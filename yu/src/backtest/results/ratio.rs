//!
//! 在本mod中。想要作为一个回测结果的trait。
//! 在构思的时候，我想做成Sequence为主的模式。
//!
//! 主要原因是这个算是比较核心的一个模块。最好代码共享。而batch，本质是Sequence的一个组合。
//! 除非用polar这类作用，Batch也没有任何优化
//!
//! 本mod计算的是通过仓位的占比来计算整体的收益。也就是说，会不断的去rebalance仓位持有的各个的instrument。
//! 不考虑也不支持任何的固定的某个instrument的固定持仓的情况。计划中，这类情况应该在其他的mod实现。
//! 主要的原因还是，这类情况相对来适用性最广。因为这种可以去模拟那种固定持仓的情况。
//!
//! 而且觉得，这里的仓位调整，应该在策略方面，而不应该在这里。
//!
//!

use crate::backtest::core::ReturnCalculateTrait;
use crate::backtest::results::models::{AccountSnapshot, BacktestPosition, BacktestResult};
use crate::errors::YuError;
use crate::models::BacktestInst;
use polars::prelude::{DataFrame, DataType, IntoLazy, JoinArgs, JoinType, NULL, SortMultipleOptions, col, lit};
use std::collections::{HashMap, HashSet};
use yue::models::{Decimal, HistoryInterval};

///
/// 把position data和market data进行匹配。然后返回一个新的DataFrame，里面包含了position data和对应的market data。
/// 为了下一步做准备。单独列出来，主要主要是为了代码整洁，而且因为真实的处理场景数据比较大，所以都是用dataframe来处理。
/// - 输入参数，可以参考BatchCalculateReturn的calculate方法的参数说明。
/// - 返回的字段，可以参考yu/src/backtest/results/models.rs中的PositionTarget
///     - PositionTarget中的position_target是一个amount，而这里的position_data传入position_ratio，这里不用做转换，一般用外部来做转换。这个保留。并且不计算position_target
///
///
/// # 参数与中间值
/// - `position_data`: 仓位比例 DataFrame，包含 `time_stamp` 或 `timestamp`、`inst_id`、`position_ratio` 字段。
/// - `market_data`: 市场 K 线 DataFrame，包含 `window_end`、`inst_id`、`open`、`close` 及可选 `funding_fee` / `funding_rate` 字段。
/// - `tick_interval`: 每个 tick 的时间间隔，用于计算下一周期的成交与收盘时间戳。
/// - `position_timestamp_column`: 仓位表中实际使用的时间戳列名（`time_stamp` 或 `timestamp`）。
/// - `interval_ms`: `tick_interval` 转换后的有符号毫秒数。
/// - `positions`: 标准化时间戳并附带 `next_timestamp` 的仓位惰性查询。
/// - `funding_fee_expr`: 资金费率列表达式，无对应列时填充为空 `Float64`。
/// - `current_market`: 当前 tick 的市场收盘价惰性查询。
/// - `next_market`: 下一 tick 的开盘成交价、收盘价与资金费率惰性查询。
/// - `joined`: 关联并排序后的仓位与行情合并结果 DataFrame。
fn match_position_market_data(position_data: &DataFrame, market_data: &DataFrame, tick_interval: &HistoryInterval) -> Result<DataFrame, YuError> {
    // 兼容 time_stamp 和 timestamp 两种仓位时间戳列名。
    let position_timestamp_column = if position_data.get_column_index("time_stamp").is_some() {
        "time_stamp"
    } else {
        "timestamp"
    };
    validate_position_data(position_data, position_timestamp_column)?;

    // 计算当前 tick 到下一 tick 的毫秒步长并构建仓位惰性视图。
    let interval_ms = i64::try_from(tick_interval.to_milliseconds()).map_err(|_| YuError::DataError("tick interval is too large".to_string()))?;
    let positions = position_data.clone().lazy().select([
        col(position_timestamp_column).alias("timestamp"),
        (col(position_timestamp_column) + lit(interval_ms)).alias("next_timestamp"),
        col("inst_id"),
        col("position_ratio"),
    ]);

    // 根据行情表是否携带资金费率列构造统一的 funding_fee 表达式。
    let funding_fee_expr = if market_data.get_column_index("funding_fee").is_some() {
        col("funding_fee")
    } else if market_data.get_column_index("funding_rate").is_some() {
        col("funding_rate").alias("funding_fee")
    } else {
        lit(NULL).cast(DataType::Float64).alias("funding_fee")
    };
    let current_market = market_data
        .clone()
        .lazy()
        .select([col("window_end").alias("timestamp"), col("inst_id"), col("close")]);

    // 提取下一周期行情的开盘价、收盘价与资金费率，用于匹配成交价、下期收盘价与下期结算的资金费率。
    let next_market = market_data.clone().lazy().select([
        col("window_end").alias("next_timestamp"),
        col("inst_id"),
        col("open").alias("trade_price"),
        col("close").alias("next_close"),
        funding_fee_expr,
    ]);

    // 左连接当前与下一周期行情，保留目标输出字段并按时间和标的排序。
    let joined = positions
        .join(
            current_market,
            [col("timestamp"), col("inst_id")],
            [col("timestamp"), col("inst_id")],
            JoinArgs::new(JoinType::Left),
        )
        .join(
            next_market,
            [col("next_timestamp"), col("inst_id")],
            [col("next_timestamp"), col("inst_id")],
            JoinArgs::new(JoinType::Left),
        )
        .select([
            col("timestamp"),
            col("inst_id"),
            col("position_ratio"),
            col("close"),
            col("trade_price"),
            col("next_close"),
            col("funding_fee"),
        ])
        .collect()
        .map_err(|error| YuError::DataError(error.to_string()))?
        .sort(["timestamp", "inst_id"], SortMultipleOptions::default())
        .map_err(|error| YuError::DataError(error.to_string()))?;

    // 校验每行仓位都能匹配到唯一的有效当前行情，且可选下一周期价格与资金费率合法。
    validate_matched_market_data(&joined, position_data.height())?;

    Ok(joined)
}

/// 校验仓位 DataFrame 的主键唯一性与仓位比例数值合法性。
///
/// # 参数与中间值
/// - `position_data`: 待校验的仓位 DataFrame。
/// - `position_timestamp_column`: 仓位表中使用的时间戳列名。
/// - `position_timestamps`: 仓位表时间戳列视图。
/// - `position_inst_ids`: 仓位表标的代码列视图。
/// - `position_ratios`: 仓位表目标比例列视图。
/// - `position_keys`: 用于检测 `(timestamp, inst_id)` 重复的集合。
/// - `row`: 当前校验的行索引。
/// - `timestamp`: 当前行时间戳。
/// - `inst_id`: 当前行标的代码。
/// - `position_ratio`: 当前行仓位比例。
fn validate_position_data(position_data: &DataFrame, position_timestamp_column: &str) -> Result<(), YuError> {
    // 读取校验所需的仓位时间戳、标的代码和仓位比例列。
    let position_timestamps = position_data
        .column(position_timestamp_column)
        .and_then(|column| column.i64())
        .map_err(|error| YuError::DataError(error.to_string()))?;
    let position_inst_ids = position_data
        .column("inst_id")
        .and_then(|column| column.i64())
        .map_err(|error| YuError::DataError(error.to_string()))?;
    let position_ratios = position_data
        .column("position_ratio")
        .and_then(|column| column.f64())
        .map_err(|error| YuError::DataError(error.to_string()))?;

    // 记录已出现的 (timestamp, inst_id) 主键，确保无重复持仓记录。
    let mut position_keys = HashSet::with_capacity(position_data.height());
    for row in 0..position_data.height() {
        // 校验主键字段非空、inst_id 非负且组合键不重复。
        let timestamp = position_timestamps
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("null {position_timestamp_column} at row {row}")))?;
        let inst_id = position_inst_ids
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("null position inst_id at row {row}")))?;
        if inst_id < 0 {
            return Err(YuError::DataError(format!("negative position inst_id at row {row}")));
        }
        if !position_keys.insert((timestamp, inst_id)) {
            return Err(YuError::DataError(format!(
                "duplicate position key for timestamp {timestamp} and inst_id {inst_id}"
            )));
        }

        // 校验仓位比例非空且为有限数值（允许负数和零）。
        let position_ratio = position_ratios
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("null position_ratio at row {row}")))?;
        if !position_ratio.is_finite() {
            return Err(YuError::DataError(format!("position_ratio must be finite at row {row}")));
        }
    }

    Ok(())
}

/// 校验合并后的 DataFrame 没有重复行情匹配，且当前行情必存在、各价格及资金费率字段合法。
///
/// # 参数与中间值
/// - `joined`: 左连接市场数据后的结果 DataFrame。
/// - `expected_rows`: 原始 `position_data` 的行数，用于判断是否存在重复行情匹配。
/// - `timestamps`: 合并结果的时间戳列视图。
/// - `inst_ids`: 合并结果的标的代码列视图。
/// - `closes`: 当前周期收盘价列视图。
/// - `trade_prices`: 下一周期成交价（open）列视图。
/// - `next_closes`: 下一周期收盘价列视图。
/// - `funding_fees`: 下一周期资金费率列视图。
/// - `row`: 当前校验的行索引。
/// - `timestamp`: 当前行时间戳。
/// - `inst_id`: 当前行标的代码。
/// - `close`: 当前行收盘价。
/// - `trade_price`: 当前行下一周期成交价（可为空）。
/// - `next_close`: 当前行下一周期收盘价（可为空）。
/// - `funding_fee`: 当前行下一周期资金费率（可为空）。
fn validate_matched_market_data(joined: &DataFrame, expected_rows: usize) -> Result<(), YuError> {
    // 行数超过输入持仓行数说明存在重复市场数据匹配到同一持仓行。
    if joined.height() > expected_rows {
        return Err(YuError::DataError("duplicate market data matched to position rows".to_string()));
    }

    // 读取待校验的键列、价格列与资金费率列。
    let timestamps = joined
        .column("timestamp")
        .and_then(|column| column.i64())
        .map_err(|error| YuError::DataError(error.to_string()))?;
    let inst_ids = joined
        .column("inst_id")
        .and_then(|column| column.i64())
        .map_err(|error| YuError::DataError(error.to_string()))?;
    let closes = joined
        .column("close")
        .and_then(|column| column.f64())
        .map_err(|error| YuError::DataError(error.to_string()))?;
    let trade_prices = joined
        .column("trade_price")
        .and_then(|column| column.f64())
        .map_err(|error| YuError::DataError(error.to_string()))?;
    let next_closes = joined
        .column("next_close")
        .and_then(|column| column.f64())
        .map_err(|error| YuError::DataError(error.to_string()))?;
    let funding_fees = joined
        .column("funding_fee")
        .and_then(|column| column.f64())
        .map_err(|error| YuError::DataError(error.to_string()))?;

    // 逐行检查当前收盘价存在且为正，下一周期价格和资金费率满足有限性要求。
    for row in 0..joined.height() {
        let timestamp = timestamps
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("null timestamp at row {row}")))?;
        let inst_id = inst_ids
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("null inst_id at row {row}")))?;
        let close = closes
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("market data not found for inst_id {inst_id} at {timestamp}")))?;
        if !close.is_finite() || close <= 0.0 {
            return Err(YuError::DataError(format!("market close must be finite and positive at row {row}")));
        }

        // 校验下一周期开盘价、收盘价（若存在则必须为正有限数）及资金费率（若存在则必须有限）。
        let trade_price = trade_prices.get(row);
        if trade_price.is_some_and(|price| !price.is_finite() || price <= 0.0) {
            return Err(YuError::DataError(format!("next market open must be finite and positive at row {row}")));
        }
        let next_close = next_closes.get(row);
        if next_close.is_some_and(|price| !price.is_finite() || price <= 0.0) {
            return Err(YuError::DataError(format!("next market close must be finite and positive at row {row}")));
        }
        let funding_fee = funding_fees.get(row);
        if funding_fee.is_some_and(|rate| !rate.is_finite()) {
            return Err(YuError::DataError(format!("funding_fee must be finite at row {row}")));
        }
    }

    Ok(())
}

pub struct SequenceCalculateReturn {
    tick_interval: HistoryInterval,
    account: AccountSnapshot,
}

impl SequenceCalculateReturn {
    pub fn new(tick_interval: HistoryInterval, initial_account: AccountSnapshot) -> Self {
        SequenceCalculateReturn {
            tick_interval,
            account: initial_account,
        }
    }
}

impl ReturnCalculateTrait for SequenceCalculateReturn {}

pub struct BatchCalculateReturn {
    position_state: HashMap<u64, BacktestPosition>, // inst_id -> position
    tick_interval: HistoryInterval,
    instruments: HashMap<u64, BacktestInst>, // inst_id -> instrument
}

impl BatchCalculateReturn {
    /// # 参数
    /// ## position_data:
    /// DataFrame, 包含了每个时间点的仓位信息，包含了timestamp, inst_id, position_ratio, direction等字段
    /// 1. timestamp应该是连续的。也就是说在max和min之间的每个时间点都应该有数据，因为同一时间，inst_id个数不一定，所以不能确定。
    /// 2. position_ratio是仓位占总资金的比例，可能为负，direction是方向，1表示多头，-1表示空头
    /// ## market_data: DataFrame, 包含了每个时间点的市场信息，inst_id, price等字段
    /// 标准的K线的数据。必须有window_end和close两个字段,时间戳是以window_end为准
    ///
    /// # 需求
    /// 简单的来说，
    /// 1. 账户变化。
    ///     - 余额变化
    ///     - 收益变化
    ///     - 换手率
    /// 2. 有多少笔交易。
    ///
    /// # 设计
    ///
    /// ## struct维护
    /// 1. 账户信息。记录需要变化的内容
    /// 2. instrument的基础信息，比如最小交易单位，最小变动价格等
    ///
    /// ## 流程
    /// 1. 预处理数据，用match_position_market_data做相应的调整。
    /// 2. 生成一个AccountSnapshot的历史记录，初始金额wallet_balance为initial_amount
    /// 3. 按日期，转换成TimestampPositionTarget
    /// 4. 在每个周期中，用yu/src/backtest/results/amount.rs中AmountCalculator的on_tick方法，计算每个时间点的账户变化
    ///     - 做好ratio道position的转换
    /// 5. 组合成BacktestResult返回
    ///
    ///
    fn calculate(&self, initial_amount: Decimal, position_data: &DataFrame, market_data: &DataFrame) -> Result<BacktestResult, YuError> {
        let position_with_market = match_position_market_data(&position_data, &market_data, &self.tick_interval)?;
        Ok(BacktestResult {
            account_history: vec![],
            order_infos: vec![],
        })
    }
}

impl ReturnCalculateTrait for BatchCalculateReturn {}

#[cfg(test)]
mod tests {
    use super::*;
    use polars::prelude::{NamedFrom, Series};

    // 测试目的：验证 match_position_market_data 主流程能将仓位记录与当前/下一周期行情数据正确匹配并输出目标列。
    // 准备的数据：1 行仓位数据（timestamp=3_600_000, inst_id=1001, position_ratio=0.5）与 2 行连续小时 K 线行情数据（3_600_000 与 7_200_000）。
    // 初始条件与过程：使用 HistoryInterval::OneHour 调用 match_position_market_data，连接当前 close 及下一周期 open/close。
    // 预期输出：返回包含 7 个目标列的 1 行 DataFrame，close=100.0、trade_price=Some(102.0)、next_close=Some(105.0)、funding_fee=None。
    #[test]
    fn matches_position_with_current_and_next_market_data() {
        // 准备单时间点单标的的仓位目标比例数据。
        let position_data = DataFrame::new(vec![
            Series::new("timestamp".into(), vec![3_600_000_i64]).into(),
            Series::new("inst_id".into(), vec![1001_i64]).into(),
            Series::new("position_ratio".into(), vec![0.5_f64]).into(),
        ])
        .unwrap();
        // 准备当前周期（3_600_000）与下一周期（7_200_000）的 K 线行情数据。
        let market_data = DataFrame::new(vec![
            Series::new("window_end".into(), vec![3_600_000_i64, 7_200_000_i64]).into(),
            Series::new("inst_id".into(), vec![1001_i64, 1001_i64]).into(),
            Series::new("open".into(), vec![95.0_f64, 102.0_f64]).into(),
            Series::new("close".into(), vec![100.0_f64, 105.0_f64]).into(),
        ])
        .unwrap();

        // 执行仓位与行情数据匹配。
        let matched = match_position_market_data(&position_data, &market_data, &HistoryInterval::OneHour).unwrap();
        let column_names: Vec<&str> = matched.get_column_names().iter().map(|name| name.as_str()).collect();

        assert_eq!(matched.height(), 1);
        assert_eq!(
            column_names,
            vec![
                "timestamp",
                "inst_id",
                "position_ratio",
                "close",
                "trade_price",
                "next_close",
                "funding_fee"
            ]
        );
        assert_eq!(matched.column("timestamp").unwrap().i64().unwrap().get(0), Some(3_600_000));
        assert_eq!(matched.column("inst_id").unwrap().i64().unwrap().get(0), Some(1001));
        assert_eq!(matched.column("position_ratio").unwrap().f64().unwrap().get(0), Some(0.5));
        assert_eq!(matched.column("close").unwrap().f64().unwrap().get(0), Some(100.0));
        assert_eq!(matched.column("trade_price").unwrap().f64().unwrap().get(0), Some(102.0));
        assert_eq!(matched.column("next_close").unwrap().f64().unwrap().get(0), Some(105.0));
        assert_eq!(matched.column("funding_fee").unwrap().f64().unwrap().get(0), None);
    }

    // 测试目的：验证永续合约的资金费率是从下一周期（next_timestamp）的行情行提取，而不是当前周期。
    // 准备的数据：1 行仓位数据（timestamp=3_600_000, inst_id=1001）与 2 行连续小时 K 线行情（3_600_000 的 funding_rate=0.001，7_200_000 的 funding_rate=0.005）。
    // 初始条件与过程：调用 match_position_market_data，连接当前 close 及下一周期 open/close/funding_rate。
    // 预期输出：输出行的 funding_fee 为下一周期的 0.005。
    #[test]
    fn matches_next_period_funding_rate_from_next_timestamp() {
        let position_data = DataFrame::new(vec![
            Series::new("timestamp".into(), vec![3_600_000_i64]).into(),
            Series::new("inst_id".into(), vec![1001_i64]).into(),
            Series::new("position_ratio".into(), vec![0.5_f64]).into(),
        ])
        .unwrap();
        let market_data = DataFrame::new(vec![
            Series::new("window_end".into(), vec![3_600_000_i64, 7_200_000_i64]).into(),
            Series::new("inst_id".into(), vec![1001_i64, 1001_i64]).into(),
            Series::new("open".into(), vec![95.0_f64, 102.0_f64]).into(),
            Series::new("close".into(), vec![100.0_f64, 105.0_f64]).into(),
            Series::new("funding_rate".into(), vec![0.001_f64, 0.005_f64]).into(),
        ])
        .unwrap();

        let matched = match_position_market_data(&position_data, &market_data, &HistoryInterval::OneHour).unwrap();

        assert_eq!(matched.height(), 1);
        assert_eq!(matched.column("close").unwrap().f64().unwrap().get(0), Some(100.0));
        assert_eq!(matched.column("trade_price").unwrap().f64().unwrap().get(0), Some(102.0));
        assert_eq!(matched.column("next_close").unwrap().f64().unwrap().get(0), Some(105.0));
        assert_eq!(matched.column("funding_fee").unwrap().f64().unwrap().get(0), Some(0.005));
    }

    // 测试目的：验证合约下架或处于末期没有下一周期行情时，仅保留当前 close，下一周期价格与资金费率均为 None 且不报错。
    // 准备的数据：1 行仓位数据（timestamp=3_600_000, inst_id=1001）与仅有当前周期（3_600_000）的 K 线行情数据。
    // 初始条件与过程：调用 match_position_market_data 进行左连接与合法性校验。
    // 预期输出：输出 1 行，close=Some(100.0)，trade_price、next_close、funding_fee 均为 None。
    #[test]
    fn leaves_next_period_fields_null_when_instrument_delisted() {
        let position_data = DataFrame::new(vec![
            Series::new("timestamp".into(), vec![3_600_000_i64]).into(),
            Series::new("inst_id".into(), vec![1001_i64]).into(),
            Series::new("position_ratio".into(), vec![0.5_f64]).into(),
        ])
        .unwrap();
        let market_data = DataFrame::new(vec![
            Series::new("window_end".into(), vec![3_600_000_i64]).into(),
            Series::new("inst_id".into(), vec![1001_i64]).into(),
            Series::new("open".into(), vec![95.0_f64]).into(),
            Series::new("close".into(), vec![100.0_f64]).into(),
            Series::new("funding_rate".into(), vec![0.001_f64]).into(),
        ])
        .unwrap();

        let matched = match_position_market_data(&position_data, &market_data, &HistoryInterval::OneHour).unwrap();

        assert_eq!(matched.height(), 1);
        assert_eq!(matched.column("close").unwrap().f64().unwrap().get(0), Some(100.0));
        assert_eq!(matched.column("trade_price").unwrap().f64().unwrap().get(0), None);
        assert_eq!(matched.column("next_close").unwrap().f64().unwrap().get(0), None);
        assert_eq!(matched.column("funding_fee").unwrap().f64().unwrap().get(0), None);
    }
}
