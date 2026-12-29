use crate::backtest::models::{BacktestConfig, QuantityRoundingMode};
use crate::backtest::results::models::{
    AccountSnapshot, BacktestPosition, OrderInfo, OrderReason, PNL, PositionTarget, ReadyPosChg, TickBacktestResult, TimestampPositionTarget,
};
use crate::errors::YuError;
use crate::models::BacktestInst;
use li::tools::time::UnixTimeStamp;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use yue::models::Decimal;

/// 按 instrument 或 account 和 tick 计算仓位变化与盈亏。
///
/// 上层调用方依赖此 trait 后，可以在单元测试中使用 `MockOneTickAmountCalculatorTrait` 替代实际计算。
#[cfg_attr(any(test, feature = "mockable"), mockall::automock)]
pub trait OneTickAmountCalculatorTrait {
    /// 计算一个 instrument 在一个 tick 中的订单成交与已实现盈亏。
    /// 若 `instruments` 为 `None`，则回退使用 `BacktestConfig` 中的默认最小下单金额与默认最小数量步长。
    fn one_instrument_one_tick<'a>(
        &self,
        target: &PositionTarget,
        position: &BacktestPosition,
        instruments: Option<&'a BacktestInst>,
    ) -> Result<ReadyPosChg, YuError>;

    /// 计算一个 account 在一个 tick 中的新持仓、账户快照与订单列表。
    ///
    /// 采用期末结算模型：`targets.timestamp` 时刻产生信号、下一周期按 `trade_price` 成交、
    /// 持有至 `targets.next_timestamp` 按 `next_close` 结算并输出 `timestamp = targets.next_timestamp` 的 `AccountSnapshot`。
    /// 详细时间轴语义及回测末尾/实盘接入注意事项见 `calculate_one_tick` 文档注释。
    fn one_tick(
        &self,
        targets: &TimestampPositionTarget,
        account: &AccountSnapshot,
        instruments: &HashMap<u64, BacktestInst>,
    ) -> Result<TickBacktestResult, YuError>;
}

pub type OneTickAmountCalculator = Arc<dyn OneTickAmountCalculatorTrait + Send + Sync>;

pub fn new_one_tick_amount_calculator(config: BacktestConfig) -> OneTickAmountCalculator {
    Arc::new(AmountCalculator::new(config))
}

/// 使用回测配置执行仓位变化、盈亏与爆仓计算。
pub struct AmountCalculator {
    /// 此计算器实例使用的回测配置（含手续费率与维持保证金率阈值）。
    pub config: BacktestConfig,
}

impl AmountCalculator {
    /// 使用指定的 `BacktestConfig` 创建计算器。
    pub fn new(config: BacktestConfig) -> Self {
        Self { config }
    }
}

impl OneTickAmountCalculatorTrait for AmountCalculator {
    fn one_instrument_one_tick<'a>(
        &self,
        target: &PositionTarget,
        position: &BacktestPosition,
        instruments: Option<&'a BacktestInst>,
    ) -> Result<ReadyPosChg, YuError> {
        calculate_one_instrument_one_tick(target, position, instruments, &self.config)
    }

    fn one_tick(
        &self,
        targets: &TimestampPositionTarget,
        account: &AccountSnapshot,
        instruments: &HashMap<u64, BacktestInst>,
    ) -> Result<TickBacktestResult, YuError> {
        calculate_one_tick(targets, account, instruments, &self.config)
    }
}

///
/// 计算一个instrument在一个tick中因为仓位变化，而产生的收益和order。
/// - 不涉及仓位的变化。仓位的变化，应该在其调用的地方去管理。
///     - 外部的仓位变化，应该根据这里的PNL的变化来定义。
/// - 产生的订单。在使用时，更偏向于日志，或者实盘时候，发给执行模块去执行的。
///     - 这里其实我也没有想好，因为这样会产生很多rebalance的小订单。但是分析的时候是没用的。现在的初步设想是分析订单放入策略模块。
///
/// # 数据计算
/// 1. realized_position: 本次订单平掉的数量，计算方式为当前仓位与反向订单量绝对值的较小值。
/// 2. realized_pnl: 已实现盈亏，计算公式为：(trade_price - entry_price) * realized_position * 当前仓位方向。
/// 3. trade_amount: 本次交易金额，计算公式为：trade_price * order_amount.abs()。
/// 4. unrealized_pnl: 未实现盈亏，计算公式为：(close - 新持仓均价) * 新持仓数量。
/// 5. hold_value: 持仓价值，计算公式为：close * 新持仓数量.abs()。
/// 6. commission: 手续费，计算公式为：trade_amount * c_rate
/// # 基本流程
///
/// 1. 将 position_target 作为有符号目标数量（负数代表做空）。
/// 2. 根据当前持仓与目标数量的差值计算订单，并处理最小下单单位和最小名义金额。
/// 3. 按成交方向拆分已平仓数量，计算已实现/未实现盈亏、费用和持仓价值。
/// 4. 返回 PNL 汇总及包含新持仓状态的 OrderInfo。
/// OrderInfo 只记录本次订单，不承担持仓状态的传递。
///
///
/// # 规则
/// 1. instrument的下架
///     - target中的trade_price或者next_close为None，说明下架了
///     - 下架的instrument，以target的close的价格来平仓
/// 2. 数量按 instrument 的最小交易数量取最近档位，小于最小名义金额的非零目标单不下单。
/// 3. 当前周期资金费按交易前仓位和当前收盘价计算；手续费沿用 Python cal_one_symbol 的计算方式。
/// 5. next_close 用于确认下一周期行情有效；不用于当前tick的任何计算。
///
/// # 参数与中间值
/// - `target`: 本 tick 的目标数量及当前/下一周期市场数据。
/// - `position`: 交易前仓位数量和入场均价。
/// - `instruments`: 最小下单数量和最小名义金额规则。
/// - `c_rate`: 本次成交的手续费率。
/// - `min_trade_quantity` / `min_trade_size`: 数量精度和名义金额限制。
/// - `order_amount` / `trade_price` / `order_reason`: 本次订单数量、成交价和原因。
/// - `raw_order_amount` / `rounded_order`: 舍入前后的目标持仓差值。
/// - `order_value` / `commission`: 本次订单按成交价计算的名义金额及手续费。
/// - `current_position` / `new_position`: 交易前后的仓位数量。
/// - `realized_position` / `position_direction` / `realized_pnl`: 平仓数量、原仓位方向及已实现盈亏。
/// - `next_close`: 用于确认下一周期行情有效；不用于当前tick的任何计算。
/// - `funding_rate` / `funding_fee`: 当前周期费率及按本 tick 仓位计算的资金费用。
/// - `new_entry_price` / `unrealized_pnl`: 新仓位均价及未实现盈亏。
/// - `hold_value`: 当前持仓的名义价值。
///
/// # FUTURE
/// 1. 这个方法暂时先以函数方式保留，而不是改成trait。以后想明白的时候再重构
///     - 主要是因为想要降低复杂度。否则就是trait，套trait，太复杂了。而且以后还要重构
/// 2. 像c_rate，这种交易的常数，改成一个类。以后重构的重构的时候考虑吧。
/// 当前调用入口已使用 `AmountCalculator` 持有手续费率；本函数仅实现具体计算。
/// 3. 职责边界（已重构）：本函数仅负责单标的成交与已实现结算（`order_amount`、`trade_price`、`realized_pnl`、`commission`），
///    不再计算 `new_position`、`new_entry_price`、`unrealized_pnl`、`funding_fee` 与 `hold_value`（统一由 `calculate_one_account_one_tick` 计算）。
/// 4. 扩展配置（`BacktestConfig`）：
///    - 合约不存在（`instruments` 为 `None`）时，回退使用 `config.default_min_trade_size` 与 `config.default_min_trade_quantity`。
///    - 最小名义金额校验直接使用实际成交价 `trade_price`（无下期成交价时沿用下架强平分支按 `target.close` 平仓）。
///    - `filter_close_orders_by_min_notional`：控制目标为零的清仓单是否受最小名义金额过滤（下架强平分支始终无条件平仓）。
///    - `quantity_rounding_mode`：支持对差值做银行家舍入，或先对目标持仓向零截断再减去当前持仓。
///
/// # 输入/输出范本
/// ```text
/// 输入: target = PositionTarget { position_target: 0.001916, close: 33453, trade_price: Some(33453), next_close: Some(33500) },
///       position = BacktestPosition { position: 0, entry_price: 0 },
///       instruments = None,
///       config = BacktestConfig { c_rate: 0.0006, default_min_trade_size: 5, default_min_trade_quantity: 0.001, quantity_rounding_mode: TargetTruncateToZero, ... }
/// 输出: Ok(ReadyPosChg { order_info: OrderInfo { order_amount: 0.001, entry_price: 33453, .. }, pnl: PNL { commission: 0.0200718, .. } })
/// ```
fn calculate_one_instrument_one_tick(
    target: &PositionTarget,
    position: &BacktestPosition,
    instrument: Option<&BacktestInst>,
    config: &BacktestConfig,
) -> Result<ReadyPosChg, YuError> {
    // 合约存在时使用合约自身的数量精度和最小名义金额；合约不存在时回退至 BacktestConfig 默认值。
    let (min_trade_quantity, min_trade_size) = match instrument {
        Some(inst) => (inst.min_trade_quantity(), inst.min_trade_size()),
        None => (config.default_min_trade_quantity, config.default_min_trade_size),
    };
    if min_trade_quantity <= Decimal::ZERO {
        return Err(YuError::DataError(format!(
            "min_trade_quantity must be positive for inst_id {}, got {min_trade_quantity}",
            target.inst_id
        )));
    }

    // 正常情况下按下一根 K 线成交；价格缺失或无效时，沿用引擎规则按当前收盘价强平。
    // 统一确定本次订单数量、成交价和订单原因，避免后续重复判断下架状态。
    let (order_amount, trade_price, order_reason) = match (target.trade_price, target.next_close) {
        (Some(trade_price), Some(next_close)) if trade_price > Decimal::ZERO && next_close > Decimal::ZERO => {
            // 按配置的离散化策略计算对齐 min_trade_quantity 档位的下单数量。
            let rounded_order = match config.quantity_rounding_mode {
                QuantityRoundingMode::DeltaNearestEven => {
                    let raw_order_amount = target.position_target - position.position;
                    (raw_order_amount / min_trade_quantity).round_dp_with_strategy(0, rust_decimal::RoundingStrategy::MidpointNearestEven)
                        * min_trade_quantity
                }
                QuantityRoundingMode::TargetTruncateToZero => {
                    let discretized_target = (target.position_target / min_trade_quantity)
                        .round_dp_with_strategy(0, rust_decimal::RoundingStrategy::ToZero)
                        * min_trade_quantity;
                    discretized_target - position.position
                }
            };
            // 使用实际成交价 trade_price 与清仓豁免开关过滤低于最小名义金额的订单。
            let should_check_min_notional = config.filter_close_orders_by_min_notional || !target.position_target.is_zero();
            let order_amount = if should_check_min_notional && rounded_order.abs() * trade_price < min_trade_size {
                Decimal::ZERO
            } else {
                rounded_order
            };
            (order_amount, trade_price, OrderReason::ReBalance)
        }
        _ => (-position.position, target.close, OrderReason::PositionChange),
    };

    // 按实际成交价计算订单金额与手续费，并保存交易前仓位用于计算平仓盈亏。
    let order_value = order_amount.abs() * trade_price;
    let commission = order_value * config.c_rate;
    let current_position = position.position;

    // 只有反向订单会平掉已有仓位；开仓和同向加仓不产生已实现仓位。
    let realized_position = if order_amount * current_position < Decimal::ZERO {
        order_amount.abs().min(current_position.abs())
    } else {
        Decimal::ZERO
    };
    // 空仓时该方向不会影响盈亏，因为 realized_position 为零。
    let position_direction = if current_position < Decimal::ZERO {
        Decimal::NEGATIVE_ONE
    } else {
        Decimal::ONE
    };
    // 已实现盈亏仅使用本次被平掉的数量。
    let realized_pnl = realized_position * (trade_price - position.entry_price) * position_direction;

    Ok(ReadyPosChg {
        pnl: PNL { realized_pnl, commission },
        order_info: OrderInfo {
            inst_id: target.inst_id,
            order_amount,
            realized_pnl,
            // OrderInfo描述本次成交，不承载账户持仓的加权入场价。
            entry_price: trade_price,
            order_reason,
        },
    })
}

/// 根据上一 tick 持仓和本次订单成交，计算更新后的持仓数量与加权入场均价。
///
/// # 参数与中间值
/// - `position`: 交易前持仓数量与入场均价。
/// - `order_amount`: 本次成交订单数量（正买负卖）。
/// - `trade_price`: 本次成交价格。
/// - `current_position`: 交易前持仓数量。
/// - `new_position`: 交易后持仓数量（旧持仓加本次成交量）。
/// - `new_entry_price`: 交易后持仓均价（清零归零、同向加权、反手取成交价、减仓保留原均价）。
fn update_position(position: &BacktestPosition, order_amount: Decimal, trade_price: Decimal) -> BacktestPosition {
    // 无成交时直接返回原持仓，避免不必要的除法精度扰动。
    if order_amount.is_zero() {
        return position.clone();
    }

    // 计算交易后的新持仓数量，并按开仓/加仓/减仓/反手/清仓规则更新持仓均价。
    let current_position = position.position;
    let new_position = current_position + order_amount;
    let new_entry_price = if new_position.is_zero() {
        Decimal::ZERO
    } else if order_amount * current_position >= Decimal::ZERO {
        (current_position * position.entry_price + order_amount * trade_price) / new_position
    } else if order_amount.abs() >= current_position.abs() {
        trade_price
    } else {
        position.entry_price
    };

    BacktestPosition {
        position: new_position,
        entry_price: new_entry_price,
    }
}

///
/// 计算一个 account 在一个 tick 中所有目标 instrument 的持仓更新、收益汇总，并生成新的 `AccountSnapshot` 和 `OrderInfo` 列表。
/// - 复用 `calculate_one_instrument_one_tick` 计算单笔订单成交与已实现结算，并在本函数内统一更新持仓及盯市指标。
///
/// # 数据计算
/// 0. 若上期账户快照 `account.is_liquidated == true`，本 tick 不再执行任何交易，直接返回归零空仓快照（`timestamp = targets.next_timestamp`、`leverage = 0`、`is_liquidated = true`、`order_infos` 为空），以保证回测快照数量与时间序列一致。
/// 1. 校验 `targets.value` 无重复 `inst_id`，且上一 tick `account.positions` 中的活跃持仓均在本 tick 中结算。
/// 2. 对每个 `PositionTarget` 调用 `calculate_one_instrument_one_tick` 得到成交量、成交价、`realized_pnl` 与 `commission`。
/// 3. 调用 `update_position` 更新持仓与均价；持仓归零则不写入新快照，非零则写入 `new_positions`。
/// 4. 空仓（含下架强平清零）时 `funding_fee`、`unrealized_pnl` 与 `hold_value` 为 `0`；否则以 `mark_price`（`target.next_close`）计算这三项。
/// 5. `wallet_balance` = 上一 tick `wallet_balance` + `total_realized_pnl` + `total_funding_fee` - `total_commission`。
/// 6. `margin_balance` = `wallet_balance` + `total_unrealized_pnl`。
/// 7. `leverage` = 直接记录外部传入的目标输入杠杆 `targets.leverage`。
/// 8. `margin_ratio` = `total_hold_value > 0` 时为 `Some(margin_balance / total_hold_value)`，空仓时为 `None`。
/// 9. `trade_value` = 本 tick 成交总额 `total_trade_value`（不跨 tick 累加，周度/月度换手率由外层按固定时间窗口汇总）。
/// 10. `AccountSnapshot.timestamp` 取 `targets.next_timestamp`（即 `next_close` 对应的期末结算时刻）。
/// 11. 爆仓判定：若 `margin_balance <= 0` 或 `margin_ratio < config.min_margin_ratio`，则置 `is_liquidated = true`，清空 `positions`，并将 `wallet_balance`、`margin_balance`、`unrealized_pnl` 归零及 `margin_ratio` 置为 `None`（不额外扣强平手续费）。
///
/// # 时间轴语义与设计说明
/// - **期末结算时间轴**：一次 `one_tick` 覆盖“`t`（`targets.timestamp`）收盘产生信号 → 下一周期按 `trade_price` 成交调仓 →
///   持有至 `t + Δt`（`targets.next_timestamp`）收盘按 `next_close` 盯市并结算该周期 `funding_fee`”。
///   因此 `AccountSnapshot.timestamp` 记为 `targets.next_timestamp`，保证快照时间、盯市价与资金费对齐，
///   并可直接作为下一周期 `t + Δt` 计算目标仓位（`position_ratio -> position_target`）和风控检查的净值基准。
/// - **为何不用 `close` 或 `trade_price` 盯市**：
///   - 用当前 `close` 盯市会产生“用成交前价格给成交后持仓估值”的时间轴错位；
///   - 直接改成用成交瞬间的 `trade_price` 盯市会导致新开仓浮盈恒为 `0`，丢失 `(t, t + Δt]` 周期内的涨跌与爆仓风险，
///     还会使下一周期算目标仓位时拿到滞后 1 周期的 `margin_balance` 而算错，且与期末结算的 `funding_fee` 时间点不一致。
/// - **回测末尾与实盘接入说明（不影响 `one_tick` 实现）**：
///   - **回测末尾**：最后一个缺少下一根 K 线（`trade_price` / `next_close` 为 `None`）的时间点不要送入 `one_tick`，
///     否则会触发下架强平逻辑误平全仓并多扣手续费；前一个周期结算产出的快照（`timestamp = next_timestamp`）
///     已完整覆盖截至最后收盘时刻的账户状态。
///   - **实盘接入**：实盘时无需修改 `one_tick` 实现——实盘账户状态以交易所为准（或仅对已收盘完整周期跑影子账本并忽略未收盘的最后一个快照）；
///     当前时刻待发送给交易所的 `order_amount`，后续可单独复用下单量舍入与最小名义金额过滤逻辑，
///     或用当前 `close` 临时占位算出 `order_infos` 后废弃该次 `AccountSnapshot`，切勿传 `next_close = None` 导致误触发强平。
///
/// # 参数与中间值
/// - `targets`: 本 tick 的信号时间戳、期末结算时间戳、目标输入杠杆及所有目标仓位列表。
/// - `account`: 上一 tick 的账户快照（含上一 tick 的活跃持仓 `positions`）。
/// - `instruments`: 合约基础信息映射。
/// - `config`: 回测核心配置（含手续费率 `c_rate` 与维持保证金率阈值 `min_margin_ratio`）。
/// - `target_inst_ids`: 本 tick 目标列表中的所有 `inst_id` 集合，用于防重与漏传校验。
/// - `timestamp`: 本 tick 的期末结算时间戳 `targets.next_timestamp`。
/// - `total_realized_pnl` / `total_unrealized_pnl` / `total_funding_fee` / `total_commission`: 本 tick 各项盈亏与费用之和。
/// - `total_hold_value` / `total_trade_value`: 本 tick 持仓名义价值与成交金额之和。
/// - `order_infos`: 本 tick 汇总后的全部订单信息列表。
/// - `new_positions`: 本 tick 结算后的非零活跃持仓映射。
/// - `default_position`: 某合约当前无持仓时使用的零仓位默认值。
/// - `instrument` / `position` / `ready`: 当前遍历的目标合约规则、交易前持仓与单合约成交结果。
/// - `order_amount` / `trade_price`: 本次订单数量与成交价。
/// - `updated_position`: 当前标的更新后的持仓数量与入场均价。
/// - `mark_price`: 活跃持仓盯市基准价（取下一周期收盘价 `target.next_close`）。
/// - `funding_fee` / `unrealized_pnl` / `hold_value` / `trade_value`: 当前标的资金费、未实现盈亏、持仓价值与成交金额。
/// - `wallet_balance` / `margin_balance` / `unrealized_pnl` / `leverage` / `margin_ratio` / `trade_value` / `positions` / `is_liquidated`: 本 tick 结算后的账户快照指标与爆仓标记（爆仓时余额、未实现盈亏与持仓归零，保证金率置为 `None`）。
fn calculate_one_tick(
    targets: &TimestampPositionTarget,
    account: &AccountSnapshot,
    instruments: &HashMap<u64, BacktestInst>,
    config: &BacktestConfig,
) -> Result<TickBacktestResult, YuError> {
    // 若账户在先前周期已爆仓，则本 tick 不再执行任何交易，直接返回归零空仓快照以保持快照数量与时间序列一致。
    if account.is_liquidated {
        return Ok(TickBacktestResult {
            account_snapshot: AccountSnapshot {
                timestamp: targets.next_timestamp,
                wallet_balance: Decimal::ZERO,
                margin_balance: Decimal::ZERO,
                realized_pnl: Decimal::ZERO,
                funding_fee: Decimal::ZERO,
                unrealized_pnl: Decimal::ZERO,
                commission: Decimal::ZERO,
                margin_ratio: None,
                trade_value: Decimal::ZERO,
                leverage: Decimal::ZERO,
                positions: HashMap::new(),
                is_liquidated: true,
            },
            order_infos: Vec::new(),
        });
    }

    // 校验目标列表中没有重复标的，且上一 tick 的所有活跃持仓都在本 tick 目标中得到处理。
    let mut target_inst_ids = HashSet::with_capacity(targets.value.len());
    for target in &targets.value {
        if !target_inst_ids.insert(target.inst_id) {
            return Err(YuError::DataError(format!("duplicate target inst_id {}", target.inst_id)));
        }
    }
    for (&inst_id, pos) in &account.positions {
        if !pos.position.is_zero() && !target_inst_ids.contains(&inst_id) {
            return Err(YuError::DataError(format!("active position inst_id {} missing from targets", inst_id)));
        }
    }

    // 初始化本 tick 期末结算时间戳（对应 next_close 时刻）、各类累加指标、订单列表与新持仓映射。
    let timestamp: UnixTimeStamp = targets.next_timestamp;
    let mut total_realized_pnl = Decimal::ZERO;
    let mut total_unrealized_pnl = Decimal::ZERO;
    let mut total_funding_fee = Decimal::ZERO;
    let mut total_commission = Decimal::ZERO;
    let mut total_hold_value = Decimal::ZERO;
    let mut total_trade_value = Decimal::ZERO;
    let mut order_infos: Vec<OrderInfo> = Vec::with_capacity(targets.value.len());
    let mut new_positions: HashMap<u64, BacktestPosition> = HashMap::with_capacity(targets.value.len());
    let default_position = BacktestPosition {
        position: Decimal::ZERO,
        entry_price: Decimal::ZERO,
    };

    // 遍历本 tick 目标仓位：先计算成交与已实现结算，再更新持仓并计算盯市指标。
    for target in &targets.value {
        let instrument = instruments.get(&target.inst_id);
        let position = account.positions.get(&target.inst_id).unwrap_or(&default_position);
        let ready = calculate_one_instrument_one_tick(target, position, instrument, config)?;

        // 更新持仓状态并在唯一一处计算资金费、未实现盈亏与持仓价值。
        let order_amount = ready.order_info.order_amount;
        let trade_price = ready.order_info.entry_price;
        let updated_position = update_position(position, order_amount, trade_price);
        // 空仓（含下架强平清零）时盯市指标与资金费均为零；活跃持仓统一使用 next_close 作为盯市价计算。
        let (funding_fee, unrealized_pnl, hold_value) = if updated_position.position.is_zero() {
            (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO)
        } else {
            // 活跃持仓盯市基准价（取下一周期收盘价 next_close）。
            let mark_price = target.next_close.filter(|&price| price > Decimal::ZERO).ok_or_else(|| {
                YuError::DataError(format!(
                    "missing or non-positive next_close for active position inst_id {}",
                    target.inst_id
                ))
            })?;
            let funding_fee = target
                .funding_fee
                .map_or(Decimal::ZERO, |rate| -updated_position.position * mark_price * rate);
            let unrealized_pnl = (mark_price - updated_position.entry_price) * updated_position.position;
            let hold_value = updated_position.position.abs() * mark_price;
            (funding_fee, unrealized_pnl, hold_value)
        };

        // 仅保留非零活跃持仓，并将本标的各项指标累加至账户汇总。
        if !updated_position.position.is_zero() {
            new_positions.insert(target.inst_id, updated_position);
        }
        total_realized_pnl += ready.pnl.realized_pnl;
        total_unrealized_pnl += unrealized_pnl;
        total_funding_fee += funding_fee;
        total_commission += ready.pnl.commission;
        total_hold_value += hold_value;

        let trade_value = order_amount.abs() * trade_price;
        total_trade_value += trade_value;
        if !order_amount.is_zero() {
            order_infos.push(ready.order_info);
        }
    }

    // 根据本 tick 的已实现盈亏、资金费与手续费更新钱包余额、保证金余额及风险指标。
    let wallet_balance = account.wallet_balance + total_realized_pnl + total_funding_fee - total_commission;
    let margin_balance = wallet_balance + total_unrealized_pnl;
    let leverage = targets.leverage;
    let margin_ratio = if total_hold_value > Decimal::ZERO {
        Some(margin_balance / total_hold_value)
    } else {
        None
    };
    let trade_value = total_trade_value;

    // 判定是否触发爆仓：保证金余额耗尽/穿仓，或持仓保证金率低于维持保证金率阈值。
    let is_liquidated = margin_balance <= Decimal::ZERO || margin_ratio.is_some_and(|ratio| ratio < config.min_margin_ratio);
    // 触发爆仓时清空持仓并将钱包余额、保证金余额、未实现盈亏归零（不额外扣强平手续费），保证快照字段自洽。
    let (wallet_balance, margin_balance, unrealized_pnl, margin_ratio, positions) = if is_liquidated {
        (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO, None, HashMap::new())
    } else {
        (wallet_balance, margin_balance, total_unrealized_pnl, margin_ratio, new_positions)
    };

    Ok(TickBacktestResult {
        account_snapshot: AccountSnapshot {
            timestamp,
            wallet_balance,
            margin_balance,
            realized_pnl: total_realized_pnl,
            funding_fee: total_funding_fee,
            unrealized_pnl,
            commission: total_commission,
            margin_ratio,
            trade_value,
            leverage,
            positions,
            is_liquidated,
        },
        order_infos,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backtest::results::models::BacktestPosition;
    use crate::models::BacktestInstTrait;
    use rust_decimal::dec;

    struct TestInstrument {
        inst_id: u64,
        min_trade_size: Decimal,
        min_trade_quantity: Decimal,
    }

    impl BacktestInstTrait for TestInstrument {
        fn inst_id(&self) -> u64 {
            self.inst_id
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
            self.min_trade_size
        }

        fn min_trade_quantity(&self) -> Decimal {
            self.min_trade_quantity
        }

        fn tick_size(&self) -> Decimal {
            dec!(0.01)
        }
    }

    fn instrument(min_trade_size: Decimal, min_trade_quantity: Decimal) -> BacktestInst {
        instrument_with_id(7, min_trade_size, min_trade_quantity)
    }

    fn instrument_with_id(inst_id: u64, min_trade_size: Decimal, min_trade_quantity: Decimal) -> BacktestInst {
        Box::new(TestInstrument {
            inst_id,
            min_trade_size,
            min_trade_quantity,
        })
    }

    fn backtest_config(c_rate: Decimal) -> BacktestConfig {
        BacktestConfig::new(c_rate, dec!(0.01))
    }

    fn account_snapshot(timestamp: UnixTimeStamp, wallet_balance: Decimal, positions: HashMap<u64, BacktestPosition>) -> AccountSnapshot {
        AccountSnapshot {
            timestamp,
            wallet_balance,
            margin_balance: wallet_balance,
            realized_pnl: Decimal::ZERO,
            funding_fee: Decimal::ZERO,
            unrealized_pnl: Decimal::ZERO,
            commission: Decimal::ZERO,
            margin_ratio: None,
            trade_value: Decimal::ZERO,
            leverage: Decimal::ZERO,
            positions,
            is_liquidated: false,
        }
    }

    // 测试目的：验证 one_instrument_one_tick 按目标数量计算订单成交、已实现盈亏和手续费。
    // 准备数据/过程：目标数量为 10，设置下一周期价格后执行单标的结算计算。
    // 预期结果：目标下单量为 10，成交价为 110，开仓的 realized_pnl 为零，手续费为 1.1。
    #[test]
    fn calculates_position_and_pnl_for_a_regular_tick() {
        let target = PositionTarget {
            inst_id: 7,
            position_target: Decimal::from(10),
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(110)),
            next_close: Some(Decimal::from(120)),
            funding_fee: Some(dec!(0.01)),
        };
        let position = BacktestPosition {
            position: Decimal::ZERO,
            entry_price: Decimal::ZERO,
        };
        let instrument = instrument(Decimal::from(5), dec!(0.1));

        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_instrument_one_tick(&target, &position, Some(&instrument))
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::from(10));
        assert_eq!(result.order_info.entry_price, Decimal::from(110));
        assert_eq!(result.pnl.realized_pnl, Decimal::ZERO);
        assert_eq!(result.pnl.commission, dec!(1.1));
    }

    // 测试目的：验证 OrderInfo 的 entry_price 记录本次订单成交价，而不是持仓加权入场价。
    // 准备数据/过程：已有 1 单位、入场价 90 的多仓，目标调整到 2 单位，并以 110 成交。
    // 预期结果：下单量为 1、OrderInfo.entry_price 为 110、已实现盈亏为零、手续费为 0.11。
    #[test]
    fn order_info_uses_this_tick_trade_price() {
        let target = PositionTarget {
            inst_id: 7,
            position_target: Decimal::from(2),
            close: Decimal::from(105),
            trade_price: Some(Decimal::from(110)),
            next_close: Some(Decimal::from(120)),
            funding_fee: None,
        };
        let position = BacktestPosition {
            position: Decimal::ONE,
            entry_price: Decimal::from(90),
        };
        let instrument = instrument(Decimal::from(5), dec!(0.1));

        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_instrument_one_tick(&target, &position, Some(&instrument))
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::ONE);
        assert_eq!(result.order_info.entry_price, Decimal::from(110));
        assert_eq!(result.pnl.realized_pnl, Decimal::ZERO);
        assert_eq!(result.pnl.commission, dec!(0.11));
    }

    // 测试目的：验证缺失下一周期价格时按当前收盘价强制平仓。
    // 准备数据/过程：构造 2 单位多仓、90 的入场价及缺失的下一周期成交价，调用单 instrument tick 计算。
    // 预期结果：下单量为 -2，按当前收盘价实现盈亏 20 并收取手续费 0.2。
    #[test]
    fn closes_position_at_current_close_when_next_market_data_is_missing() {
        let target = PositionTarget {
            inst_id: 7,
            position_target: Decimal::ONE,
            close: Decimal::from(100),
            trade_price: None,
            next_close: Some(Decimal::from(105)),
            funding_fee: None,
        };
        let position = BacktestPosition {
            position: Decimal::from(2),
            entry_price: Decimal::from(90),
        };
        let instrument = instrument(Decimal::from(5), dec!(0.1));

        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_instrument_one_tick(&target, &position, Some(&instrument))
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::from(-2));
        assert_eq!(result.order_info.entry_price, Decimal::from(100));
        assert_eq!(result.pnl.realized_pnl, Decimal::from(20));
        assert_eq!(result.pnl.commission, dec!(0.2));
        assert!(matches!(result.order_info.order_reason, OrderReason::PositionChange));
    }

    // 测试目的：验证低于最小名义下单金额的非零目标订单会被取消。
    // 准备数据/过程：使用小目标仓位使舍入后的下单金额低于 instrument 的最小下单金额。
    // 预期结果：订单量和手续费均为零，持仓维持不变。
    #[test]
    fn skips_orders_below_minimum_trade_size() {
        let target = PositionTarget {
            inst_id: 7,
            position_target: dec!(0.00001),
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(100)),
            next_close: Some(Decimal::from(100)),
            funding_fee: None,
        };
        let position = BacktestPosition {
            position: Decimal::ZERO,
            entry_price: Decimal::ZERO,
        };
        let instrument = instrument(Decimal::from(5), dec!(0.001));

        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_instrument_one_tick(&target, &position, Some(&instrument))
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::ZERO);
        assert_eq!(result.pnl.commission, Decimal::ZERO);
    }

    // 测试目的：验证从空头反手为多头时，订单先平空再开多，并按旧空仓方向计算已实现盈亏。
    // 准备数据/过程：交易前持有 2 单位空仓、入场价 100，目标多仓为 3，成交价为 110。
    // 预期结果：订单为买入 5 单位，已实现盈亏为 -20，成交价为 110，手续费为 0.55。
    #[test]
    fn reverses_short_position_to_long() {
        // 目标多仓数量和当前周期市场价格。
        let target = PositionTarget {
            inst_id: 7,
            position_target: Decimal::from(3),
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(110)),
            next_close: Some(Decimal::from(120)),
            funding_fee: None,
        };
        // 交易前的空仓数量和入场均价。
        let position = BacktestPosition {
            position: Decimal::from(-2),
            entry_price: Decimal::from(100),
        };
        // instrument 的最小名义金额和数量档位。
        let instrument = instrument(Decimal::from(5), dec!(0.1));

        // 按目标仓位差计算本次反手订单及其已实现盈亏。
        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_instrument_one_tick(&target, &position, Some(&instrument))
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::from(5));
        assert_eq!(result.pnl.realized_pnl, Decimal::from(-20));
        assert_eq!(result.pnl.commission, dec!(0.55));
        assert_eq!(result.order_info.entry_price, Decimal::from(110));
    }

    // 测试目的：验证从空仓直接建立纯空头时，开仓不产生已实现盈亏。
    // 准备数据/过程：以零仓位为起点，目标空仓为 -3，成交价为 110，当前 close 为 100。
    // 预期结果：订单为 -3，已实现盈亏为零，成交价为 110，手续费为 0.33。
    #[test]
    fn opens_a_pure_short_position() {
        // 目标空仓数量和当前周期市场价格。
        let target = PositionTarget {
            inst_id: 7,
            position_target: Decimal::from(-3),
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(110)),
            next_close: Some(Decimal::from(120)),
            funding_fee: None,
        };
        // 从零仓位开始，不存在可实现的旧仓盈亏。
        let position = BacktestPosition {
            position: Decimal::ZERO,
            entry_price: Decimal::ZERO,
        };
        // instrument 的最小名义金额和数量档位。
        let instrument = instrument(Decimal::from(5), dec!(0.1));

        // 按负目标数量开空并计算成交后的已实现盈亏。
        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_instrument_one_tick(&target, &position, Some(&instrument))
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::from(-3));
        assert_eq!(result.pnl.realized_pnl, Decimal::ZERO);
        assert_eq!(result.pnl.commission, dec!(0.33));
        assert_eq!(result.order_info.entry_price, Decimal::from(110));
    }

    // 测试目的：验证 one_instrument_one_tick 在一般非整数目标数量下的就近档位舍入（向下舍、向上入、负向舍入）。
    // 准备数据：最小名义金额 5、最小下单精度 0.1、手续费率 0.001，初始空仓 0@0，价格均为 100。
    // 初始条件、过程与预期输出：分别传入目标 1.24、1.26、-1.26 调用 one_instrument_one_tick，预期下单量分别为 1.2、1.3、-1.3，手续费分别为 0.12、0.13、0.13。
    #[test]
    fn rounds_order_amount_to_nearest_min_trade_quantity() {
        // 构造共享的空仓起点、合约规则与计算器实例。
        let position = BacktestPosition {
            position: Decimal::ZERO,
            entry_price: Decimal::ZERO,
        };
        let instrument = instrument(Decimal::from(5), dec!(0.1));
        let calculator = AmountCalculator::new(backtest_config(dec!(0.001)));

        // 校验正向向下舍入：1.24 -> 1.2。
        let down_target = PositionTarget {
            inst_id: 7,
            position_target: dec!(1.24),
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(100)),
            next_close: Some(Decimal::from(100)),
            funding_fee: None,
        };
        let down_result = calculator.one_instrument_one_tick(&down_target, &position, Some(&instrument)).unwrap();
        assert_eq!(down_result.order_info.order_amount, dec!(1.2));
        assert_eq!(down_result.pnl.commission, dec!(0.12));

        // 校验正向向上入：1.26 -> 1.3。
        let up_target = PositionTarget {
            inst_id: 7,
            position_target: dec!(1.26),
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(100)),
            next_close: Some(Decimal::from(100)),
            funding_fee: None,
        };
        let up_result = calculator.one_instrument_one_tick(&up_target, &position, Some(&instrument)).unwrap();
        assert_eq!(up_result.order_info.order_amount, dec!(1.3));
        assert_eq!(up_result.pnl.commission, dec!(0.13));

        // 校验负向就近舍入：-1.26 -> -1.3。
        let short_target = PositionTarget {
            inst_id: 7,
            position_target: dec!(-1.26),
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(100)),
            next_close: Some(Decimal::from(100)),
            funding_fee: None,
        };
        let short_result = calculator.one_instrument_one_tick(&short_target, &position, Some(&instrument)).unwrap();
        assert_eq!(short_result.order_info.order_amount, dec!(-1.3));
        assert_eq!(short_result.pnl.commission, dec!(0.13));
    }

    // 测试目的：验证 one_instrument_one_tick 在档位中点（.5）临界值时采用银行家舍入（MidpointNearestEven，四舍六入五成双）。
    // 准备数据：最小名义金额 5、最小下单精度 0.1、手续费率 0.001，初始空仓 0@0，价格均为 100。
    // 初始条件、过程与预期输出：传入 1.25、1.35、-1.25、-1.35，分别向最近偶数档位舍入为 1.2、1.4、-1.2、-1.4。
    #[test]
    fn rounds_midpoint_order_amount_with_bankers_rounding() {
        // 构造共享的空仓起点、合约规则与计算器实例。
        let position = BacktestPosition {
            position: Decimal::ZERO,
            entry_price: Decimal::ZERO,
        };
        let instrument = instrument(Decimal::from(5), dec!(0.1));
        let calculator = AmountCalculator::new(backtest_config(dec!(0.001)));

        // 准备四组中点临界目标数量与对应预期偶数档位。
        let cases = [
            (dec!(1.25), dec!(1.2)),
            (dec!(1.35), dec!(1.4)),
            (dec!(-1.25), dec!(-1.2)),
            (dec!(-1.35), dec!(-1.4)),
        ];
        // 逐一验证正负中点均向偶数档位舍入。
        for (raw_target, expected_amount) in cases {
            let target = PositionTarget {
                inst_id: 7,
                position_target: raw_target,
                close: Decimal::from(100),
                trade_price: Some(Decimal::from(100)),
                next_close: Some(Decimal::from(100)),
                funding_fee: None,
            };
            let result = calculator.one_instrument_one_tick(&target, &position, Some(&instrument)).unwrap();
            assert_eq!(result.order_info.order_amount, expected_amount);
        }
    }

    // 测试目的：验证目标为零的小额清仓单可绕过 min_trade_size 限制正常平仓，而非零目标的小额减仓单仍会被过滤跳过。
    // 准备数据：min_trade_size=5、min_trade_quantity=0.01、c_rate=0.001，已有小额多仓 0.02@100，close=100、trade_price=110、next_close=120。
    // 初始条件、过程与预期输出：目标为 0 时下单 -0.02（名义额 2 < 5 仍成交），realized_pnl=0.2、commission=0.0022、OrderReason::ReBalance；目标为 0.01 时（名义额 1 < 5）被过滤跳过，下单量为 0。
    #[test]
    fn allows_small_close_order_below_minimum_trade_size() {
        // 构造小额初始多仓、合约规则与计算器实例。
        let position = BacktestPosition {
            position: dec!(0.02),
            entry_price: Decimal::from(100),
        };
        let instrument = instrument(Decimal::from(5), dec!(0.01));
        let calculator = AmountCalculator::new(backtest_config(dec!(0.001)));

        // 验证目标为零的小额清仓单绕过最小名义金额限制成交。
        let close_target = PositionTarget {
            inst_id: 7,
            position_target: Decimal::ZERO,
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(110)),
            next_close: Some(Decimal::from(120)),
            funding_fee: None,
        };
        let close_result = calculator.one_instrument_one_tick(&close_target, &position, Some(&instrument)).unwrap();
        assert_eq!(close_result.order_info.order_amount, dec!(-0.02));
        assert_eq!(close_result.order_info.entry_price, Decimal::from(110));
        assert_eq!(close_result.pnl.realized_pnl, dec!(0.2));
        assert_eq!(close_result.pnl.commission, dec!(0.0022));
        assert!(matches!(close_result.order_info.order_reason, OrderReason::ReBalance));

        // 对照：非零目标的小额减仓单低于最小名义金额时仍会被过滤跳过。
        let partial_target = PositionTarget {
            inst_id: 7,
            position_target: dec!(0.01),
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(110)),
            next_close: Some(Decimal::from(120)),
            funding_fee: None,
        };
        let partial_result = calculator.one_instrument_one_tick(&partial_target, &position, Some(&instrument)).unwrap();
        assert_eq!(partial_result.order_info.order_amount, Decimal::ZERO);
        assert_eq!(partial_result.pnl.realized_pnl, Decimal::ZERO);
        assert_eq!(partial_result.pnl.commission, Decimal::ZERO);
    }

    // 测试目的：验证 xbx 对齐模式主流程（目标向零截断 + 按成交价校验 + 清仓单同样受限）。
    // 准备数据：空仓起点，合约规则 min_trade_size=5、min_trade_quantity=0.001，目标 0.001916，close=trade_price=33453、next_close=33500、c_rate=0.0006。
    // 初始条件、过程与预期输出：启用 xbx 对齐配置调用 one_instrument_one_tick，预期目标向零截断为 0.001（而非四舍五入为 0.002），按合约阈值 5 校验通过（33.453 >= 5）后正常下单，手续费为 33.453 * 0.0006。
    #[test]
    fn truncates_target_and_filters_by_execution_price_in_xbx_mode() {
        let target = PositionTarget {
            inst_id: 7,
            position_target: dec!(0.001916),
            close: Decimal::from(33453),
            trade_price: Some(Decimal::from(33453)),
            next_close: Some(Decimal::from(33500)),
            funding_fee: None,
        };
        let position = BacktestPosition {
            position: Decimal::ZERO,
            entry_price: Decimal::ZERO,
        };
        let instrument = instrument(Decimal::from(5), dec!(0.001));
        let config = BacktestConfig::builder()
            .c_rate(dec!(0.0006))
            .min_margin_ratio(dec!(0.01))
            .filter_close_orders_by_min_notional(true)
            .quantity_rounding_mode(QuantityRoundingMode::TargetTruncateToZero)
            .build();

        let result = AmountCalculator::new(config)
            .one_instrument_one_tick(&target, &position, Some(&instrument))
            .unwrap();

        assert_eq!(result.order_info.order_amount, dec!(0.001));
        assert_eq!(result.order_info.entry_price, Decimal::from(33453));
        assert_eq!(result.pnl.realized_pnl, Decimal::ZERO);
        assert_eq!(result.pnl.commission, dec!(33.453) * dec!(0.0006));
    }

    // 测试目的：验证最小下单名义金额固定按实际成交价 trade_price 校验，而非信号收盘价 close（下穿阈值时拦截）。
    // 准备数据：空仓起点，min_trade_size=5、min_trade_quantity=0.01、c_rate=0.001，目标 0.05，close=100、trade_price=90、next_close=95。
    // 初始条件、过程与预期输出：按 close 计名义金额为 5 达标，但按 trade_price 计仅 4.5 < 5，预期下单量与手续费均为 0。
    #[test]
    fn filters_order_using_trade_price_when_execution_drops_below_min_trade_size() {
        let target = PositionTarget {
            inst_id: 7,
            position_target: dec!(0.05),
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(90)),
            next_close: Some(Decimal::from(95)),
            funding_fee: None,
        };
        let position = BacktestPosition {
            position: Decimal::ZERO,
            entry_price: Decimal::ZERO,
        };
        let instrument = instrument(Decimal::from(5), dec!(0.01));

        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_instrument_one_tick(&target, &position, Some(&instrument))
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::ZERO);
        assert_eq!(result.pnl.commission, Decimal::ZERO);
    }

    // 测试目的：验证最小下单名义金额固定按实际成交价 trade_price 校验，而非信号收盘价 close（上穿阈值时放行）。
    // 准备数据：空仓起点，min_trade_size=5、min_trade_quantity=0.01、c_rate=0.001，目标 0.05，close=90、trade_price=100、next_close=105。
    // 初始条件、过程与预期输出：按 close 计名义金额仅 4.5 < 5，但按 trade_price 计为 5 达标，预期下单 0.05、成交价 100、手续费 0.005。
    #[test]
    fn allows_order_using_trade_price_when_execution_rises_to_min_trade_size() {
        let target = PositionTarget {
            inst_id: 7,
            position_target: dec!(0.05),
            close: Decimal::from(90),
            trade_price: Some(Decimal::from(100)),
            next_close: Some(Decimal::from(105)),
            funding_fee: None,
        };
        let position = BacktestPosition {
            position: Decimal::ZERO,
            entry_price: Decimal::ZERO,
        };
        let instrument = instrument(Decimal::from(5), dec!(0.01));

        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_instrument_one_tick(&target, &position, Some(&instrument))
            .unwrap();

        assert_eq!(result.order_info.order_amount, dec!(0.05));
        assert_eq!(result.order_info.entry_price, Decimal::from(100));
        assert_eq!(result.pnl.commission, dec!(0.005));
    }

    // 测试目的：验证开启 filter_close_orders_by_min_notional 后，低于最小名义金额的清仓单（目标为 0）同样被拦截。
    // 准备数据：持有多仓 0.02@100，min_trade_size=5、min_trade_quantity=0.01、c_rate=0.001，目标 0，close=100、trade_price=110、next_close=120。
    // 初始条件、过程与预期输出：清仓名义金额 0.02 * 110 = 2.2 < 5，预期下单量、已实现盈亏与手续费均为 0。
    #[test]
    fn skips_small_close_order_when_filter_close_orders_enabled() {
        let target = PositionTarget {
            inst_id: 7,
            position_target: Decimal::ZERO,
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(110)),
            next_close: Some(Decimal::from(120)),
            funding_fee: None,
        };
        let position = BacktestPosition {
            position: dec!(0.02),
            entry_price: Decimal::from(100),
        };
        let instrument = instrument(Decimal::from(5), dec!(0.01));
        let config = BacktestConfig::builder()
            .c_rate(dec!(0.001))
            .min_margin_ratio(dec!(0.01))
            .filter_close_orders_by_min_notional(true)
            .build();

        let result = AmountCalculator::new(config)
            .one_instrument_one_tick(&target, &position, Some(&instrument))
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::ZERO);
        assert_eq!(result.pnl.realized_pnl, Decimal::ZERO);
        assert_eq!(result.pnl.commission, Decimal::ZERO);
    }

    // 测试目的：验证 TargetTruncateToZero 减仓时先对目标持仓向零截断再减当前持仓（而非先求差再截断）。
    // 准备数据：持有多仓 3@100，min_trade_size=5、min_trade_quantity=1、c_rate=0.001，目标 1.7，close=trade_price=next_close=100。
    // 初始条件、过程与预期输出：trunc(1.7) - 3 = -2（区别于 trunc(1.7 - 3) = -1），预期下单量 -2、已实现盈亏 0、手续费 0.2。
    #[test]
    fn truncates_target_towards_zero_when_reducing_long_position() {
        let target = PositionTarget {
            inst_id: 7,
            position_target: dec!(1.7),
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(100)),
            next_close: Some(Decimal::from(100)),
            funding_fee: None,
        };
        let position = BacktestPosition {
            position: Decimal::from(3),
            entry_price: Decimal::from(100),
        };
        let instrument = instrument(Decimal::from(5), Decimal::ONE);
        let config = BacktestConfig::builder()
            .c_rate(dec!(0.001))
            .min_margin_ratio(dec!(0.01))
            .quantity_rounding_mode(QuantityRoundingMode::TargetTruncateToZero)
            .build();

        let result = AmountCalculator::new(config)
            .one_instrument_one_tick(&target, &position, Some(&instrument))
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::from(-2));
        assert_eq!(result.pnl.realized_pnl, Decimal::ZERO);
        assert_eq!(result.pnl.commission, dec!(0.2));
    }

    // 测试目的：验证 TargetTruncateToZero 在空头负目标下按向零截断处理（而非向下 floor）。
    // 准备数据：空仓起点，min_trade_size=5、min_trade_quantity=1、c_rate=0.001，目标 -1.9，close=trade_price=next_close=100。
    // 初始条件、过程与预期输出：trunc(-1.9) = -1（非 floor 的 -2），预期下单量 -1、已实现盈亏 0、手续费 0.1。
    #[test]
    fn truncates_short_target_towards_zero_not_floor() {
        let target = PositionTarget {
            inst_id: 7,
            position_target: dec!(-1.9),
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(100)),
            next_close: Some(Decimal::from(100)),
            funding_fee: None,
        };
        let position = BacktestPosition {
            position: Decimal::ZERO,
            entry_price: Decimal::ZERO,
        };
        let instrument = instrument(Decimal::from(5), Decimal::ONE);
        let config = BacktestConfig::builder()
            .c_rate(dec!(0.001))
            .min_margin_ratio(dec!(0.01))
            .quantity_rounding_mode(QuantityRoundingMode::TargetTruncateToZero)
            .build();

        let result = AmountCalculator::new(config)
            .one_instrument_one_tick(&target, &position, Some(&instrument))
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::from(-1));
        assert_eq!(result.pnl.realized_pnl, Decimal::ZERO);
        assert_eq!(result.pnl.commission, dec!(0.1));
    }

    // 测试目的：验证开启 filter_close_orders_by_min_notional 后，合约下架强平分支仍无条件平掉小额持仓。
    // 准备数据：持有多仓 0.02@100，min_trade_size=5、min_trade_quantity=0.01、c_rate=0.001，close=100、trade_price=None、next_close=None。
    // 初始条件、过程与预期输出：缺失下期行情触发强平，忽略最小下单额限制，预期下单 -0.02、成交价 100、原因 PositionChange、手续费 0.002。
    #[test]
    fn force_closes_small_delisted_position_even_when_filter_close_orders_enabled() {
        let target = PositionTarget {
            inst_id: 7,
            position_target: dec!(0.02),
            close: Decimal::from(100),
            trade_price: None,
            next_close: None,
            funding_fee: None,
        };
        let position = BacktestPosition {
            position: dec!(0.02),
            entry_price: Decimal::from(100),
        };
        let instrument = instrument(Decimal::from(5), dec!(0.01));
        let config = BacktestConfig::builder()
            .c_rate(dec!(0.001))
            .min_margin_ratio(dec!(0.01))
            .filter_close_orders_by_min_notional(true)
            .build();

        let result = AmountCalculator::new(config)
            .one_instrument_one_tick(&target, &position, Some(&instrument))
            .unwrap();

        assert_eq!(result.order_info.order_amount, dec!(-0.02));
        assert_eq!(result.order_info.entry_price, Decimal::from(100));
        assert_eq!(result.order_info.order_reason, OrderReason::PositionChange);
        assert_eq!(result.pnl.commission, dec!(0.002));
    }

    // 测试目的：验证合约信息不存在（instruments 为 None）时回退使用 BacktestConfig 的默认 min_trade_size 与 min_trade_quantity。
    // 准备数据：空仓起点，传入 instruments = None，配置 default_min_trade_size=5、default_min_trade_quantity=0.1、c_rate=0.001，目标 1.24，close=trade_price=next_close=100。
    // 初始条件、过程与预期输出：按默认数量步长 0.1 就近舍入为 1.2（名义金额 120 >= 默认阈值 5），预期下单量 1.2、手续费 0.12。
    #[test]
    fn falls_back_to_config_defaults_when_instrument_is_missing() {
        let target = PositionTarget {
            inst_id: 999,
            position_target: dec!(1.24),
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(100)),
            next_close: Some(Decimal::from(100)),
            funding_fee: None,
        };
        let position = BacktestPosition {
            position: Decimal::ZERO,
            entry_price: Decimal::ZERO,
        };
        let config = BacktestConfig::builder()
            .c_rate(dec!(0.001))
            .min_margin_ratio(dec!(0.01))
            .default_min_trade_size(Decimal::from(5))
            .default_min_trade_quantity(dec!(0.1))
            .build();

        let result = AmountCalculator::new(config).one_instrument_one_tick(&target, &position, None).unwrap();

        assert_eq!(result.order_info.order_amount, dec!(1.2));
        assert_eq!(result.pnl.commission, dec!(0.12));
    }

    // 测试目的：验证合约信息不存在时，名义金额低于 BacktestConfig.default_min_trade_size 的订单会被过滤跳过。
    // 准备数据：空仓起点，传入 instruments = None，配置 default_min_trade_size=5、default_min_trade_quantity=0.01、c_rate=0.001，目标 0.04，close=trade_price=next_close=100。
    // 初始条件、过程与预期输出：订单名义金额 0.04 * 100 = 4 < 5，预期下单量与手续费均为 0。
    #[test]
    fn skips_missing_instrument_order_below_default_min_trade_size() {
        let target = PositionTarget {
            inst_id: 999,
            position_target: dec!(0.04),
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(100)),
            next_close: Some(Decimal::from(100)),
            funding_fee: None,
        };
        let position = BacktestPosition {
            position: Decimal::ZERO,
            entry_price: Decimal::ZERO,
        };
        let config = BacktestConfig::builder()
            .c_rate(dec!(0.001))
            .min_margin_ratio(dec!(0.01))
            .default_min_trade_size(Decimal::from(5))
            .default_min_trade_quantity(dec!(0.01))
            .build();

        let result = AmountCalculator::new(config).one_instrument_one_tick(&target, &position, None).unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::ZERO);
        assert_eq!(result.pnl.commission, Decimal::ZERO);
    }

    // 测试目的：验证合约信息不存在且 BacktestConfig.default_min_trade_quantity 为 0 时返回数据错误拦截。
    // 准备数据：空仓起点，传入 instruments = None，配置 default_min_trade_quantity=0，目标 1，价格均为 100。
    // 初始条件、过程与预期输出：调用 one_instrument_one_tick 返回 YuError::DataError，提示 min_trade_quantity must be positive。
    #[test]
    fn rejects_zero_default_min_trade_quantity_when_instrument_is_missing() {
        let target = PositionTarget {
            inst_id: 999,
            position_target: Decimal::ONE,
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(100)),
            next_close: Some(Decimal::from(100)),
            funding_fee: None,
        };
        let position = BacktestPosition {
            position: Decimal::ZERO,
            entry_price: Decimal::ZERO,
        };
        let config = BacktestConfig::builder()
            .c_rate(dec!(0.001))
            .min_margin_ratio(dec!(0.01))
            .default_min_trade_quantity(Decimal::ZERO)
            .build();

        let Err(err) = AmountCalculator::new(config).one_instrument_one_tick(&target, &position, None) else {
            panic!("expected non-positive min_trade_quantity error");
        };

        assert!(matches!(err, YuError::DataError(msg) if msg.contains("min_trade_quantity must be positive")));
    }

    // 测试目的：验证合约存在但其 min_trade_quantity 为负数时返回数据错误拦截。
    // 准备数据：空仓起点，构造 min_trade_quantity=-0.1 的合约，目标 1，价格均为 100。
    // 初始条件、过程与预期输出：调用 one_instrument_one_tick 返回 YuError::DataError，提示 min_trade_quantity must be positive。
    #[test]
    fn rejects_negative_instrument_min_trade_quantity() {
        let target = PositionTarget {
            inst_id: 7,
            position_target: Decimal::ONE,
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(100)),
            next_close: Some(Decimal::from(100)),
            funding_fee: None,
        };
        let position = BacktestPosition {
            position: Decimal::ZERO,
            entry_price: Decimal::ZERO,
        };
        let instrument = instrument(Decimal::from(5), dec!(-0.1));

        let Err(err) = AmountCalculator::new(backtest_config(dec!(0.001))).one_instrument_one_tick(&target, &position, Some(&instrument)) else {
            panic!("expected non-positive min_trade_quantity error");
        };

        assert!(matches!(err, YuError::DataError(msg) if msg.contains("min_trade_quantity must be positive")));
    }

    // 测试目的：验证 AmountCalculator::one_tick 能够汇总单合约成交结果、更新 AccountSnapshot 持仓状态并按 next_close 计算盯市盈亏与资金费。
    // 准备数据：初始钱包余额 10000、空持仓映射，手续费率 0.001，目标输入杠杆 1，设置信号时间 2000、结算时间 3000，合约目标仓位为 10（成交价 110、下一周期收盘价 120、下一周期资金费率 0.01）。
    // 过程与预期输出：调用 one_tick 后，新快照时间戳为结算时间 3000、持仓更新为 10@110，funding_fee 为 -12，unrealized_pnl 为 100，commission 为 1.1，wallet_balance 为 9986.9，margin_balance 为 10086.9，margin_ratio 为 Some(10086.9 / 1200)，trade_value 为 1100，leverage 为 1。
    #[test]
    fn calculates_account_snapshot_and_orders_for_one_tick() {
        // 准备合约规则集合。
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument(Decimal::from(5), dec!(0.1)));

        // 准备上一 tick 的账户快照（含空活跃持仓）和本 tick 的目标仓位。
        let account = AccountSnapshot {
            timestamp: 1000,
            wallet_balance: Decimal::from(10000),
            margin_balance: Decimal::from(10000),
            realized_pnl: Decimal::ZERO,
            funding_fee: Decimal::ZERO,
            unrealized_pnl: Decimal::ZERO,
            commission: Decimal::ZERO,
            margin_ratio: None,
            trade_value: Decimal::ZERO,
            leverage: Decimal::ZERO,
            positions: HashMap::new(),
            is_liquidated: false,
        };
        let targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::ONE,
            value: vec![PositionTarget {
                inst_id: 7,
                position_target: Decimal::from(10),
                close: Decimal::from(100),
                trade_price: Some(Decimal::from(110)),
                next_close: Some(Decimal::from(120)),
                funding_fee: Some(dec!(0.01)),
            }],
        };

        // 执行账户单 tick 计算并校验账户快照、更新后持仓与订单汇总结果。
        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_tick(&targets, &account, &instruments)
            .unwrap();

        assert_eq!(result.account_snapshot.timestamp, 3000);
        assert_eq!(result.account_snapshot.realized_pnl, Decimal::ZERO);
        assert_eq!(result.account_snapshot.funding_fee, Decimal::from(-12));
        assert_eq!(result.account_snapshot.unrealized_pnl, Decimal::from(100));
        assert_eq!(result.account_snapshot.commission, dec!(1.1));
        assert_eq!(result.account_snapshot.wallet_balance, dec!(9986.9));
        assert_eq!(result.account_snapshot.margin_balance, dec!(10086.9));
        assert_eq!(result.account_snapshot.margin_ratio, Some(dec!(10086.9) / Decimal::from(1200)));
        assert_eq!(result.account_snapshot.trade_value, Decimal::from(1100));
        assert_eq!(result.account_snapshot.leverage, Decimal::ONE);
        assert_eq!(
            result.account_snapshot.positions.get(&7),
            Some(&BacktestPosition {
                position: Decimal::from(10),
                entry_price: Decimal::from(110),
            })
        );
        assert_eq!(result.order_infos.len(), 1);
    }

    // 测试目的：验证部分减仓时只兑现平仓部分的已实现盈亏，剩余持仓保留原入场均价并按 next_close 计提浮盈与资金费。
    // 准备数据：钱包余额 10000，已有 10@100 多仓，手续费率 0.001，目标持仓减至 4（成交价 110、下期收盘 120、资金费率 0.01）。
    // 过程与预期输出：下单量 -6，realized_pnl=60，funding_fee=-4.8，unrealized_pnl=80，commission=0.66，wallet_balance=10054.54，margin_balance=10134.54，trade_value=660，剩余持仓 4@100。
    #[test]
    fn reduces_long_position_and_preserves_entry_price() {
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument(Decimal::from(5), dec!(0.1)));
        let mut positions = HashMap::new();
        positions.insert(
            7,
            BacktestPosition {
                position: Decimal::from(10),
                entry_price: Decimal::from(100),
            },
        );
        let account = account_snapshot(1000, Decimal::from(10000), positions);
        let targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::ONE,
            value: vec![PositionTarget {
                inst_id: 7,
                position_target: Decimal::from(4),
                close: Decimal::from(105),
                trade_price: Some(Decimal::from(110)),
                next_close: Some(Decimal::from(120)),
                funding_fee: Some(dec!(0.01)),
            }],
        };

        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_tick(&targets, &account, &instruments)
            .unwrap();

        assert_eq!(result.order_infos[0].order_amount, Decimal::from(-6));
        assert_eq!(result.account_snapshot.realized_pnl, Decimal::from(60));
        assert_eq!(result.account_snapshot.funding_fee, dec!(-4.8));
        assert_eq!(result.account_snapshot.unrealized_pnl, Decimal::from(80));
        assert_eq!(result.account_snapshot.commission, dec!(0.66));
        assert_eq!(result.account_snapshot.wallet_balance, dec!(10054.54));
        assert_eq!(result.account_snapshot.margin_balance, dec!(10134.54));
        assert_eq!(result.account_snapshot.margin_ratio, Some(dec!(10134.54) / Decimal::from(480)));
        assert_eq!(result.account_snapshot.trade_value, Decimal::from(660));
        assert_eq!(
            result.account_snapshot.positions.get(&7),
            Some(&BacktestPosition {
                position: Decimal::from(4),
                entry_price: Decimal::from(100),
            })
        );
    }

    // 测试目的：验证全部清仓后账户回到空仓状态，不收取下期资金费且保证金率为 None。
    // 准备数据：钱包余额 10000，已有 10@100 多仓，目标仓位为 0（成交价 110、下期收盘 120、资金费率 0.01）。
    // 过程与预期输出：realized_pnl=100，funding_fee=0，unrealized_pnl=0，commission=1.1，wallet_balance=10098.9，margin_ratio=None，positions 为空。
    #[test]
    fn closes_entire_position_and_clears_margin_ratio() {
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument(Decimal::from(5), dec!(0.1)));
        let mut positions = HashMap::new();
        positions.insert(
            7,
            BacktestPosition {
                position: Decimal::from(10),
                entry_price: Decimal::from(100),
            },
        );
        let account = account_snapshot(1000, Decimal::from(10000), positions);
        let targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::ONE,
            value: vec![PositionTarget {
                inst_id: 7,
                position_target: Decimal::ZERO,
                close: Decimal::from(105),
                trade_price: Some(Decimal::from(110)),
                next_close: Some(Decimal::from(120)),
                funding_fee: Some(dec!(0.01)),
            }],
        };

        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_tick(&targets, &account, &instruments)
            .unwrap();

        assert_eq!(result.account_snapshot.realized_pnl, Decimal::from(100));
        assert_eq!(result.account_snapshot.funding_fee, Decimal::ZERO);
        assert_eq!(result.account_snapshot.unrealized_pnl, Decimal::ZERO);
        assert_eq!(result.account_snapshot.commission, dec!(1.1));
        assert_eq!(result.account_snapshot.wallet_balance, dec!(10098.9));
        assert_eq!(result.account_snapshot.margin_balance, dec!(10098.9));
        assert_eq!(result.account_snapshot.margin_ratio, None);
        assert_eq!(result.account_snapshot.trade_value, Decimal::from(1100));
        assert!(result.account_snapshot.positions.is_empty());
    }

    // 测试目的：验证多翻空反手建仓时，先结算旧多头盈亏，再以成交价记录新空头均价，并在正资金费率下收取资金费。
    // 准备数据：钱包余额 10000，已有 5@100 多仓，目标反手做空 -5（成交价 110、下期收盘 100、资金费率 0.01）。
    // 过程与预期输出：下单量 -10，realized_pnl=50，funding_fee=5，unrealized_pnl=50，commission=1.1，wallet_balance=10053.9，margin_balance=10103.9，持仓更新为 -5@110。
    #[test]
    fn reverses_long_to_short_and_receives_positive_funding() {
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument(Decimal::from(5), dec!(0.1)));
        let mut positions = HashMap::new();
        positions.insert(
            7,
            BacktestPosition {
                position: Decimal::from(5),
                entry_price: Decimal::from(100),
            },
        );
        let account = account_snapshot(1000, Decimal::from(10000), positions);
        let targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::ONE,
            value: vec![PositionTarget {
                inst_id: 7,
                position_target: Decimal::from(-5),
                close: Decimal::from(108),
                trade_price: Some(Decimal::from(110)),
                next_close: Some(Decimal::from(100)),
                funding_fee: Some(dec!(0.01)),
            }],
        };

        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_tick(&targets, &account, &instruments)
            .unwrap();

        assert_eq!(result.order_infos[0].order_amount, Decimal::from(-10));
        assert_eq!(result.account_snapshot.realized_pnl, Decimal::from(50));
        assert_eq!(result.account_snapshot.funding_fee, Decimal::from(5));
        assert_eq!(result.account_snapshot.unrealized_pnl, Decimal::from(50));
        assert_eq!(result.account_snapshot.commission, dec!(1.1));
        assert_eq!(result.account_snapshot.wallet_balance, dec!(10053.9));
        assert_eq!(result.account_snapshot.margin_balance, dec!(10103.9));
        assert_eq!(result.account_snapshot.margin_ratio, Some(dec!(10103.9) / Decimal::from(500)));
        assert_eq!(result.account_snapshot.trade_value, Decimal::from(1100));
        assert_eq!(
            result.account_snapshot.positions.get(&7),
            Some(&BacktestPosition {
                position: Decimal::from(-5),
                entry_price: Decimal::from(110),
            })
        );
    }

    // 测试目的：验证微小调仓被最小名义金额过滤（未产生订单）时，仍按 next_close 正常更新浮盈、持仓价值与资金费。
    // 准备数据：已有 10@100 多仓，最小下单额 5，目标调整为 10.02（名义差额 2 < 5），下期收盘 120，资金费率 0.005。
    // 过程与预期输出：order_infos 为空、trade_value=0、commission=0、realized_pnl=0，但 funding_fee=-6、unrealized_pnl=200、wallet_balance=9994、margin_balance=10194。
    #[test]
    fn holds_position_without_order_and_still_marks_to_market() {
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument(Decimal::from(5), dec!(0.01)));
        let mut positions = HashMap::new();
        positions.insert(
            7,
            BacktestPosition {
                position: Decimal::from(10),
                entry_price: Decimal::from(100),
            },
        );
        let account = account_snapshot(1000, Decimal::from(10000), positions);
        let targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::ONE,
            value: vec![PositionTarget {
                inst_id: 7,
                position_target: dec!(10.02),
                close: Decimal::from(100),
                trade_price: Some(Decimal::from(105)),
                next_close: Some(Decimal::from(120)),
                funding_fee: Some(dec!(0.005)),
            }],
        };

        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_tick(&targets, &account, &instruments)
            .unwrap();

        assert!(result.order_infos.is_empty());
        assert_eq!(result.account_snapshot.trade_value, Decimal::ZERO);
        assert_eq!(result.account_snapshot.commission, Decimal::ZERO);
        assert_eq!(result.account_snapshot.realized_pnl, Decimal::ZERO);
        assert_eq!(result.account_snapshot.funding_fee, Decimal::from(-6));
        assert_eq!(result.account_snapshot.unrealized_pnl, Decimal::from(200));
        assert_eq!(result.account_snapshot.wallet_balance, Decimal::from(9994));
        assert_eq!(result.account_snapshot.margin_balance, Decimal::from(10194));
        assert_eq!(result.account_snapshot.margin_ratio, Some(Decimal::from(10194) / Decimal::from(1200)));
        assert_eq!(
            result.account_snapshot.positions.get(&7),
            Some(&BacktestPosition {
                position: Decimal::from(10),
                entry_price: Decimal::from(100),
            })
        );
    }

    // 测试目的：验证多空对冲组合中资金费净额、双边绝对值持仓价值、保证金率以及账户余额恒等式。
    // 准备数据：初始钱包 10000，杠杆 2；同时做多标的 7（100@100，下期 105）和做空标的 8（-100@100，下期 102），资金费率均为 0.01，手续费率 0.001。
    // 过程与预期输出：funding_fee=-3（-105+102）、commission=20、unrealized_pnl=300（500-200）、hold_value=20700（双边总敞口），margin_ratio=Some(10277/20700)。
    #[test]
    fn hedged_long_and_short_portfolio_uses_gross_hold_value() {
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument_with_id(7, Decimal::from(5), dec!(0.1)));
        instruments.insert(8, instrument_with_id(8, Decimal::from(5), dec!(0.1)));
        let account = account_snapshot(1000, Decimal::from(10000), HashMap::new());
        let targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::from(2),
            value: vec![
                PositionTarget {
                    inst_id: 7,
                    position_target: Decimal::from(100),
                    close: Decimal::from(100),
                    trade_price: Some(Decimal::from(100)),
                    next_close: Some(Decimal::from(105)),
                    funding_fee: Some(dec!(0.01)),
                },
                PositionTarget {
                    inst_id: 8,
                    position_target: Decimal::from(-100),
                    close: Decimal::from(100),
                    trade_price: Some(Decimal::from(100)),
                    next_close: Some(Decimal::from(102)),
                    funding_fee: Some(dec!(0.01)),
                },
            ],
        };

        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_tick(&targets, &account, &instruments)
            .unwrap();
        let snapshot = &result.account_snapshot;

        assert_eq!(snapshot.realized_pnl, Decimal::ZERO);
        assert_eq!(snapshot.funding_fee, Decimal::from(-3));
        assert_eq!(snapshot.commission, Decimal::from(20));
        assert_eq!(snapshot.unrealized_pnl, Decimal::from(300));
        assert_eq!(snapshot.trade_value, Decimal::from(20000));
        assert_eq!(snapshot.wallet_balance, Decimal::from(9977));
        assert_eq!(snapshot.margin_balance, Decimal::from(10277));
        assert_eq!(snapshot.margin_ratio, Some(Decimal::from(10277) / Decimal::from(20700)));
        assert_eq!(snapshot.leverage, Decimal::from(2));
        assert_eq!(snapshot.positions.len(), 2);
        assert_eq!(
            snapshot.wallet_balance,
            account.wallet_balance + snapshot.realized_pnl + snapshot.funding_fee - snapshot.commission
        );
    }

    // 测试目的：验证负资金费率下多头收取资金费、空头支付资金费的方向正确性。
    // 准备数据：手续费率 0，价格恒定 100，资金费率 -0.01，分别持有 10 份多头和 -10 份空头调用 one_tick。
    // 过程与预期输出：多头 funding_fee=+10、wallet_balance=10010；空头 funding_fee=-10、wallet_balance=9990。
    #[test]
    fn applies_negative_funding_rate_correctly_for_long_and_short() {
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument(Decimal::from(5), dec!(0.1)));
        let calculator = AmountCalculator::new(backtest_config(Decimal::ZERO));
        let account = account_snapshot(1000, Decimal::from(10000), HashMap::new());

        let long_targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::ONE,
            value: vec![PositionTarget {
                inst_id: 7,
                position_target: Decimal::from(10),
                close: Decimal::from(100),
                trade_price: Some(Decimal::from(100)),
                next_close: Some(Decimal::from(100)),
                funding_fee: Some(dec!(-0.01)),
            }],
        };
        let short_targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::ONE,
            value: vec![PositionTarget {
                inst_id: 7,
                position_target: Decimal::from(-10),
                close: Decimal::from(100),
                trade_price: Some(Decimal::from(100)),
                next_close: Some(Decimal::from(100)),
                funding_fee: Some(dec!(-0.01)),
            }],
        };

        let long_res = calculator.one_tick(&long_targets, &account, &instruments).unwrap();
        let short_res = calculator.one_tick(&short_targets, &account, &instruments).unwrap();

        assert_eq!(long_res.account_snapshot.funding_fee, Decimal::from(10));
        assert_eq!(long_res.account_snapshot.wallet_balance, Decimal::from(10010));
        assert_eq!(short_res.account_snapshot.funding_fee, Decimal::from(-10));
        assert_eq!(short_res.account_snapshot.wallet_balance, Decimal::from(9990));
    }

    // 测试目的：验证连续两个周期接力结算时，账户余额与持仓加权均价正确延续，且 trade_value 只记当期不累加。
    // 准备数据：第 1 周期以杠杆 1 买入 10@100（下期 110）；第 2 周期以杠杆 2 加仓到 20@110（下期 120），手续费率 0.001。
    // 过程与预期输出：第 1 期 trade_value=1000、wallet=9999；第 2 期 trade_value=1100（不累加）、leverage=2、持仓 20@105、unrealized_pnl=300、wallet=9997.9。
    #[test]
    fn advances_two_consecutive_ticks_without_accumulating_trade_value() {
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument(Decimal::from(5), dec!(0.1)));
        let calculator = AmountCalculator::new(backtest_config(dec!(0.001)));
        let initial_account = account_snapshot(1000, Decimal::from(10000), HashMap::new());

        let tick1_targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::ONE,
            value: vec![PositionTarget {
                inst_id: 7,
                position_target: Decimal::from(10),
                close: Decimal::from(100),
                trade_price: Some(Decimal::from(100)),
                next_close: Some(Decimal::from(110)),
                funding_fee: None,
            }],
        };
        let tick1 = calculator.one_tick(&tick1_targets, &initial_account, &instruments).unwrap();

        assert_eq!(tick1.account_snapshot.timestamp, 3000);
        assert_eq!(tick1.account_snapshot.trade_value, Decimal::from(1000));
        assert_eq!(tick1.account_snapshot.wallet_balance, Decimal::from(9999));
        assert_eq!(tick1.account_snapshot.margin_balance, Decimal::from(10099));

        let tick2_targets = TimestampPositionTarget {
            timestamp: 3000,
            next_timestamp: 4000,
            leverage: Decimal::from(2),
            value: vec![PositionTarget {
                inst_id: 7,
                position_target: Decimal::from(20),
                close: Decimal::from(110),
                trade_price: Some(Decimal::from(110)),
                next_close: Some(Decimal::from(120)),
                funding_fee: None,
            }],
        };
        let tick2 = calculator.one_tick(&tick2_targets, &tick1.account_snapshot, &instruments).unwrap();

        assert_eq!(tick2.account_snapshot.timestamp, 4000);

        assert_eq!(tick2.account_snapshot.trade_value, Decimal::from(1100));
        assert_eq!(tick2.account_snapshot.commission, dec!(1.1));
        assert_eq!(tick2.account_snapshot.unrealized_pnl, Decimal::from(300));
        assert_eq!(tick2.account_snapshot.wallet_balance, dec!(9997.9));
        assert_eq!(tick2.account_snapshot.margin_balance, dec!(10297.9));
        assert_eq!(tick2.account_snapshot.margin_ratio, Some(dec!(10297.9) / Decimal::from(2400)));
        assert_eq!(tick2.account_snapshot.leverage, Decimal::from(2));
        assert_eq!(
            tick2.account_snapshot.positions.get(&7),
            Some(&BacktestPosition {
                position: Decimal::from(20),
                entry_price: Decimal::from(105),
            })
        );
    }

    // 测试目的：验证合约下架（缺少下期成交价与收盘价）时按当前收盘价强平全仓，不触发缺少 next_close 错误且清空活跃持仓。
    // 准备数据：钱包余额 10000，已有 10@100 多仓，当前 close=95，trade_price=None、next_close=None、funding_fee=0.01。
    // 过程与预期输出：以 95 强平 10 份，order_reason 为 PositionChange，realized_pnl=-50、funding_fee=0、commission=0.95、wallet=9949.05、margin_ratio=None、positions 为空。
    #[test]
    fn force_closes_delisted_instrument_and_clears_active_position() {
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument(Decimal::from(5), dec!(0.1)));
        let mut positions = HashMap::new();
        positions.insert(
            7,
            BacktestPosition {
                position: Decimal::from(10),
                entry_price: Decimal::from(100),
            },
        );
        let account = account_snapshot(1000, Decimal::from(10000), positions);
        let targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::ONE,
            value: vec![PositionTarget {
                inst_id: 7,
                position_target: Decimal::from(10),
                close: Decimal::from(95),
                trade_price: None,
                next_close: None,
                funding_fee: Some(dec!(0.01)),
            }],
        };

        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_tick(&targets, &account, &instruments)
            .unwrap();

        assert_eq!(result.order_infos[0].order_amount, Decimal::from(-10));
        assert_eq!(result.order_infos[0].order_reason, OrderReason::PositionChange);
        assert_eq!(result.account_snapshot.realized_pnl, Decimal::from(-50));
        assert_eq!(result.account_snapshot.funding_fee, Decimal::ZERO);
        assert_eq!(result.account_snapshot.unrealized_pnl, Decimal::ZERO);
        assert_eq!(result.account_snapshot.commission, dec!(0.95));
        assert_eq!(result.account_snapshot.trade_value, Decimal::from(950));
        assert_eq!(result.account_snapshot.wallet_balance, dec!(9949.05));
        assert_eq!(result.account_snapshot.margin_balance, dec!(9949.05));
        assert_eq!(result.account_snapshot.margin_ratio, None);
        assert!(result.account_snapshot.positions.is_empty());
    }

    // 测试目的：验证上一 tick 存在的活跃持仓若在本 tick 目标列表中遗漏，必须返回数据错误拦截。
    // 准备数据：上一 tick 持有 5@100 的标的 7，但本 tick targets.value 为空。
    // 过程与预期输出：调用 one_tick 返回 YuError::DataError，提示遗漏活跃持仓。
    #[test]
    fn rejects_missing_active_position_in_targets() {
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument(Decimal::from(5), dec!(0.1)));
        let mut positions = HashMap::new();
        positions.insert(
            7,
            BacktestPosition {
                position: Decimal::from(5),
                entry_price: Decimal::from(100),
            },
        );
        let account = account_snapshot(1000, Decimal::from(10000), positions);
        let targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::ONE,
            value: vec![],
        };

        let Err(err) = AmountCalculator::new(backtest_config(dec!(0.001))).one_tick(&targets, &account, &instruments) else {
            panic!("expected missing active position error");
        };

        assert!(matches!(err, YuError::DataError(message) if message.contains("missing from targets")));
    }

    // 测试目的：验证本 tick 目标列表中出现重复 inst_id 时直接返回数据错误拦截。
    // 准备数据：targets.value 中包含两条 inst_id=7 的目标记录。
    // 过程与预期输出：调用 one_tick 返回 YuError::DataError，提示 duplicate target inst_id。
    #[test]
    fn rejects_duplicate_inst_id_in_targets() {
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument(Decimal::from(5), dec!(0.1)));
        let account = account_snapshot(1000, Decimal::from(10000), HashMap::new());
        let targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::ONE,
            value: vec![
                PositionTarget {
                    inst_id: 7,
                    position_target: Decimal::from(5),
                    close: Decimal::from(100),
                    trade_price: Some(Decimal::from(100)),
                    next_close: Some(Decimal::from(105)),
                    funding_fee: None,
                },
                PositionTarget {
                    inst_id: 7,
                    position_target: Decimal::from(10),
                    close: Decimal::from(100),
                    trade_price: Some(Decimal::from(100)),
                    next_close: Some(Decimal::from(105)),
                    funding_fee: None,
                },
            ],
        };

        let Err(err) = AmountCalculator::new(backtest_config(dec!(0.001))).one_tick(&targets, &account, &instruments) else {
            panic!("expected missing active position error");
        };

        assert!(matches!(err, YuError::DataError(message) if message.contains("duplicate target inst_id")));
    }

    // 测试目的：验证活跃持仓在 funding_fee=None 时（如现货或非结算周期）资金费明确计为零，且其余盯市与余额指标正常结算。
    // 准备数据：初始钱包余额 10000、空仓快照，手续费率 0.001，目标持仓 10（close=100、trade_price=110、next_close=120、funding_fee=None）。
    // 初始条件、过程与预期输出：调用 one_tick 后，timestamp=3000、funding_fee=0、realized_pnl=0、unrealized_pnl=100、commission=1.1、wallet_balance=9998.9、margin_balance=10098.9、margin_ratio=Some(10098.9/1200)，持仓更新为 10@110。
    #[test]
    fn charges_zero_funding_fee_for_active_position_when_funding_rate_is_none() {
        // 准备合约规则集合、初始空仓账户快照与 funding_fee=None 的目标仓位。
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument(Decimal::from(5), dec!(0.1)));
        let account = account_snapshot(1000, Decimal::from(10000), HashMap::new());
        let targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::ONE,
            value: vec![PositionTarget {
                inst_id: 7,
                position_target: Decimal::from(10),
                close: Decimal::from(100),
                trade_price: Some(Decimal::from(110)),
                next_close: Some(Decimal::from(120)),
                funding_fee: None,
            }],
        };

        // 执行单 tick 结算并明确断言活跃持仓下资金费为零、盯市与余额计算正确。
        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_tick(&targets, &account, &instruments)
            .unwrap();
        assert_eq!(result.account_snapshot.timestamp, 3000);
        assert_eq!(result.account_snapshot.funding_fee, Decimal::ZERO);
        assert_eq!(result.account_snapshot.realized_pnl, Decimal::ZERO);
        assert_eq!(result.account_snapshot.unrealized_pnl, Decimal::from(100));
        assert_eq!(result.account_snapshot.commission, dec!(1.1));
        assert_eq!(result.account_snapshot.wallet_balance, dec!(9998.9));
        assert_eq!(result.account_snapshot.margin_balance, dec!(10098.9));
        assert_eq!(result.account_snapshot.margin_ratio, Some(dec!(10098.9) / Decimal::from(1200)));
        assert_eq!(
            result.account_snapshot.positions.get(&7),
            Some(&BacktestPosition {
                position: Decimal::from(10),
                entry_price: Decimal::from(110),
            })
        );
    }

    // 测试目的：验证当期末 margin_ratio 低于 BacktestConfig.min_margin_ratio 时触发爆仓，置位 is_liquidated 并清空持仓与余额。
    // 准备数据：BacktestConfig(c_rate=0.001, min_margin_ratio=0.1)，初始钱包余额 1000、空仓，目标买入 100 份（close=100、trade_price=100、next_close=91、funding_fee=None）。
    // 初始条件、过程与预期输出：成交额 10000、手续费 10、浮亏 -900，期末爆仓前 margin_balance=90、margin_ratio=90/9100<0.1，触发爆仓后 is_liquidated=true、wallet_balance=0、margin_balance=0、unrealized_pnl=0、margin_ratio=None、positions 为空，commission=10、trade_value=10000、order_infos 长度为 1。
    #[test]
    fn liquidates_account_when_margin_ratio_falls_below_min_margin_ratio() {
        // 准备合约规则、包含维持保证金率阈值的回测配置、初始账户快照与高杠杆目标仓位。
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument(Decimal::from(5), dec!(0.1)));
        let config = BacktestConfig::new(dec!(0.001), dec!(0.1));
        let account = account_snapshot(1000, Decimal::from(1000), HashMap::new());
        let targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::from(10),
            value: vec![PositionTarget {
                inst_id: 7,
                position_target: Decimal::from(100),
                close: Decimal::from(100),
                trade_price: Some(Decimal::from(100)),
                next_close: Some(Decimal::from(91)),
                funding_fee: None,
            }],
        };

        // 执行单 tick 结算并校验触发爆仓后的账户快照归零与清仓状态。
        let result = AmountCalculator::new(config).one_tick(&targets, &account, &instruments).unwrap();
        assert!(result.account_snapshot.is_liquidated);
        assert_eq!(result.account_snapshot.timestamp, 3000);
        assert_eq!(result.account_snapshot.wallet_balance, Decimal::ZERO);
        assert_eq!(result.account_snapshot.margin_balance, Decimal::ZERO);
        assert_eq!(result.account_snapshot.unrealized_pnl, Decimal::ZERO);
        assert_eq!(result.account_snapshot.margin_ratio, None);
        assert!(result.account_snapshot.positions.is_empty());
        assert_eq!(result.account_snapshot.commission, Decimal::from(10));
        assert_eq!(result.account_snapshot.trade_value, Decimal::from(10000));
        assert_eq!(result.order_infos.len(), 1);
    }

    // 测试目的：验证账户已爆仓后，后续 tick 调用 one_tick 不再下单且全部数值字段保持为零，仅推进时间戳以保持快照数量一致。
    // 准备数据：已爆仓账户快照（is_liquidated=true、余额为 0、空仓）与正常目标仓位（timestamp=3000、next_timestamp=4000、leverage=5、目标 10）。
    // 初始条件、过程与预期输出：调用 one_tick 后，is_liquidated=true、timestamp=4000、wallet_balance/margin_balance/realized_pnl/funding_fee/unrealized_pnl/commission/trade_value/leverage 均为 0，margin_ratio=None，positions 和 order_infos 均为空。
    #[test]
    fn keeps_zero_snapshot_on_subsequent_ticks_after_liquidation() {
        // 构造已爆仓的上期账户快照与包含正常目标仓位的下期输入。
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument(Decimal::from(5), dec!(0.1)));
        let mut account = account_snapshot(3000, Decimal::ZERO, HashMap::new());
        account.is_liquidated = true;
        let targets = TimestampPositionTarget {
            timestamp: 3000,
            next_timestamp: 4000,
            leverage: Decimal::from(5),
            value: vec![PositionTarget {
                inst_id: 7,
                position_target: Decimal::from(10),
                close: Decimal::from(100),
                trade_price: Some(Decimal::from(100)),
                next_close: Some(Decimal::from(110)),
                funding_fee: Some(dec!(0.01)),
            }],
        };

        // 执行后续 tick 结算并校验所有数值字段均保持为零且不产生任何订单。
        let result = AmountCalculator::new(backtest_config(dec!(0.001)))
            .one_tick(&targets, &account, &instruments)
            .unwrap();
        assert!(result.account_snapshot.is_liquidated);
        assert_eq!(result.account_snapshot.timestamp, 4000);
        assert_eq!(result.account_snapshot.wallet_balance, Decimal::ZERO);
        assert_eq!(result.account_snapshot.margin_balance, Decimal::ZERO);
        assert_eq!(result.account_snapshot.realized_pnl, Decimal::ZERO);
        assert_eq!(result.account_snapshot.funding_fee, Decimal::ZERO);
        assert_eq!(result.account_snapshot.unrealized_pnl, Decimal::ZERO);
        assert_eq!(result.account_snapshot.commission, Decimal::ZERO);
        assert_eq!(result.account_snapshot.trade_value, Decimal::ZERO);
        assert_eq!(result.account_snapshot.leverage, Decimal::ZERO);
        assert_eq!(result.account_snapshot.margin_ratio, None);
        assert!(result.account_snapshot.positions.is_empty());
        assert!(result.order_infos.is_empty());
    }

    // 测试目的：验证行情大幅反向跳空导致穿仓（margin_balance < 0）时触发爆仓，余额与持仓同样清零而不保留负权益。
    // 准备数据：BacktestConfig(c_rate=0.001, min_margin_ratio=0.01)，初始钱包 1000，以 100 开多 100 份，下期收盘跌至 80（浮亏 -2000）。
    // 初始条件、过程与预期输出：爆仓前 margin_balance=-1010<0，触发爆仓后 is_liquidated=true、wallet_balance=0、margin_balance=0、unrealized_pnl=0、margin_ratio=None、positions 为空。
    #[test]
    fn liquidates_and_zeroes_account_when_loss_exceeds_wallet_balance() {
        // 准备初始账户、回测配置与触发穿仓的大幅下跌行情输入。
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument(Decimal::from(5), dec!(0.1)));
        let config = BacktestConfig::new(dec!(0.001), dec!(0.01));
        let account = account_snapshot(1000, Decimal::from(1000), HashMap::new());
        let targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::from(10),
            value: vec![PositionTarget {
                inst_id: 7,
                position_target: Decimal::from(100),
                close: Decimal::from(100),
                trade_price: Some(Decimal::from(100)),
                next_close: Some(Decimal::from(80)),
                funding_fee: None,
            }],
        };

        // 执行单 tick 结算并校验穿仓后账户权益与持仓归零。
        let result = AmountCalculator::new(config).one_tick(&targets, &account, &instruments).unwrap();
        assert!(result.account_snapshot.is_liquidated);
        assert_eq!(result.account_snapshot.wallet_balance, Decimal::ZERO);
        assert_eq!(result.account_snapshot.margin_balance, Decimal::ZERO);
        assert_eq!(result.account_snapshot.unrealized_pnl, Decimal::ZERO);
        assert_eq!(result.account_snapshot.margin_ratio, None);
        assert!(result.account_snapshot.positions.is_empty());
    }

    // 测试目的：验证 margin_ratio 恰好等于 min_margin_ratio 临界值时不触发爆仓，仅在严格小于阈值时触发。
    // 准备数据：BacktestConfig(c_rate=0, min_margin_ratio=0.1)，初始钱包 1000，以 100 买入 100 份（持仓价值 10000，margin_ratio 恰好为 0.1）。
    // 初始条件、过程与预期输出：is_liquidated=false，wallet_balance=1000、margin_balance=1000、margin_ratio=Some(0.1)、保留 1 个活跃持仓。
    #[test]
    fn does_not_liquidate_when_margin_ratio_equals_min_margin_ratio() {
        // 准备零手续费配置与保证金率恰好等于阈值 0.1 的目标仓位输入。
        let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
        instruments.insert(7, instrument(Decimal::from(5), dec!(0.1)));
        let config = BacktestConfig::new(Decimal::ZERO, dec!(0.1));
        let account = account_snapshot(1000, Decimal::from(1000), HashMap::new());
        let targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::from(10),
            value: vec![PositionTarget {
                inst_id: 7,
                position_target: Decimal::from(100),
                close: Decimal::from(100),
                trade_price: Some(Decimal::from(100)),
                next_close: Some(Decimal::from(100)),
                funding_fee: None,
            }],
        };

        // 执行单 tick 结算并校验临界值不爆仓。
        let result = AmountCalculator::new(config).one_tick(&targets, &account, &instruments).unwrap();
        assert!(!result.account_snapshot.is_liquidated);
        assert_eq!(result.account_snapshot.wallet_balance, Decimal::from(1000));
        assert_eq!(result.account_snapshot.margin_balance, Decimal::from(1000));
        assert_eq!(result.account_snapshot.margin_ratio, Some(dec!(0.1)));
        assert_eq!(result.account_snapshot.positions.len(), 1);
    }

    // 测试目的：验证 one_tick 在 instruments 映射中缺少目标 inst_id 时不报错，而是回退使用 BacktestConfig 默认值完成结算。
    // 准备数据：空的 instruments map，配置 c_rate=0.001、min_margin_ratio=0.01、default_min_trade_size=5、default_min_trade_quantity=0.1；初始钱包 10000，目标 inst_id=999、position_target=1.24、close=100、trade_price=100、next_close=110、funding_fee=None。
    // 初始条件、过程与预期输出：按默认步长 0.1 舍入下单 1.2，手续费 0.12、浮盈 12、wallet_balance=9999.88、margin_balance=10011.88，持仓更新为 1.2@100。
    #[test]
    fn one_tick_falls_back_to_config_defaults_when_instrument_missing_from_map() {
        let instruments: HashMap<u64, BacktestInst> = HashMap::new();
        let config = BacktestConfig::builder()
            .c_rate(dec!(0.001))
            .min_margin_ratio(dec!(0.01))
            .default_min_trade_size(Decimal::from(5))
            .default_min_trade_quantity(dec!(0.1))
            .build();
        let account = account_snapshot(1000, Decimal::from(10000), HashMap::new());
        let targets = TimestampPositionTarget {
            timestamp: 2000,
            next_timestamp: 3000,
            leverage: Decimal::ONE,
            value: vec![PositionTarget {
                inst_id: 999,
                position_target: dec!(1.24),
                close: Decimal::from(100),
                trade_price: Some(Decimal::from(100)),
                next_close: Some(Decimal::from(110)),
                funding_fee: None,
            }],
        };

        let result = AmountCalculator::new(config).one_tick(&targets, &account, &instruments).unwrap();

        assert_eq!(result.order_infos.len(), 1);
        assert_eq!(result.order_infos[0].order_amount, dec!(1.2));
        assert_eq!(result.account_snapshot.commission, dec!(0.12));
        assert_eq!(result.account_snapshot.unrealized_pnl, Decimal::from(12));
        assert_eq!(result.account_snapshot.wallet_balance, dec!(9999.88));
        assert_eq!(result.account_snapshot.margin_balance, dec!(10011.88));
        assert_eq!(
            result.account_snapshot.positions.get(&999),
            Some(&BacktestPosition {
                position: dec!(1.2),
                entry_price: Decimal::from(100),
            })
        );
    }
}
