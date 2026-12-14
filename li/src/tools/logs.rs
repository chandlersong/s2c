use crate::errors::LiError;
use log::LevelFilter;
use std::collections::HashMap;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::Directive;
//PLAN: 以后加入一些分布式的log库

/// 将 log::LevelFilter 转换为 tracing_subscriber EnvFilter 可识别的级别字符串。
fn level_filter_to_str(level: LevelFilter) -> &'static str {
    match level {
        LevelFilter::Off => "off",
        LevelFilter::Error => "error",
        LevelFilter::Warn => "warn",
        LevelFilter::Info => "info",
        LevelFilter::Debug => "debug",
        LevelFilter::Trace => "trace",
    }
}

/// 根据默认级别和按模块配置的级别映射构造 tracing EnvFilter。
///
/// 新增变量说明：
/// - `default_filter`：解包后的默认日志级别（未指定时回退为 Debug）。
/// - `env_filter`：累积基础级别与各模块指令的过滤器实例。
/// - `directive_str`：单个模块级别指令文本（格式为 `<module>=<level>`）。
/// - `directive`：解析后的 tracing 过滤指令对象。
fn build_env_filter(default_level: Option<LevelFilter>, special_level: HashMap<String, LevelFilter>) -> Result<EnvFilter, LiError> {
    // 若调用方未提供默认级别，则沿用原逻辑回退为 Debug
    let default_filter = default_level.unwrap_or(LevelFilter::Debug);
    // 基于默认日志级别构造初始过滤器
    let mut env_filter = EnvFilter::new(level_filter_to_str(default_filter));

    // 遍历按模块指定的级别映射，逐条追加过滤指令
    for (module, level) in special_level {
        // 拼装模块级指令字符串，例如 "yu=info"
        let directive_str = format!("{module}={}", level_filter_to_str(level));
        // 解析模块过滤指令，格式非法时返回 LiError
        let directive = directive_str
            .parse::<Directive>()
            .map_err(|e| LiError::new(&format!("Invalid log filter directive '{directive_str}': {e}")))?;
        env_filter = env_filter.add_directive(directive);
    }

    Ok(env_filter)
}

pub fn setup_logger_all(log_level: Option<LevelFilter>) -> Result<(), LiError> {
    setup_logger(log_level, HashMap::new())?;
    Ok(())
}

pub fn parse_level(level: Option<&str>) -> LevelFilter {
    match level.map(|s| s.to_ascii_lowercase()) {
        Some(ref s) if s == "off" => LevelFilter::Off,
        Some(ref s) if s == "error" => LevelFilter::Error,
        Some(ref s) if s == "warn" || s == "warning" => LevelFilter::Warn,
        Some(ref s) if s == "info" => LevelFilter::Info,
        Some(ref s) if s == "debug" => LevelFilter::Debug,
        Some(ref s) if s == "trace" => LevelFilter::Trace,
        _ => LevelFilter::Warn,
    }
}

/// 初始化全局 tracing 日志订阅者，并自动桥接所有现有的 `log` 宏调用。
///
/// 新增变量说明：
/// - `env_filter`：最终生效的日志过滤器（优先使用非空 `RUST_LOG` 环境变量，否则使用参数构造）。
pub fn setup_logger(default_level: Option<LevelFilter>, special_level: HashMap<String, LevelFilter>) -> Result<(), LiError> {
    // 优先读取 RUST_LOG 环境变量，非空时覆盖代码中的默认/模块配置
    let env_filter = match std::env::var(EnvFilter::DEFAULT_ENV) {
        Ok(raw_env) if !raw_env.is_empty() => EnvFilter::try_new(raw_env).map_err(|e| LiError::new(&format!("Invalid RUST_LOG filter: {e}")))?,
        _ => build_env_filter(default_level, special_level)?,
    };

    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(true)
        .with_file(true)
        .with_line_number(true)
        .with_writer(std::io::stdout)
        .try_init()
        .map_err(|e| LiError::new(&format!("Failed to initialize tracing subscriber: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试目的：验证 `build_env_filter` 在提供默认级别与单个模块级别时的主流程过滤规则生成。
    /// 准备的数据：默认级别 `Some(LevelFilter::Warn)`，模块级别映射 `{"yu": LevelFilter::Info}`。
    /// 初始条件/过程/预期输出：
    /// - 初始条件：无外部状态依赖，直接传入构造好的默认级别与模块映射。
    /// - 过程：调用 `build_env_filter(Some(LevelFilter::Warn), special_level)`。
    /// - 预期输出：返回 `Ok(filter)`，且过滤器文本表示包含基础级别 `"warn"` 与模块规则 `"yu=info"`。
    #[test]
    fn test_build_env_filter_basic() {
        // 准备待测试的模块级别映射
        let mut special_level = HashMap::new();
        special_level.insert("yu".to_string(), LevelFilter::Info);

        // 调用被测方法生成 EnvFilter
        let filter = build_env_filter(Some(LevelFilter::Warn), special_level).expect("build_env_filter should succeed");
        // 将过滤器转为字符串以便校验核心指令
        let filter_text = filter.to_string();

        assert!(filter_text.contains("warn"), "expected default level 'warn' in filter: {filter_text}");
        assert!(
            filter_text.contains("yu=info"),
            "expected module directive 'yu=info' in filter: {filter_text}"
        );
    }
}
