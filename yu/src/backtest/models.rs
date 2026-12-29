use bon::Builder;
use rust_decimal::dec;
use yue::models::Decimal;

/// 订单数量按 `min_trade_quantity` 离散化的策略。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum QuantityRoundingMode {
    /// 默认对调仓差值 `target - position` 做银行家舍入（`s2c` 既有行为）。
    #[default]
    DeltaNearestEven,
    /// 先对目标持仓 `target` 向零截断至 `min_trade_quantity` 整数倍，再减去当前持仓（对齐 `xbx` 行为）。
    TargetTruncateToZero,
}

/// 回测核心运行配置参数。
#[derive(Clone, Debug, PartialEq, Builder)]
pub struct BacktestConfig {
    /// 成交手续费率（例如千分之一记为 `dec!(0.001)`）。
    pub c_rate: Decimal,
    /// 维持保证金率阈值（当 `margin_ratio < min_margin_ratio` 或保证金余额 `<= 0` 时触发爆仓）。
    pub min_margin_ratio: Decimal,
    /// 合约信息不存在时使用的默认最小下单名义金额（默认 `5`）。
    #[builder(default = dec!(5))]
    pub default_min_trade_size: Decimal,
    /// 合约信息不存在时使用的默认最小下单数量步长（默认 `0.001`）。
    #[builder(default = dec!(0.001))]
    pub default_min_trade_quantity: Decimal,
    /// 清仓单（`position_target == 0`）是否也受最小下单名义金额限制；默认 `false` 放行清仓单，`true` 时对齐 `xbx`。
    #[builder(default)]
    pub filter_close_orders_by_min_notional: bool,
    /// 数量离散化取整策略，默认对调仓差值做银行家舍入。
    #[builder(default)]
    pub quantity_rounding_mode: QuantityRoundingMode,
}

impl BacktestConfig {
    /// 创建包含手续费率与维持保证金率阈值的默认回测配置（其余策略字段取默认值）。
    pub fn new(c_rate: Decimal, min_margin_ratio: Decimal) -> Self {
        Self::builder().c_rate(c_rate).min_margin_ratio(min_margin_ratio).build()
    }
}
