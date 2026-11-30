//! 权限裁决与人工确认：`decide_permission` 是全部工具调用的唯一裁决出口（对应 Java
//! `evaluateOne`）；确认结果按内容绑定回放（批 A 不能跑 B），孤儿调用补齐也在本文件。

use super::*;
use super::stream::RunContext;

impl ReActAgent {
    /// 权限裁决（对齐 Java `evaluateOne`）：会话权限上下文非 trivial（配置了规则
    /// 或非默认模式）时走规则引擎；trivial 时退化为 `PermissionChecker`——builder
    /// 默认 [`crate::permission::RequireApprovalAll`]（fail-closed：忘了配权限 =
    /// 每条调用都要人确认，而不是静默放行），测试/离线场景显式装配 `AllowAll`。
    /// 开启 `without_permission_prompts` 的 agent 在这一个出口把两条路径的
    /// `RequireApproval` 统一降级为带说明的 `Deny`。
    /// 引擎在锁外裁决：锁内只 clone 快照，避免 std Mutex 跨 await 持有。
    pub(super) async fn decide_permission(
        &self,
        ctx: &RunContext,
        name: &str,
        input: &Value,
    ) -> PermissionDecision {
        let permission_context = ctx
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .permission_context
            .clone();
        let decision = if permission_context.is_trivial() {
            self.permission.check(name, input).await
        } else {
            let tool = self.toolkit.get(name).map(|tool| tool.as_ref());
            PermissionEngine::new(permission_context)
                .check(tool, name, input)
                .await
        };
        // 没有审批通道的 agent（子代理、后台任务）在这一个出口统一降级：
        // trivial（检查器）与非 trivial（引擎）两条路径都经过这里。
        if self.no_permission_prompts {
            decision.without_prompt(name)
        } else {
            decision
        }
    }

    /// 把 context 里指定 id 的 ToolUse 块标记为目标状态（对齐 Java
    /// `MessageUtils.replaceToolUseBlocks` + `ToolUseBlock.withState`）。
    pub(super) fn mark_tool_call_state(
        &self,
        ctx: &RunContext,
        id: &str,
        target: ToolCallState,
    ) -> Result<()> {
        let mut state = ctx.state.lock().unwrap_or_else(|error| error.into_inner());
        'outer: for msg in state.context.iter_mut().rev() {
            for block in msg.content.iter_mut() {
                if let ContentBlock::ToolUse {
                    id: block_id,
                    state: block_state,
                    ..
                } = block
                {
                    if block_id == id {
                        *block_state = Some(target);
                        break 'outer;
                    }
                }
            }
        }
        Ok(())
    }

    /// 取会话里指定 id、处于 ASKING 状态的那份工具调用（name / input 以会话为准）。
    /// 不存在或不在 ASKING 返回 `None`。
    pub(super) fn asking_tool_call(&self, ctx: &RunContext, id: &str) -> Option<ToolCallSpec> {
        let state = ctx.state.lock().unwrap_or_else(|error| error.into_inner());
        for msg in state.context.iter().rev() {
            for block in &msg.content {
                if let ContentBlock::ToolUse {
                    id: block_id,
                    name,
                    input,
                    state: Some(ToolCallState::Asking),
                    ..
                } = block
                {
                    if block_id == id {
                        return Some(ToolCallSpec {
                            id: id.to_string(),
                            name: name.clone(),
                            input: input.clone(),
                        });
                    }
                }
            }
        }
        None
    }

    /// 应用权限 HITL 确认结果（对齐 Java `applyConfirmResults`）：
    /// 批准 → ToolUse 块升 ALLOWED + 建议规则写进会话权限上下文，随后直接执行
    /// （对齐 Java resume 的 direct execute，不再过权限门）；拒绝 → 写 DENIED
    /// 工具结果（完整 denied 生命周期）。确认只能引用当前 ASKING 的调用，且
    /// name / input 必须与会话里挂起的那份**完全一致**（对齐 Java
    /// `validateAndAcceptConfirmResults` 的「只能引用 ASKING」，并补上内容绑定）：
    /// 批准的只能是被挂起的那一次调用，调用方（UI / MCP 客户端）不能借「批准 A」
    /// 之机换一份 input 执行 B——直接执行存着的那份，不信任确认结果里的内容。
    pub(super) async fn apply_confirm_results(&self, ctx: &RunContext, results: Vec<ConfirmResult>) -> Result<()> {
        let mut approved: Vec<ToolCallSpec> = Vec::new();
        for result in results {
            let ContentBlock::ToolUse {
                id,
                name,
                input,
                ..
            } = result.tool_call
            else {
                continue;
            };
            let Some(pending) = self.asking_tool_call(ctx, &id) else {
                return Err(Error::InvalidInput(format!(
                    "confirm result references a tool call that is not asking: {id}"
                )));
            };
            if pending.name != name || pending.input != input {
                return Err(Error::InvalidInput(format!(
                    "confirm result for tool call {id} does not match the suspended call \
                     (name or input changed): refusing to run a different call than the one approved"
                )));
            }
            if result.confirmed {
                // 建议规则写进会话权限上下文（对齐 Java `permissionEngine.addRule`；
                // Rust 侧引擎每次从状态快照构造，写状态即对后续裁决生效）
                if let Some(rules) = result.rules {
                    let mut state = ctx.state.lock().unwrap_or_else(|error| error.into_inner());
                    // add_allow_rule 自带「移除同工具 ask」语义（用户显式授权
                    // 覆盖项目 ask 配置，否则「始终允许」对 ask 工具永不生效）。
                    for rule in rules {
                        state.permission_context.add_allow_rule(rule);
                    }
                }
                self.mark_tool_call_state(ctx, &id, ToolCallState::Allowed)?;
                approved.push(ToolCallSpec { id, name, input });
            } else {
                let reason = result
                    .reason
                    .unwrap_or_else(|| "Permission denied by user".to_string());
                self.execute_tool(
                    ctx,
                    &id,
                    &name,
                    &input,
                    PermissionDecision::Deny(reason),
                    false,
                )
                .await?;
            }
        }
        // 同类自动通过：用户批准了某工具的一次调用，同批次仍挂起的同名工具
        // 调用一并放行——同一批次的权限语义相同（如并行发出的多个 edit_file），
        // 逐个确认只会逼用户连点 N 次「批准」、且每次恢复一轮。拒绝不受影响
        // （仍逐个生效）；不同名工具（如混在批里的 delete_file）不自动放行。
        if !approved.is_empty() {
            let approved_names: Vec<String> = approved.iter().map(|c| c.name.clone()).collect();
            let mut auto: Vec<ToolCallSpec> = Vec::new();
            {
                let mut state = ctx.state.lock().unwrap_or_else(|error| error.into_inner());
                // ask 配置的工具不参与同批放行：项目/用户配置的「每次确认」
                // 语义优先于批量便利——如 db_dml 每条 DML 影响面不同，批准
                // 一条不代表放行同批其余（显式逐条批准不受影响）。
                let ask_guarded: Vec<String> = approved_names
                    .iter()
                    .filter(|n| state.permission_context.ask_rules.contains_key(*n))
                    .cloned()
                    .collect();
                for msg in state.context.iter_mut() {
                    for block in msg.content.iter_mut() {
                        if let ContentBlock::ToolUse {
                            id,
                            name,
                            input,
                            state: block_state,
                            ..
                        } = block
                        {
                            if matches!(block_state, Some(ToolCallState::Asking))
                                && approved_names.contains(name)
                                && !ask_guarded.contains(name)
                            {
                                *block_state = Some(ToolCallState::Allowed);
                                auto.push(ToolCallSpec {
                                    id: id.clone(),
                                    name: name.clone(),
                                    input: input.clone(),
                                });
                            }
                        }
                    }
                }
            }
            approved.extend(auto);
        }
        for call in approved {
            self.execute_tool(
                ctx,
                &call.id,
                &call.name,
                &call.input,
                PermissionDecision::Allow,
                false,
            )
            .await?;
        }
        Ok(())
    }

    /// 取历史中最后一条 assistant 消息（对齐 Java `MessageUtils.lastAssistantMessage`）。
    pub(super) fn last_assistant_message(&self, ctx: &RunContext) -> Option<Msg> {
        let state = ctx.state.lock().unwrap_or_else(|error| error.into_inner());
        state
            .context
            .iter()
            .rev()
            .find(|msg| msg.role == crate::message::Role::Assistant)
            .cloned()
    }

    /// 为历史中的孤儿工具调用合成错误结果（对应 Java `maybePatchPendingToolCalls`）。
    ///
    /// 孤儿 = 最后一条 assistant 消息里有 `tool_use`，但历史中没有配对的
    /// `tool_result`。成因：工具执行前进程退出、回合被中断、权限确认后未续跑。
    /// 留着不管，下一次模型请求会因缺 `tool_call_id` 配对被协议层判非法（400）。
    ///
    /// 处理规则（对齐 Java）：
    /// - 只看**最后一条** assistant 消息的 `tool_use`（更早的批次已成对）；
    /// - 跳过 `ASKING` 的调用——它们等的是用户确认，尚未执行，抹掉会破坏 HITL；
    /// - 本次调用已自带工具结果时不补齐（真实结果优先，绝不覆盖）；
    /// - 合成结果是**错误**状态，不是成功——不伪造执行结论。
    pub(super) fn patch_pending_tool_calls(&self, ctx: &RunContext) -> Result<()> {
        let pending = {
            let state = ctx.state.lock().unwrap_or_else(|error| error.into_inner());
            crate::message::extract_pending_tool_calls(&state.context)
        };
        if pending.is_empty() {
            return Ok(());
        }
        // 只补「非 ASKING」的调用：ASKING 还在等用户确认，等确认结果落地后
        // 由 apply_confirm_results 正常执行或拒绝。
        let orphan: Vec<ContentBlock> = pending
            .into_iter()
            .filter(|block| {
                !matches!(
                    block,
                    ContentBlock::ToolUse {
                        state: Some(crate::message::ToolCallState::Asking),
                        ..
                    }
                )
            })
            .collect();
        if orphan.is_empty() {
            return Ok(());
        }
        let mut patched = Vec::new();
        for block in orphan {
            let ContentBlock::ToolUse { id, name, .. } = block else {
                continue;
            };
            let message = Msg::tool_result(
                &self.name,
                &id,
                &name,
                format!(
                    "Previous tool execution failed or was interrupted. Tool: {name}"
                ),
                crate::message::ToolResultState::Error,
            );
            // 对应的 tool_use 标记为已结束：它不会再被执行。
            {
                let mut state = ctx.state.lock().unwrap_or_else(|error| error.into_inner());
                for msg in state.context.iter_mut() {
                    for block in msg.content.iter_mut() {
                        if let ContentBlock::ToolUse {
                            id: block_id,
                            state: block_state,
                            ..
                        } = block
                        {
                            if block_id == &id {
                                *block_state = Some(crate::message::ToolCallState::Finished);
                            }
                        }
                    }
                }
            }
            ctx.push(message.clone());
            patched.push(message);
        }
        if patched.is_empty() {
            return Ok(());
        }
        // 补齐是「历史事实」，必须落进会话日志，否则重启后又是孤儿。
        ctx.capture("pending_tool_calls_patched")?;
        for message in patched {
            if let Some(recorder) = &ctx.recorder {
                recorder.append(
                    "tool/result",
                    serde_json::json!({ "message": message, "synthetic": true }),
                )?;
            }
        }
        Ok(())
    }
}
