use crate::backtest::core::StatisticVaultTrait;
use crate::errors::YuError;
use async_trait::async_trait;
use polars::frame::DataFrame;
use polars::prelude::{CsvReadOptions, CsvWriter, IpcReader, IpcWriter, ParquetReader, ParquetWriter, SerReader, SerWriter};
use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatisticVaultFormat {
    Csv,
    Parquet,
    Arrow,
}

impl FileStatisticVaultFormat {
    /// 获取文件格式对应的扩展名（不含点号）。
    ///
    /// 输入范本：`FileStatisticVaultFormat::Parquet`
    /// 输出范本：`"parquet"`
    ///
    /// 主要流程：将枚举变体映射为固定小写扩展名字符串，用于拼接导出文件路径。
    /// 异常说明：无异常。
    pub fn extension(&self) -> &'static str {
        match self {
            FileStatisticVaultFormat::Csv => "csv",
            FileStatisticVaultFormat::Parquet => "parquet",
            FileStatisticVaultFormat::Arrow => "arrow",
        }
    }
}

///
/// FUTURE:
/// 1. 加入ttl的逻辑，因为有时候文件会很长。
///     - 业务没有完全想好，两种情况，第一种，改进的回测，不如调试一个参数，第二种，一群因子的回测。这两种逻辑其实是不同的。
///     - 不一定要整合在这里。可以在上一层加一个StatisticVaultFactory的逻辑。
///
#[derive(Debug, Clone)]
pub struct FileStatisticVault {
    format: FileStatisticVaultFormat,
    export_root_path: String,
    ignore_keys: Vec<String>,
}

#[bon::bon]
impl FileStatisticVault {
    /// 创建基于本地文件的统计存储实例，并确保根目录已就绪。
    ///
    /// 输入范本：
    /// ```ignore
    /// FileStatisticVault::builder()
    ///     .format(FileStatisticVaultFormat::Parquet)
    ///     .export_root_path("/tmp/backtest_stats")
    ///     .ignore_keys(vec!["debug_tmp".to_string()])
    ///     .build()
    /// ```
    /// 输出范本：`Ok(FileStatisticVault { ... })`
    ///
    /// 重要参数说明：
    /// - `format`：决定后续 `log`/`load` 的序列化格式与文件扩展名。
    /// - `export_root_path`：所有统计文件平铺存放在该目录下；若目录已存在则直接复用。
    /// - `ignore_keys`：精确匹配的忽略列表，默认为空；命中的 `key` 在 `log` 时跳过、`load` 时返回 `Ok(None)`。
    ///
    /// 主要流程与异常说明：
    /// 1. 校验 `export_root_path` 非空且非纯空白，否则返回 `YuError::ConfigError`。
    /// 2. 若路径已存在但不是目录（如普通文件），返回 `YuError::ConfigError`。
    /// 3. 调用 `std::fs::create_dir_all` 创建缺失目录，IO 失败时返回 `YuError::SystemIOError`。
    #[builder]
    pub fn new(
        format: FileStatisticVaultFormat,
        #[builder(into)] export_root_path: String,
        #[builder(default)] ignore_keys: Vec<String>,
    ) -> Result<Self, YuError> {
        if export_root_path.trim().is_empty() {
            return Err(YuError::ConfigError("export_root_path must not be empty".to_string()));
        }

        let root_path = Path::new(&export_root_path);
        if root_path.exists() && !root_path.is_dir() {
            return Err(YuError::ConfigError(format!(
                "export_root_path exists and is not a directory: {export_root_path}"
            )));
        }

        std::fs::create_dir_all(root_path)?;

        Ok(Self {
            format,
            export_root_path,
            ignore_keys,
        })
    }

    /// 用途：防御性编程/校验 — 校验统计 `key` 为合法的单层文件名。
    ///
    /// 输入范本：`"equity_curve"`
    /// 输出范本：`Ok(())`
    ///
    /// 重要参数说明：
    /// - `key`：不允许为空、不允许包含路径分隔符（`/`、`\`）或空字符 `\0`，且只能包含单一路径普通段（排除 `.`、`..` 等）。
    ///
    /// 主要流程与异常说明：先检查空值与非法字符，再校验 `Path::components` 仅包含一个 `Component::Normal`，不合法时返回 `YuError::CustomError`。
    fn validate_key(key: &str) -> Result<(), YuError> {
        if key.is_empty() {
            return Err(YuError::CustomError("statistic key must not be empty".to_string()));
        }

        if key.contains('/') || key.contains('\\') || key.contains('\0') {
            return Err(YuError::CustomError(format!(
                "statistic key must be a single file name without path separators: {key}"
            )));
        }

        let mut components = Path::new(key).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(_)), None) => Ok(()),
            _ => Err(YuError::CustomError(format!("statistic key must be a single normal file name: {key}"))),
        }
    }

    /// 用途：核心业务 — 判断 `key` 是否命中 `ignore_keys` 忽略列表。
    ///
    /// 输入范本：`key = "debug_tmp"`（当 `ignore_keys = ["debug_tmp"]`）
    /// 输出范本：`true`
    ///
    /// 主要流程：对 `ignore_keys` 做精确字符串相等匹配；无异常。
    fn is_ignored(&self, key: &str) -> bool {
        self.ignore_keys.iter().any(|k| k == key)
    }

    /// 用途：核心业务 — 校验 `key` 并拼接统计文件的完整路径。
    ///
    /// 输入范本：`key = "equity_curve"`（根目录 `"/tmp/stats"`，格式 `Parquet`）
    /// 输出范本：`Ok(PathBuf::from("/tmp/stats/equity_curve.parquet"))`
    ///
    /// 重要中间变量：`file_name` 为 `<key>.<ext>`，直接拼在 `export_root_path` 下，不创建子目录。
    /// 主要流程与异常说明：先调用 `validate_key` 校验，非法 `key` 透传 `YuError::CustomError`。
    fn build_file_path(&self, key: &str) -> Result<PathBuf, YuError> {
        Self::validate_key(key)?;
        let file_name = format!("{key}.{}", self.format.extension());
        Ok(Path::new(&self.export_root_path).join(file_name))
    }

    /// 用途：核心业务 — 将 `DataFrame` 以指定格式原子新建写入目标文件。
    ///
    /// 输入范本：`path = "/tmp/stats/demo.parquet"`, `format = FileStatisticVaultFormat::Parquet`, `df = &mut df`
    /// 输出范本：`Ok(())`
    ///
    /// 重要参数说明：
    /// - `path`：目标文件路径，文件已存在时不会覆盖，直接返回错误。
    /// - `format`：决定使用 `CsvWriter`、`ParquetWriter` 或 `IpcWriter`。
    ///
    /// 主要流程与异常说明：
    /// 1. 使用 `OpenOptions::new().write(true).create_new(true)` 原子创建文件；若已存在则返回带路径说明的 `YuError::SystemIOError(ErrorKind::AlreadyExists)`。
    /// 2. 按格式写入 `DataFrame`；若序列化或写入失败，先关闭文件句柄再尽力删除半成品文件，然后返回 `YuError::PolarsError`。
    fn write_dataframe(path: &Path, format: FileStatisticVaultFormat, df: &mut DataFrame) -> Result<(), YuError> {
        // 原子创建新文件，避免检查存在性与打开文件之间的竞态。
        let mut file = OpenOptions::new().write(true).create_new(true).open(path).map_err(|err| {
            if err.kind() == ErrorKind::AlreadyExists {
                std::io::Error::new(ErrorKind::AlreadyExists, format!("statistic file already exists: {}", path.display()))
            } else {
                err
            }
        })?;

        // 按格式序列化写入 DataFrame；CSV 固定写入表头，Arrow 使用 IPC 文件格式。
        let write_result = match format {
            FileStatisticVaultFormat::Csv => CsvWriter::new(&mut file).include_header(true).include_bom(true).finish(df),
            FileStatisticVaultFormat::Parquet => ParquetWriter::new(&mut file).finish(df).map(|_| ()),
            FileStatisticVaultFormat::Arrow => IpcWriter::new(&mut file).finish(df),
        };

        // 写入失败时先释放文件句柄，再清理半成品文件，避免污染目录并误触发下次重复报错。
        if let Err(err) = write_result {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(err.into());
        }

        Ok(())
    }

    /// 用途：核心业务 — 从目标文件按指定格式读取 `DataFrame`。
    ///
    /// 输入范本：`path = "/tmp/stats/demo.parquet"`, `format = FileStatisticVaultFormat::Parquet`
    /// 输出范本：`Ok(Some(df))`（文件不存在时为 `Ok(None)`）
    ///
    /// 主要流程与异常说明：
    /// 1. 打开目标文件；若返回 `ErrorKind::NotFound`，直接返回 `Ok(None)`，其他 IO 错误透传为 `YuError::SystemIOError`。
    /// 2. 按格式调用对应 Polars Reader 解析返回 `DataFrame`，解析错误透传为 `YuError::PolarsError`。
    fn read_dataframe(path: &Path, format: FileStatisticVaultFormat) -> Result<Option<DataFrame>, YuError> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };

        let df = match format {
            FileStatisticVaultFormat::Csv => CsvReadOptions::default()
                .with_has_header(true)
                .into_reader_with_file_handle(file)
                .finish()?,
            FileStatisticVaultFormat::Parquet => ParquetReader::new(file).finish()?,
            FileStatisticVaultFormat::Arrow => IpcReader::new(file).finish()?,
        };

        Ok(Some(df))
    }
}

#[async_trait]
impl StatisticVaultTrait for FileStatisticVault {
    ///
    /// 1. 保存的文件为 `<export_root_path>/<key>.<format>`，其中 `<format>` 为 `csv`、`parquet` 或 `arrow`。
    /// 2. 如果是ignore_keys中的key，则不保存。
    ///
    /// 输入范本：`key = "equity_curve"`, `df = &df`
    /// 输出范本：`Ok(())`
    ///
    /// 重要参数说明：
    /// - `key`：必须为单层合法文件名；命中 `ignore_keys` 时直接跳过且不做路径写入。
    ///
    /// 主要流程与异常说明：
    /// 1. 若命中 `ignore_keys`，直接返回 `Ok(())`。
    /// 2. 校验 `key` 并生成目标路径；非法 `key` 返回 `YuError::CustomError`。
    /// 3. 克隆 `DataFrame` 后交由 `tokio::task::spawn_blocking` 调用 `write_dataframe` 写盘；文件已存在返回 `YuError::SystemIOError`，任务执行或序列化失败返回对应错误。
    async fn log(&self, key: &str, df: &DataFrame) -> Result<(), YuError> {
        if self.is_ignored(key) {
            return Ok(());
        }

        let path = self.build_file_path(key)?;
        let format = self.format;
        let mut df_to_write = df.clone();

        tokio::task::spawn_blocking(move || Self::write_dataframe(&path, format, &mut df_to_write))
            .await
            .map_err(|err| YuError::CustomError(format!("spawn_blocking write statistic failed: {err}")))??;

        Ok(())
    }

    /// 从本地文件加载指定 `key` 对应的统计 `DataFrame`。
    ///
    /// 输入范本：`key = "equity_curve"`
    /// 输出范本：`Ok(Some(df))`（忽略或文件不存在时为 `Ok(None)`）
    ///
    /// 重要参数说明：
    /// - `key`：必须为单层合法文件名；命中 `ignore_keys` 时直接返回 `Ok(None)`，不触发读盘。
    ///
    /// 主要流程与异常说明：
    /// 1. 若命中 `ignore_keys`，直接返回 `Ok(None)`。
    /// 2. 校验 `key` 并生成目标路径；非法 `key` 返回 `YuError::CustomError`。
    /// 3. 交由 `tokio::task::spawn_blocking` 调用 `read_dataframe` 读取；文件不存在返回 `Ok(None)`，任务执行或解析失败返回对应错误。
    async fn load(&self, key: &str) -> Result<Option<DataFrame>, YuError> {
        if self.is_ignored(key) {
            return Ok(None);
        }

        let path = self.build_file_path(key)?;
        let format = self.format;

        tokio::task::spawn_blocking(move || Self::read_dataframe(&path, format))
            .await
            .map_err(|err| YuError::CustomError(format!("spawn_blocking read statistic failed: {err}")))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use polars::prelude::{NamedFrom, Series};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// 测试目的：验证 `FileStatisticVault` 使用 `Parquet` 格式执行 `log` 后再 `load` 的主流程读写一致性。
    /// 准备的数据：包含 `inst_id`（i64）和 `value`（f64）两列的 `DataFrame`，以及唯一的临时导出目录。
    /// 初始条件：临时目录尚未存在，通过 `FileStatisticVault::builder()` 自动创建并初始化存储实例。
    /// 过程：调用 `log("demo_stat", &df)` 写入文件，再调用 `load("demo_stat")` 读取并清理临时目录。
    /// 预期输出：`log` 返回 `Ok(())`，`load` 返回 `Ok(Some(loaded_df))` 且 `loaded_df == df`。
    #[tokio::test]
    async fn test_log_and_load_parquet_round_trip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time should be after epoch")
            .as_nanos();
        let root_dir = std::env::temp_dir().join(format!("s2c_file_statistic_vault_{}_{}", std::process::id(), nanos));

        let vault = FileStatisticVault::builder()
            .format(FileStatisticVaultFormat::Parquet)
            .export_root_path(root_dir.to_string_lossy().to_string())
            .build()
            .expect("vault creation should succeed");

        let df = DataFrame::new(vec![
            Series::new("inst_id".into(), &[1_i64, 2_i64]).into(),
            Series::new("value".into(), &[10.5_f64, 20.25_f64]).into(),
        ])
        .expect("dataframe creation should succeed");

        vault.log("demo_stat", &df).await.expect("log should succeed");
        let loaded = vault.load("demo_stat").await.expect("load should succeed");

        let _ = std::fs::remove_dir_all(&root_dir);

        assert_eq!(loaded, Some(df));
    }
}
