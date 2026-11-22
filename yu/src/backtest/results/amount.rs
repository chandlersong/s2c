use crate::backtest::results::models::{BacktestPosition, OrderInfo, OrderReason, PNL, PositionTarget, ReadyPosChg};
use crate::errors::YuError;
use crate::models::BacktestInst;
use std::sync::Arc;
use yue::models::Decimal;

/// 按 instrument 和 tick 计算仓位变化与盈亏。
///
/// 上层调用方依赖此 trait 后，可以在单元测试中使用 `MockOneTickAmountCalculatorTrait` 替代实际计算。
#[cfg_attr(any(test, feature = "mockable"), mockall::automock)]
pub trait OneTickAmountCalculatorTrait {
    /// 计算一个 instrument 在一个 tick 中的仓位变化及收益。
    fn one_instrument_one_tick(
        &self,
        target: &PositionTarget,
        position: &BacktestPosition,
        instruments: &BacktestInst,
    ) -> Result<ReadyPosChg, YuError>;
}

pub type OneTickAmountCalculator = Arc<dyn OneTickAmountCalculatorTrait + Send + Sync>;

pub fn new_one_tick_amount_calculator(c_rate: Decimal) -> OneTickAmountCalculator {
    Arc::new(AmountCalculator::new(c_rate))
}

/// 使用固定手续费率执行仓位变化与盈亏计算。
pub struct AmountCalculator {
    /// 此计算器实例使用的手续费率。
    pub c_rate: Decimal,
}

impl AmountCalculator {
    /// 创建手续费率固定为 `c_rate` 的计算器。
    pub fn new(c_rate: Decimal) -> Self {
        Self { c_rate }
    }
}

impl OneTickAmountCalculatorTrait for AmountCalculator {
    fn one_instrument_one_tick(
        &self,
        target: &PositionTarget,
        position: &BacktestPosition,
        instruments: &BacktestInst,
    ) -> Result<ReadyPosChg, YuError> {
        calculate_one_instrument_one_tick(target, position, instruments, self.c_rate)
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
fn calculate_one_instrument_one_tick(
    target: &PositionTarget,
    position: &BacktestPosition,
    instruments: &BacktestInst,
    c_rate: Decimal,
) -> Result<ReadyPosChg, YuError> {
    // 获取 instrument 的数量精度和最小名义金额限制。
    let min_trade_quantity = instruments.min_trade_quantity();
    let min_trade_size = instruments.min_trade_size();

    // 正常情况下按下一根 K 线成交；价格缺失或无效时，沿用引擎规则按当前收盘价强平。
    // 统一确定本次订单数量、成交价和订单原因，避免后续重复判断下架状态。
    let (order_amount, trade_price, order_reason) = match (target.trade_price, target.next_close) {
        (Some(trade_price), Some(next_close)) if trade_price > Decimal::ZERO && next_close > Decimal::ZERO => {
            // position_target 是目标数量，订单是目标数量减去当前持仓。
            let raw_order_amount = target.position_target - position.position;
            // 将订单数量就近舍入到 instrument 允许的数量档位。
            let rounded_order = (raw_order_amount / min_trade_quantity)
                .round_dp_with_strategy(0, rust_decimal::RoundingStrategy::MidpointNearestEven)
                * min_trade_quantity;
            // 非零目标订单低于最小名义金额时跳过；目标为零时仍允许平仓。
            let order_amount = if rounded_order.abs() * target.close < min_trade_size && !target.position_target.is_zero() {
                Decimal::ZERO
            } else {
                rounded_order
            };
            (order_amount, trade_price, OrderReason::ReBalance)
        }
        _ => (-position.position, target.close, OrderReason::PositionChange),
    };

    // 按实际成交价计算订单金额，用于计算手续费。
    let order_value = order_amount.abs() * trade_price;
    // 保存交易前仓位，用于计算平仓盈亏。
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
    // 交易后仓位数量等于旧仓位加本次订单量。
    let new_position = current_position + order_amount;

    // 当前周期资金费按本 tick 调整后的仓位和当前 close 计算，不预提下一周期费用。
    let funding_fee = target.funding_fee.map_or(Decimal::ZERO, |rate| -new_position * target.close * rate);

    // 加仓按数量加权；减仓保留旧均价；完全反手时新仓均价从成交价开始。
    let new_entry_price = if new_position.is_zero() {
        Decimal::ZERO
    } else if realized_position.is_zero() {
        (current_position * position.entry_price + order_amount * trade_price) / new_position
    } else if order_amount.abs() >= current_position.abs() {
        trade_price
    } else {
        position.entry_price
    };
    // 按当前周期收盘价计算未实现盈亏和持仓价值。
    let unrealized_pnl = (target.close - new_entry_price) * new_position;

    // 持仓价值按当前收盘价计算多空总敞口。
    let hold_value = new_position.abs() * target.close;
    // 手续费和成交金额均按本次实际成交价计算。
    let commission = order_value * c_rate;

    Ok(ReadyPosChg {
        pnl: PNL {
            realized_pnl,
            unrealized_pnl,
            funding_fee,
            commission,
            hold_value,
        },
        order_info: OrderInfo {
            inst_id: target.inst_id,
            order_amount,
            unrealized_pnl,
            realized_pnl,
            // OrderInfo描述本次成交，不承载账户持仓的加权入场价。
            entry_price: trade_price,
            order_reason,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backtest::results::models::BacktestPosition;
    use crate::models::BacktestInstTrait;
    use rust_decimal::dec;

    struct TestInstrument {
        min_trade_size: Decimal,
        min_trade_quantity: Decimal,
    }

    impl BacktestInstTrait for TestInstrument {
        fn inst_id(&self) -> u64 {
            7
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
        Box::new(TestInstrument {
            min_trade_size,
            min_trade_quantity,
        })
    }

    // 测试目的：验证 position_target 直接作为目标数量，并汇总交易盈亏、资金费和手续费。
    // 准备数据/过程：目标数量为 10，设置下一周期价格与资金费率后执行计算。
    // 预期结果：目标下单量为 10；开仓的 realized_pnl 为零，当期资金费为 -10，手续费单独记录。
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

        let result = AmountCalculator::new(dec!(0.001))
            .one_instrument_one_tick(&target, &position, &instrument)
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::from(10));
        assert_eq!(result.order_info.entry_price, Decimal::from(110));
        assert_eq!(result.pnl.realized_pnl, Decimal::ZERO);
        assert_eq!(result.pnl.funding_fee, Decimal::from(-10));
        assert_eq!(result.pnl.unrealized_pnl, Decimal::from(-100));
        assert_eq!(result.pnl.commission, dec!(1.1));
        assert_eq!(result.pnl.hold_value, Decimal::from(1000));
    }

    // 测试目的：验证资金费只按当前周期已有仓位计算，不提前使用新仓位和下一周期收盘价。
    // 准备数据/过程：保留 2 单位多仓，当前 close 为 100、下一 close 为 120，资金费率为 1%。
    // 预期结果：当前周期资金费用为 -2，且不计入 realized_pnl。
    #[test]
    fn calculates_funding_fee_for_current_period_position() {
        // 当前 tick 的仓位目标与已有仓位相同，不产生下单量。
        let target = PositionTarget {
            inst_id: 7,
            position_target: Decimal::from(2),
            close: Decimal::from(100),
            trade_price: Some(Decimal::from(110)),
            next_close: Some(Decimal::from(120)),
            funding_fee: Some(dec!(0.01)),
        };
        // 交易前已有 2 单位多仓，资金费用按此仓位计提。
        let position = BacktestPosition {
            position: Decimal::from(2),
            entry_price: Decimal::from(90),
        };
        let instrument = instrument(Decimal::from(5), dec!(0.1));

        let result = AmountCalculator::new(dec!(0.001))
            .one_instrument_one_tick(&target, &position, &instrument)
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::ZERO);
        assert_eq!(result.pnl.realized_pnl, Decimal::ZERO);
        assert_eq!(result.pnl.funding_fee, Decimal::from(-2));
    }

    // 测试目的：验证 OrderInfo 的 entry_price 记录本次订单成交价，而不是持仓加权入场价。
    // 准备数据/过程：已有 1 单位、入场价 90 的多仓，目标调整到 2 单位，并以 110 成交。
    // 预期结果：OrderInfo.entry_price 为 110；未实现盈亏按当前收盘价与调整后的持仓均价计算。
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

        let result = AmountCalculator::new(dec!(0.001))
            .one_instrument_one_tick(&target, &position, &instrument)
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::ONE);
        assert_eq!(result.order_info.entry_price, Decimal::from(110));
        assert_eq!(result.pnl.unrealized_pnl, Decimal::from(10));
    }

    // 测试目的：验证缺失下一周期价格时按当前收盘价强制平仓。
    // 准备数据/过程：构造 2 单位多仓、90 的入场价及缺失的下一周期成交价，调用单 instrument tick 计算。
    // 预期结果：下单量为 -2，按当前收盘价实现盈亏并收取手续费，仓位归零。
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

        let result = AmountCalculator::new(dec!(0.001))
            .one_instrument_one_tick(&target, &position, &instrument)
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::from(-2));
        assert_eq!(result.order_info.entry_price, Decimal::from(100));
        assert_eq!(result.pnl.realized_pnl, Decimal::from(20));
        assert_eq!(result.pnl.unrealized_pnl, Decimal::ZERO);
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

        let result = AmountCalculator::new(dec!(0.001))
            .one_instrument_one_tick(&target, &position, &instrument)
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::ZERO);
        assert_eq!(result.pnl.commission, Decimal::ZERO);
    }

    // 测试目的：验证从空头反手为多头时，订单先平空再开多，并按旧空仓方向计算已实现盈亏。
    // 准备数据/过程：交易前持有 2 单位空仓、入场价 100，目标多仓为 3，成交价为 110。
    // 预期结果：订单为买入 5 单位，已实现盈亏为 -20，新多仓未实现盈亏为 -30。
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

        // 按目标仓位差计算本次反手订单及其 PNL。
        let result = AmountCalculator::new(dec!(0.001))
            .one_instrument_one_tick(&target, &position, &instrument)
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::from(5));
        assert_eq!(result.pnl.realized_pnl, Decimal::from(-20));
        assert_eq!(result.pnl.unrealized_pnl, Decimal::from(-30));
        assert_eq!(result.order_info.entry_price, Decimal::from(110));
    }

    // 测试目的：验证从空仓直接建立纯空头时，开仓不产生已实现盈亏。
    // 准备数据/过程：以零仓位为起点，目标空仓为 -3，成交价为 110，当前 close 为 100。
    // 预期结果：订单和新仓位均为 -3，已实现盈亏为零，未实现盈亏为正 30。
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

        // 按负目标数量开空并计算成交后的 PNL。
        let result = AmountCalculator::new(dec!(0.001))
            .one_instrument_one_tick(&target, &position, &instrument)
            .unwrap();

        assert_eq!(result.order_info.order_amount, Decimal::from(-3));
        assert_eq!(result.pnl.realized_pnl, Decimal::ZERO);
        assert_eq!(result.pnl.unrealized_pnl, Decimal::from(30));
        assert_eq!(result.order_info.entry_price, Decimal::from(110));
    }
}
