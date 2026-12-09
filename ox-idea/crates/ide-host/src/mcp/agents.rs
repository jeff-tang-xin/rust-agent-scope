//! 内置专属只读工具：内置 agent 读取宿主侧的 agent 任务表、任务时间线（含子智能体）
//! 与被截断的工具完整输出——看清自己在 IDE 里的呈现、复盘子智能体的错误、核对其它
//! agent 会话的进展。全部走 `Project.agents`（ide_agent::AgentManager）的只读 API：
//! 不换事件 sink、不发 prompt、不取消——操控（send_prompt / steer / cancel）等
//! HITL 规则另定后再加。

use super::tool::{Call, Output, Param, ParamType, Tool};
use ide_core::{IdeError, IdeResult};
use serde_json::json;

/// `agent_read_outputs` 单次返回的行数：缺省与上限。
const DEFAULT_LINES: i64 = 400;
const MAX_LINES: i64 = 2000;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new(
            "agent_list_tasks",
            "Lists the agent tasks of this project (every ACP session the IDE runs: the built-in agent \
and external agents alike), newest first. Items are the IDE's task records: id, title, provider, \
model, status (starting / running / needsInput / ready / failed / limited / archived), isolation, \
cwd, branch, baseCommit, error, createdMs, updatedMs, config, commands, usage, queue. Read-only: \
does not prompt, steer or cancel anything. Take an id into agent_read_timeline.",
            list_tasks,
        ),
        Tool::new(
            "agent_read_timeline",
            "Returns the IDE timeline of an agent task: the entries the user sees in the UI, in order \
— user messages, agent messages and thoughts, tool calls (id, title, kind, status, input, output, \
diffs), plan cards and subagent cards (id, title, status, error, prompt, reply). A Subagent \
entry's id names that subagent's own timeline: pass it as `subagent` to read what the subagent \
did and where it failed. A Tool entry's output that ends in an `[output truncated: …]` notice \
names a spill file — read it with agent_read_outputs. Read-only.",
            read_timeline,
        )
        .param(Param::required("id", ParamType::String, "Task id from agent_list_tasks"))
        .param(Param::optional(
            "subagent",
            ParamType::String,
            "A Subagent entry's id: read that subagent's own timeline instead of the task's",
        )),
        Tool::new(
            "agent_read_outputs",
            "Returns the full output of a tool call that was truncated in the timeline (the \
`[output truncated: …]` notice at the end of that Tool entry's output). Only files the IDE \
spilled under the task's outputs directory are reachable — the call id is sanitized exactly as \
the spiller does, so nothing outside it can be read. Page with offset / limit; nextOffset is \
null once everything was returned.",
            read_outputs,
        )
        .param(Param::required("id", ParamType::String, "Task id from agent_list_tasks"))
        .param(Param::required(
            "toolCallId",
            ParamType::String,
            "The Tool entry's id whose output was truncated",
        ))
        .param(Param::optional("offset", ParamType::Integer, "1-based first line to return (default 1)"))
        .param(Param::optional("limit", ParamType::Integer, "Lines to return (default 400, max 2000)")),
    ]
}

async fn list_tasks(call: Call) -> IdeResult<Output> {
    let tasks = call.project.agents.tasks();
    Output::json(json!({ "tasks": tasks }))
}

async fn read_timeline(call: Call) -> IdeResult<Output> {
    let id = call.str("id")?;
    let subagent = call.opt_str("subagent")?;
    let entries = call.project.agents.entries(&id, subagent.clone())?;
    Output::json(json!({ "id": id, "subagent": subagent, "entries": entries }))
}

async fn read_outputs(call: Call) -> IdeResult<Output> {
    let id = call.str("id")?;
    let tool_call_id = call.str("toolCallId")?;
    let path = call.project.agents.output_path(&id, &tool_call_id)?;
    let offset = call.opt_i64("offset")?.unwrap_or(1).max(1) as usize;
    let limit = call.opt_i64("limit")?.unwrap_or(DEFAULT_LINES).clamp(1, MAX_LINES) as usize;
    call.host
        .blocking(move || {
            let text = std::fs::read_to_string(&path).map_err(|e| {
                IdeError::not_found(format!(
                    "no spilled output for tool call `{tool_call_id}` (the file exists only while \
that output is truncated in the timeline): {e}"
                ))
            })?;
            let total = text.lines().count();
            let lines: Vec<&str> = text.lines().skip(offset - 1).take(limit).collect();
            let next = (offset - 1 + lines.len() < total).then_some((offset + lines.len()) as i64);
            Output::json(json!({
                "path": path,
                "totalLines": total,
                "offset": offset,
                "nextOffset": next,
                "content": lines.join("\n"),
            }))
        })
        .await
}
