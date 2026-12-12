//! 单连接客户端：建立传输（stdio 子进程 / streamable HTTP）→ initialize 握手 →
//! 枚举工具（自动翻页）→ 调用与结果渲染。
//!
//! 本模块只提供无状态原语；连接生命周期由 [`crate::manager::McpManager`] 持有。

use std::collections::BTreeMap;
use std::time::Duration;

use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, ResourceContents, Tool};
use rmcp::service::{RoleClient, RunningService, ServiceError};
use rmcp::transport::child_process::TokioChildProcess;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use rmcp::transport::which_command;
use serde_json::Value;

use crate::config::{McpServerConfig, McpTransport, expand_env};

/// 枚举到的 server 侧工具（注册前的原始发现结果）。
#[derive(Debug, Clone)]
pub struct DiscoveredTool {
    /// server 侧原始工具名。
    pub name: String,
    /// 描述（缺失时给占位文案，保证模型侧描述非空）。
    pub description: String,
    /// 入参 JSON Schema（对象）。
    pub input_schema: Value,
    /// server 自述只读提示（仅 `trusted: true` 的 server 采用）。
    pub read_only_hint: bool,
}

/// 调用失败分类：传输层失效（可重连重试一次）vs 结果级失败（原样回传，不重连）。
#[derive(Debug)]
pub enum CallError {
    /// 传输层失效（子进程退出 / HTTP 连接断开）。
    Transport(String),
    /// MCP 层失败（server 报错、协议错误、`is_error` 结果）。
    Failed(String),
}

/// stdio 子进程传输：PATH 探测（`which_command` 兜底 Windows 上 npx → npx.cmd 之类
/// 的解析），失败退回裸 `Command` 交给 OS 解析；`${VAR}` 环境展开；stderr 继承宿主
/// 日志；子进程随传输销毁自动终止（process-wrap KillOnDrop 兜底）。
fn stdio_transport(
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> Result<TokioChildProcess, String> {
    let mut cmd = match which_command(command) {
        Ok(cmd) => cmd,
        // PATH 探测失败不直接报错：交回 OS 解析，兼容 shell 内建/别名场景
        Err(_) => tokio::process::Command::new(command),
    };
    let args = args
        .iter()
        .map(|a| expand_env(a))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| format!("启动参数含未定义的环境变量引用: {args:?}"))?;
    cmd.args(&args);
    for (key, raw) in env {
        let value =
            expand_env(raw).ok_or_else(|| format!("环境变量 {key} 的值引用了未定义的变量"))?;
        cmd.env(key, value);
    }
    // TokioChildProcess::new 返回 Result（子进程句柄创建可能失败）
    TokioChildProcess::new(cmd).map_err(|e| format!("子进程创建失败 '{command}': {e}"))
}

/// streamable HTTP 传输：headers 注入为客户端默认头（Authorization 等鉴权场景）。
fn http_transport(
    url: &str,
    headers: &BTreeMap<String, String>,
) -> Result<StreamableHttpClientTransport<reqwest::Client>, String> {
    let mut builder = reqwest::Client::builder();
    if !headers.is_empty() {
        let mut map = reqwest::header::HeaderMap::new();
        for (key, raw) in headers {
            let name = reqwest::header::HeaderName::from_bytes(key.as_bytes())
                .map_err(|e| format!("HTTP header 名无效 '{key}': {e}"))?;
            let header_value = reqwest::header::HeaderValue::from_str(raw)
                .map_err(|e| format!("HTTP header '{key}' 的值无效: {e}"))?;
            map.insert(name, header_value);
        }
        builder = builder.default_headers(map);
    }
    let client = builder
        .build()
        .map_err(|e| format!("HTTP 客户端构建失败: {e}"))?;
    Ok(StreamableHttpClientTransport::with_client(
        client,
        StreamableHttpClientTransportConfig::with_uri(url),
    ))
}

/// 连接（initialize 握手）并枚举全部工具。握手 + 枚举整体受调用方超时控制。
pub(crate) async fn connect_and_list(
    config: &McpServerConfig,
) -> Result<(RunningService<RoleClient, ()>, Vec<DiscoveredTool>), String> {
    let service = match &config.transport {
        McpTransport::Stdio { command, args, env } => {
            let transport = stdio_transport(command, args, env)?;
            // 默认 handler（）：不响应 sampling/roots/elicitation 等反向请求
            rmcp::service::serve_client((), transport)
                .await
                .map_err(|e| format!("stdio 握手失败: {e}"))?
        }
        McpTransport::Http { url, headers } => {
            let transport = http_transport(url, headers)?;
            rmcp::service::serve_client((), transport)
                .await
                .map_err(|e| format!("HTTP 握手失败: {e}"))?
        }
    };
    let tools = list_tools(&service).await?;
    Ok((service, tools))
}

/// 枚举全部工具（rmcp 内部自动翻页，页数封顶由 SDK 控制）。
async fn list_tools(
    service: &RunningService<RoleClient, ()>,
) -> Result<Vec<DiscoveredTool>, String> {
    let tools = service
        .peer()
        .list_all_tools()
        .await
        .map_err(|e| format!("枚举工具失败: {e}"))?;
    Ok(tools.into_iter().map(discover_tool).collect())
}

fn discover_tool(tool: Tool) -> DiscoveredTool {
    DiscoveredTool {
        name: tool.name.to_string(),
        description: tool
            .description
            .as_ref()
            .map(|d| d.to_string())
            .unwrap_or_else(|| "(server 未提供描述)".to_owned()),
        input_schema: tool.schema_as_json_value(),
        read_only_hint: tool
            .annotations
            .as_ref()
            .and_then(|a| a.read_only_hint)
            .unwrap_or(false),
    }
}

/// 调用 server 侧工具。`args` 必须是 JSON 对象（由上层校验）。
/// MCP `is_error` 结果 → `Err(Failed)`；传输层错误 → `Err(Transport)`。
pub(crate) async fn call_tool(
    service: &RunningService<RoleClient, ()>,
    tool: &str,
    args: Value,
) -> Result<String, CallError> {
    // CallToolRequestParams 是 #[non_exhaustive]：外部 crate 不能用结构体字面量构造，
    // 只能 default + 字段赋值。
    let mut params = CallToolRequestParams::default();
    params.name = tool.to_owned().into();
    params.arguments = args.as_object().cloned();
    let result = service
        .peer()
        .call_tool(params)
        .await
        .map_err(|e| match e {
            // 只有传输层失效值得重连重试；MCP 层错误是确定性的，重连无意义
            ServiceError::TransportSend(_) | ServiceError::TransportClosed => {
                CallError::Transport(e.to_string())
            }
            other => CallError::Failed(other.to_string()),
        })?;
    render_result(result).map_err(CallError::Failed)
}

/// 独立探测：连接 → 枚举 → 随作用域结束断开（管理界面「查看工具」用，不经管理器）。
pub async fn probe_server(
    config: &McpServerConfig,
    timeout: Duration,
) -> Result<Vec<DiscoveredTool>, String> {
    match tokio::time::timeout(timeout, connect_and_list(config)).await {
        Ok(Ok((service, tools))) => {
            drop(service); // 断开连接（stdio 子进程随之终止）
            Ok(tools)
        }
        Ok(Err(reason)) => Err(reason),
        Err(_) => Err(format!("探测超时（{}s）", timeout.as_secs())),
    }
}

/// 结果渲染：text 块拼正文；内嵌文本资源取其文本；图片/音频/资源链接等非文本块
/// 标注省略；`is_error` → `Err`（调用层转成失败输出）；结构化输出附在末尾。
fn render_result(result: CallToolResult) -> Result<String, String> {
    let mut text = String::new();
    for block in &result.content {
        match block {
            ContentBlock::Text(t) => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(t.text.as_ref());
            }
            ContentBlock::Resource(res) => match &res.resource {
                ResourceContents::TextResourceContents { text: inner, .. } => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(inner);
                }
                _ => text.push_str("\n[内嵌二进制资源省略]"),
            },
            _ => text.push_str("\n[非文本内容块省略]"),
        }
    }
    if result.is_error == Some(true) {
        return Err(if text.is_empty() {
            "MCP 工具返回错误（无详细信息）".to_owned()
        } else {
            text
        });
    }
    if let Some(structured) = &result.structured_content {
        if !structured.is_null() {
            text.push_str(&format!(
                "\n[structured] {}",
                serde_json::to_string(structured).unwrap_or_default()
            ));
        }
    }
    Ok(text)
}
