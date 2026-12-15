// 示例目的：演示从 SwapHourlyDataFeed 读取带 funding_rate 的永续合约小时行情、生成选币仓位并计算含资金费结算的完整回测流程。
// 准备的数据：从 PostgreSQL 读取最近 5000 小时整点对齐的 Binance 永续合约（Swap）K 线与资金费率，以及 USDT 计价永续合约基础信息；初始资金 10000、1 倍静态杠杆、手续费率 0.001、维持保证金率 0.01。
// 初始条件、过程与预期输出：加载行情与仓位比例 DataFrame 后，调用 BatchCalculateReturn::calculate 计算每个周期的账户快照、资金费与成交订单，并输出账户快照总数、订单总数及期末净值/盈亏汇总。

use li::tools::logs::setup_logger;
use log::{LevelFilter, info};
use rust_decimal::dec;
use sqlx::PgPool;
use std::collections::HashMap;
use yu::backtest::binance::pg_datafeed::SwapHourlyDataFeed;
use yu::backtest::binance::pg_repository::{BacktestBinanceInstrumentRepositoryImpl, BacktestBinanceInstrumentRepositoryTrait};
use yu::backtest::core::BatchDataFeedTrait;
use yu::backtest::models::BacktestConfig;
use yu::backtest::results::amount::new_one_tick_amount_calculator;
use yu::backtest::results::models::{BacktestResult, new_static_leverage};
use yu::backtest::results::ratio::BatchCalculateReturn;
use yu::backtest::selection_strategy::demo::SelectionDemoStrategy;
use yu::binance::models::local_po::BinanceInstrumentType;
use yu::config::get_config;
use yu::errors::YuError;
use yu::models::BacktestInst;
use yu::postgresql_db::get_sync_client_pg_pool_sync;
use yue::models::{Decimal, HistoryInterval, USDT_TEXT};

/// 从 PostgreSQL 加载 Binance 永续合约（Swap）回测规则并按 `inst_id` 建立映射。
///
/// # 参数与中间值
/// - `pg_pool`: PostgreSQL 连接池。
/// - `repository`: 合约信息仓库实现。
/// - `raw_instruments`: 查询得到的 Binance 永续合约 PO 列表。
async fn load_swap_instruments(pg_pool: PgPool) -> Result<HashMap<u64, BacktestInst>, YuError> {
    let repository = BacktestBinanceInstrumentRepositoryImpl::new(pg_pool); // 合约信息仓库实例。
    let raw_instruments = repository.list_all_instruments(BinanceInstrumentType::Swap, USDT_TEXT).await?; // 永续合约原始配置列表。
    Ok(raw_instruments.into_iter().map(|po| (po.inst_id, Box::new(po) as BacktestInst)).collect())
}

/// 汇总并打印回测账户净值、累计盈亏费用（含资金费）及订单成交统计。
///
/// # 参数与中间值
/// - `backtest_result`: `BatchCalculateReturn::calculate` 返回的完整回测结果。
/// - `total_realized_pnl`: 回测期累计已实现盈亏。
/// - `total_funding_fee`: 回测期累计资金费。
/// - `total_commission`: 回测期累计手续费。
/// - `total_trade_value`: 回测期累计成交金额。
/// - `first` / `last`: 首条（期初）与末条（期末）账户快照。
fn log_backtest_summary(backtest_result: &BacktestResult) {
    // 累加各周期已实现盈亏、资金费、手续费与成交总额。
    let total_realized_pnl: Decimal = backtest_result.account_history.iter().map(|s| s.realized_pnl).sum(); // 累计已实现盈亏。
    let total_funding_fee: Decimal = backtest_result.account_history.iter().map(|s| s.funding_fee).sum(); // 累计资金费。
    let total_commission: Decimal = backtest_result.account_history.iter().map(|s| s.commission).sum(); // 累计手续费。
    let total_trade_value: Decimal = backtest_result.account_history.iter().map(|s| s.trade_value).sum(); // 累计成交金额。

    info!(
        "Swap backtest finished: snapshots={}, orders={}",
        backtest_result.account_history.len(),
        backtest_result.order_infos.len()
    );
    if let (Some(first), Some(last)) = (backtest_result.account_history.first(), backtest_result.account_history.last()) {
        info!(
            "Account summary: initial_ts={}, initial_wallet={}, final_ts={}, final_wallet={}, final_margin={}, unrealized_pnl={}, margin_ratio={:?}, is_liquidated={}, active_positions={}",
            first.timestamp,
            first.wallet_balance,
            last.timestamp,
            last.wallet_balance,
            last.margin_balance,
            last.unrealized_pnl,
            last.margin_ratio,
            last.is_liquidated,
            last.positions.len()
        );
    }
    info!(
        "Cumulative totals: realized_pnl={}, funding_fee={}, commission={}, trade_value={}",
        total_realized_pnl, total_funding_fee, total_commission, total_trade_value
    );
}

/// 运行 Binance Swap 整点行情与资金费率回测示例主流程。
///
/// # 参数与中间值
/// - `special_log`: 按模块划分的日志级别配置。
/// - `pg_pool`: 客户端 PostgreSQL 连接池。
/// - `backtest_config`: 回测手续费率与维持保证金率配置。
/// - `data_feed`: 默认整点对齐的 Swap 小时数据源。
/// - `instruments`: Swap 合约规则映射。
/// - `market_df`: 含 `funding_rate` 列的 Swap 行情 DataFrame。
/// - `demo_strategy`: 选币策略实例。
/// - `position_df`: 选币策略输出的仓位比例 DataFrame。
/// - `amount_calculator` / `leverage_calculator` / `return_calculator`: 单 tick 账本、静态杠杆与批量回测计算器。
/// - `initial_amount`: 初始账户资金。
/// - `backtest_result`: 完整回测账本与订单结果。
#[tokio::main]
async fn main() -> Result<(), YuError> {
    // 初始化日志级别配置与系统配置。
    let mut special_log = HashMap::new(); // 模块日志级别映射。
    special_log.insert("li".to_string(), LevelFilter::Info);
    special_log.insert("yue".to_string(), LevelFilter::Info);
    special_log.insert("yu".to_string(), LevelFilter::Info);
    special_log.insert("backtest_swap_simple_example".to_string(), LevelFilter::Info);
    setup_logger(Some(LevelFilter::Warn), special_log)?;
    let _app_config = get_config(); // 加载全局配置触发环境初始化。

    // 初始化 PostgreSQL 连接池与回测参数（手续费率 0.001，维持保证金率 0.01）。
    let pg_pool = get_sync_client_pg_pool_sync()?; // 客户端 PostgreSQL 连接池。
    let backtest_config = BacktestConfig::new(dec!(0.001), dec!(0.01)); // 回测风控与费率配置。

    // 加载默认整点对齐（minute_index = 59）的最近 5000 小时 Swap 行情（含 funding_rate）与合约规则。
    let data_feed = SwapHourlyDataFeed::new(pg_pool.clone(), 100); // Swap 小时数据源。
    let instruments = load_swap_instruments(pg_pool).await?; // USDT 永续合约规则映射。
    let market_df = data_feed.get_all_data().await?; // 永续合约行情及资金费率 DataFrame。

    // 运行选币策略生成仓位比例 DataFrame 并输出数据规模。
    let demo_strategy = SelectionDemoStrategy::new_for_demo(); // 选币策略实例。
    let position_df = demo_strategy.select(&market_df).await?; // 选币策略输出的仓位比例表。
    info!(
        "Loaded inputs: position_rows={}, market_rows={}, swap_instruments={}",
        position_df.height(),
        market_df.height(),
        instruments.len()
    );

    // 组装回测计算器并按初始资金 10000 执行批量回测（自动纳入 funding_rate 计算资金费）。
    let amount_calculator = new_one_tick_amount_calculator(backtest_config); // 单周期账本计算器。
    let leverage_calculator = new_static_leverage(Decimal::ONE); // 1 倍静态杠杆计算器。
    let return_calculator = BatchCalculateReturn::new(HistoryInterval::OneHour, instruments, amount_calculator, leverage_calculator); // 批量收益计算器。
    let initial_amount = Decimal::from(10000); // 初始资金总额。
    let backtest_result = return_calculator.calculate(initial_amount, &position_df, &market_df)?; // 回测结果对象。

    // 输出账户净值、累计资金费与订单汇总。
    log_backtest_summary(&backtest_result);
    Ok(())
}
