use crate::backtest::core::BatchDataFeedTrait;
use crate::errors::YuError;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use li::tools::time::unix_time_now_u64_utc;
use polars::prelude::{Column, DataFrame, NamedFrom, Series};
use sqlx::Row;
use sqlx_postgres::{PgPool, PgRow};

/// 默认对齐整点 window_end（HH:00:00），以匹配 binance_swap_kline_rolling(60, ...) 中 funding_time = window_end 的费率记录。
const DEFAULT_SWAP_HOURLY_MINUTE_INDEX: usize = 59;

/// 返回 K 线滚动表函数的 14 个核心业务导出列名。
fn kline_export_columns() -> Vec<String> {
    vec![
        "id".to_string(),
        "inst_id".to_string(),
        "candle_begin_time".to_string(),
        "window_end".to_string(),
        "open".to_string(),
        "high".to_string(),
        "low".to_string(),
        "close".to_string(),
        "volume".to_string(),
        "quote_volume".to_string(),
        "number_of_trades".to_string(),
        "taker_buy_base_asset_volume".to_string(),
        "taker_buy_quote_asset_volume".to_string(),
        "close_time".to_string(),
    ]
}

/// 根据回溯窗口毫秒数计算查询起始 UTC 时间。
///
/// # 参数与中间值
/// - `bt_retention_ms`: 从当前时间回溯的毫秒数。
/// - `now`: 当前 UTC 毫秒时间戳。
/// - `earliest_ms`: 回溯起始有符号毫秒时间戳。
fn compute_earliest_time(bt_retention_ms: u64) -> Result<DateTime<Utc>, YuError> {
    // 计算当前 UTC 时间戳并减去回溯窗口，得到合法的 SQL TIMESTAMPTZ 参数。
    let now = unix_time_now_u64_utc(); // 当前 UTC 毫秒时间戳。
    let earliest_ms = i64::try_from(now.saturating_sub(bt_retention_ms)).map_err(|error| YuError::new(&error.to_string()))?; // 起始毫秒时间戳。
    DateTime::<Utc>::from_timestamp_millis(earliest_ms).ok_or_else(|| YuError::new("earliest timestamp is out of range"))
}

/// 从 PostgreSQL 查询结果行中提取核心 K 线列（可选附带 `funding_rate`）并组装为 Polars 列向量。
///
/// # 参数与中间值
/// - `rows`: 从滚动 K 线表函数查询出的 PostgreSQL 行切片。
/// - `include_funding_rate`: 是否在单次遍历中一并读取并追加可空 `funding_rate` 列。
/// - `id` / `inst_id` / `candle_begin_time` / `window_end`: 主键、标的 ID 与窗口起止时间戳列缓冲。
/// - `open` / `high` / `low` / `close` / `volume` / `quote_volume`: OHLCV 行情列缓冲。
/// - `number_of_trades` / `taker_buy_base_asset_volume` / `taker_buy_quote_asset_volume` / `close_time`: 成交笔数、主动买量与收盘时间戳列缓冲。
/// - `funding_rate`: 可空资金费率列缓冲（仅 `include_funding_rate` 为 `true` 时预分配并填充）。
/// - `columns`: 组装后的 Polars 列向量。
fn build_kline_columns(rows: &[PgRow], include_funding_rate: bool) -> Result<Vec<Column>, YuError> {
    // 预分配主键与时间窗口列缓冲，避免逐行追加时频繁扩容。
    let mut id = Vec::with_capacity(rows.len()); // K 线记录 ID 列表。
    let mut inst_id = Vec::with_capacity(rows.len()); // 交易对本地 ID 列表。
    let mut candle_begin_time = Vec::with_capacity(rows.len()); // K 线开始毫秒时间戳列表。
    let mut window_end = Vec::with_capacity(rows.len()); // 滚动窗口结束毫秒时间戳列表。

    // 预分配 OHLCV 核心行情列缓冲。
    let mut open = Vec::with_capacity(rows.len()); // 开盘价列表。
    let mut high = Vec::with_capacity(rows.len()); // 最高价列表。
    let mut low = Vec::with_capacity(rows.len()); // 最低价列表。
    let mut close = Vec::with_capacity(rows.len()); // 收盘价列表。
    let mut volume = Vec::with_capacity(rows.len()); // 成交量列表。
    let mut quote_volume = Vec::with_capacity(rows.len()); // 成交额列表。

    // 预分配成交统计、收盘时间与可选资金费率列缓冲。
    let mut number_of_trades = Vec::with_capacity(rows.len()); // 成交笔数列表。
    let mut taker_buy_base_asset_volume = Vec::with_capacity(rows.len()); // 主动买入基础资产成交量列表。
    let mut taker_buy_quote_asset_volume = Vec::with_capacity(rows.len()); // 主动买入计价资产成交额列表。
    let mut close_time = Vec::with_capacity(rows.len()); // K 线结束毫秒时间戳列表。
    let mut funding_rate = Vec::with_capacity(if include_funding_rate { rows.len() } else { 0 }); // 资金费率列缓冲（未结算窗口为 None）。

    // 单次遍历行集解析核心 K 线字段，并在需要时同步提取 funding_rate。
    for row in rows {
        // 提取标的标识与窗口起止时间（TIMESTAMPTZ 统一转为 UTC 毫秒）。
        id.push(row.try_get::<i64, _>("id")?);
        inst_id.push(row.try_get::<i64, _>("inst_id")?);
        candle_begin_time.push(row.try_get::<DateTime<Utc>, _>("candle_begin_time")?.timestamp_millis());
        window_end.push(row.try_get::<DateTime<Utc>, _>("window_end")?.timestamp_millis());

        // 提取 OHLCV 价格与成交量字段。
        open.push(row.try_get::<f64, _>("open")?);
        high.push(row.try_get::<f64, _>("high")?);
        low.push(row.try_get::<f64, _>("low")?);
        close.push(row.try_get::<f64, _>("close")?);
        volume.push(row.try_get::<f64, _>("volume")?);
        quote_volume.push(row.try_get::<f64, _>("quote_volume")?);

        // 提取成交统计、收盘时间戳及可选资金费率。
        number_of_trades.push(row.try_get::<i64, _>("number_of_trades")?);
        taker_buy_base_asset_volume.push(row.try_get::<f64, _>("taker_buy_base_asset_volume")?);
        taker_buy_quote_asset_volume.push(row.try_get::<f64, _>("taker_buy_quote_asset_volume")?);
        close_time.push(row.try_get::<i64, _>("close_time")?);
        if include_funding_rate {
            funding_rate.push(row.try_get::<Option<f64>, _>("funding_rate")?);
        }
    }

    // 组装标识、时间窗口与 OHLCV 核心列向量。
    let mut columns: Vec<Column> = vec![
        Series::new("id".into(), id).into(),
        Series::new("inst_id".into(), inst_id).into(),
        Series::new("candle_begin_time".into(), candle_begin_time).into(),
        Series::new("window_end".into(), window_end).into(),
        Series::new("open".into(), open).into(),
        Series::new("high".into(), high).into(),
        Series::new("low".into(), low).into(),
        Series::new("close".into(), close).into(),
    ];

    // 追加成交量、主动买盘、收盘时间戳及可选 funding_rate 列向量。
    columns.extend([
        Series::new("volume".into(), volume).into(),
        Series::new("quote_volume".into(), quote_volume).into(),
        Series::new("number_of_trades".into(), number_of_trades).into(),
        Series::new("taker_buy_base_asset_volume".into(), taker_buy_base_asset_volume).into(),
        Series::new("taker_buy_quote_asset_volume".into(), taker_buy_quote_asset_volume).into(),
        Series::new("close_time".into(), close_time).into(),
    ]);
    if include_funding_rate {
        columns.push(Series::new("funding_rate".into(), funding_rate).into());
    }
    Ok(columns)
}

///
/// 数数据库中，获取Spot的小时数据。
///
///
///
pub struct SpotHourlyDataFeed {
    minute: usize, // 取第几分钟的数据
    pg_pool: PgPool,
    bt_retention_ms: u64, // 当前小时前的数据
}

impl SpotHourlyDataFeed {
    pub fn new(minute: usize, pg_pool: PgPool, hours: u64) -> Self {
        let bt_retention_ms = hours.saturating_mul(3_600_000);
        SpotHourlyDataFeed {
            minute,
            pg_pool,
            bt_retention_ms,
        }
    }
}

#[async_trait]
impl BatchDataFeedTrait for SpotHourlyDataFeed {
    fn export_columns(&self) -> Result<Vec<String>, YuError> {
        Ok(kline_export_columns())
    }

    ///
    /// 从binance_spot_kline_rolling_1h这个view当中获取数据，满足以下条件
    /// 1. 根据bt_retention_ms，计算earliest_ms = now - self.bt_retention_ms，然后取earliest_ms之后的数据
    /// 2. 取minute_index为minute的数据
    ///
    ///
    async fn get_all_data(&self) -> Result<DataFrame, YuError> {
        if self.minute > 59 {
            return Err(YuError::new("minute index must be between 0 and 59"));
        }

        let earliest_time = compute_earliest_time(self.bt_retention_ms)?;

        let rows = sqlx::query(
            r#"
            SELECT
                id,
                inst_id,
                candle_begin_time,
                window_end,
                open,
                high,
                low,
                close,
                volume,
                quote_volume,
                number_of_trades,
                taker_buy_base_asset_volume,
                taker_buy_quote_asset_volume,
                close_time
            FROM binance_spot_kline_rolling(60, $1, $2)
            ORDER BY candle_begin_time, inst_id
            "#,
        )
        .bind(earliest_time)
        .bind(i32::try_from(self.minute).map_err(|error| YuError::new(&error.to_string()))?)
        .fetch_all(&self.pg_pool)
        .await?;

        let columns = build_kline_columns(&rows, false)?;
        DataFrame::new(columns).map_err(|error| YuError::new(&error.to_string()))
    }
}

/// 从 PostgreSQL 滚动视图读取 Binance 永续合约（Swap）小时级 K 线及资金费率数据。
pub struct SwapHourlyDataFeed {
    /// 滚动窗口末分钟索引（默认 59，对应整点 window_end 以匹配资金费率结算时间）。
    minute: usize,
    /// PostgreSQL 连接池。
    pg_pool: PgPool,
    /// 回溯保留窗口长度（毫秒）。
    bt_retention_ms: u64,
}

impl SwapHourlyDataFeed {
    /// 创建默认整点对齐（`minute_index = 59`）的 Swap 小时数据源。
    ///
    /// # 参数与中间值
    /// - `pg_pool`: PostgreSQL 连接池。
    /// - `hours`: 从当前时刻向前读取的小时数。
    /// - `bt_retention_ms`: `hours` 转换后的毫秒保留时长。
    pub fn new(pg_pool: PgPool, hours: u64) -> Self {
        let bt_retention_ms = hours.saturating_mul(3_600_000); // 小时回溯窗口转换为毫秒。
        SwapHourlyDataFeed {
            minute: DEFAULT_SWAP_HOURLY_MINUTE_INDEX,
            pg_pool,
            bt_retention_ms,
        }
    }

    /// 覆盖滚动窗口末分钟索引（`0..=59`），用于非整点对齐测试或偏移采样。
    ///
    /// # 参数与中间值
    /// - `minute`: 目标分钟索引（`0..=59`）。
    pub fn with_minute(mut self, minute: usize) -> Self {
        self.minute = minute;
        self
    }
}

#[async_trait]
impl BatchDataFeedTrait for SwapHourlyDataFeed {
    fn export_columns(&self) -> Result<Vec<String>, YuError> {
        let mut columns = kline_export_columns(); // 20 个公共 K 线导出列名列表。
        columns.push("funding_rate".to_string());
        Ok(columns)
    }

    /// 从 `binance_swap_kline_rolling(60, ...)` 读取最近 `bt_retention_ms` 内的指定分钟索引行情及 `funding_rate`。
    ///
    /// # 参数与中间值
    /// - `earliest_time`: 根据 `bt_retention_ms` 计算出的查询起始 UTC 时间。
    /// - `minute_index`: 转换为 SQL `INT4` 的分钟索引绑定参数。
    /// - `rows`: 从 `binance_swap_kline_rolling(60, ...)` 查出的原始数据库行列表。
    /// - `columns`: 在单次遍历中组装好的 15 列 Polars 列向量（含 `funding_rate`）。
    async fn get_all_data(&self) -> Result<DataFrame, YuError> {
        // 校验分钟索引合法性并计算查询起始时间参数。
        if self.minute > 59 {
            return Err(YuError::new("minute index must be between 0 and 59"));
        }
        let earliest_time = compute_earliest_time(self.bt_retention_ms)?; // 查询起始 UTC 时间。
        let minute_index = i32::try_from(self.minute).map_err(|error| YuError::new(&error.to_string()))?; // SQL 分钟索引参数。

        // 从 swap 滚动表函数按起始时间与分钟索引查询 60 分钟聚合行情与关联的 funding_rate。
        let rows = sqlx::query(
            r#"
            SELECT
                id,
                inst_id,
                candle_begin_time,
                window_end,
                open,
                high,
                low,
                close,
                volume,
                quote_volume,
                number_of_trades,
                taker_buy_base_asset_volume,
                taker_buy_quote_asset_volume,
                close_time,
                funding_rate
            FROM binance_swap_kline_rolling(60, $1, $2)
            ORDER BY candle_begin_time, inst_id
            "#,
        )
        .bind(earliest_time)
        .bind(minute_index)
        .fetch_all(&self.pg_pool)
        .await?;

        // 在单次行遍历中组装 15 个列向量并构建 DataFrame。
        let columns = build_kline_columns(&rows, true)?; // 含 funding_rate 的全部列向量。
        DataFrame::new(columns).map_err(|error| YuError::new(&error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 测试目的：验证分钟索引超出小时范围时会立即返回错误。
    // 准备数据/过程：使用不建立真实连接的 PostgreSQL 连接池，并设置 minute 为 60 调用数据读取方法。
    // 预期结果：返回包含分钟索引范围信息的 YuError，且无需访问数据库。
    #[tokio::test]
    async fn get_all_data_rejects_minute_index_out_of_range() {
        let pg_pool = sqlx_postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:password@localhost/database")
            .expect("lazy PostgreSQL pool should be created");
        let data_feed = SpotHourlyDataFeed {
            minute: 60,
            pg_pool,
            bt_retention_ms: 3_600_000, // 1 hour in milliseconds
        };

        let error = data_feed.get_all_data().await.unwrap_err();

        assert!(matches!(error, YuError::CustomError(message) if message == "minute index must be between 0 and 59"));
    }

    // 测试目的：验证 SwapHourlyDataFeed 默认整点对齐且导出列包含末尾的 funding_rate。
    // 准备的数据：创建不建立真实连接的惰性 PostgreSQL 连接池，并以 24 小时回溯窗口构造 SwapHourlyDataFeed。
    // 初始条件、过程与预期输出：调用 export_columns 后，minute 默认为 59、bt_retention_ms 为 24 小时毫秒数，且导出共 15 列、末列为 funding_rate。
    #[tokio::test]
    async fn swap_hourly_data_feed_defaults_to_whole_hour_and_exports_funding_rate() {
        let pg_pool = sqlx_postgres::PgPoolOptions::new() // 惰性 PostgreSQL 连接池。
            .connect_lazy("postgres://user:password@localhost/database")
            .expect("lazy PostgreSQL pool should be created");
        let data_feed = SwapHourlyDataFeed::new(pg_pool, 24); // 默认整点对齐的 Swap 小时数据源。

        let columns = data_feed.export_columns().expect("export_columns should succeed"); // 导出列名列表。

        assert_eq!(data_feed.minute, 59);
        assert_eq!(data_feed.bt_retention_ms, 24 * 3_600_000);
        assert_eq!(columns.len(), 15);
        assert_eq!(columns.last().map(String::as_str), Some("funding_rate"));
    }
}
