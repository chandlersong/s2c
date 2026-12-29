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
use crate::backtest::results::amount::OneTickAmountCalculator;
use crate::backtest::results::models::{AccountSnapshot, BacktestResult, LeverageCalculator, PositionTarget, TimestampPositionTarget};
use crate::errors::YuError;
use crate::models::BacktestInst;
use li::tools::time::UnixTimeStamp;
use polars::prelude::{DataFrame, DataType, IntoLazy, JoinArgs, JoinType, NULL, SortMultipleOptions, col, lit};
use rust_decimal::prelude::FromPrimitive;
use std::collections::{BTreeMap, HashMap, HashSet};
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

/// 单个标的在某一时间点 K 线的基础行情缓存，用于补齐退池持仓的清仓目标。
struct MarketBar {
    /// 当期开盘价（对应上一周期的 `trade_price`）。
    open: Option<Decimal>,
    /// 当期收盘价（对应 `close` 与上一周期的 `next_close`）。
    close: Option<Decimal>,
    /// 当期结算资金费率（现货等一律为 `None`）。
    funding_fee: Option<Decimal>,
}

/// 将 `f64` 转换为 `Decimal`。
///
/// # 参数与中间值
/// - `value`: 待转换浮点数。
fn to_decimal(value: f64) -> Result<Decimal, YuError> {
    Decimal::from_f64(value).ok_or_else(|| YuError::DataError(format!("invalid decimal: {value}")))
}

/// 从行情 DataFrame 构建 `(window_end, inst_id) -> MarketBar` 查找表与最大行情时间戳。
///
/// # 参数与中间值
/// - `market_data`: K 线行情 DataFrame。
/// - `window_ends` / `inst_ids` / `opens` / `closes` / `funding_fees`: 行情列视图。
/// - `market_lookup`: 构建出的行情索引映射。
/// - `max_ts`: 全市场行情最大时间戳。
fn build_market_lookup(market_data: &DataFrame) -> Result<(HashMap<(UnixTimeStamp, u64), MarketBar>, Option<UnixTimeStamp>), YuError> {
    // 提取键列、开收盘价与可选资金费率列。
    let window_ends = market_data.column("window_end")?.i64()?;
    let inst_ids = market_data.column("inst_id")?.i64()?;
    let opens = market_data.column("open")?.f64()?;
    let closes = market_data.column("close")?.f64()?;
    let funding_fees = market_data
        .column("funding_fee")
        .or_else(|_| market_data.column("funding_rate"))
        .ok()
        .map(|col| col.f64())
        .transpose()?;

    // 逐行收集正有限开/收盘价与有限资金费率，并更新全局最大时间戳。
    let mut market_lookup = HashMap::with_capacity(market_data.height());
    let mut max_ts: Option<UnixTimeStamp> = None;
    for row in 0..market_data.height() {
        let ts = u64::try_from(
            window_ends
                .get(row)
                .ok_or_else(|| YuError::DataError(format!("null window_end at row {row}")))?,
        )
        .map_err(|_| YuError::DataError(format!("negative window_end at row {row}")))?;
        let inst_id = u64::try_from(
            inst_ids
                .get(row)
                .ok_or_else(|| YuError::DataError(format!("null inst_id at row {row}")))?,
        )
        .map_err(|_| YuError::DataError(format!("negative inst_id at row {row}")))?;
        max_ts = Some(max_ts.map_or(ts, |cur| cur.max(ts)));

        let open = opens.get(row).filter(|p| p.is_finite() && *p > 0.0).map(to_decimal).transpose()?;
        let close = closes.get(row).filter(|p| p.is_finite() && *p > 0.0).map(to_decimal).transpose()?;
        let funding_fee = funding_fees
            .and_then(|c| c.get(row))
            .filter(|r| r.is_finite())
            .map(to_decimal)
            .transpose()?;
        market_lookup.insert((ts, inst_id), MarketBar { open, close, funding_fee });
    }

    Ok((market_lookup, max_ts))
}

/// 将匹配好行情的 DataFrame 按时间戳升序分组为 `TimestampPositionTarget` 列表。
/// 注意：返回项中的 `PositionTarget.position_target` 暂存原始 `position_ratio`，待逐 tick 确定杠杆后在 `BatchCalculateReturn::calculate` 中原地换算为数量。
///
/// # 参数与中间值
/// - `df`: `match_position_market_data` 返回的 DataFrame。
/// - `interval_ms`: 单个 tick 的毫秒步长，用于生成 `next_timestamp`。
/// - `timestamps` / `inst_ids` / `ratios` / `closes` / `trade_prices` / `next_closes` / `funding_fees`: 各目标列视图。
/// - `grouped`: 按信号时间戳升序分组的 `PositionTarget` 临时映射。
fn group_ratio_targets(df: &DataFrame, interval_ms: UnixTimeStamp) -> Result<Vec<TimestampPositionTarget>, YuError> {
    // 提取合并表各目标列。
    let timestamps = df.column("timestamp")?.i64()?;
    let inst_ids = df.column("inst_id")?.i64()?;
    let ratios = df.column("position_ratio")?.f64()?;
    let closes = df.column("close")?.f64()?;
    let trade_prices = df.column("trade_price")?.f64()?;
    let next_closes = df.column("next_close")?.f64()?;
    let funding_fees = df.column("funding_fee")?.f64()?;

    // 逐行解析并按时间戳归组（position_target 暂存 position_ratio）。
    let mut grouped: BTreeMap<UnixTimeStamp, Vec<PositionTarget>> = BTreeMap::new();
    for row in 0..df.height() {
        let ts = u64::try_from(
            timestamps
                .get(row)
                .ok_or_else(|| YuError::DataError(format!("null timestamp at row {row}")))?,
        )
        .map_err(|_| YuError::DataError(format!("negative timestamp at row {row}")))?;
        let inst_id = u64::try_from(
            inst_ids
                .get(row)
                .ok_or_else(|| YuError::DataError(format!("null inst_id at row {row}")))?,
        )
        .map_err(|_| YuError::DataError(format!("negative inst_id at row {row}")))?;
        grouped.entry(ts).or_default().push(PositionTarget {
            inst_id,
            position_target: to_decimal(
                ratios
                    .get(row)
                    .ok_or_else(|| YuError::DataError(format!("null position_ratio at row {row}")))?,
            )?,
            close: to_decimal(closes.get(row).ok_or_else(|| YuError::DataError(format!("null close at row {row}")))?)?,
            trade_price: trade_prices.get(row).map(to_decimal).transpose()?,
            next_close: next_closes.get(row).map(to_decimal).transpose()?,
            funding_fee: funding_fees.get(row).map(to_decimal).transpose()?,
        });
    }

    // 组装为有序 TimestampPositionTarget 列表（leverage 占位 0，待每期动态计算后回填）。
    grouped
        .into_iter()
        .map(|(timestamp, value)| {
            let next_timestamp = timestamp
                .checked_add(interval_ms)
                .ok_or_else(|| YuError::DataError("next_timestamp overflow".to_string()))?;
            Ok(TimestampPositionTarget {
                timestamp,
                next_timestamp,
                leverage: Decimal::ZERO,
                value,
            })
        })
        .collect()
}

/// 为本期退出选股池的活跃持仓补齐 `position_target = 0` 清仓目标，满足 `one_tick` 全量持仓校验。
///
/// # 参数与中间值
/// - `tick`: 当前周期的目标输入（原地追加缺失活跃持仓）。
/// - `account`: 交易前账户快照。
/// - `market_lookup`: 行情索引表。
/// - `present`: 本期目标已覆盖的 `inst_id` 集合。
/// - `missing`: 需补齐清仓的活跃 `inst_id` 升序列表。
fn fill_exit_targets(
    tick: &mut TimestampPositionTarget,
    account: &AccountSnapshot,
    market_lookup: &HashMap<(UnixTimeStamp, u64), MarketBar>,
) -> Result<(), YuError> {
    if account.is_liquidated || account.positions.is_empty() {
        return Ok(());
    }

    // 收集本期已有标的，筛选并排序上期活跃但本期未出现的退池标的。
    let present: HashSet<u64> = tick.value.iter().map(|item| item.inst_id).collect();
    let mut missing: Vec<u64> = account
        .positions
        .iter()
        .filter(|(id, pos)| !pos.position.is_zero() && !present.contains(id))
        .map(|(&id, _)| id)
        .collect();
    missing.sort_unstable();

    // 查出退池标的当前 close 与下期行情，生成零目标清仓项。
    for inst_id in missing {
        let close = market_lookup.get(&(tick.timestamp, inst_id)).and_then(|bar| bar.close).ok_or_else(|| {
            YuError::DataError(format!(
                "market close not found for active position inst_id {inst_id} at {}",
                tick.timestamp
            ))
        })?;
        let next_bar = market_lookup.get(&(tick.next_timestamp, inst_id));
        tick.value.push(PositionTarget {
            inst_id,
            position_target: Decimal::ZERO,
            close,
            trade_price: next_bar.and_then(|bar| bar.open),
            next_close: next_bar.and_then(|bar| bar.close),
            funding_fee: next_bar.and_then(|bar| bar.funding_fee),
        });
    }

    Ok(())
}

/// 批量模式仓位比例收益计算器，内部复用 `match_position_market_data` 与 `OneTickAmountCalculator` 逐周期推进结算。
pub struct BatchCalculateReturn {
    /// 每个 tick 的时间间隔。
    tick_interval: HistoryInterval,
    /// 合约基础信息映射。
    instruments: HashMap<u64, BacktestInst>,
    /// 单 tick 数量级结算计算器。
    amount_calculator: OneTickAmountCalculator,
    /// 杠杆计算器。
    leverage_calculator: LeverageCalculator,
}

impl BatchCalculateReturn {
    /// 创建批量模式仓位比例收益计算器。
    pub fn new(
        tick_interval: HistoryInterval,
        instruments: HashMap<u64, BacktestInst>,
        amount_calculator: OneTickAmountCalculator,
        leverage_calculator: LeverageCalculator,
    ) -> Self {
        BatchCalculateReturn {
            tick_interval,
            instruments,
            amount_calculator,
            leverage_calculator,
        }
    }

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
    /// # 实现说明（补充）
    /// - `account_history` 第 0 条记录首个信号时间戳的初始快照，末尾缺少下一根 K 线的信号跳过不送入 `one_tick`。
    /// - `group_ratio_targets` 直接构造 `Vec<TimestampPositionTarget>`（暂存 `position_ratio`），循环内原地按当期杠杆与资金折算为数量后直接送入 `one_tick`。
    ///
    /// # 参数与中间值
    /// - `initial_amount`: 初始钱包资金（必须为正）。
    /// - `position_data` / `market_data`: 仓位比例表与 K 线行情表。
    /// - `position_with_market`: 匹配两期行情后的 DataFrame。
    /// - `market_lookup` / `max_ts`: 全市场行情索引及最大行情时间戳。
    /// - `ticks`: 按信号时间戳升序排列的 `TimestampPositionTarget` 列表。
    /// - `first_ts`: 首个信号时间戳。
    /// - `account_history` / `order_infos`: 账户快照历史与订单明细列表。
    /// - `tick` / `current_account` / `leverage` / `all_trade_usdt` / `tick_result`: 单周期迭代、杠杆换算与结算结果变量。
    pub fn calculate(&self, initial_amount: Decimal, position_data: &DataFrame, market_data: &DataFrame) -> Result<BacktestResult, YuError> {
        // 校验初始资金并完成仓位与前后两期行情匹配。
        if initial_amount <= Decimal::ZERO {
            return Err(YuError::DataError("initial_amount must be positive".to_string()));
        }
        let position_with_market = match_position_market_data(position_data, market_data, &self.tick_interval)?;
        if position_with_market.height() == 0 {
            return Ok(BacktestResult {
                account_history: vec![],
                order_infos: vec![],
            });
        }

        // 构建行情索引、按时间生成 TimestampPositionTarget 列表并写入第 0 条初始快照。
        let (market_lookup, max_ts) = build_market_lookup(market_data)?;
        let ticks = group_ratio_targets(&position_with_market, self.tick_interval.to_milliseconds())?;
        let first_ts = ticks
            .first()
            .ok_or_else(|| YuError::DataError("no timestamps found in position data".to_string()))?
            .timestamp;
        let mut account_history = vec![AccountSnapshot {
            timestamp: first_ts,
            wallet_balance: initial_amount,
            margin_balance: initial_amount,
            realized_pnl: Decimal::ZERO,
            funding_fee: Decimal::ZERO,
            unrealized_pnl: Decimal::ZERO,
            commission: Decimal::ZERO,
            margin_ratio: None,
            trade_value: Decimal::ZERO,
            leverage: Decimal::ZERO,
            positions: HashMap::new(),
            is_liquidated: false,
        }];
        let mut order_infos = Vec::new();

        // 逐周期推进：计算杠杆并在原地把仓位比例换算为目标数量，补齐退池持仓后直接调用 one_tick。
        for mut tick in ticks {
            if max_ts.is_none_or(|max| tick.next_timestamp > max) {
                continue;
            }
            let current_account = account_history.last().expect("account_history always contains initial snapshot");
            let leverage = self.leverage_calculator.cal_leverage(&account_history, tick.timestamp)?;
            if leverage < Decimal::ZERO {
                return Err(YuError::DataError("leverage must be non-negative".to_string()));
            }
            tick.leverage = leverage;

            // 将暂存的 position_ratio 原地替换为绝对目标数量，并补齐退池清仓标的。
            let all_trade_usdt = current_account.margin_balance * leverage;
            for item in &mut tick.value {
                if item.close <= Decimal::ZERO {
                    return Err(YuError::DataError(format!("close must be positive for inst_id {}", item.inst_id)));
                }
                item.position_target = all_trade_usdt * item.position_target / item.close;
            }
            fill_exit_targets(&mut tick, current_account, &market_lookup)?;

            // 调用 OneTickAmountCalculator 完成单周期结算并累积历史快照与订单。
            let tick_result = self.amount_calculator.one_tick(&tick, current_account, &self.instruments)?;
            account_history.push(tick_result.account_snapshot);
            order_infos.extend(tick_result.order_infos);
        }

        Ok(BacktestResult {
            account_history,
            order_infos,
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

    use crate::backtest::models::BacktestConfig;
    use crate::backtest::results::amount::new_one_tick_amount_calculator;
    use crate::backtest::results::models::{MockLeverageCalculatorTrait, OrderReason, new_static_leverage};
    use crate::models::BacktestInstTrait;
    use rust_decimal::dec;
    use std::sync::Arc;

    struct TestInstrument(u64);

    impl BacktestInstTrait for TestInstrument {
        fn inst_id(&self) -> u64 {
            self.0
        }
        fn symbol(&self) -> &str {
            "BTCUSDT"
        }
        fn status(&self) -> &str {
            "TRADING"
        }
        fn base_asset(&self) -> &str {
            "BTC"
        }
        fn quote_asset(&self) -> &str {
            "USDT"
        }
        fn instrument_type(&self) -> &str {
            "binance_SWAP"
        }
        fn min_trade_size(&self) -> Decimal {
            Decimal::from(5)
        }
        fn min_trade_quantity(&self) -> Decimal {
            dec!(0.1)
        }
        fn tick_size(&self) -> Decimal {
            dec!(0.01)
        }
    }

    fn test_instruments(ids: &[u64]) -> HashMap<u64, BacktestInst> {
        ids.iter().map(|&id| (id, Box::new(TestInstrument(id)) as BacktestInst)).collect()
    }

    fn pos_df(rows: &[(i64, i64, f64)]) -> DataFrame {
        DataFrame::new(vec![
            Series::new("timestamp".into(), rows.iter().map(|r| r.0).collect::<Vec<_>>()).into(),
            Series::new("inst_id".into(), rows.iter().map(|r| r.1).collect::<Vec<_>>()).into(),
            Series::new("position_ratio".into(), rows.iter().map(|r| r.2).collect::<Vec<_>>()).into(),
        ])
        .unwrap()
    }

    fn kline_df(rows: &[(i64, i64, f64, f64, Option<f64>)]) -> DataFrame {
        let mut cols = vec![
            Series::new("window_end".into(), rows.iter().map(|r| r.0).collect::<Vec<_>>()).into(),
            Series::new("inst_id".into(), rows.iter().map(|r| r.1).collect::<Vec<_>>()).into(),
            Series::new("open".into(), rows.iter().map(|r| r.2).collect::<Vec<_>>()).into(),
            Series::new("close".into(), rows.iter().map(|r| r.3).collect::<Vec<_>>()).into(),
        ];
        if rows.iter().any(|r| r.4.is_some()) {
            cols.push(Series::new("funding_rate".into(), rows.iter().map(|r| r.4).collect::<Vec<_>>()).into());
        }
        DataFrame::new(cols).unwrap()
    }

    // 测试目的：验证动态杠杆业务场景：BatchCalculateReturn 在净值回撤后读取完整历史快照曲线下调杠杆并按新资金缩减持仓。
    // 准备数据：3 小时、单标的 1001，初始 10000；动态杠杆在余额 >= 10000 时给 2 倍、扣手续费回撤后降为 1 倍，比例恒为 0.5（价格恒定 100）。
    // 初始条件、过程与预期输出：第 1 期 2 倍建仓 100@100（余额降至 9990）；第 2 期动态降至 1 倍并减仓至 50@100，历史共 3 条快照。
    #[test]
    fn batch_dynamic_leverage_adjusts_position_from_account_history() {
        let mut mock_lev = MockLeverageCalculatorTrait::new();
        mock_lev.expect_cal_leverage().times(2).returning(|history, ts| {
            let wallet = history.last().unwrap().wallet_balance;
            assert_eq!(history.len(), if ts == 3_600_000 { 1 } else { 2 });
            Ok(if wallet >= Decimal::from(10000) {
                Decimal::from(2)
            } else {
                Decimal::ONE
            })
        });
        let pos = pos_df(&[(3_600_000, 1001, 0.5), (7_200_000, 1001, 0.5), (10_800_000, 1001, 0.5)]);
        let kline = kline_df(&[
            (3_600_000, 1001, 100.0, 100.0, None),
            (7_200_000, 1001, 100.0, 100.0, None),
            (10_800_000, 1001, 100.0, 100.0, None),
        ]);
        let calc = BatchCalculateReturn::new(
            HistoryInterval::OneHour,
            test_instruments(&[1001]),
            new_one_tick_amount_calculator(BacktestConfig::new(dec!(0.001), dec!(0.01))),
            Arc::new(mock_lev),
        );

        let res = calc.calculate(Decimal::from(10000), &pos, &kline).unwrap();

        assert_eq!(res.account_history.len(), 3);
        assert_eq!(res.account_history[1].positions[&1001].position, Decimal::from(100));
        assert_eq!(res.account_history[2].leverage, Decimal::ONE);
        assert_eq!(res.account_history[2].positions[&1001].position, Decimal::from(50));
    }

    // 测试目的：验证多空选币轮动业务场景：调仓、退池标的自动补齐清仓、新选入标的开仓，并跳过末尾无下期行情信号。
    // 准备数据：3 小时、3 标的（1001/1002/1003），第 1 期 1001(+0.5)/1002(-0.5)，第 2 期 1001(+0.3)/1003(+0.5) 且 1002 退池。
    // 初始条件、过程与预期输出：共 3 条快照、5 笔订单；1002 自动以 +50 买平退出，1001 调仓至 28.6@100，1003 开仓 104.9@50。
    #[test]
    fn batch_rotates_long_short_portfolio_and_closes_dropped_positions() {
        let pos = pos_df(&[
            (3_600_000, 1001, 0.5),
            (3_600_000, 1002, -0.5),
            (7_200_000, 1001, 0.3),
            (7_200_000, 1003, 0.5),
            (10_800_000, 1001, 0.3),
            (10_800_000, 1003, 0.5),
        ]);
        let kline = kline_df(&[
            (3_600_000, 1001, 100.0, 100.0, None),
            (3_600_000, 1002, 100.0, 100.0, None),
            (3_600_000, 1003, 50.0, 50.0, None),
            (7_200_000, 1001, 100.0, 110.0, None),
            (7_200_000, 1002, 100.0, 100.0, None),
            (7_200_000, 1003, 50.0, 50.0, None),
            (10_800_000, 1001, 110.0, 120.0, None),
            (10_800_000, 1002, 100.0, 100.0, None),
            (10_800_000, 1003, 50.0, 55.0, None),
        ]);
        let calc = BatchCalculateReturn::new(
            HistoryInterval::OneHour,
            test_instruments(&[1001, 1002, 1003]),
            new_one_tick_amount_calculator(BacktestConfig::new(dec!(0.001), dec!(0.01))),
            new_static_leverage(Decimal::ONE),
        );

        let res = calc.calculate(Decimal::from(10000), &pos, &kline).unwrap();

        assert_eq!(res.account_history.len(), 3);
        assert_eq!(res.account_history[1].positions[&1002].position, Decimal::from(-50));
        assert!(!res.account_history[2].positions.contains_key(&1002));
        assert_eq!(res.account_history[2].positions[&1001].position, dec!(28.6));
        assert_eq!(res.account_history[2].positions[&1003].position, dec!(104.9));
        assert_eq!(res.order_infos.len(), 5);
    }

    // 测试目的：验证中途单合约下架强平业务场景：下架标的按当期 close 强平退出，其余标的继续正常持有。
    // 准备数据：3 小时、标的 1001 与 1002，第 3 个时间点 1002 缺失行情（下架），1001 行情完整。
    // 初始条件、过程与预期输出：第 2 期结算时 1002 生成成交价 95、数量 -50 的 PositionChange 强平单并清空持仓，1001 保持持仓。
    #[test]
    fn batch_force_closes_delisted_instrument_while_continuing_other_positions() {
        let pos = pos_df(&[
            (3_600_000, 1001, 0.5),
            (3_600_000, 1002, 0.5),
            (7_200_000, 1001, 0.5),
            (7_200_000, 1002, 0.5),
            (10_800_000, 1001, 0.5),
        ]);
        let kline = kline_df(&[
            (3_600_000, 1001, 100.0, 100.0, None),
            (3_600_000, 1002, 100.0, 100.0, None),
            (7_200_000, 1001, 100.0, 105.0, None),
            (7_200_000, 1002, 100.0, 95.0, None),
            (10_800_000, 1001, 105.0, 110.0, None),
        ]);
        let calc = BatchCalculateReturn::new(
            HistoryInterval::OneHour,
            test_instruments(&[1001, 1002]),
            new_one_tick_amount_calculator(BacktestConfig::new(dec!(0.001), dec!(0.01))),
            new_static_leverage(Decimal::ONE),
        );

        let res = calc.calculate(Decimal::from(10000), &pos, &kline).unwrap();

        assert_eq!(res.account_history.len(), 3);
        assert!(res.account_history[2].positions.contains_key(&1001));
        assert!(!res.account_history[2].positions.contains_key(&1002));
        assert!(res.order_infos.iter().any(|o| {
            o.inst_id == 1002
                && o.order_amount == Decimal::from(-50)
                && o.entry_price == Decimal::from(95)
                && o.order_reason == OrderReason::PositionChange
        }));
    }

    // 测试目的：验证中途爆仓业务场景：触发爆仓后，之后剩余周期全部记为零并保持快照数量与时间序列一致。
    // 准备数据：4 小时满仓 10 倍杠杆信号，第 1 期下跌至 91 触发爆仓（min_margin_ratio=0.1），后续两期价格回升。
    // 初始条件、过程与预期输出：返回 4 条对齐快照，第 2 条起 is_liquidated=true 且第 3/4 条全字段为零、无新订单。
    #[test]
    fn batch_liquidates_mid_backtest_and_keeps_all_zero_snapshots_for_remaining_ticks() {
        let pos = pos_df(&[
            (3_600_000, 1001, 1.0),
            (7_200_000, 1001, 1.0),
            (10_800_000, 1001, 1.0),
            (14_400_000, 1001, 1.0),
        ]);
        let kline = kline_df(&[
            (3_600_000, 1001, 100.0, 100.0, None),
            (7_200_000, 1001, 100.0, 91.0, None),
            (10_800_000, 1001, 91.0, 95.0, None),
            (14_400_000, 1001, 95.0, 100.0, None),
        ]);
        let calc = BatchCalculateReturn::new(
            HistoryInterval::OneHour,
            test_instruments(&[1001]),
            new_one_tick_amount_calculator(BacktestConfig::new(dec!(0.001), dec!(0.1))),
            new_static_leverage(Decimal::from(10)),
        );

        let res = calc.calculate(Decimal::from(1000), &pos, &kline).unwrap();

        assert_eq!(res.account_history.len(), 4);
        assert!(!res.account_history[0].is_liquidated);
        assert!(res.account_history[1].is_liquidated);
        for snap in &res.account_history[2..] {
            assert!(snap.is_liquidated && snap.positions.is_empty() && snap.margin_ratio.is_none());
            assert_eq!(snap.wallet_balance, Decimal::ZERO);
            assert_eq!(snap.margin_balance, Decimal::ZERO);
            assert_eq!(snap.realized_pnl, Decimal::ZERO);
            assert_eq!(snap.funding_fee, Decimal::ZERO);
            assert_eq!(snap.unrealized_pnl, Decimal::ZERO);
            assert_eq!(snap.commission, Decimal::ZERO);
            assert_eq!(snap.trade_value, Decimal::ZERO);
            assert_eq!(snap.leverage, Decimal::ZERO);
        }
        assert_eq!(res.order_infos.len(), 1);
    }

    // 测试目的：验证持仓切换至全平观望业务场景：清仓后后续周期不再产生资金费与浮动盈亏。
    // 准备数据：3 小时永续合约行情（funding_rate=0.01），第 1 期持仓 0.5，第 2 期调至 0.0。
    // 初始条件、过程与预期输出：第 1 期资金费 -55；第 2 期清仓后 funding_fee=0、unrealized_pnl=0、margin_ratio=None、positions 为空。
    #[test]
    fn batch_exits_all_positions_to_flat_and_stops_funding_fee() {
        let pos = pos_df(&[(3_600_000, 1001, 0.5), (7_200_000, 1001, 0.0), (10_800_000, 1001, 0.0)]);
        let kline = kline_df(&[
            (3_600_000, 1001, 100.0, 100.0, Some(0.01)),
            (7_200_000, 1001, 100.0, 110.0, Some(0.01)),
            (10_800_000, 1001, 110.0, 120.0, Some(0.01)),
        ]);
        let calc = BatchCalculateReturn::new(
            HistoryInterval::OneHour,
            test_instruments(&[1001]),
            new_one_tick_amount_calculator(BacktestConfig::new(dec!(0.001), dec!(0.01))),
            new_static_leverage(Decimal::ONE),
        );

        let res = calc.calculate(Decimal::from(10000), &pos, &kline).unwrap();

        assert_eq!(res.account_history.len(), 3);
        assert_eq!(res.account_history[1].funding_fee, Decimal::from(-55));
        assert_eq!(res.account_history[2].funding_fee, Decimal::ZERO);
        assert_eq!(res.account_history[2].unrealized_pnl, Decimal::ZERO);
        assert_eq!(res.account_history[2].margin_ratio, None);
        assert!(res.account_history[2].positions.is_empty());
    }
}
