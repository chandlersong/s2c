// 回归测试目的：验证 `BatchCalculateReturn::calculate` 在本地最小化 Parquet 输入数据上的回测输出与 xbx 对齐基准结果完全一致。
// 准备的数据：全部位于 `yu/tests/batch_calculate_return_data/` 目录下：
//   - 输入仓位：`xbx_selection_positions_small.parquet`（72 小时 / 76 个币种 / 2,375 行）
//   - 输入行情：`xbx_selection_market_small.parquet`（73 小时 / 76 个币种 / 5,548 行，5 列）
//   - 输入合约：`xbx_selection_instruments_small.parquet`（76 行，4 列；缺失 PG 与 CSV 规则的 11 个币种置空走默认配置）
//   - 基准输出：`xbx_positions_backtest/` 下的 `account_history`、`account_positions`、`order_infos` 三张表
// 初始条件、过程与预期输出：纯本地读取且不写盘；完成轻量 `symbol -> inst_id` 对齐与当期有效行情过滤后，按与 `xbx_positions_backtest_example.rs` 相同的回测配置执行结算，并对三张基准表全量逐行逐列校验（整数/布尔/字符串/空值严格相等，浮点容差 <= 1e-9）。

use bon::Builder;
use polars::prelude::{BooleanChunked, DataFrame, NamedFrom, ParquetReader, SerReader, Series};
use rust_decimal::dec;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use yu::backtest::models::{BacktestConfig, QuantityRoundingMode};
use yu::backtest::results::amount::new_one_tick_amount_calculator;
use yu::backtest::results::models::{BacktestResult, OrderReason, new_static_leverage};
use yu::backtest::results::ratio::BatchCalculateReturn;
use yu::errors::YuError;
use yu::models::{BacktestInst, BacktestInstTrait};
use yue::models::{Decimal, HistoryInterval};

/// 浮点字段回归比对容差。
const FLOAT_TOLERANCE: f64 = 1e-9;
/// 测试数据根目录相对 `CARGO_MANIFEST_DIR` 的路径。
const FIXTURE_DIR_REL: &str = "tests/batch_calculate_return_data";
/// 标的主键列名。
const INST_ID_COL: &str = "inst_id";
/// 标的名称列名。
const SYMBOL_COL: &str = "symbol";

/// 回归测试专用的最小化合约规则结构体。
#[derive(Clone, Debug, Builder)]
struct FixtureInstrument {
    /// 合约唯一 ID。
    inst_id: u64,
    /// 合约交易对名称。
    symbol: String,
    /// 最小下单名义金额（USDT）。
    min_trade_size: Decimal,
    /// 最小下单数量步长。
    min_trade_quantity: Decimal,
}

impl BacktestInstTrait for FixtureInstrument {
    fn inst_id(&self) -> u64 {
        self.inst_id
    }

    fn symbol(&self) -> &str {
        &self.symbol
    }

    fn status(&self) -> &str {
        "TRADING"
    }

    fn base_asset(&self) -> &str {
        ""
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
        Decimal::ZERO
    }
}

/// 解析回归测试数据根目录的绝对路径，确保任意工作目录下均可运行。
///
/// # 拆分用途
/// - **核心业务**：统一管理测试夹具根目录路径拼接。
///
/// # 主要流程与异常处理
/// - 基于编译期 `CARGO_MANIFEST_DIR` 拼接 `FIXTURE_DIR_REL` 并返回 `PathBuf`，无异常分支。
///
/// # 关键影响说明
/// - 所有输入与基准 Parquet 文件路径均基于此目录解析。
///
/// # 输入/输出范本
/// ```text
/// 输入: ()
/// 输出: PathBuf("<workspace>/yu/tests/batch_calculate_return_data")
/// ```
fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE_DIR_REL)
}

/// 从指定路径全量读取 Parquet 文件为 `DataFrame`。
///
/// # 拆分用途
/// - **核心业务**：统一封装测试夹具与基准结果 Parquet 文件读取。
///
/// # 主要流程与异常处理
/// 1. 打开目标文件，IO 失败时返回 `YuError::SystemIOError`。
/// 2. 使用 `ParquetReader::new(file).finish()` 解析并返回 `DataFrame`。
///
/// # 关键影响说明
/// - 保持源 Parquet 文件的列名与数据类型不变。
///
/// # 输入/输出范本
/// ```text
/// 输入: path = Path::new(".../xbx_selection_market_small.parquet")
/// 输出: Ok(DataFrame { shape: (5548, 5), .. })
/// ```
fn load_parquet(path: &Path) -> Result<DataFrame, YuError> {
    let file = File::open(path)?;
    Ok(ParquetReader::new(file).finish()?)
}

/// 规范化交易对 symbol：去除首尾空白、移除 `-`/`/`/`_` 分隔符并转为 ASCII 大写。
///
/// # 拆分用途
/// - **核心业务**：确保仓位表与合约表的 symbol 匹配语义与 `xbx_positions_backtest_example.rs` 一致。
///
/// # 主要流程与异常处理
/// - 依次执行 `trim()`、过滤分隔符并执行 `to_ascii_uppercase()`，无异常分支。
///
/// # 关键影响说明
/// - 决定仓位表 `inst_id` 对齐是否命中正确的基准合约 ID。
///
/// # 输入/输出范本
/// ```text
/// 输入: raw = "ANT_SW0-USDT"
/// 输出: "ANTSW0USDT"
/// ```
fn normalize_symbol(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| !matches!(c, '-' | '/' | '_'))
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// 识别仓位表中使用的时间戳列名（兼容 `time_stamp` 与 `timestamp`）。
///
/// # 拆分用途
/// - **核心业务**：兼容两种常见仓位时间戳列名。
///
/// # 主要流程与异常处理
/// - 存在 `time_stamp` 列时返回 `"time_stamp"`，否则返回 `"timestamp"`，无异常分支。
///
/// # 关键影响说明
/// - 影响有效行情过滤时读取的时间戳列。
///
/// # 输入/输出范本
/// ```text
/// 输入: position_df (含 time_stamp 列)
/// 输出: "time_stamp"
/// ```
fn detect_position_timestamp_column(position_df: &DataFrame) -> &'static str {
    if position_df.get_column_index("time_stamp").is_some() {
        "time_stamp"
    } else {
        "timestamp"
    }
}

/// 从最小化合约夹具 Parquet 加载回测合约映射及双向量化 symbol 查找表。
///
/// # 拆分用途
/// - **核心业务**：替代示例中的 PostgreSQL + CSV 加载流程，还原精确的合约规则与 `inst_id` 映射。
///
/// # 主要流程与异常处理
/// 1. 读取 `inst_id`、`symbol`、可空 `min_trade_size` 与可空 `min_trade_quantity` 列。
/// 2. 逐行填充 `normalized_symbol_to_id` 与 `symbol_map`；两规则列均非空时解析 `Decimal` 并写入 `instruments`，均为空时留空走 `BacktestConfig` 默认值。
/// - 异常：列缺失、类型错误、空值、仅一列规则为空或 `Decimal` 解析失败时返回 `YuError::DataError`。
///
/// # 关键影响说明
/// - 保留“缺失合约不入表”的语义，确保回退到 `BacktestConfig` 默认参数的行为与主链路一致。
///
/// # 输入/输出范本
/// ```text
/// 输入: path = Path::new(".../xbx_selection_instruments_small.parquet")
/// 输出: Ok((instruments[65], normalized_symbol_to_id[76], symbol_map[76]))
/// ```
fn load_fixture_instruments(path: &Path) -> Result<(HashMap<u64, BacktestInst>, HashMap<String, i64>, HashMap<i64, String>), YuError> {
    // 1. 读取合约夹具 Parquet 并提取 4 列视图。
    let df = load_parquet(path)?;
    let inst_ids = df.column(INST_ID_COL)?.i64().map_err(|err| YuError::DataError(err.to_string()))?;
    let symbols = df.column(SYMBOL_COL)?.str().map_err(|err| YuError::DataError(err.to_string()))?;
    let min_sizes = df.column("min_trade_size")?.str().map_err(|err| YuError::DataError(err.to_string()))?;
    let min_qtys = df
        .column("min_trade_quantity")?
        .str()
        .map_err(|err| YuError::DataError(err.to_string()))?;

    // 2. 逐行构造 symbol 映射，并仅在两个规则字段都非空时写入 instruments 表。
    let mut instruments: HashMap<u64, BacktestInst> = HashMap::new();
    let mut normalized_symbol_to_id: HashMap<String, i64> = HashMap::with_capacity(df.height());
    let mut symbol_map: HashMap<i64, String> = HashMap::with_capacity(df.height());
    for row in 0..df.height() {
        let inst_id_i64 = inst_ids
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("null inst_id in instruments fixture at row {row}")))?;
        let inst_id_u64 = u64::try_from(inst_id_i64).map_err(|_| YuError::DataError(format!("negative inst_id {inst_id_i64} at row {row}")))?;
        let symbol = symbols
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("null symbol in instruments fixture at row {row}")))?;
        normalized_symbol_to_id.insert(normalize_symbol(symbol), inst_id_i64);
        symbol_map.insert(inst_id_i64, symbol.to_string());

        match (min_sizes.get(row), min_qtys.get(row)) {
            (Some(size_str), Some(qty_str)) => {
                let min_trade_size = Decimal::from_str_exact(size_str)
                    .map_err(|err| YuError::DataError(format!("invalid min_trade_size '{size_str}' at row {row}: {err}")))?;
                let min_trade_quantity = Decimal::from_str_exact(qty_str)
                    .map_err(|err| YuError::DataError(format!("invalid min_trade_quantity '{qty_str}' at row {row}: {err}")))?;
                let inst = FixtureInstrument::builder()
                    .inst_id(inst_id_u64)
                    .symbol(symbol.to_string())
                    .min_trade_size(min_trade_size)
                    .min_trade_quantity(min_trade_quantity)
                    .build();
                instruments.insert(inst_id_u64, Box::new(inst) as BacktestInst);
            }
            (None, None) => {}
            (size_opt, qty_opt) => {
                return Err(YuError::DataError(format!(
                    "inconsistent nullable instrument rules at row {row}: min_trade_size={size_opt:?}, min_trade_quantity={qty_opt:?}"
                )));
            }
        }
    }

    Ok((instruments, normalized_symbol_to_id, symbol_map))
}

/// 按规范化 `symbol` 将仓位表中的 `inst_id` 对齐为基准合约 ID。
///
/// # 拆分用途
/// - **防御性编程/校验**：仓位夹具文件保留原始 `inst_id`，需按 `symbol` 映射为与行情及基准一致的 `inst_id`。
///
/// # 主要流程与异常处理
/// 1. 逐行读取 `symbol` 并经 `normalize_symbol` 在 `normalized_symbol_to_id` 中查表。
/// 2. 任意行缺失 `symbol`、含空值或未命中映射时返回 `YuError::DataError`；否则原地替换 `inst_id` 列。
///
/// # 关键影响说明
/// - 对齐失败会直接阻断 `BatchCalculateReturn` 的 `(timestamp, inst_id)` 行情连接。
///
/// # 输入/输出范本
/// ```text
/// 输入: position_df (symbol="FTMUSDT", inst_id=187491128216332480), normalized_symbol_to_id={"FTMUSDT" => 648183155047727257}
/// 输出: Ok(DataFrame(inst_id 列已替换为 648183155047727257))
/// ```
fn align_position_inst_ids(mut position_df: DataFrame, normalized_symbol_to_id: &HashMap<String, i64>) -> Result<DataFrame, YuError> {
    let symbols = position_df.column(SYMBOL_COL)?.str().map_err(|err| YuError::DataError(err.to_string()))?;
    let mut aligned_inst_ids = Vec::with_capacity(position_df.height());
    for row in 0..position_df.height() {
        let sym = symbols
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("null symbol in position data at row {row}")))?;
        let normalized = normalize_symbol(sym);
        let &target_id = normalized_symbol_to_id
            .get(&normalized)
            .ok_or_else(|| YuError::DataError(format!("position symbol '{sym}' not found in instruments fixture")))?;
        aligned_inst_ids.push(target_id);
    }
    position_df
        .with_column(Series::new(INST_ID_COL.into(), aligned_inst_ids))
        .map_err(|err| YuError::DataError(err.to_string()))?;
    Ok(position_df)
}

/// 按当期有效行情 `(window_end, inst_id)` 过滤仓位表，剔除无有效正收盘价的残余仓位行。
///
/// # 拆分用途
/// - **Corner case/错误流程**：与 `xbx_positions_backtest_example.rs` 保持一致，避免无有效行情的仓位行触发 `BatchCalculateReturn` 校验错误。
///
/// # 主要流程与异常处理
/// 1. 遍历 `market_df` 收集三列非空且 `close.is_finite() && close > 0.0` 的 `(window_end, inst_id)` 键集合。
/// 2. 遍历 `position_df` 生成保留掩码；全部命中直接零拷贝返回，否则按掩码过滤。
/// - 异常：必要列缺失、类型非法或时间戳/标的含空值时返回 `YuError::DataError`。
///
/// # 关键影响说明
/// - 保证传入 `BatchCalculateReturn::calculate` 的仓位行与基准生成流程完全一致。
///
/// # 输入/输出范本
/// ```text
/// 输入: position_df (2375 rows), market_df (5548 rows)
/// 输出: Ok(DataFrame(仅保留存在有效正收盘价行情的仓位行))
/// ```
fn filter_positions_with_available_market(position_df: DataFrame, market_df: &DataFrame) -> Result<DataFrame, YuError> {
    if position_df.height() == 0 {
        return Ok(position_df);
    }

    // 1. 构建有效行情键集合 (window_end, inst_id)，仅收录 close 为有限正数的记录。
    let window_ends = market_df.column("window_end")?.i64().map_err(|err| YuError::DataError(err.to_string()))?;
    let market_inst_ids = market_df.column(INST_ID_COL)?.i64().map_err(|err| YuError::DataError(err.to_string()))?;
    let closes = market_df.column("close")?.f64().map_err(|err| YuError::DataError(err.to_string()))?;
    let mut available_keys: HashSet<(i64, i64)> = HashSet::with_capacity(market_df.height());
    for row in 0..market_df.height() {
        if let (Some(ts), Some(inst_id), Some(close)) = (window_ends.get(row), market_inst_ids.get(row), closes.get(row))
            && close.is_finite()
            && close > 0.0
        {
            available_keys.insert((ts, inst_id));
        }
    }

    // 2. 扫描仓位表生成保留掩码；全部命中时零拷贝返回，否则按掩码过滤。
    let ts_col_name = detect_position_timestamp_column(&position_df);
    let pos_ts = position_df
        .column(ts_col_name)?
        .i64()
        .map_err(|err| YuError::DataError(err.to_string()))?;
    let pos_inst_ids = position_df
        .column(INST_ID_COL)?
        .i64()
        .map_err(|err| YuError::DataError(err.to_string()))?;
    let mut keep = Vec::with_capacity(position_df.height());
    let mut dropped = false;
    for row in 0..position_df.height() {
        let ts = pos_ts
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("null {ts_col_name} in position data at row {row}")))?;
        let inst_id = pos_inst_ids
            .get(row)
            .ok_or_else(|| YuError::DataError(format!("null {INST_ID_COL} in position data at row {row}")))?;
        let valid = available_keys.contains(&(ts, inst_id));
        if !valid {
            dropped = true;
        }
        keep.push(valid);
    }

    if !dropped {
        return Ok(position_df);
    }
    let mask = BooleanChunked::from_iter(keep);
    Ok(position_df.filter(&mask)?)
}

/// 将 `Decimal` 转换为有限 `f64`，转换失败或非有限值时 panic 报告字段名。
///
/// # 拆分用途
/// - **防御性编程/校验**：统一基准表比对中的 `Decimal -> f64` 转换。
///
/// # 主要流程与异常处理
/// - 调用 `f64::try_from(value)` 并校验 `is_finite()`；异常直接触发断言失败。
///
/// # 关键影响说明
/// - 用于与基准 Parquet 中以 `Float64` 存储的数值列比对。
///
/// # 输入/输出范本
/// ```text
/// 输入: value = dec!(10000), field = "wallet_balance"
/// 输出: 10000.0
/// ```
fn decimal_to_f64(value: Decimal, field: &str) -> f64 {
    let float_val = f64::try_from(value).unwrap_or_else(|err| panic!("failed to convert '{field}' decimal '{value}' to f64: {err}"));
    assert!(float_val.is_finite(), "field '{field}' converted to non-finite f64 from '{value}'");
    float_val
}

/// 断言两个 `f64` 在 `FLOAT_TOLERANCE` 容差内相等，失败时打印表名、行号、列名与差值。
///
/// # 拆分用途
/// - **核心业务**：统一非空浮点列逐行断言格式。
///
/// # 主要流程与异常处理
/// - 校验双侧有限且 `|actual - expected| <= FLOAT_TOLERANCE`，不满足则 panic。
///
/// # 关键影响说明
/// - 统一回归误差上界 `1e-9`。
///
/// # 输入/输出范本
/// ```text
/// 输入: table = "account_history", row = 1, col = "wallet_balance", actual = 10000.0, expected = 10000.0
/// 输出: ()
/// ```
fn assert_f64_close(table: &str, row: usize, col: &str, actual: f64, expected: f64) {
    let diff = (actual - expected).abs();
    assert!(
        actual.is_finite() && expected.is_finite() && diff <= FLOAT_TOLERANCE,
        "[{table}] row {row} col '{col}' mismatch: actual={actual:?}, expected={expected:?}, diff={diff:e}, tol={FLOAT_TOLERANCE:e}"
    );
}

/// 断言两个可空 `f64` 的空值状态一致，非空时在 `FLOAT_TOLERANCE` 容差内相等。
///
/// # 拆分用途
/// - **核心业务**：统一可空浮点列（如 `margin_ratio`）逐行断言。
///
/// # 主要流程与异常处理
/// - 双方均为 `None` 通过；双方均为 `Some` 调用 `assert_f64_close`；空值不一致则 panic。
///
/// # 关键影响说明
/// - 防止空仓/持仓状态切换时 `margin_ratio` 空值行为回归。
///
/// # 输入/输出范本
/// ```text
/// 输入: table = "account_history", row = 0, col = "margin_ratio", actual = None, expected = None
/// 输出: ()
/// ```
fn assert_opt_f64_close(table: &str, row: usize, col: &str, actual: Option<f64>, expected: Option<f64>) {
    match (actual, expected) {
        (None, None) => {}
        (Some(a), Some(e)) => assert_f64_close(table, row, col, a, e),
        (a, e) => panic!("[{table}] row {row} col '{col}' nullability mismatch: actual={a:?}, expected={e:?}"),
    }
}

/// 将 `OrderReason` 枚举映射为与基准 Parquet 一致的小写蛇形字符串。
///
/// # 拆分用途
/// - **核心业务**：对齐订单原因字段序列化格式。
///
/// # 主要流程与异常处理
/// - `ReBalance -> "rebalance"`，`PositionChange -> "position_change"`，无异常分支。
///
/// # 关键影响说明
/// - 参与 `order_infos` 表字符串精确比对。
///
/// # 输入/输出范本
/// ```text
/// 输入: reason = &OrderReason::ReBalance
/// 输出: "rebalance"
/// ```
fn order_reason_as_str(reason: &OrderReason) -> &'static str {
    match reason {
        OrderReason::ReBalance => "rebalance",
        OrderReason::PositionChange => "position_change",
    }
}

/// 断言基准 `DataFrame` 的列名与顺序完全匹配预期。
///
/// # 拆分用途
/// - **防御性编程/校验**：在逐行比对前先校验 schema 列顺序。
///
/// # 主要流程与异常处理
/// - 提取列名切片并与 `expected_cols` 做严格相等断言。
///
/// # 关键影响说明
/// - 及早暴露基准 Parquet 列名或顺序漂移。
///
/// # 输入/输出范本
/// ```text
/// 输入: table = "account_history", df = &expected_df, expected_cols = &["timestamp", ...]
/// 输出: ()
/// ```
fn assert_columns(table: &str, df: &DataFrame, expected_cols: &[&str]) {
    let actual_cols: Vec<&str> = df.get_column_names().iter().map(|name| name.as_str()).collect();
    assert_eq!(actual_cols, expected_cols, "[{table}] schema columns mismatch");
}

/// 逐行逐列校验 `account_history` 基准表（11 列）。
///
/// # 拆分用途
/// - **核心业务**：验证每个 tick 的资金曲线、费用、保证金率、杠杆与爆仓标记未发生回归。
///
/// # 主要流程与异常处理
/// 1. 校验 11 个列名顺序与快照行数完全一致。
/// 2. 提取基准表各列视图，逐行比对 `timestamp`、`is_liquidated` 精确值及 9 个数值列（容差 `1e-9`）。
///
/// # 关键影响说明
/// - 覆盖 `wallet_balance`、`margin_balance`、`realized_pnl`、`funding_fee`、`unrealized_pnl`、`commission`、`margin_ratio`、`trade_value`、`leverage`。
///
/// # 输入/输出范本
/// ```text
/// 输入: result = &backtest_result, expected_df = &account_history_df (73x11)
/// 输出: ()
/// ```
fn assert_account_history_matches(result: &BacktestResult, expected_df: &DataFrame) {
    // 1. 校验列名顺序与总行数。
    const TABLE: &str = "account_history";
    assert_columns(
        TABLE,
        expected_df,
        &[
            "timestamp",
            "wallet_balance",
            "margin_balance",
            "realized_pnl",
            "funding_fee",
            "unrealized_pnl",
            "commission",
            "margin_ratio",
            "trade_value",
            "leverage",
            "is_liquidated",
        ],
    );
    assert_eq!(result.account_history.len(), expected_df.height(), "[{TABLE}] row count mismatch");

    // 2. 提取全部 11 列强类型视图并逐行比对。
    let timestamps = expected_df.column("timestamp").unwrap().i64().unwrap();
    let wallet_balances = expected_df.column("wallet_balance").unwrap().f64().unwrap();
    let margin_balances = expected_df.column("margin_balance").unwrap().f64().unwrap();
    let realized_pnls = expected_df.column("realized_pnl").unwrap().f64().unwrap();
    let funding_fees = expected_df.column("funding_fee").unwrap().f64().unwrap();
    let unrealized_pnls = expected_df.column("unrealized_pnl").unwrap().f64().unwrap();
    let commissions = expected_df.column("commission").unwrap().f64().unwrap();
    let margin_ratios = expected_df.column("margin_ratio").unwrap().f64().unwrap();
    let trade_values = expected_df.column("trade_value").unwrap().f64().unwrap();
    let leverages = expected_df.column("leverage").unwrap().f64().unwrap();
    let is_liquidated_flags = expected_df.column("is_liquidated").unwrap().bool().unwrap();

    for (row, snap) in result.account_history.iter().enumerate() {
        let actual_ts = i64::try_from(snap.timestamp).expect("timestamp fits in i64");
        assert_eq!(Some(actual_ts), timestamps.get(row), "[{TABLE}] row {row} col 'timestamp' mismatch");
        assert_f64_close(
            TABLE,
            row,
            "wallet_balance",
            decimal_to_f64(snap.wallet_balance, "wallet_balance"),
            wallet_balances.get(row).unwrap(),
        );
        assert_f64_close(
            TABLE,
            row,
            "margin_balance",
            decimal_to_f64(snap.margin_balance, "margin_balance"),
            margin_balances.get(row).unwrap(),
        );
        assert_f64_close(
            TABLE,
            row,
            "realized_pnl",
            decimal_to_f64(snap.realized_pnl, "realized_pnl"),
            realized_pnls.get(row).unwrap(),
        );
        assert_f64_close(
            TABLE,
            row,
            "funding_fee",
            decimal_to_f64(snap.funding_fee, "funding_fee"),
            funding_fees.get(row).unwrap(),
        );
        assert_f64_close(
            TABLE,
            row,
            "unrealized_pnl",
            decimal_to_f64(snap.unrealized_pnl, "unrealized_pnl"),
            unrealized_pnls.get(row).unwrap(),
        );
        assert_f64_close(
            TABLE,
            row,
            "commission",
            decimal_to_f64(snap.commission, "commission"),
            commissions.get(row).unwrap(),
        );
        assert_opt_f64_close(
            TABLE,
            row,
            "margin_ratio",
            snap.margin_ratio.map(|v| decimal_to_f64(v, "margin_ratio")),
            margin_ratios.get(row),
        );
        assert_f64_close(
            TABLE,
            row,
            "trade_value",
            decimal_to_f64(snap.trade_value, "trade_value"),
            trade_values.get(row).unwrap(),
        );
        assert_f64_close(
            TABLE,
            row,
            "leverage",
            decimal_to_f64(snap.leverage, "leverage"),
            leverages.get(row).unwrap(),
        );
        assert_eq!(
            Some(snap.is_liquidated),
            is_liquidated_flags.get(row),
            "[{TABLE}] row {row} col 'is_liquidated' mismatch"
        );
    }
}

/// 逐行逐列校验 `account_positions` 基准表（5 列）。
///
/// # 拆分用途
/// - **核心业务**：验证每个 tick 的活跃持仓标的、数量与加权入场均价未发生回归。
///
/// # 主要流程与异常处理
/// 1. 校验 5 个列名顺序；将每个快照内持仓按 `inst_id` 升序展开后校验总行数。
/// 2. 逐行比对 `timestamp`、`inst_id`、`symbol` 精确值，以及 `position`、`entry_price`（容差 `1e-9`）。
///
/// # 关键影响说明
/// - 同快照内按 `inst_id` 升序展开，与 `xbx_positions_backtest_example.rs` 导出顺序一致，消除 `HashMap` 顺序随机性。
///
/// # 输入/输出范本
/// ```text
/// 输入: result = &backtest_result, expected_df = &account_positions_df (2366x5), symbol_map = &symbol_map
/// 输出: ()
/// ```
fn assert_account_positions_matches(result: &BacktestResult, expected_df: &DataFrame, symbol_map: &HashMap<i64, String>) {
    // 1. 校验列名顺序并按 (snap 顺序, inst_id 升序) 展开全部活跃持仓。
    const TABLE: &str = "account_positions";
    assert_columns(TABLE, expected_df, &["timestamp", INST_ID_COL, SYMBOL_COL, "position", "entry_price"]);
    let mut actual_rows = Vec::with_capacity(expected_df.height());
    for snap in &result.account_history {
        let ts = i64::try_from(snap.timestamp).expect("timestamp fits in i64");
        let mut sorted: Vec<_> = snap.positions.iter().collect();
        sorted.sort_by_key(|(inst_id, _)| **inst_id);
        for (&inst_id, pos) in sorted {
            let id_i64 = i64::try_from(inst_id).expect("inst_id fits in i64");
            let sym = symbol_map.get(&id_i64).map(String::as_str);
            actual_rows.push((ts, id_i64, sym, pos.position, pos.entry_price));
        }
    }
    assert_eq!(actual_rows.len(), expected_df.height(), "[{TABLE}] row count mismatch");

    // 2. 提取基准表 5 列视图并逐行比对。
    let timestamps = expected_df.column("timestamp").unwrap().i64().unwrap();
    let inst_ids = expected_df.column(INST_ID_COL).unwrap().i64().unwrap();
    let symbols = expected_df.column(SYMBOL_COL).unwrap().str().unwrap();
    let positions = expected_df.column("position").unwrap().f64().unwrap();
    let entry_prices = expected_df.column("entry_price").unwrap().f64().unwrap();

    for (row, (ts, inst_id, sym, pos, entry_price)) in actual_rows.into_iter().enumerate() {
        assert_eq!(Some(ts), timestamps.get(row), "[{TABLE}] row {row} col 'timestamp' mismatch");
        assert_eq!(Some(inst_id), inst_ids.get(row), "[{TABLE}] row {row} col 'inst_id' mismatch");
        assert_eq!(sym, symbols.get(row), "[{TABLE}] row {row} col 'symbol' mismatch");
        assert_f64_close(TABLE, row, "position", decimal_to_f64(pos, "position"), positions.get(row).unwrap());
        assert_f64_close(
            TABLE,
            row,
            "entry_price",
            decimal_to_f64(entry_price, "entry_price"),
            entry_prices.get(row).unwrap(),
        );
    }
}

/// 逐行逐列校验 `order_infos` 基准表（6 列）。
///
/// # 拆分用途
/// - **核心业务**：验证全部成交订单的标的、数量、已实现盈亏、成交价与原因未发生回归。
///
/// # 主要流程与异常处理
/// 1. 校验 6 个列名顺序与总订单数。
/// 2. 逐行比对 `inst_id`、`symbol`、`order_reason` 精确值，以及 `order_amount`、`realized_pnl`、`entry_price`（容差 `1e-9`）。
///
/// # 关键影响说明
/// - 保持原订单生成顺序比对，能同时捕获下单顺序变化与数量/价格精度偏差。
///
/// # 输入/输出范本
/// ```text
/// 输入: result = &backtest_result, expected_df = &order_infos_df (1097x6), symbol_map = &symbol_map
/// 输出: ()
/// ```
fn assert_order_infos_matches(result: &BacktestResult, expected_df: &DataFrame, symbol_map: &HashMap<i64, String>) {
    // 1. 校验列名顺序与总订单数。
    const TABLE: &str = "order_infos";
    assert_columns(
        TABLE,
        expected_df,
        &[INST_ID_COL, SYMBOL_COL, "order_amount", "realized_pnl", "entry_price", "order_reason"],
    );
    assert_eq!(result.order_infos.len(), expected_df.height(), "[{TABLE}] row count mismatch");

    // 2. 提取基准表 6 列视图并逐行比对。
    let inst_ids = expected_df.column(INST_ID_COL).unwrap().i64().unwrap();
    let symbols = expected_df.column(SYMBOL_COL).unwrap().str().unwrap();
    let order_amounts = expected_df.column("order_amount").unwrap().f64().unwrap();
    let realized_pnls = expected_df.column("realized_pnl").unwrap().f64().unwrap();
    let entry_prices = expected_df.column("entry_price").unwrap().f64().unwrap();
    let order_reasons = expected_df.column("order_reason").unwrap().str().unwrap();

    for (row, order) in result.order_infos.iter().enumerate() {
        let id_i64 = i64::try_from(order.inst_id).expect("inst_id fits in i64");
        let sym = symbol_map.get(&id_i64).map(String::as_str);
        assert_eq!(Some(id_i64), inst_ids.get(row), "[{TABLE}] row {row} col 'inst_id' mismatch");
        assert_eq!(sym, symbols.get(row), "[{TABLE}] row {row} col 'symbol' mismatch");
        assert_f64_close(
            TABLE,
            row,
            "order_amount",
            decimal_to_f64(order.order_amount, "order_amount"),
            order_amounts.get(row).unwrap(),
        );
        assert_f64_close(
            TABLE,
            row,
            "realized_pnl",
            decimal_to_f64(order.realized_pnl, "realized_pnl"),
            realized_pnls.get(row).unwrap(),
        );
        assert_f64_close(
            TABLE,
            row,
            "entry_price",
            decimal_to_f64(order.entry_price, "entry_price"),
            entry_prices.get(row).unwrap(),
        );
        assert_eq!(
            Some(order_reason_as_str(&order.order_reason)),
            order_reasons.get(row),
            "[{TABLE}] row {row} col 'order_reason' mismatch"
        );
    }
}

// 测试目的：验证 `BatchCalculateReturn::calculate` 使用最小化本地 Parquet 夹具计算所得的结果与 xbx 对齐基准三张表全量一致。
// 准备的数据：读取 `yu/tests/batch_calculate_return_data/` 下的最小化仓位（2,375 行）、行情（5,548 行）、合约（76 行，65 显式 + 11 默认兜底）以及 `xbx_positions_backtest/` 下三张基准输出表。
// 初始条件、过程与预期输出：初始资金 10000、1 倍静态杠杆、手续费率 0.0006、维持保证金率 0.01、默认最小下单额 5、默认最小下单量 0.001、清仓单受最小名义额过滤、目标向零截断、1 小时周期；对齐仓位 `inst_id` 并按当期有效行情过滤后执行回测，三张表行数、列名、非浮点字段与空值严格相等，浮点列误差 <= 1e-9。
#[test]
fn batch_calculate_return_matches_xbx_small_baseline() {
    // 1. 加载最小化本地输入 Parquet，并完成轻量的 symbol -> inst_id 对齐与有效行情过滤。
    let root = fixture_root();
    let baseline_dir = root.join("xbx_positions_backtest");
    let (instruments, normalized_symbol_to_id, symbol_map) =
        load_fixture_instruments(&root.join("xbx_selection_instruments_small.parquet")).expect("load instruments fixture");
    let market_df = load_parquet(&root.join("xbx_selection_market_small.parquet")).expect("load market fixture");
    let raw_position_df = load_parquet(&root.join("xbx_selection_positions_small.parquet")).expect("load position fixture");
    let aligned_position_df = align_position_inst_ids(raw_position_df, &normalized_symbol_to_id).expect("align position inst_ids");
    let position_df = filter_positions_with_available_market(aligned_position_df, &market_df).expect("filter positions with market");

    // 2. 按与 xbx_positions_backtest_example.rs 相同的配置构造 BatchCalculateReturn 并执行结算。
    let backtest_config = BacktestConfig::builder()
        .c_rate(dec!(0.0006))
        .min_margin_ratio(dec!(0.01))
        .default_min_trade_size(dec!(5))
        .default_min_trade_quantity(dec!(0.001))
        .filter_close_orders_by_min_notional(true)
        .quantity_rounding_mode(QuantityRoundingMode::TargetTruncateToZero)
        .build();
    let amount_calculator = new_one_tick_amount_calculator(backtest_config);
    let leverage_calculator = new_static_leverage(Decimal::ONE);
    let return_calculator = BatchCalculateReturn::new(HistoryInterval::OneHour, instruments, amount_calculator, leverage_calculator);
    let result = return_calculator
        .calculate(Decimal::from(10_000), &position_df, &market_df)
        .expect("calculate backtest return");

    // 3. 读取三张基准 Parquet 并全量逐行逐列比对。
    let expected_history = load_parquet(&baseline_dir.join("xbx_selection_positions_account_history.parquet")).expect("load baseline history");
    let expected_positions = load_parquet(&baseline_dir.join("xbx_selection_positions_account_positions.parquet")).expect("load baseline positions");
    let expected_orders = load_parquet(&baseline_dir.join("xbx_selection_positions_order_infos.parquet")).expect("load baseline orders");
    assert_account_history_matches(&result, &expected_history);
    assert_account_positions_matches(&result, &expected_positions, &symbol_map);
    assert_order_infos_matches(&result, &expected_orders, &symbol_map);
}
