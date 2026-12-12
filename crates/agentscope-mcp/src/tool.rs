//! MCP 工具工厂：把 server 侧工具包装为 agentscope-core [`Tool`]。
//!
//! 命名 `mcp__<server>__<tool>`；信任分级：仅当 server 配置 `trusted: true` 且 server
//! 自述 `readOnlyHint` 时 `is_read_only() = true`（进权限白名单免确认），其余一律走
//! 宿主 HITL 确认——MCP 工具默认不信任，server 自述仅是提示不是保证。

use std::sync::Arc;

use agentscope_core::{Error, Result, Tool, ToolOutput};
use serde_json::Value;

use crate::client::DiscoveredTool;
use crate::config::tool_name;
use crate::manager::McpManager;

/// 单个 MCP 工具（经管理器转发调用）。
pub struct McpTool {
    manager: Arc<McpManager>,
    server: String,
    remote_name: String,
    full_name: String,
    description: String,
    input_schema: Value,
    read_only: bool,
}

impl McpTool {
    pub fn new(
        manager: Arc<McpManager>,
        server: String,
        tool: DiscoveredTool,
        trusted: bool,
    ) -> Self {
        Self {
            full_name: tool_name(&server, &tool.name),
            description: tool.description,
            input_schema: tool.input_schema,
            read_only: trusted && tool.read_only_hint,
            remote_name: tool.name,
            server,
            manager,
        }
    }
}

#[async_trait::async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.full_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        self.input_schema.clone()
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    async fn call(&self, input: Value) -> Result<ToolOutput> {
        if !input.is_object() {
            return Err(Error::InvalidInput(
                "MCP 工具入参必须是 JSON 对象".to_owned(),
            ));
        }
        // MCP 层失败以 error 结果回传给模型（模型可据此调整重试），不抛 Error 中断对话循环。
        match self
            .manager
            .call_tool(&self.server, &self.remote_name, input)
            .await
        {
            Ok(text) => Ok(ToolOutput::ok(text)),
            Err(reason) => Ok(ToolOutput::error(reason)),
        }
    }
}
