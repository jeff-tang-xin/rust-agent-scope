//! 目录管理器：并行连接全部 enabled server（单服务器失败不阻断其它），持有连接
//! 与工具清单，统一调用超时；传输失效自动重连一次重试。
//!
//! 连接保活到管理器销毁：`RunningService` drop 触发 SDK 关闭流程，stdio 子进程随之
//! 终止。`tools/list_changed` 通知不热更新（变更在重建会话后生效）。

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentscope_core::Tool;
use futures_util::future::join_all;
use rmcp::service::{RoleClient, RunningService};
use serde_json::Value;

use crate::client::{self, CallError, DiscoveredTool};
use crate::config::McpServerEntry;
use crate::tool::McpTool;

/// 连接超时：npx 首次拉包可能较慢；超时的 server 在报告中可见，修好后重建会话即可。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// 单次工具调用超时。
pub const CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// 单服务器连接报告（诊断）。
#[derive(Debug, Clone)]
pub struct ConnectReport {
    pub server: String,
    pub ok: bool,
    pub tool_count: usize,
    pub error: Option<String>,
}

/// 单服务器状态快照（管理界面诊断）。
#[derive(Debug, Clone)]
pub struct McpServerStatus {
    pub name: String,
    pub connected: bool,
    pub tools: Vec<DiscoveredTool>,
}

/// MCP server 目录管理器：目录条目 + 活跃连接 + 已发现工具。
pub struct McpManager {
    entries: BTreeMap<String, McpServerEntry>,
    conns: Mutex<HashMap<String, Arc<RunningService<RoleClient, ()>>>>,
    tools: Mutex<HashMap<String, Vec<DiscoveredTool>>>,
}

impl McpManager {
    /// 并行连接全部 enabled server；目录为空或全部禁用 → `None`（宿主据此跳过 MCP 装配）。
    /// 失败 server 记 warn 日志并跳过（其工具不注册），不阻断其它 server。
    pub async fn build(catalog: crate::config::McpCatalog) -> Option<Arc<Self>> {
        let enabled: Vec<McpServerEntry> = catalog
            .entries
            .iter()
            .filter(|e| e.config.enabled)
            .cloned()
            .collect();
        if enabled.is_empty() {
            return None;
        }
        let entries: BTreeMap<String, McpServerEntry> = catalog
            .entries
            .into_iter()
            .map(|e| (e.name.clone(), e))
            .collect();
        let mgr = Arc::new(Self {
            entries,
            conns: Mutex::new(HashMap::new()),
            tools: Mutex::new(HashMap::new()),
        });
        let reports = join_all(enabled.iter().map(|entry| {
            let mgr = Arc::clone(&mgr);
            let entry = entry.clone();
            async move { mgr.connect_entry(&entry).await }
        }))
        .await;
        for report in &reports {
            if report.ok {
                tracing::info!(server = %report.server, tools = report.tool_count, "MCP server 已连接");
            } else {
                tracing::warn!(
                    server = %report.server,
                    error = ?report.error,
                    "MCP server 连接失败，其工具不注册"
                );
            }
        }
        Some(mgr)
    }

    async fn connect_entry(&self, entry: &McpServerEntry) -> ConnectReport {
        let mut report = ConnectReport {
            server: entry.name.clone(),
            ok: false,
            tool_count: 0,
            error: None,
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, client::connect_and_list(&entry.config)).await {
            Ok(Ok((service, tools))) => {
                report.ok = true;
                report.tool_count = tools.len();
                self.conns
                    .lock()
                    .unwrap()
                    .insert(entry.name.clone(), Arc::new(service));
                self.tools.lock().unwrap().insert(entry.name.clone(), tools);
            }
            Ok(Err(reason)) => report.error = Some(reason),
            Err(_) => {
                report.error = Some(format!("连接超时（{}s）", CONNECT_TIMEOUT.as_secs()));
            }
        }
        report
    }

    /// 展开全部已连接 server 的工具为注册形态（`mcp__<server>__<tool>`）。
    /// 连接失败 / 被禁用的 server 自然不在清单里。
    pub fn registration_tools(self: &Arc<Self>) -> Vec<Arc<dyn Tool>> {
        let tools = self.tools.lock().unwrap();
        tools
            .iter()
            .flat_map(|(server, list)| {
                let trusted = self
                    .entries
                    .get(server)
                    .map(|e| e.config.trusted)
                    .unwrap_or(false);
                list.iter().map(move |t| {
                    Arc::new(McpTool::new(
                        Arc::clone(self),
                        server.clone(),
                        t.clone(),
                        trusted,
                    )) as Arc<dyn Tool>
                })
            })
            .collect()
    }

    /// 调用某 server 的某工具（统一超时 + 传输失效重连一次重试）。
    pub async fn call_tool(&self, server: &str, tool: &str, args: Value) -> Result<String, String> {
        let conn = self
            .conn(server)
            .ok_or_else(|| format!("MCP server '{server}' 未连接（连接失败或已禁用）"))?;
        let retry_args = args.clone();
        match tokio::time::timeout(CALL_TIMEOUT, client::call_tool(&conn, tool, args)).await {
            Ok(Ok(text)) => Ok(text),
            Ok(Err(CallError::Failed(reason))) => Err(reason),
            Ok(Err(CallError::Transport(reason))) => {
                tracing::warn!(server, reason = %reason, "MCP 传输失效，尝试重连一次");
                self.reconnect(server).await?;
                let conn = self
                    .conn(server)
                    .ok_or_else(|| format!("MCP server '{server}' 重连后仍不可用"))?;
                match tokio::time::timeout(CALL_TIMEOUT, client::call_tool(&conn, tool, retry_args))
                    .await
                {
                    Ok(Ok(text)) => Ok(text),
                    Ok(Err(CallError::Failed(reason))) | Ok(Err(CallError::Transport(reason))) => {
                        Err(reason)
                    }
                    Err(_) => Err(format!("重连后调用仍超时（{}s）", CALL_TIMEOUT.as_secs())),
                }
            }
            Err(_) => Err(format!("MCP 调用超时（{}s）", CALL_TIMEOUT.as_secs())),
        }
    }

    /// 重连：摘除旧连接 → 全新握手 → 回填连接与工具清单。
    async fn reconnect(&self, server: &str) -> Result<(), String> {
        let entry = self
            .entries
            .get(server)
            .ok_or_else(|| format!("未知 MCP server '{server}'"))?
            .clone();
        self.conns.lock().unwrap().remove(server);
        self.tools.lock().unwrap().remove(server);
        match tokio::time::timeout(CONNECT_TIMEOUT, client::connect_and_list(&entry.config)).await {
            Ok(Ok((service, tools))) => {
                let count = tools.len();
                self.conns
                    .lock()
                    .unwrap()
                    .insert(server.to_owned(), Arc::new(service));
                self.tools.lock().unwrap().insert(server.to_owned(), tools);
                tracing::info!(server, tools = count, "MCP server 重连成功");
                Ok(())
            }
            Ok(Err(reason)) => Err(format!("重连失败: {reason}")),
            Err(_) => Err(format!("重连超时（{}s）", CONNECT_TIMEOUT.as_secs())),
        }
    }

    fn conn(&self, server: &str) -> Option<Arc<RunningService<RoleClient, ()>>> {
        self.conns.lock().unwrap().get(server).cloned()
    }

    /// 状态快照（管理界面诊断：含未连接的 server 条目）。
    pub fn status(&self) -> Vec<McpServerStatus> {
        let conns = self.conns.lock().unwrap();
        let tools = self.tools.lock().unwrap();
        self.entries
            .values()
            .map(|e| McpServerStatus {
                name: e.name.clone(),
                connected: conns.contains_key(&e.name),
                tools: tools.get(&e.name).cloned().unwrap_or_default(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{McpCatalog, McpServerConfig, McpSource, McpTransport};

    fn entry(name: &str, command: &str, enabled: bool) -> McpServerEntry {
        McpServerEntry {
            name: name.to_owned(),
            source: McpSource::User,
            config: McpServerConfig {
                transport: McpTransport::Stdio {
                    command: command.to_owned(),
                    args: Vec::new(),
                    env: Default::default(),
                },
                enabled,
                trusted: false,
            },
        }
    }

    #[tokio::test]
    async fn empty_catalog_builds_nothing() {
        assert!(McpManager::build(McpCatalog::default()).await.is_none());
    }

    #[tokio::test]
    async fn disabled_only_catalog_builds_nothing() {
        let catalog = McpCatalog {
            entries: vec![entry("off", "echo", false)],
        };
        assert!(McpManager::build(catalog).await.is_none());
    }

    #[tokio::test]
    async fn failing_server_is_reported_and_skipped() {
        let catalog = McpCatalog {
            entries: vec![entry("bad", "oxidea-definitely-not-a-command-9x7", true)],
        };
        let mgr = McpManager::build(catalog).await.expect("管理器仍应构建");
        let status = mgr.status();
        assert_eq!(status.len(), 1);
        assert!(!status[0].connected, "连接失败应标记未连接");
        assert!(status[0].tools.is_empty());
        assert!(mgr.registration_tools().is_empty());
    }
}
