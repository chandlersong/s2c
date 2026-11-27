use crate::errors::YuError;
use li::tools::time::UnixTimeStamp;
use std::collections::HashMap;
use std::sync::Arc;
use yue::models::Decimal;

/// 订单产生的原因分类。
#[derive(Clone, Debug, PartialEq)]
pub enum OrderReason {
    /// 正常周期再平衡调仓订单（按下一周期 `trade_price` 成交）。
    ReBalance,
    /// 异常或强制仓位变动订单（如下一周期行情缺失或合约下架时，按当前 `close` 强制平仓）。
    PositionChange,
}

/// 单个标的在一次 tick 中产生的订单成交明细（仅记录本次成交，不承担持仓状态传递）。
#[derive(Clone, Debug, PartialEq)]
pub struct OrderInfo {
    /// 交易标的唯一 ID。
    pub inst_id: u64,
    /// 本次成交数量（正数买入，负数卖出，零表示本 tick 未下单）。
    pub order_amount: Decimal,
    /// 本次反向平仓产生的已实现盈亏（纯平仓盈亏，不含资金费与手续费）。
    pub realized_pnl: Decimal,
    /// 本次订单的实际成交价（正常调仓取 `trade_price`，下架强平取当前 `close`；非账户持仓加权均价）。
    pub entry_price: Decimal,
    /// 本次订单触发原因。
    pub order_reason: OrderReason,
}

/// 单个 tick 结算后的完整账户状态快照。
///
/// 包含资金指标与当前活跃持仓映射（`positions` 仅保留非零活跃持仓，清零标的会在结算后移除）。
#[derive(Clone, Debug, PartialEq)]
pub struct AccountSnapshot {
    /// 本次快照对应的期末结算时间戳（`t + Δt`，取 `TimestampPositionTarget.next_timestamp`，与 `next_close` 及本周期资金费结算时刻一致）。
    pub timestamp: UnixTimeStamp,
    /// 钱包余额，递推公式：`上一期 wallet_balance + realized_pnl + funding_fee - commission`。
    pub wallet_balance: Decimal,
    /// 保证金余额（账户总权益），计算公式：`wallet_balance + unrealized_pnl`，可供下一周期换算目标仓位与风控检查使用。
    pub margin_balance: Decimal,
    /// 本 tick 所有标的平仓汇总的已实现盈亏（纯平仓盈亏，不含资金费与手续费）。
    pub realized_pnl: Decimal,
    /// 本 tick 活跃持仓按期末 `next_close` 结算的资金费汇总（正数表示收取，负数表示支付）。
    pub funding_fee: Decimal,
    /// 期末所有活跃持仓按 `next_close` 盯市计算的未实现盈亏汇总。
    pub unrealized_pnl: Decimal,
    /// 本 tick 所有成交订单的手续费总额（正数表示费用支出）。
    pub commission: Decimal,
    /// 保证金率（`margin_balance / total_hold_value`，其中 `total_hold_value = ∑ |pos| × next_close`，即实际有效杠杆的倒数）；空仓时为 `None`，用于外层回测循环判定是否低于维持保证金率触发爆仓，并追踪真实杠杆风险。
    pub margin_ratio: Option<Decimal>,
    /// 本 tick 所有订单按成交价计算的成交总额（单期不跨 tick 累加，供外层按时间窗口汇总计算换手率）。
    pub trade_value: Decimal,
    /// 本 tick 外部输入的目标杠杆（直接记录 `TimestampPositionTarget.leverage`，区分于 `1 / margin_ratio` 反映的事后实际有效杠杆）。
    pub leverage: Decimal,
    /// 本 tick 结算后的活跃持仓映射（`inst_id -> BacktestPosition`），仅保留非零持仓，清零标的会在结算后移除。
    pub positions: HashMap<u64, BacktestPosition>,
    /// 账户是否已触发爆仓（当本 tick 结算后 `margin_ratio < min_margin_ratio` 或 `margin_balance <= 0` 时置为 `true`；一旦为 `true`，后续 tick 将保持归零与空仓状态不再交易，以保证快照数量与时间序列一致）。
    pub is_liquidated: bool,
}

/// 完整回测运行结果汇总。
#[derive(Clone)]
pub struct BacktestResult {
    /// 按时间顺序记录的各 tick 账户快照历史。
    pub account_history: Vec<AccountSnapshot>,
    /// 回测期间产生的所有订单明细列表。
    pub order_infos: Vec<OrderInfo>,
}

/// 单个标的当前的持仓状态。
#[derive(Clone, Debug, PartialEq)]
pub struct BacktestPosition {
    /// 有符号持仓数量（正数为多头，负数为空头，零为空仓）。
    pub position: Decimal,
    /// 当前持仓的加权平均入场价（同向加仓加权更新，部分减仓保持不变，反手取新成交价，清仓归零）。
    pub entry_price: Decimal,
}

/// 单个 tick 结算后的输出结果。
#[derive(Clone)]
pub struct TickBacktestResult {
    /// 本 tick 期末结算后的完整账户快照。
    pub account_snapshot: AccountSnapshot,
    /// 本 tick 针对各目标标的生成的订单列表。
    pub order_infos: Vec<OrderInfo>,
}

/// 单个标的在一个 tick 内的目标仓位及配套行情输入（覆盖信号时刻 `t` 至下一周期收盘 `t + Δt`）。
#[derive(Debug, PartialEq)]
pub struct PositionTarget {
    /// 交易标的唯一 ID。
    pub inst_id: u64,
    /// 本 tick 期望达到的有符号目标持仓数量（正数做多，负数做空，零为清仓）。
    pub position_target: Decimal,
    /// 信号生成时刻 `t` 的当前周期收盘价（用于最小名义金额过滤及合约下架时的强平价格）。
    pub close: Decimal,
    /// 下一周期的执行成交价（如 `next_open` 或成交均价）；缺失或非正时视为下期行情无效并按 `close` 强平。
    pub trade_price: Option<Decimal>,
    /// 下一周期收盘价（`t + Δt` 时刻）；既用于确认下一周期行情有效，也是活跃持仓期末计算 `unrealized_pnl`、`hold_value` 与 `funding_fee` 的盯市基准价。
    pub next_close: Option<Decimal>,
    /// 下一周期结算的资金费率（正费率下多头支付、空头收取，按期末 `next_close` 计提）。
    pub funding_fee: Option<Decimal>, //永续合约的用，其他一律为None
}

/// 单个 tick 的全市场目标仓位输入。
#[derive(Debug, PartialEq)]
pub struct TimestampPositionTarget {
    /// 信号生成时刻（当前周期收盘时间戳 `t`，对应 `PositionTarget.close`）。
    pub(crate) timestamp: UnixTimeStamp,
    /// 期末结算时刻（下一周期收盘时间戳 `t + Δt`，对应 `PositionTarget.next_close` 与结算输出的 `AccountSnapshot.timestamp`）。
    pub(crate) next_timestamp: UnixTimeStamp,
    /// 本周期外部输入的目标杠杆。
    pub(crate) leverage: Decimal,
    /// 本周期所有目标标的列表。
    pub(crate) value: Vec<PositionTarget>,
}

/// 单个标的在一次 tick 成交中产生的已实现盈亏与手续费汇总。
#[derive(Clone, Debug, PartialEq)]
pub struct PNL {
    /// 本次平仓产生的已实现盈亏（纯平仓盈亏，不含资金费与手续费）。
    pub realized_pnl: Decimal,
    /// 本次成交产生的手续费（正数表示费用支出）。
    pub commission: Decimal,
}

///
/// 预计的收益和订单信息
///
#[derive(Clone, Debug, PartialEq)]
pub struct ReadyPosChg {
    /// 本次单标的成交产生的已实现盈亏与手续费。
    pub pnl: PNL,
    /// 本次单标的生成的订单成交明细。
    pub order_info: OrderInfo,
}

/// 动态或静态杠杆计算器接口。
///
/// 上层回测模块依赖此 trait，以便当前使用固定静态杠杆，后续平滑扩展为基于历史账户曲线的动态杠杆策略。
#[cfg_attr(any(test, feature = "mockable"), mockall::automock)]
pub trait LeverageCalculatorTrait {
    /// 根据历史账户快照（最后一个元素为当前最新快照）与当前信号时间戳，计算本周期目标杠杆。
    fn cal_leverage(&self, account_history: &[AccountSnapshot], timestamp: UnixTimeStamp) -> Result<Decimal, YuError>;
}

/// 线程安全的杠杆计算器类型别名。
pub type LeverageCalculator = Arc<dyn LeverageCalculatorTrait + Send + Sync>;

/// 固定静态杠杆计算器。
pub struct StaticLeverage {
    /// 固定目标杠杆倍数。
    pub leverage: Decimal,
}

impl StaticLeverage {
    /// 创建固定目标杠杆为 `leverage` 的静态杠杆计算器。
    pub fn new(leverage: Decimal) -> Self {
        Self { leverage }
    }
}

impl LeverageCalculatorTrait for StaticLeverage {
    fn cal_leverage(&self, _account_history: &[AccountSnapshot], _timestamp: UnixTimeStamp) -> Result<Decimal, YuError> {
        Ok(self.leverage)
    }
}

/// 创建包装为 `LeverageCalculator` 的静态杠杆实例。
pub fn new_static_leverage(leverage: Decimal) -> LeverageCalculator {
    Arc::new(StaticLeverage::new(leverage))
}
