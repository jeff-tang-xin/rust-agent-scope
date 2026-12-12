//! agentscope-mcp：MCP（Model Context Protocol）客户端工具集。
//!
//! 结构：
//! - [`config`]：生态兼容的两层 server 目录（用户级 `~/.oxidea/mcp.json` + 项目级
//!   `<cwd>/.oxidea/mcp.json`，项目级同名覆盖），`mcpServers` JSON 与 Claude Desktop /
//!   Cursor 一致，可原样粘贴；
//! - [`client`]：基于 rmcp 官方 SDK 的连接原语（stdio 子进程 / streamable HTTP、
//!   initialize 握手、工具枚举自动翻页、调用与结果渲染、独立探测）；
//! - [`manager`]：目录管理器（并行连接全部 enabled server、失败不阻断其它、
//!   调用统一超时、传输失效重连一次重试）；
//! - [`tool`]：工具工厂（注册为 `mcp__<server>__<tool>`，信任分级控制只读标记）。
//!
//! v1 取舍：
//! - 只接入 tools（resources / prompts / sampling 不接入）；`tools/list_changed`
//!   通知不热更新（变更在重建会话后生效）；
//! - 连接保活到管理器销毁；连接不参与会话恢复（会话重建时重新握手）；
//! - 信任分级：默认全部工具走宿主 HITL 确认；仅当 server 配置 `trusted: true` 且
//!   工具自述 `readOnlyHint` 时标记只读（进权限白名单免确认）；
//! - 反向能力（sampling / roots / elicitation）不支持：默认 handler 直接拒绝
//!   server 发起的这类请求。

pub mod client;
pub mod config;
pub mod manager;
pub mod tool;

pub use client::{CallError, DiscoveredTool, probe_server};
pub use config::{
    McpCatalog, McpServerConfig, McpServerEntry, McpSource, McpTransport, TOOL_PREFIX, expand_env,
    parse_tool_name, tool_name,
};
pub use manager::{CALL_TIMEOUT, CONNECT_TIMEOUT, ConnectReport, McpManager, McpServerStatus};
pub use tool::McpTool;
