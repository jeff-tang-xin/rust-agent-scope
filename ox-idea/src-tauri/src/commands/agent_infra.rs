//! IPC commands of `ide_host::ops::agent_infra` (the shared implementation):
//! 设置页「Agent 基础设施」面板——skills / 记忆 / blackboard 的查看、修复、删除，
//! 以及 MCP server 目录清单的只读列表。

use crate::state::AppState;
use ide_core::IdeResult;
use ide_host::ops::agent_infra::{
    BlackboardView, InfraSource, McpServerEntry, MemoryFile, SkillEntry,
};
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
