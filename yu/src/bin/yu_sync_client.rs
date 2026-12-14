use li::tools::logs::{parse_level, setup_logger};
use log::{LevelFilter, error, info};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::signal;

use li::tools::time::{UnixTimeStamp, unix_time_now_u64_utc};
use tonic::Request;
use yu::config::get_config;
use yu::cron_job;
use yu::errors::YuError;
use yu::sync::client::database::initial_grpc_client_tables;
use yu::sync::client::grpc_manager::{GrpcChannelManager, get_grpc_manager_from_config};
use yu::sync::client::sync_client_service::SyncClientService;
use yu::sync::models::grpc_sync::Empty;
use yu::sync::models::grpc_sync::sync_interface_client::SyncInterfaceClient;
use yue::http_client::init_http_client;

#[tokio::main]
async fn main() -> Result<(), YuError> {
    let app_config = get_config();
    let mut special_log = HashMap::new();
    let log_in_config = app_config.log_level.as_deref();
    special_log.insert("yu_sync_client".to_string(), parse_level(log_in_config));
    special_log.insert("yu".to_string(), parse_level(log_in_config));
    special_log.insert("yue".to_string(), parse_level(log_in_config));
    special_log.insert("li".to_string(), parse_level(log_in_config));
    setup_logger(Some(LevelFilter::Warn), special_log)?;

    let proxy = app_config.proxy_url.clone();
    if let Some(url_proxy) = proxy {
        info!("Using proxy: {}", url_proxy);
        init_http_client(Some(&url_proxy));
    } else {
        init_http_client(None);
    }
    initial_grpc_client_tables(None).await?;

    let client_service = Arc::new(SyncClientService::for_production()?);
    let connection_manager = get_grpc_manager_from_config();
    info!("已连接到 gRPC 服务端");

    if let Err(e) = initial_grpc_client_tables(None).await {
        error!("error starting initial grpc client tables: {}", e);
        return Err(e);
    }
    let sync_server_manager = connection_manager.clone();
    let sync_client_service = client_service.clone();
    let start_up_time = unix_time_now_u64_utc();
    // 这里是否要统一，比如initial和reconcile的时候，是否需要这里一致。我想以后再说吧
    let _ = client_service.start_subscribe(sync_server_manager.clone()).await?;

    tokio::spawn(async move {
        if let Err(e) = initial_data(sync_client_service, sync_server_manager, start_up_time).await {
            error!("Error when initial instruments with server: {}", e);
        }
    });

    let daily_client_service = client_service.clone();
    let sync_manager = connection_manager.clone();
    let _ = cron_job!("0 28 */6 * * *", move |_uuid, _locked| {
        let sync_client_service = daily_client_service.clone();
        let sync_connection_manager = sync_manager.clone();
        Box::pin(async move {
            info!("start refresh binance exchange info");
            let channel = sync_connection_manager.get_channel().await;
            let mut server = SyncInterfaceClient::new(channel);
            let resp = match server.list_instrument(Request::new(Empty {})).await {
                Ok(resp) => resp,
                Err(e) => {
                    error!("Error when refresh exchange info: {}", e);
                    return;
                }
            };
            let inst_list = resp.into_inner();
            info!("获取instrument列表个数.{}", inst_list.instruments.len());
            let server_inst_vec = inst_list.clone().instruments;
            for instrument in server_inst_vec {
                if let Err(e) = sync_client_service.reconcile_instrument(instrument).await {
                    error!("error reconciling instrument with server: {}", e);
                }
            }
            if let Err(e) = sync_client_service.reconcile_history_data().await {
                error!("Error when async instruments with server: {}", e);
            }
        })
    });

    signal::ctrl_c().await.expect("监听 Ctrl+C 失败");
    Ok(())
}

///
/// 这些信息并不是全部需要长连接的。所以暂时先不考虑锻炼身体
///
/// FUTURE:
/// 1. 可能会有一些已经关闭的instrument。这里也要同步。但是因为这里的问题其实希望client有完整信息，所以就过了吧。
async fn initial_data(client_service: Arc<SyncClientService>, manager: GrpcChannelManager, start_up_time: UnixTimeStamp) -> Result<(), YuError> {
    let channel = manager.get_channel().await;
    let mut server = SyncInterfaceClient::new(channel).max_decoding_message_size(16 * 1024 * 1024); // 16 M;
    let resp = server.list_instrument(Request::new(Empty {})).await?;
    let inst_list = resp.into_inner();
    info!("获取instrument列表个数.{}", inst_list.instruments.len());

    let server_inst_vec = inst_list.clone().instruments;
    for instrument in server_inst_vec {
        if let Err(e) = client_service.reconcile_instrument(instrument).await {
            error!("error reconciling instrument with server: {}", e);
        }
    }

    if let Err(e) = client_service.initial_data(inst_list.clone(), start_up_time).await {
        error!("error initializing client: {}", e);
    }

    info!("async_sync_server done. 历史数据异步写入，可能过会儿更新");
    Ok(())
}
