DROP VIEW IF EXISTS binance_spot_kline_rolling_1h;
DROP VIEW IF EXISTS binance_spot_kline_rolling_5m;
DROP VIEW IF EXISTS binance_spot_kline_rolling_15m;
DROP VIEW IF EXISTS binance_swap_kline_rolling_5m;
DROP VIEW IF EXISTS binance_swap_kline_rolling_15m;
DROP VIEW IF EXISTS binance_swap_kline_rolling_1h;

CREATE INDEX IF NOT EXISTS idx_binance_swap_funding_rate_inst_time_id
ON binance_swap_funding_rate_history (inst_id, funding_time, id DESC)
INCLUDE (funding_rate);

CREATE OR REPLACE FUNCTION binance_spot_kline_rolling(
    p_bucket_minutes INTEGER,
    p_start TIMESTAMPTZ,
    p_minute_index INTEGER,
    p_end TIMESTAMPTZ DEFAULT NULL
)
RETURNS TABLE (
    id BIGINT,
    inst_id BIGINT,
    candle_begin_time TIMESTAMPTZ,
    window_end TIMESTAMPTZ,
    open DOUBLE PRECISION,
    high DOUBLE PRECISION,
    low DOUBLE PRECISION,
    close DOUBLE PRECISION,
    volume DOUBLE PRECISION,
    quote_volume DOUBLE PRECISION,
    number_of_trades BIGINT,
    taker_buy_base_asset_volume DOUBLE PRECISION,
    taker_buy_quote_asset_volume DOUBLE PRECISION,
    close_time BIGINT
)
LANGUAGE sql
STABLE
AS $$
WITH bucketed AS (
    SELECT
        last(k.id, k.candle_begin_time) AS id,
        k.inst_id,
        time_bucket(
            make_interval(mins => p_bucket_minutes),
            k.candle_begin_time,
            TIMESTAMPTZ '2000-01-01 00:00:00+00' + make_interval(mins => (p_minute_index + 1) % p_bucket_minutes)
        ) AS bucket_start,
        first(k.open, k.candle_begin_time) AS open,
        MAX(k.high) AS high,
        MIN(k.low) AS low,
        last(k.close, k.candle_begin_time) AS close,
        SUM(k.volume) AS volume,
        SUM(k.quote_volume) AS quote_volume,
        SUM(k.number_of_trades)::BIGINT AS number_of_trades,
        SUM(k.taker_buy_base_asset_volume) AS taker_buy_base_asset_volume,
        SUM(k.taker_buy_quote_asset_volume) AS taker_buy_quote_asset_volume,
        MAX(k.close_time) AS close_time
    FROM binance_spot_kline_history k
    WHERE k.candle_begin_time > p_start
      AND k.candle_begin_time < COALESCE(p_end + make_interval(mins => p_bucket_minutes), TIMESTAMPTZ 'infinity')
    GROUP BY
        k.inst_id,
        time_bucket(
            make_interval(mins => p_bucket_minutes),
            k.candle_begin_time,
            TIMESTAMPTZ '2000-01-01 00:00:00+00' + make_interval(mins => (p_minute_index + 1) % p_bucket_minutes)
        )
    HAVING COUNT(*) = p_bucket_minutes
)
SELECT
    b.id,
    b.inst_id,
    b.bucket_start AS candle_begin_time,
    b.bucket_start + make_interval(mins => p_bucket_minutes) AS window_end,
    b.open,
    b.high,
    b.low,
    b.close,
    b.volume,
    b.quote_volume,
    b.number_of_trades,
    b.taker_buy_base_asset_volume,
    b.taker_buy_quote_asset_volume,
    b.close_time
FROM bucketed b
WHERE b.bucket_start > p_start
  AND b.bucket_start < COALESCE(p_end, TIMESTAMPTZ 'infinity');
$$;

CREATE OR REPLACE FUNCTION binance_swap_kline_rolling(
    p_bucket_minutes INTEGER,
    p_start TIMESTAMPTZ,
    p_minute_index INTEGER,
    p_end TIMESTAMPTZ DEFAULT NULL
)
RETURNS TABLE (
    id BIGINT,
    inst_id BIGINT,
    candle_begin_time TIMESTAMPTZ,
    window_end TIMESTAMPTZ,
    open DOUBLE PRECISION,
    high DOUBLE PRECISION,
    low DOUBLE PRECISION,
    close DOUBLE PRECISION,
    volume DOUBLE PRECISION,
    quote_volume DOUBLE PRECISION,
    number_of_trades BIGINT,
    taker_buy_base_asset_volume DOUBLE PRECISION,
    taker_buy_quote_asset_volume DOUBLE PRECISION,
    close_time BIGINT,
    funding_rate DOUBLE PRECISION
)
LANGUAGE sql
STABLE
AS $$
WITH bucketed AS (
    SELECT
        last(k.id, k.candle_begin_time) AS id,
        k.inst_id,
        time_bucket(
            make_interval(mins => p_bucket_minutes),
            k.candle_begin_time,
            TIMESTAMPTZ '2000-01-01 00:00:00+00' + make_interval(mins => (p_minute_index + 1) % p_bucket_minutes)
        ) AS bucket_start,
        first(k.open, k.candle_begin_time) AS open,
        MAX(k.high) AS high,
        MIN(k.low) AS low,
        last(k.close, k.candle_begin_time) AS close,
        SUM(k.volume) AS volume,
        SUM(k.quote_volume) AS quote_volume,
        SUM(k.number_of_trades)::BIGINT AS number_of_trades,
        SUM(k.taker_buy_base_asset_volume) AS taker_buy_base_asset_volume,
        SUM(k.taker_buy_quote_asset_volume) AS taker_buy_quote_asset_volume,
        MAX(k.close_time) AS close_time
    FROM binance_swap_kline_history k
    WHERE k.candle_begin_time > p_start
      AND k.candle_begin_time < COALESCE(p_end + make_interval(mins => p_bucket_minutes), TIMESTAMPTZ 'infinity')
    GROUP BY
        k.inst_id,
        time_bucket(
            make_interval(mins => p_bucket_minutes),
            k.candle_begin_time,
            TIMESTAMPTZ '2000-01-01 00:00:00+00' + make_interval(mins => (p_minute_index + 1) % p_bucket_minutes)
        )
    HAVING COUNT(*) = p_bucket_minutes
),
latest_funding_rate AS (
    SELECT DISTINCT ON (inst_id, funding_time)
        inst_id,
        funding_time,
        funding_rate
    FROM binance_swap_funding_rate_history
    WHERE funding_time > p_start + make_interval(mins => p_bucket_minutes)
      AND funding_time < COALESCE(p_end + make_interval(mins => p_bucket_minutes), TIMESTAMPTZ 'infinity')
    ORDER BY inst_id, funding_time, id DESC
)
SELECT
    b.id,
    b.inst_id,
    b.bucket_start AS candle_begin_time,
    b.bucket_start + make_interval(mins => p_bucket_minutes) AS window_end,
    b.open,
    b.high,
    b.low,
    b.close,
    b.volume,
    b.quote_volume,
    b.number_of_trades,
    b.taker_buy_base_asset_volume,
    b.taker_buy_quote_asset_volume,
    b.close_time,
    f.funding_rate
FROM bucketed b
LEFT JOIN latest_funding_rate f
    ON f.inst_id = b.inst_id
    AND f.funding_time = b.bucket_start + make_interval(mins => p_bucket_minutes)
WHERE b.bucket_start > p_start
  AND b.bucket_start < COALESCE(p_end, TIMESTAMPTZ 'infinity');
$$;
