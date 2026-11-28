use li::tools::logs::setup_logger;
use li::tools::time::unix_time_now_u64_utc;
use log::{LevelFilter, error, info};
use polars::prelude::{CsvWriter, DataFrame, NamedFrom, SerWriter, Series};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use tonic::Request;
use yu::config::get_config;
use yu::errors::YuError;
use yu::sync::client::database::initial_grpc_client_tables;
use yu::sync::client::grpc_manager::get_grpc_manager_from_config;
use yu::sync::client::service::binance::BinanceSpotClientInstrumentService;
use yu::sync::models::grpc_sync::instrument::Payload;
use yu::sync::models::grpc_sync::sync_interface_client::SyncInterfaceClient;
use yu::sync::models::grpc_sync::{Empty, Instrument, InstrumentType};

const TARGET_SYMBOL_TYPE: &str = "SPOT";
const TARGET_SYMBOL: &str = "BOMEUSDT";

// 示例目的：统计服务端各类 instrument 的数量并导出标识和名称。
// 准备数据：配置可连接的同步服务端，并确保服务端已准备 instrument 数据。
// 初始条件、过程和预期：读取服务端列表，输出各类型数量及 instruments.csv。
#[tokio::main]
async fn main() -> Result<(), YuError> {
    let mut special_log = HashMap::new();
    special_log.insert("li".to_string(), LevelFilter::Trace);
    special_log.insert("yu".to_string(), LevelFilter::Trace);
    special_log.insert("sync_client_exchange_service_binance_swap_example".to_string(), LevelFilter::Trace);
    setup_logger(Some(LevelFilter::Warn), special_log)?;
    let _app_config = get_config();

    initial_grpc_client_tables(None).await?;
    let binance_instrument_service = BinanceSpotClientInstrumentService::for_production()?;
    let connection_manager = get_grpc_manager_from_config();
    let mut server = SyncInterfaceClient::new(connection_manager.connect().await).max_decoding_message_size(16 * 1024 * 1024); // 16 M;
    let response = server.list_instrument(Request::new(Empty {})).await?;
    let instruments = response.into_inner().instruments;
    info!("server instrument count: {}", instruments.len());
    export_instruments(&instruments)?;

    let Some(instrument) = instruments.into_iter().find(|instrument| {
        matches!(
            instrument.payload.as_ref(),
            Some(Payload::Binance(binance_instrument))
                if binance_instrument.symbol_type.eq_ignore_ascii_case(TARGET_SYMBOL_TYPE)
                    && binance_instrument.symbol.to_ascii_uppercase().contains(TARGET_SYMBOL)
        )
    }) else {
        return Err(YuError::new("no matching Binance instrument found in server instrument list"));
    };

    let end_ms = unix_time_now_u64_utc();
    if let Err(e) = binance_instrument_service.initial_data(instrument, end_ms).await {
        error!("failed to initial data: {}", e);
    }
    for (history_type, history_service) in binance_instrument_service.supported_history_services()? {
        info!("reconcile history type: {}", history_type.readable_name());
        history_service.reconcile_history_data(end_ms).await?;
    }

    Ok(())
}

// 统计 instrument_type 的数量，并将 server_id 和名称写入当前目录的 CSV。
// 变量：counts 保存类型计数，server_ids 和 inst_names 保存 CSV 两列，
// instrument_type 和 count 用于输出计数，instrument 和 payload 用于提取记录，
// server_id 和 inst_name 是提取的字段，value 是已识别的类型，
// type_name 用于显示类型，data 保存表格。
// instrument_types 保存每条记录对应的可读类型名称。
// market_types 保存每条记录对应的现货、合约或期权类型。
fn export_instruments(instruments: &[Instrument]) -> Result<(), YuError> {
    // 按服务端类型计数，同时提取各 payload 的标识与名称。
    // counts 保存每种 instrument_type 的记录数。
    let mut counts = BTreeMap::<i32, usize>::new();
    // server_ids 保存每条 instrument 的服务端标识。
    let mut server_ids = Vec::with_capacity(instruments.len());
    // inst_names 保存与服务端标识对应的名称。
    let mut inst_names = Vec::with_capacity(instruments.len());
    // instrument_types 保存与服务端标识对应的类型名称。
    let mut instrument_types = Vec::with_capacity(instruments.len());
    // market_types 保存 Binance 的 SPOT/SWAP 等市场类型。
    let mut market_types = Vec::with_capacity(instruments.len());
    // instrument 是服务端返回的单条记录。
    for instrument in instruments {
        *counts.entry(instrument.instrument_type).or_default() += 1;
        // server_id 和 inst_name 根据不同 payload 提取。
        let (server_id, inst_name, market_type) = match instrument.payload.as_ref() {
            Some(Payload::Polymarket(payload)) => (payload.server_id, payload.asset_slug.as_str(), ""),
            Some(Payload::Okx(payload)) => (payload.server_id, payload.inst_id.as_str(), ""),
            Some(Payload::Binance(payload)) => (payload.server_id, payload.symbol.as_str(), payload.symbol_type.as_str()),
            Some(Payload::BinanceOptionInstrument(payload)) => (payload.server_id, payload.symbol.as_str(), "OPTION"),
            None => return Err(YuError::new("cannot export instrument without a payload")),
        };
        server_ids.push(server_id);
        inst_names.push(inst_name);
        instrument_types.push(instrument_type_name(instrument.instrument_type));
        market_types.push(market_type);
    }

    // 输出类型计数；未知类型保留原始数值，避免遗漏统计。
    // instrument_type 是类型数值，count 是该类型的数量。
    for (instrument_type, count) in counts {
        // type_name 是可读类型名称；value 是已识别的类型，未知值显示原始数值。
        let type_name = instrument_type_name(instrument_type);
        info!("instrument type {type_name}: {count}");
    }

    // 使用 Polars 处理 CSV 转义，确保名称中的特殊字符被正确写入。
    // data 保存最终导出的两列表格。
    // 表格还包含 type 和 market_type 列，用于标识每条记录的类型及现货/合约市场。
    let mut data = DataFrame::new(vec![
        Series::new("server_id".into(), server_ids).into(),
        Series::new("inst_name".into(), inst_names).into(),
        Series::new("type".into(), instrument_types).into(),
        Series::new("market_type".into(), market_types).into(),
    ])?;
    CsvWriter::new(File::create("instruments.csv")?).finish(&mut data)?;
    info!("exported instrument details to instruments.csv");
    Ok(())
}

// 将服务端类型转换为可读名称；value 是识别出的类型，未知值保留原始数值。
fn instrument_type_name(instrument_type: i32) -> String {
    InstrumentType::try_from(instrument_type)
        .map(|value| value.readable_name().to_owned())
        .unwrap_or_else(|_| format!("unknown({instrument_type})"))
}
