use crate::models::BacktestInst;
use li::tools::time::UnixTimeStamp;
use std::collections::HashMap;
use yue::models::Decimal;

#[derive(Clone)]
pub enum OrderReason {
    ReBalance,
    PositionChange,
}

#[derive(Clone)]
pub struct OrderInfo {
    pub inst_id: u64,
    pub order_amount: Decimal,
    pub unrealized_pnl: Decimal,
    pub realized_pnl: Decimal,
    pub entry_price: Decimal,
    pub order_reason: OrderReason,
}
#[derive(Clone)]
pub struct AccountSnapshot {
    pub timestamp: UnixTimeStamp,
    pub wallet_balance: Decimal,
    pub margin_balance: Decimal,
    pub realized_pnl: Decimal,
    pub unrealized_pnl: Decimal,
    pub commission: Decimal,
    pub margin_ratio: Decimal,
    pub turnover_monthly: Decimal,
    pub leverage: Decimal,
}

#[derive(Clone)]
pub struct BacktestResult {
    pub account_history: Vec<AccountSnapshot>,
    pub order_infos: Vec<OrderInfo>,
}

#[derive(Clone)]
pub struct BacktestPosition {
    pub position: Decimal,
    pub entry_price: Decimal,
}

#[derive(Clone)]
pub struct SequencePosition<'p> {
    position_state: &'p HashMap<u64, BacktestPosition>,
    instruments: &'p HashMap<u64, BacktestInst>,
}

#[derive(Clone)]
pub struct TickBacktestResult {
    pub account_snapshot: AccountSnapshot,
    pub order_infos: Vec<OrderInfo>,
}

#[derive(Debug, PartialEq)]
pub struct PositionTarget {
    pub inst_id: u64,
    pub position_target: Decimal,
    pub close: Decimal,
    pub trade_price: Option<Decimal>,
    pub next_close: Option<Decimal>,
    pub funding_fee: Option<Decimal>, //永续合约的用，其他一律为None
}

#[derive(Debug, PartialEq)]
pub struct TimestampPositionTarget {
    pub(crate) timestamp: i64,
    pub(crate) value: Vec<PositionTarget>,
}

#[derive(Clone)]
pub struct PNL {
    pub realized_pnl: Decimal,
    pub unrealized_pnl: Decimal,
    /// 当前周期资金费用，不提前计入下一周期。
    pub funding_fee: Decimal,
    pub commission: Decimal,
    pub hold_value: Decimal,
}

///
/// 预计的收益和订单信息
///
#[derive(Clone)]
pub struct ReadyPosChg {
    pub pnl: PNL,
    pub order_info: OrderInfo,
}
