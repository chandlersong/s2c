---
name: server-side-sync-entity
description: 同步业务对象时，服务器端需要做的工作。主要是 History 和 Instrument 的 service、repository 实现，以及 job 组装、yu_sync_server 接线与示例。客户端的处理不在本技能范围内。
---

# 根据 PO 或 VO 完成服务端同步链路

## 目标

用户提供指定业务对象（PO 或 VO）后，沿现有同步示例识别该数据需要经过的组件（repository、service、协议和启动接线），使数据能够按项目现有机制从服务端同步到客户端。已有实现先复用，不因输入是 VO 就默认重建 instrument 链路。

## 参考范例

- 组件参考：`yu/examples/sync_server_polymarket_token_example.rs` 中列出了服务端同步一个对象所需的组件及需要实现的方法。
- 组装组件参考：`yu/src/polymarket/sync_job.rs` 中的 `start_polymarket_sync_series_job` 方法。
- 程序入口：`yu/src/bin/yu_sync_server.rs`。

优先复用示例采用的业务实现和既有类型；只检查与本次数据链路相关的代码。

## 实施流程

### 1. 补齐服务器端的内容

依据要求参考现有示例和实现，补全缺失组件与逻辑。

#### History 相关

包括 repository 与 service。

##### service

参考 `yu/src/polymarket/sync_server.rs` 的 `PolyMarketSyncHistoryService`。

必须实现的功能：

- 接收 `history_tx: Sender<HistoryEntry>`，并在 `broadcast_message` 中将 PO 转换为 `HistoryEntry` 后发送。
- `for_production` 方法，用于在生产函数调用（可按业务需要添加参数）。
- 实现 `SyncHistoryServiceTrait` trait。

可选/条件实现的功能（无法确定时使用 `ask_question` 询问用户是否实现或留空，不能擅自生成）：

- `initial_history_data`：初始化历史数据。
  - 默认使用 RESTful API 获取历史数据，先在 `yu` 和 `yue` 中查看是否已有相应 API；若无则询问用户，不允许擅自编造。
  - 生成的数据需保存到数据库，**禁止发送到客户端**。
  - 若业务上无法获取历史数据（如 `OkxOptionSummaryPo`），可不实现此方法，打印 `debug` 级别日志并写明注释原因。
  - 尽量使用批量保存（发送 `QueryCommand::BatchInsert` 或 repository 提供的批量保存方法）。
- `sync_all`：获取最新数据并发送到客户端。
  - 先检查 `yu` 和 `yue` 是否已有对应 API；若无则询问用户。
  - RESTful 获取方式（参考 `PolyMarketSyncHistoryService::sync_all`）：需在组装处周期性调用（当前基本以 1 小时为周期，原则上随机安排在整点后 90 秒内）。
  - WebSocket 获取方式（参考 `OkxSyncHistoryService`）：不在组装处加周期调用。
- `check_history_data`：检查本地数据。
  - 使用现有二分查找工具（`BinarySearchDS` 默认作为 struct 字段并在 `for_production` 中初始化）。
  - 补全逻辑参考自身的 `initial_history_data`，但**缺失数据补全后需要发给客户端**。
  - 尽量用单条保存（发送 `QueryCommand::Insert` 或 repository 提供的单条保存方法）。

##### 只有实时数据的例子

当只有实时数据、没有历史数据时，常见两种实现：

1. **定时拉取**：参考 `yue/src/binance/order_book.rs` 中的 `OrderBookService` 定期调用 `query_order_book`，在 `yu/src/binance/sync_server.rs` 中 `subscribe_spot_order_book` 组装，并在 `yu/src/binance/sync_job.rs` 的 `start_binance_sync_server_job` 中定时调用。
2. **纯实时 WebSocket 流**：参考 `yu/src/binance/trading_service.rs` 中的 `TradingService`，并在 `sync_job` 中用独立方法组装（写入 `start_binance_sync_server_job` 仅作参考，推荐拆分独立方法）。

##### repository

- History repository 参考：`yu/src/polymarket/duckdb_repository.rs` 的 `PolyMarketHistoryRepositoryTrait`。
- 根据 service 业务需求生成相应方法。

#### Instrument 相关

包括 repository 与 service（非必要选项，可视业务需求跳过）。

##### service

参考 `yu/src/polymarket/sync_server.rs` 的 `PolyMarketSyncInstrumentService`。

必须实现的功能：

- `list_all_instruments`：列出所有 instrument 的 PO。
- `for_production`：生产环境构造函数（可按需要增加参数）。
- 维护可在多环境共享的 `live_instruments` 缓存：
  - 简单场景（单一 instrument 类型）：参考 `yu/src/polymarket/sync_job.rs` 的加锁方式。
  - 复杂场景（多种 instrument 类型）：参考 `yu/src/binance/sync_job.rs` 中的 `BinanceDashboard` 独立类维护。
- `support_history_list`：返回支持的历史数据类型列表，优先使用外部注入的方式。

可选/条件实现的功能（无法确定时询问用户，不能擅自生成）：

- `sync_instruments`：同步 instrument，并更新上述 `live_instruments` 缓存。

注意事项：

- Service 应直接依赖各个 repository 的接口，而不应依赖其他 service 的接口。

##### repository

- Instrument repository 参考：`yu/src/polymarket/duckdb_repository.rs` 的 `PolyMarketInstrumentRepositoryTrait`。
- 根据 service 业务需求生成相应方法。

### 2. 接线、示例与验证

#### 组装代码

- 参考 `yu/src/polymarket/sync_job.rs` 中的 `start_polymarket_sync_series_job` 组装同步链路：
  - **HistoryService 组装**：
    - 在 InstrumentService 初始 `sync_instruments` 之后调用 `initial_history_data` 初始化历史数据。
    - 每隔 6 小时调用一次 `check_history_data`（具体分钟数随机，且**不能是整点或 5 的倍数**）。
    - 每隔 1 小时调用一次 `sync_all` 获取最新数据（RESTful 路径按整点后 90 秒内随机）。
  - **InstrumentService 组装**：
    - 调用 `list_all_instruments` 获取全部 instrument。
    - 启动时调用一次 `sync_instruments`。
    - 每隔 6 小时调用一次 `sync_instruments`（分钟和秒随机，且**不能是整点或 5 的倍数**）。
- 在 `yu/src/bin/yu_sync_server.rs` 中调用上述组装函数并注册到 `YuSyncServer`，同时检查配置文件开关是否启用该服务。

#### 示例代码

- 创建示例文件：`yu/examples/sync_server_{history_type}_example.rs`（例如 `yu/examples/sync_server_polymarket_token_example.rs`）。
- 不允许直接调用 `sync_job.rs` 封装函数，必须显式调用各个 service/job 组装步骤，覆盖 `sync_job.rs` 的完整调用链。

#### 验证

- 运行最小相关格式化、编译和测试命令（如 `cargo fmt --check`、`cargo check -p yu --examples`、目标模块测试），仅报告实际执行结果。

## 决策与约束

- 用户提供 PO/VO 不代表授权或要求更新 instrument；是否新增 instrument 由目标链路缺口决定。若 history 只能在新增 instrument 后才能正确映射且用户意图不明确，先使用 `ask_question` 询问。
- 只有在代码无法判定且会改变行为/范围时才向用户确认（如是否需要实时广播、全量初始化回补、完整性修复或是否允许新增 instrument）；可从示例与现有生产接线确认的事项不重复询问。
- 严格核对时间单位和精度：沿 API、VO、PO、proto、SQL 追踪转换，不混用秒/毫秒和数据库时间类型；保留 `Option` 语义，不以默认值掩盖缺失数据。
- 写入需幂等；唯一约束冲突按现有 repository 模式处理，不可静默丢弃有效数据。
- 遵循 Cargo 分层（`yu -> yue -> li`，允许 `yu -> li`）和现有错误处理；不复制查询逻辑、不增加无关抽象，不改无关文件、用户注释或既有说明。
- 尊重工作区未提交改动；不要读取、输出或修改 `.env`、`local_config/` 等凭证与私有环境配置。
- 本 skill 仅负责服务器端处理，不涉及客户端的任何改动。
- 若某些方法在业务上不需要或无法实现，可不实现，但必须打印 `debug` 级别日志并写上注释说明原因。
