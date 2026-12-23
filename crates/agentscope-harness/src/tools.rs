//! Harness 平台工具（对应 Java `agent.tool` 包的 ShellExecute / Web / Task /
//! WaitAsyncResults / PlanMode / SessionSearch / ArtifactDelivery / AgentGenerate
//! 工具类；AgentSpawn / Team / Skill* 随后续批次补齐）。
//!
//! 与 Java 的形态差异：Java 一个工具类可含多个 `@Tool` 方法；Rust [`Tool`]
//! trait 一个实现对应一个工具名，故每工具一个结构体 + `*ToolSet` 聚合装配。
//! Java 工具方法注入的 `RuntimeContext` 由 [`ToolContext::session_id`] /
//! [`ToolContext::state`] 承载（`call_with_context` 入口）。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentscope_core::message::{ToolExecutionDetails, ToolExecutionOutcome, ToolResultState};
use agentscope_core::permission::PermissionDecision;
use agentscope_core::session::{transcript, SessionKey, SessionLogStore};
use agentscope_core::tool::{Tool, ToolContext, ToolOutput};
use agentscope_core::RuntimeContext;
use serde_json::{json, Value};

use crate::plan::PlanModeManager;
use crate::subagent::DefaultAgentManager;
use crate::task::{TaskRepository, TaskStatus};
use crate::workspace::WorkspaceManager;

// 模块布局：本文件保留各工具共用的参数解析辅助函数；工具按族拆在 `tools/` 子模块，
// 全部经 `pub use` 再导出——对外路径（`crate::tools::X`）不变。
mod agent_generate;
mod artifact;
mod plan_tools;
mod self_tools;
mod session_tools;
mod shell;
mod task_tools;
mod web;

pub use agent_generate::*;
pub use artifact::*;
pub use plan_tools::*;
pub use self_tools::*;
pub use session_tools::*;
pub use shell::*;
pub use task_tools::*;
pub use web::*;

// ---------- 共享参数辅助（对齐 tools_filesystem / tools_memory 的形态） ----------

fn string_param(input: &Value, key: &str) -> Result<String, ToolOutput> {
    match input.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Null) | None => Err(ToolOutput::error(format!("{key} is required"))),
        Some(other) => Ok(other.to_string()),
    }
}

fn optional_string(input: &Value, key: &str) -> Option<String> {
    match input.get(key) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn optional_bool(input: &Value, key: &str) -> Option<bool> {
    input.get(key).and_then(Value::as_bool)
}

fn optional_i64(input: &Value, key: &str) -> Option<i64> {
    input.get(key).and_then(Value::as_i64)
}

#[cfg(test)]
mod tests;
