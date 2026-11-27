use yue::models::Decimal;

/// 回测核心运行配置参数。
#[derive(Clone, Debug, PartialEq)]
pub struct BacktestConfig {
    /// 成交手续费率（例如千分之一记为 `dec!(0.001)`）。
    pub c_rate: Decimal,
    /// 维持保证金率阈值（当 `margin_ratio < min_margin_ratio` 或保证金余额 `<= 0` 时触发爆仓）。
    pub min_margin_ratio: Decimal,
}

impl BacktestConfig {
    /// 创建包含手续费率与维持保证金率阈值的回测配置。
    pub fn new(c_rate: Decimal, min_margin_ratio: Decimal) -> Self {
        Self { c_rate, min_margin_ratio }
    }
}
