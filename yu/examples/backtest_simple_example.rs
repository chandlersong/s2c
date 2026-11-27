use li::tools::logs::setup_logger;
use log::{LevelFilter, info};
use polars::prelude::{ParquetReader, ParquetWriter, SerReader};
use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
use yu::backtest::binance::pg_datafeed::SpotHourlyDataFeed;
use yu::backtest::core::EngineTrait;
use yu::backtest::selection_strategy::BatchSelectionEngine;
use yu::backtest::selection_strategy::demo::SelectionDemoStrategy;
use yu::config::get_config;
use yu::errors::YuError;
use yu::postgresql_db::get_sync_client_pg_pool_sync;

#[tokio::main]
async fn main() -> Result<(), YuError> {
    let mut special_log = HashMap::new();
    special_log.insert("li".to_string(), LevelFilter::Trace);
    special_log.insert("yue".to_string(), LevelFilter::Trace);
    special_log.insert("yu".to_string(), LevelFilter::Trace);
    special_log.insert("backtest_simple_example".to_string(), LevelFilter::Trace);
    setup_logger(Some(LevelFilter::Warn), special_log)?;
    let _app_config = get_config();

    let cache_path = Path::new("testdata/cache/backtest_simple_result.parquet");

    let result = if cache_path.exists() {
        info!("Loading cached result from {:?}", cache_path);
        let file = File::open(cache_path)?;
        ParquetReader::new(file).finish()?
    } else {
        info!("Cache not found, executing backtest engine...");
        let pg_pool = get_sync_client_pg_pool_sync()?;
        let data_feed = SpotHourlyDataFeed::new(0, pg_pool, 5000);
        let demo_strategy = SelectionDemoStrategy::new_for_demo();
        let engine = BatchSelectionEngine::new(Box::new(data_feed), demo_strategy);

        let mut res = engine.execute().await?;

        if let Some(parent) = cache_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = File::create(cache_path)?;
        ParquetWriter::new(file).finish(&mut res)?;
        info!("Result cached to {:?}", cache_path);
        res
    };

    info!("total rows: {}", result.height());

    Ok(())
}
