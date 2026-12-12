//! IPC commands of `ide_host::ops::agent_infra` (the shared implementation):
//! 设置页「Agent 基础设施」面板——skills / 记忆 / blackboard 的查看、修复、删除，
//! 以及 MCP server 目录的管理（清单查看、启停、增删、工具探测）。

use crate::state::AppState;
use ide_core::IdeResult;
use ide_host::ops::agent_infra::{BlackboardView, InfraSource, McpServerEntry, McpToolInfo, MemoryFile, SkillEntry};
use tauri::{State, Window};

#[tauri::command]
#[specta::specta]
pub fn agent_infra_skills(window: Window, state: State<'_, AppState>) -> IdeResult<Vec<SkillEntry>> {
    ide_host::ops::agent_infra::skills(&state.host, window.label())
}

#[tauri::command]
#[specta::specta]
pub fn agent_infra_delete_skill(
    window: Window,
    state: State<'_, AppState>,
    source: InfraSource,
    name: String,
) -> IdeResult<()> {
    ide_host::ops::agent_infra::delete_skill(&state.host, window.label(), source, &name)
}

#[tauri::command]
#[specta::specta]
pub fn agent_infra_memory_list(window: Window, state: State<'_, AppState>) -> IdeResult<Vec<MemoryFile>> {
    ide_host::ops::agent_infra::memory_list(&state.host, window.label())
}

#[tauri::command]
#[specta::specta]
pub fn agent_infra_memory_read(window: Window, state: State<'_, AppState>, name: String) -> IdeResult<String> {
    ide_host::ops::agent_infra::memory_read(&state.host, window.label(), &name)
}

#[tauri::command]
#[specta::specta]
pub fn agent_infra_memory_write(
    window: Window,
    state: State<'_, AppState>,
    name: String,
    content: String,
) -> IdeResult<()> {
    ide_host::ops::agent_infra::memory_write(&state.host, window.label(), &name, &content)
}

#[tauri::command]
#[specta::specta]
pub fn agent_infra_memory_delete(window: Window, state: State<'_, AppState>, name: String) -> IdeResult<()> {
    ide_host::ops::agent_infra::memory_delete(&state.host, window.label(), &name)
}

#[tauri::command]
#[specta::specta]
pub fn agent_infra_blackboard(window: Window, state: State<'_, AppState>) -> IdeResult<BlackboardView> {
    ide_host::ops::agent_infra::blackboard(&state.host, window.label())
}

#[tauri::command]
#[specta::specta]
pub fn agent_infra_blackboard_update(
    window: Window,
    state: State<'_, AppState>,
    id: u64,
    content: String,
) -> IdeResult<()> {
    ide_host::ops::agent_infra::blackboard_update(&state.host, window.label(), id, &content)
}

#[tauri::command]
#[specta::specta]
pub fn agent_infra_blackboard_delete(window: Window, state: State<'_, AppState>, id: u64) -> IdeResult<()> {
    ide_host::ops::agent_infra::blackboard_delete(&state.host, window.label(), id)
}

#[tauri::command]
#[specta::specta]
pub fn agent_infra_mcp_servers(window: Window, state: State<'_, AppState>) -> IdeResult<Vec<McpServerEntry>> {
    ide_host::ops::agent_infra::mcp_servers(&state.host, window.label())
}

#[tauri::command]
#[specta::specta]
pub fn agent_infra_mcp_toggle(
    window: Window,
    state: State<'_, AppState>,
    source: InfraSource,
    name: String,
    enabled: bool,
) -> IdeResult<()> {
    ide_host::ops::agent_infra::mcp_toggle(&state.host, window.label(), source, &name, enabled)
}

#[tauri::command]
#[specta::specta]
pub fn agent_infra_mcp_remove(
    window: Window,
    state: State<'_, AppState>,
    source: InfraSource,
    name: String,
) -> IdeResult<()> {
    ide_host::ops::agent_infra::mcp_remove(&state.host, window.label(), source, &name)
}

#[tauri::command]
#[specta::specta]
pub fn agent_infra_mcp_add(
    window: Window,
    state: State<'_, AppState>,
    source: InfraSource,
    name: String,
    config: String,
) -> IdeResult<()> {
    ide_host::ops::agent_infra::mcp_add(&state.host, window.label(), source, &name, &config)
}

/// async：探测要临时连接 server（stdio 启动 / HTTP 握手），耗时上限 CONNECT_TIMEOUT。
#[tauri::command]
#[specta::specta]
pub async fn agent_infra_mcp_tools(
    window: Window,
    state: State<'_, AppState>,
    source: InfraSource,
    name: String,
) -> IdeResult<Vec<McpToolInfo>> {
    ide_host::ops::agent_infra::mcp_tools(&state.host, window.label(), source, &name).await
}
