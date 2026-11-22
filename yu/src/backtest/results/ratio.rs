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
use crate::backtest::results::models::{
    AccountSnapshot, BacktestPosition, BacktestResult, SequencePosition, TickBacktestResult, TimestampPositionTarget,
};
use crate::errors::YuError;
use crate::models::BacktestInst;
use li::tools::time::UnixTimeStamp;
use polars::prelude::{DataFrame, IntoLazy, JoinArgs, JoinType, SortMultipleOptions, col, lit};
use rust_decimal::prelude::FromPrimitive;
use std::collections::{HashMap, HashSet};
use yue::models::{Decimal, HistoryInterval};

fn decimal_from_f64(value: f64, field: &str, row: usize) -> Result<Decimal, YuError> {
    Decimal::from_f64(value).ok_or_else(|| YuError::DataError(format!("{field} cannot be represented as Decimal at row {row}")))
}

///
/// TODO: 这个函数的逻辑有点复杂。需要拆分成几个小函数。然后加上注释
/// 就是返回dataframe。然后在外部组变成相应的对象。相对灵活
///
fn match_position_market_data<F>(
    position_data: &DataFrame,
    market_data: &DataFrame,
    tick_interval: &HistoryInterval,
    mut process_timestamp: F,
) -> Result<(), YuError>
where
    F: FnMut(TimestampPositionTarget) -> Result<(), YuError>,
{
    let position_timestamp_column = if position_data.get_column_index("time_stamp").is_some() {
        "time_stamp"
    } else {
        "timestamp"
    };
    let position_timestamps = position_data
        .column(position_timestamp_column)
        .and_then(|column| column.i64())
        .map_err(|error| YuError::DataError(error.to_string()))?;
    let position_inst_ids = position_data
        .column("inst_id")
        .and_then(|column| column.i64())
        .map_err(|error| YuError::DataError(error.to_string()))?;
    let mut position_keys = HashSet::with_capacity(position_data.height());
    for row in 0..position_data.height() {
        let timestamp = position_timestamps
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("null {position_timestamp_column} at row {row}")))?;
        let inst_id = position_inst_ids
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("null position inst_id at row {row}")))?;
        if !position_keys.insert((timestamp, inst_id)) {
            return Err(YuError::DataError(format!(
                "duplicate position key for timestamp {timestamp} and inst_id {inst_id}"
            )));
        }
    }

    let interval_ms = i64::try_from(tick_interval.to_milliseconds()).map_err(|_| YuError::DataError("tick interval is too large".to_string()))?;
    let positions = position_data.clone().lazy().with_columns([
        col(position_timestamp_column).alias("timestamp"),
        (col(position_timestamp_column) + lit(interval_ms)).alias("next_timestamp"),
    ]);
    let current_market = market_data
        .clone()
        .lazy()
        .select([col("window_end").alias("timestamp"), col("inst_id"), col("close")]);
    let next_market = market_data.clone().lazy().select([
        col("window_end").alias("next_timestamp"),
        col("inst_id"),
        col("open").alias("trade_price"),
        col("close").alias("next_close"),
    ]);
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
        ])
        .collect()
        .map_err(|error| YuError::DataError(error.to_string()))?
        .sort(["timestamp", "inst_id"], SortMultipleOptions::default())
        .map_err(|error| YuError::DataError(error.to_string()))?;

    if joined.height() > position_data.height() {
        return Err(YuError::DataError("duplicate market data matched to position rows".to_string()));
    }

    let timestamps = joined
        .column("timestamp")
        .and_then(|column| column.i64())
        .map_err(|error| YuError::DataError(error.to_string()))?;
    let inst_ids = joined
        .column("inst_id")
        .and_then(|column| column.i64())
        .map_err(|error| YuError::DataError(error.to_string()))?;
    let position_ratios = joined
        .column("position_ratio")
        .and_then(|column| column.f64())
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
    let mut current_timestamp = None;
    let mut current_positions = Vec::new();

    for row in 0..joined.height() {
        let timestamp = timestamps
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("null {position_timestamp_column} at row {row}")))?;
        let inst_id = inst_ids
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("null position inst_id at row {row}")))?;
        let inst_id = u64::try_from(inst_id).map_err(|_| YuError::DataError(format!("negative position inst_id at row {row}")))?;
        let position_ratio = position_ratios
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("null position_ratio at row {row}")))?;
        if !position_ratio.is_finite() {
            return Err(YuError::DataError(format!("position_ratio must be finite at row {row}")));
        }
        let position_ratio = decimal_from_f64(position_ratio, "position_ratio", row)?;
        let close = closes
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("market data not found for inst_id {inst_id} at {timestamp}")))?;
        if !close.is_finite() || close <= 0.0 {
            return Err(YuError::DataError(format!("market close must be finite and positive at row {row}")));
        }
        let close = decimal_from_f64(close, "close", row)?;
        let trade_price = trade_prices.get(row);
        if trade_price.is_some_and(|price| !price.is_finite() || price <= 0.0) {
            return Err(YuError::DataError(format!("next market open must be finite and positive at row {row}")));
        }
        let trade_price = trade_price.map(|price| decimal_from_f64(price, "trade_price", row)).transpose()?;
        let next_close = next_closes.get(row);
        if next_close.is_some_and(|price| !price.is_finite() || price <= 0.0) {
            return Err(YuError::DataError(format!("next market close must be finite and positive at row {row}")));
        }
        let next_close = next_close.map(|price| decimal_from_f64(price, "next_close", row)).transpose()?;

        if let Some(previous_timestamp) = current_timestamp {
            if previous_timestamp != timestamp {
                process_timestamp(TimestampPositionTarget {
                    timestamp: previous_timestamp,
                    value: std::mem::take(&mut current_positions),
                })?;
            }
        }
        current_timestamp = Some(timestamp);
    }

    if let Some(timestamp) = current_timestamp {
        process_timestamp(TimestampPositionTarget {
            timestamp,
            value: current_positions,
        })?;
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

impl ReturnCalculateTrait for SequenceCalculateReturn {
    type Position<'p> = SequencePosition<'p>;
    type Market<'p> = &'p DataFrame;
    type Result = TickBacktestResult;

    fn calculate<'p>(&self, position_data: Self::Position<'p>, market_data: Self::Market<'p>) -> Result<Self::Result, YuError> {
        todo!()
    }
}

pub struct BatchCalculateReturn {
    position_state: HashMap<u64, BacktestPosition>, // inst_id -> position
    tick_interval: HistoryInterval,
    instruments: HashMap<u64, BacktestInst>, // inst_id -> instrument
}

impl BatchCalculateReturn {}

impl ReturnCalculateTrait for BatchCalculateReturn {
    type Position<'p> = DataFrame;
    type Market<'p> = DataFrame;
    type Result = BacktestResult;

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
    /// ## 方法
    /// 1. 分组position_data的tick，然后在market_data中找到对应的价格，计算账户变化和交易信息
    /// 2. 每个instrument+tick单独计算，然后汇总。
    ///
    ///
    fn calculate<'p>(&self, position_data: Self::Position<'p>, market_data: Self::Market<'p>) -> Result<Self::Result, YuError> {
        match_position_market_data(&position_data, &market_data, &self.tick_interval, |_| Ok(()))?;
        Ok(BacktestResult {
            account_history: vec![],
            order_infos: vec![],
        })
    }
}
