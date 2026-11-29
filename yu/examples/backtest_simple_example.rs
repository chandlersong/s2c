// 示例目的：演示从数据读取、demo 选币策略生成仓位比例，到整合 BatchCalculateReturn 计算完整回测账户净值与订单结果的端到端流程。
// 准备的数据：从 PostgreSQL 读取（或复用本地 Parquet 缓存）最近 5000 小时现货 K 线数据及 Binance 现货合约基础信息，初始资金 10000、1 倍静态杠杆、手续费率 0.001、维持保证金率 0.01。
// 初始条件、过程与预期输出：加载行情与选币比例 DataFrame 后，调用 BatchCalculateReturn::calculate 计算每个周期的账户快照与成交订单，并输出账户快照总数、订单总数及期末净值/盈亏汇总。

use li::tools::logs::setup_logger;
use log::{LevelFilter, info};
use polars::prelude::{DataFrame, ParquetReader, ParquetWriter, SerReader};
use rust_decimal::dec;
use sqlx::PgPool;
use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
use yu::backtest::binance::pg_datafeed::SpotHourlyDataFeed;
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

/// 将 DataFrame 写入指定 Parquet 路径，不存在父目录时自动创建。
///
/// # 参数与中间值
/// - `path`: 目标 Parquet 文件路径。
/// - `df`: 待写入的 DataFrame。
/// - `parent`: 目标文件的父目录路径。
/// - `file`: 创建后的输出文件句柄。
fn write_parquet(path: &Path, df: &mut DataFrame) -> Result<(), YuError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = File::create(path)?;
    ParquetWriter::new(file).finish(df)?;
    Ok(())
}

/// 优先从本地 Parquet 缓存加载选币仓位与 K 线行情；若缓存缺失则从数据库拉取并落盘缓存。
///
/// # 参数与中间值
/// - `pg_pool`: PostgreSQL 连接池。
/// - `position_cache`: 选币仓位结果缓存文件路径。
/// - `market_cache`: K 线行情缓存文件路径。
/// - `position_df` / `market_df`: 读取或新生成并写入缓存的仓位与行情 DataFrame。
/// - `data_feed` / `demo_strategy`: 现货小时行情数据源与 demo 选币策略。
async fn load_or_cache_data(pg_pool: PgPool, position_cache: &Path, market_cache: &Path) -> Result<(DataFrame, DataFrame), YuError> {
    // 若仓位与行情缓存文件同时存在，则直接读取以保证两者时间范围与标的对齐。
    if position_cache.exists() && market_cache.exists() {
        info!("Loading cached position {:?} and market {:?}...", position_cache, market_cache);
        let position_df = ParquetReader::new(File::open(position_cache)?).finish()?;
        let market_df = ParquetReader::new(File::open(market_cache)?).finish()?;
        return Ok((position_df, market_df));
    }

    // 拉取全量小时 K 线行情，并运行 demo 选币策略生成仓位比例表。
    info!("Cache incomplete or missing, fetching market data and running selection strategy...");
    let data_feed = SpotHourlyDataFeed::new(0, pg_pool, 5000);
    let mut market_df = data_feed.get_all_data().await?;
    let demo_strategy = SelectionDemoStrategy::new_for_demo();
    let mut position_df = demo_strategy.select(&market_df).await?;

    // 将生成的仓位与行情表分别落盘缓存，供后续直接复用回测。
    write_parquet(position_cache, &mut position_df)?;
    write_parquet(market_cache, &mut market_df)?;
    info!("Cached position to {:?} and market to {:?}", position_cache, market_cache);
    Ok((position_df, market_df))
}

/// 从 PostgreSQL 加载 Binance 现货回测合约规则并按 `inst_id` 建立映射。
///
/// # 参数与中间值
/// - `pg_pool`: PostgreSQL 连接池。
/// - `repository`: 合约信息仓库实现。
/// - `raw_instruments`: 查询得到的 Binance 现货合约 PO 列表。
async fn load_spot_instruments(pg_pool: PgPool) -> Result<HashMap<u64, BacktestInst>, YuError> {
    let repository = BacktestBinanceInstrumentRepositoryImpl::new(pg_pool);
    let raw_instruments = repository.list_all_instruments(BinanceInstrumentType::Spot, USDT_TEXT).await?;
    Ok(raw_instruments.into_iter().map(|po| (po.inst_id, Box::new(po) as BacktestInst)).collect())
}

/// 汇总并打印回测账户净值、累计盈亏费用及订单成交统计。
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
    let total_realized_pnl: Decimal = backtest_result.account_history.iter().map(|s| s.realized_pnl).sum();
    let total_funding_fee: Decimal = backtest_result.account_history.iter().map(|s| s.funding_fee).sum();
    let total_commission: Decimal = backtest_result.account_history.iter().map(|s| s.commission).sum();
    let total_trade_value: Decimal = backtest_result.account_history.iter().map(|s| s.trade_value).sum();

    info!(
        "Backtest finished: snapshots={}, orders={}",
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

#[tokio::main]
async fn main() -> Result<(), YuError> {
    // 初始化日志与系统配置，并建立 PostgreSQL 连接池。
    let mut special_log = HashMap::new();
    special_log.insert("li".to_string(), LevelFilter::Info);
    special_log.insert("yue".to_string(), LevelFilter::Info);
    special_log.insert("yu".to_string(), LevelFilter::Info);
    special_log.insert("backtest_simple_example".to_string(), LevelFilter::Info);
    setup_logger(Some(LevelFilter::Warn), special_log)?;
    let _app_config = get_config();
    let pg_pool = get_sync_client_pg_pool_sync()?;

    // 准备回测输入数据（选币仓位比例、小时 K 线行情与现货合约规则）。
    let position_cache = Path::new("testdata/cache/backtest_simple_result.parquet");
    let market_cache = Path::new("testdata/cache/backtest_simple_market.parquet");
    let (position_data, market_data) = load_or_cache_data(pg_pool.clone(), position_cache, market_cache).await?;
    let instruments = load_spot_instruments(pg_pool).await?;
    info!(
        "Loaded inputs: position_rows={}, market_rows={}, spot_instruments={}",
        position_data.height(),
        market_data.height(),
        instruments.len()
    );

    // 组装 BatchCalculateReturn 并执行全周期回测收益计算。
    let backtest_config = BacktestConfig::new(dec!(0.001), dec!(0.01));
    let amount_calculator = new_one_tick_amount_calculator(backtest_config);
    let leverage_calculator = new_static_leverage(Decimal::ONE);
    let return_calculator = BatchCalculateReturn::new(HistoryInterval::OneHour, instruments, amount_calculator, leverage_calculator);
    let initial_amount = Decimal::from(10000);
    let backtest_result = return_calculator.calculate(initial_amount, &position_data, &market_data)?;

    // 打印完整回测账本汇总结果。
    log_backtest_summary(&backtest_result);
    Ok(())
}
