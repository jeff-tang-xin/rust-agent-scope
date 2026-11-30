//! 单个工具调用的执行：权限门控 → 会话事件 → 执行 → ToolResult 三段事件。

use super::*;
use super::stream::RunContext;

impl ReActAgent {
    /// 执行单个工具调用：权限门控 → 会话事件 → 执行 → ToolResult 三段事件。
    ///
    /// "模型发起了什么调用"已由 reasoning 阶段的 ToolCall 三段事件表达
    /// （对齐 Java：执行开始由 ToolResultStart 承担，不重复发 ToolCallStart）。
    ///
    /// 会话事件严格按 Java 的顺序写：`action/start` → `tool/decision` →
    /// `tool/dispatch`（仅放行时）→ …执行… → `action/end`。
    /// `dispatch` 没有配对的 `action/end` 就是「结果未知」，重放会把它钉在
    /// `uncertain_tool_calls` 上，逼调用方先对账而不是猜。
    pub(super) async fn execute_tool(
        &self,
        ctx: &RunContext,
        id: &str,
        name: &str,
        input: &Value,
        decision: PermissionDecision,
        repeated_call: bool,
    ) -> Result<()> {
        // 工具调用上下文：reply_id / 调用 id / agent 身份 / 事件出口
        // （对应 Java ToolExecutionContext + ToolEmitter 注入）
        let tool_ctx = ToolContext {
            reply_id: ctx.reply_id.clone(),
            tool_call_id: id.to_string(),
            tool_name: name.to_string(),
            agent_id: self.name.clone(),
            agent_name: self.name.clone(),
            session_id: ctx.runtime.session_id().unwrap_or_default().to_string(),
            user_id: ctx.runtime.user_id().map(str::to_string),
            metadata: serde_json::Map::new(),
            emitter: ctx.tool_emitter(),
            // 元工具经它改写会话级激活组（ToolContextState.activated_groups）
            state: Some(ctx.state_handle()),
        };

        let action_id = Uuid::new_v4().to_string();
        if let Some(recorder) = &ctx.recorder {
            recorder.action_started(id, &action_id);
        }
        ctx.record(
            "action/start",
            serde_json::json!({
                "observation": {
                    "actionId": action_id,
                    "toolCallId": id,
                    "name": name,
                    "agentId": self.name,
                    "userId": ctx.runtime.user_id(),
                    "sessionId": ctx.runtime.session_id(),
                    "status": "started",
                },
                "toolCallId": id,
                "result": Value::Null,
            }),
        )?;

        // 权限门控：裁决由 acting 预裁决传入（`decide_permission`）；恢复路径对
        // 已批准的调用传 Allow 直执行（对齐 Java resume 的 direct execute）。
        // 非 Allow 以对应状态的结果回传给模型，由模型自行调整；工具执行失败
        // 同样不中断循环（对齐 Java ToolResultState 语义：denied 是独立状态，
        // 与执行错误 error 区分）。
        let allowed = matches!(decision, PermissionDecision::Allow);
        if allowed {
            // 执行前快照：工具一旦产生副作用，执行前的状态就是唯一的现场
            ctx.capture("before_tool")?;
        }
        ctx.record(
            "tool/decision",
            serde_json::json!({
                "toolCallId": id,
                "decision": if allowed { "allowed" } else { "denied" },
            }),
        )?;
        if allowed {
            ctx.record(
                "tool/dispatch",
                serde_json::json!({
                    "toolCallId": id,
                    "actionId": action_id,
                    "name": name,
                    "arguments": input,
                }),
            )?;
        }

        let output = match decision {
            PermissionDecision::Allow => {
                match self
                    .toolkit
                    .call_with_context(name, input.clone(), &tool_ctx)
                    .await
                {
                    Ok(out) => out,
                    // 挂起：工具要求外部执行（对齐 Java ToolSuspendException 语义）；
                    // 完整等待回路待 HITL 批次接入
                    Err(Error::ToolSuspended(msg)) => ToolOutput::suspended(msg),
                    Err(e) => ToolOutput::error(e.to_string()),
                }
            }
            PermissionDecision::Deny(reason) => {
                ToolOutput::denied(format!("permission denied: {reason}"))
            }
            // 正常流程下 RequireApproval 在 acting 预裁决时已被拦截挂起，
            // 不会走到这里；保留分支仅为 match 穷尽（防御性兜底）。
            PermissionDecision::RequireApproval => ToolOutput::denied(
                "permission denied: user approval required",
            ),
        };
        // 熔断提示：模型在原地打转（与上一轮完全相同的调用）且这次又失败时，
        // 在结果里明确要求换策略——否则「同样思考→同样调用→同样失败」会烧满
        // max_iters，用户看到的就是一串重复的思考卡片。
        let mut output = output;
        if repeated_call && output.state == crate::message::ToolResultState::Error {
            output.content.push_str(
                "

[system notice] This tool call is identical to your previous one and failed again. Do not retry the same call. Change the approach (different tool, different arguments, or gather more context first), or briefly explain the blocker to the user and stop.",
            );
        }
        let result_state = output.state;

        // ToolResult 三段事件：Start → 文本增量 → End(state)
        // （ToolOutput 当前为纯文本；多模态工具输出接入后在此分派 DataDelta）
        ctx.emit(AgentEventKind::ToolResultStart {
            reply_id: ctx.reply_id.clone(),
            tool_call_id: id.into(),
            tool_call_name: name.into(),
        })
        .await;
        ctx.emit(AgentEventKind::ToolResultTextDelta {
            reply_id: ctx.reply_id.clone(),
            tool_call_id: id.into(),
            tool_call_name: name.into(),
            delta: output.content.clone(),
        })
        .await;
        ctx.emit(AgentEventKind::ToolResultEnd {
            reply_id: ctx.reply_id.clone(),
            tool_call_id: id.into(),
            tool_call_name: name.into(),
            state: result_state,
        })
        .await;

        // 动作收尾：把结果块挂到动作上，重放据此清除「结果未知」。
        // 工具带回的图像（截图等）作为 Image 块追加进 output——会话历史里
        // 图跟 ToolResult 走（Anthropic 协议原生支持；OpenAI 由 formatter
        // 拆为紧随的 user 消息）。
        let mut output_blocks = vec![ContentBlock::Text {
            text: output.content.clone(),
        }];
        for image in &output.images {
            output_blocks.push(ContentBlock::Image {
                source: crate::message::Source::Base64 {
                    media_type: image.media_type.clone(),
                    data: image.data.clone(),
                },
                min_pixels: None,
                max_pixels: None,
            });
        }
        let result_block = ContentBlock::ToolResult {
            id: id.to_string(),
            name: name.to_string(),
            output: output_blocks.clone(),
            state: result_state,
            execution_details: output.execution_details.clone(),
        };
        ctx.record(
            "action/end",
            serde_json::json!({ "toolCallId": id, "result": result_block }),
        )?;

        // 进对话历史的结果消息：直接构造（带图时 output 含 Image 块，
        // Msg::tool_result 只支持纯文本）。
        let result = Msg::new(
            Role::Tool,
            &self.name,
            vec![ContentBlock::ToolResult {
                id: id.to_string(),
                name: name.to_string(),
                output: output_blocks,
                state: result_state,
                execution_details: output.execution_details.clone(),
            }],
        );
        ctx.push(result);
        Ok(())
    }
}

/// 提取输入消息里的权限确认结果（metadata `agentscope_confirm_results`，
/// 对齐 Java `Msg.METADATA_CONFIRM_RESULTS` + `extractConfirmResults`）。
pub(super) fn extract_confirm_results(msgs: &[Msg]) -> Vec<ConfirmResult> {
    let mut collected = Vec::new();
    for msg in msgs {
        let Some(raw) = msg
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.as_object())
            .and_then(|object| object.get(crate::message::metadata_keys::CONFIRM_RESULTS))
        else {
            continue;
        };
        match serde_json::from_value::<Vec<ConfirmResult>>(raw.clone()) {
            Ok(results) => collected.extend(results),
            Err(_) => continue,
        }
    }
    collected
}

/// 消息是否携带权限确认结果（这类消息是「对未决请求的答复」，不进对话历史；
/// 与 `session::execution` 的同名判定同源）。
pub(super) fn has_confirm_results(message: &Msg) -> bool {
    message
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.as_object())
        .map(|object| object.contains_key(crate::message::metadata_keys::CONFIRM_RESULTS))
        .unwrap_or(false)
}
