//! ReAct 主循环：`run`（一次执行的装配与收尾）→ `drive`（迭代）→ `reasoning` / `acting`。

use super::*;
use super::stream::{RunContext, StreamAggregator};
use super::tools::{extract_confirm_results, has_confirm_results};

impl ReActAgent {
    /// ReAct 主循环。`events` 为 Some 时推送事件；`streaming` 为 true 时
    /// reasoning 走模型流式接口并转发块级增量；`runtime` 是本调用的运行时上下文。
    pub(super) async fn run(
        &self,
        runtime: RuntimeContext,
        msgs: Vec<Msg>,
        events: Option<mpsc::Sender<AgentEvent>>,
        streaming: bool,
        execution: Option<Arc<Mutex<SessionExecution>>>,
    ) -> Result<Msg> {
        // 1) 定位槽位 → 排队 → 加载状态：顺序不能反，先排队再读才不会互相覆盖
        let (slot, entry, is_new) = self.slot_entry(&runtime).await?;
        // 同一槽位串行：两次并发运行共享一份状态与一条日志链，抢跑一定互相踩
        let _gate = entry.gate.lock().await;
        self.reload_state(&slot, &entry, is_new)?;
        let state = entry.state.clone();
        // 2) 打开记录器：打开失败说明历史有歧义（未对账/运行中/回合已完成），必须炸出
        // 执行命令的回合 id：记录器与收件箱必须对上同一个回合（对应 Java TURN_ID_KEY）
        let command_turn = execution
            .as_ref()
            .and_then(|execution| {
                execution
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .command()
                    .turn_id
                    .clone()
            });
        if execution.is_some() && command_turn.as_deref().map(str::is_empty) != Some(false) {
            return Err(Error::Session(SessionError::invalid(
                "execution command has no turn id",
            )));
        }
        let recorder = self.open_recorder(&slot, command_turn)?;
        if let Some(execution) = &execution {
            let Some(recorder) = recorder.as_ref() else {
                return Err(Error::Session(SessionError::invalid(
                    "session execution requires an event-log session backend",
                )));
            };
            // 持有写者租约时做准入校验（对应 Java prepare）；失败要关干净再传播。
            // 注意先把 Result 绑出来：if-let 条件里的 MutexGuard 临时值会活到整个
            // 块结束，块内再 lock 同一把锁就是自死锁。
            let prepared = execution
                .lock()
                .unwrap_or_else(|lock_error| lock_error.into_inner())
                .prepare(recorder);
            if let Err(error) = prepared {
                let _ = execution
                    .lock()
                    .unwrap_or_else(|lock_error| lock_error.into_inner())
                    .close(recorder);
                let _ = recorder.close();
                return Err(Error::Session(error));
            }
        }
        let ctx = RunContext::new(
            runtime,
            events,
            self.middlewares.event_filters(),
            state,
            recorder,
            execution,
            self.memory.clone(),
        );
        let outcome = self.drive(&ctx, msgs, streaming).await;
        ctx.finish_filters();
        // 3) 落状态：失败必须向上传播，不能把「写不进历史」伪装成成功
        let status = match &outcome {
            Ok(_) => "completed",
            Err(_) => "failed",
        };
        // 失败必须以事件形式外发：事件流此前只呈现过程，调用方拿到的只是
        // 「channel 关闭」，无法区分「正常结束」与「模型调用报错」，失败被静默
        // 吞掉。发出后再传播，调用方既有事件也有 Err。
        if let Err(error) = &outcome {
            ctx.emit(AgentEventKind::Error {
                reply_id: Some(ctx.reply_id.clone()),
                message: error.to_string(),
            })
            .await;
        }
        let state = ctx.snapshot();
        match &ctx.recorder {
            Some(recorder) => {
                // 先关执行（幂等：结算时已关过则无操作），再落终态
                if let Some(execution) = &ctx.execution {
                    let _ = execution
                        .lock()
                        .unwrap_or_else(|lock_error| lock_error.into_inner())
                        .close(recorder);
                }
                recorder.finish(&state, status)?
            }
            None => self.persist_state(&state)?,
        }
        // 4) 兼容镜像（尽力而为）
        ctx.mirror_history().await;
        // 5) 调用完成通知（对应 Java on_agent doOnComplete）：状态已落盘，
        //    中间件可在此 spawn fire-and-forget 的后台收尾（memory flush 等）。
        //    仅成功路径通知：失败时调用方拿到 Err，后台收尾没有意义。
        if outcome.is_ok() {
            let state_handle = ctx.state_handle();
            self.middlewares
                .notify_agent_complete(&ctx.runtime, &state_handle);
        }
        outcome
    }

    /// 循环主体：与 [`Self::run`] 分离，保证过滤器状态在任何出口都被清理。
    pub(super) async fn drive(&self, ctx: &RunContext, msgs: Vec<Msg>, streaming: bool) -> Result<Msg> {
        // onAgent：中间件可改写本次调用的输入消息
        let mut input = self.middlewares.apply_agent(&ctx.runtime, AgentInput::new(msgs));
        // onAgentStateReady：本次调用的状态就绪通知（可就地改写输入副本与状态）
        let state_handle = ctx.state_handle();
        self.middlewares
            .notify_state_ready(&ctx.runtime, &mut input.msgs, &state_handle);
        // 权限 HITL：输入里的确认答复先应用（批准/拒绝），再过滤掉不进对话历史
        // （对齐 Java `validateAndAcceptConfirmResults` + resume 滤掉确认答复）。
        let confirm_results = extract_confirm_results(&input.msgs);
        let had_confirm_results = !confirm_results.is_empty();
        if had_confirm_results {
            self.apply_confirm_results(ctx, confirm_results).await?;
        }
        // 历史里仍处于 ASKING（等授权）且没有结果的调用：
        // - 本次**没有**确认结果 → 显式失败（对齐 Java `validateAndAcceptConfirmResults`
        //   的 IllegalStateException）。继续推理会把未配对的 tool_use 带进模型请求 →
        //   协议层 400，报错还完全指不到「其实是缺一次授权」。
        // - 本次**有**确认结果但只覆盖了部分调用 → 剩余的继续等授权，本轮重新挂起
        //   （对齐 Java `resumeAgent` → `acting` → 权限门再次 ASK → 再次挂起）。
        let asking = {
            let state = ctx.state.lock().unwrap_or_else(|error| error.into_inner());
            crate::message::asking_tool_calls(&state.context)
        };
        if !asking.is_empty() {
            if !had_confirm_results {
                let summary = asking
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolUse { id, name, .. } => Some(format!("{name} (id={id})")),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                // 无确认结果也必须重新挂出审批事件：恢复的会话里，上一轮的
                // 确认卡片早已随进程消失，前端不知道有 pending 调用——只报错
                // 不给入口，用户既不能继续对话也无法批准，会话死锁。事件先发
                // （前端据此重建确认卡片），错误随后返回（保留指引语义）。
                ctx.emit(AgentEventKind::RequireUserConfirm {
                    reply_id: ctx.reply_id.clone(),
                    tool_calls: asking,
                })
                .await;
                return Err(Error::InvalidInput(format!(
                    "agent is paused for human-in-the-loop confirmation: the following tool call(s) \
                     are awaiting approval: [{summary}]. This call supplied no confirmation, so it \
                     cannot proceed; approve or deny the pending tool call(s) first."
                )));
            }
            // 部分批准：剩余调用仍待授权 → 重新挂起，等用户下一次裁决。
            ctx.emit(AgentEventKind::RequireUserConfirm {
                reply_id: ctx.reply_id.clone(),
                tool_calls: asking,
            })
            .await;
            let final_msg = self
                .last_assistant_message(ctx)
                .map(|msg| msg.with_generate_reason(GenerateReason::PermissionAsking))
                .unwrap_or_else(|| Msg::assistant(&self.name, Vec::new()));
            if let Some(recorder) = &ctx.recorder {
                recorder.result(&final_msg);
            }
            if let (Some(recorder), Some(execution)) = (&ctx.recorder, &ctx.execution) {
                execution
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .continue_or_close(recorder)
                    .map_err(Error::Session)?;
            }
            ctx.emit(AgentEventKind::AgentResult {
                result: final_msg.clone(),
            })
            .await;
            ctx.emit(AgentEventKind::AgentEnd {
                reply_id: ctx.reply_id.clone(),
            })
            .await;
            return Ok(final_msg);
        }
        for msg in &input.msgs {
            if has_confirm_results(msg) {
                continue;
            }
            ctx.push(msg.clone());
        }
        // 孤儿工具调用恢复（对齐 Java `maybePatchPendingToolCalls`）：
        // 历史里存在「有 tool_use 无 tool_result」的调用时，下一次模型请求会被
        // OpenAI 兼容协议判非法（assistant 的 tool_calls 缺配对的 tool 消息），
        // 直接 400。开启开关后，在推理前为这些调用各合成一条**错误**结果。
        //
        // 时机：必须在确认结果落定之后（否则会把「用户马上要确认的调用」当成
        // 孤儿抹掉，破坏 HITL 语义），也必须在任何模型请求之前。
        if self.enable_pending_tool_recovery {
            self.patch_pending_tool_calls(ctx)?;
        } else {
            // 恢复关闭且孤儿仍在 → 显式失败（对齐 Java `doCallInner` 末段
            // 的 IllegalStateException：「Pending tool calls exist without results.
            // Enable enablePendingToolRecovery or provide tool results.」）。
            // 不显式拦住的话，请求会带着未配对的 tool_use 打到模型，得到的 400
            // 完全指不到真正原因——用户看到的是「模型报错」而不是「历史里有个
            // 没跑完的工具调用」。
            let pending = {
                let state = ctx.state.lock().unwrap_or_else(|error| error.into_inner());
                crate::message::pending_tool_use_ids(&state.context)
            };
            if !pending.is_empty() {
                return Err(Error::InvalidInput(format!(
                    "pending tool calls exist without results: [{}]. Enable pending tool \
                     recovery, or provide the tool results for these calls.",
                    pending.join(", ")
                )));
            }
        }
        // 会话开始：基线 / 运行 / 回合 / 输入
        // 执行命令驱动时，日志里记录的是命令准入后的输入（resume 会滤掉确认答复）
        if let Some(recorder) = &ctx.recorder {
            let inputs = match &ctx.execution {
                Some(execution) => execution
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .inputs()
                    .to_vec(),
                None => input.msgs.clone(),
            };
            recorder.start(&inputs, &ctx.snapshot())?;
        }
        ctx.emit(AgentEventKind::AgentStart {
            reply_id: ctx.reply_id.clone(),
            session_id: ctx.runtime.session_id().map(str::to_string),
            name: self.name.clone(),
            role: "assistant".into(),
        })
        .await;

        // 空响应重试计数：reasoning 模型偶发只输出 thinking、正文为空且无
        // 工具调用（见下方防御），限重试一次防循环。
        let mut empty_retries = 0usize;
        for iteration in 0..self.max_iters {
            // 一步 = 一轮 reasoning（+ acting）。步边界是恢复时的最小定位单位。
            ctx.step(iteration)?;
            // 每步开始前注入收件箱里的 steer / inject 消息（对应 Java beforeStep）
            if let (Some(recorder), Some(execution)) = (&ctx.recorder, &ctx.execution) {
                let mut state = ctx.state.lock().unwrap_or_else(|error| error.into_inner());
                execution
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .before_step(recorder, &mut state)
                    .map_err(Error::Session)?;
            }
            // 运行中插入（steer）：Legacy 模式（无 execution 链路）的步边界注入，
            // 语义与上面 inbox steer 一致——插入消息当步生效，而非等调用结束。
            for msg in self.take_steers_for(ctx.runtime.session_id()) {
                ctx.push(msg);
                ctx.capture("steer_injected")?;
            }
            // 每步边界落盘（Legacy）：cancel/abort 直接杀 future，turn 末尾的
            // persist_state 不会执行——只在调用结束保存的话，被中断轮次的全部
            // 产物（含 steer 介入消息）会随下次重载回退丢失，表现为「介入后
            // 失忆」。每步保存一次，中断最多丢当前步。失败不终止任务（turn
            // 结束还有一次保存兜底）。
            if self.history_mode == SessionHistoryMode::Legacy {
                let _ = self.persist_state(&ctx.snapshot());
            }
            // 迭代边界异步钩子（对应 Java 每轮 onReasoning 的检查点，如压缩）：
            // 在 reasoning 之前执行；失败即终止调用（钩子自行决定是否降级）。
            if let Some(hook) = &self.iteration_hook {
                hook(&ctx.runtime, &ctx.state, false, ctx.events.0.as_ref()).await?;
                // 钩子可能改写上下文（压缩提交）：立即再落盘一次。上面的步边界
                // persist 在钩子之前——压缩结果原本要等下一步边界/回合末才持久化，
                // 期间进程重启/被杀会丢掉压缩，下次重载满上下文又触发压缩
                // （「自动压缩刚完成，输入几个字又压缩」的成因之一）。
                if self.history_mode == SessionHistoryMode::Legacy {
                    let _ = self.persist_state(&ctx.snapshot());
                }
            }
            let assistant = match self.reasoning(ctx, streaming).await {
                Ok(msg) => msg,
                Err(error) => {
                    // 上下文溢出恢复（对应 Java CompactionMiddleware.overflowRecovery）：
                    // 以 forced=true 调钩子做最激进压缩后，同轮重试一次 reasoning；
                    // 仍失败（或无钩子/非溢出错误）则照常传播。
                    let recoverable =
                        self.iteration_hook.is_some() && is_context_overflow_error(&error);
                    if !recoverable {
                        return Err(error);
                    }
                    if let Some(hook) = &self.iteration_hook {
                        hook(&ctx.runtime, &ctx.state, true, ctx.events.0.as_ref()).await?;
                        // 强制压缩结果同样立即落盘（防重试 reasoning 期间重启丢失）。
                        if self.history_mode == SessionHistoryMode::Legacy {
                            let _ = self.persist_state(&ctx.snapshot());
                        }
                    }
                    self.reasoning(ctx, streaming).await?
                }
            };
            if assistant.tool_uses().is_empty() {
                // 空响应防御：模型偶发只产出 thinking、正文为空且无工具调用——
                // 直接当最终回复会让回合「无疾而终」（前端无任何可见输出）。
                // 注入提示重试一次；仍空则照常结束（前端有占位兜底）。
                if assistant.text().trim().is_empty() && empty_retries == 0 {
                    empty_retries += 1;
                    ctx.push(Msg::user(
                        "system",
                        "你的上一条回复没有正文内容（可能只有思考过程）。请直接给出最终回答。",
                    ));
                    continue;
                }
                // 无工具调用 → 最终回复（携带停止原因，对齐 Java GenerateReason）
                let final_msg = assistant.with_generate_reason(GenerateReason::ModelStop);
                // 落进对话真相的必须是带 reason 的那条，否则历史与返回值不一致
                ctx.push(final_msg.clone());
                if let Some(recorder) = &ctx.recorder {
                    recorder.result(&final_msg);
                }
                // 回合结算：还有未消费的 steer 就继续下一轮（对应 Java settleSession）
                if let (Some(recorder), Some(execution)) = (&ctx.recorder, &ctx.execution) {
                    let again = execution
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .continue_or_close(recorder)
                        .map_err(Error::Session)?;
                    if again {
                        continue;
                    }
                }
                ctx.emit(AgentEventKind::AgentResult {
                    result: final_msg.clone(),
                })
                .await;
                ctx.emit(AgentEventKind::AgentEnd {
                    reply_id: ctx.reply_id.clone(),
                })
                .await;
                return Ok(final_msg);
            }
            ctx.push(assistant.clone());
            if self.acting(ctx, &assistant).await? {
                // 权限 HITL 挂起：本轮终止，等用户确认（对齐 Java ASKING pause，
                // caller MUST supply confirmations）。回合正常结算：状态已落盘，
                // ASKING 块在 context 里；确认结果随下一次 call 的
                // `CONFIRM_RESULTS` metadata 传入。
                let final_msg = assistant.with_generate_reason(GenerateReason::PermissionAsking);
                if let Some(recorder) = &ctx.recorder {
                    recorder.result(&final_msg);
                }
                if let (Some(recorder), Some(execution)) = (&ctx.recorder, &ctx.execution) {
                    execution
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .continue_or_close(recorder)
                        .map_err(Error::Session)?;
                }
                ctx.emit(AgentEventKind::AgentResult {
                    result: final_msg.clone(),
                })
                .await;
                ctx.emit(AgentEventKind::AgentEnd {
                    reply_id: ctx.reply_id.clone(),
                })
                .await;
                return Ok(final_msg);
            }
        }

        ctx.emit(AgentEventKind::ExceedMaxIters {
            reply_id: ctx.reply_id.clone(),
            max_iters: self.max_iters as u32,
            current_iter: self.max_iters as u32,
        })
        .await;
        // 终态由 `run` 统一写 `failed`（Java 侧 MAX_ITERATIONS 也是 failed outcome）
        Err(Error::MaxIterations(self.max_iters))
    }

    /// 一轮 reasoning：组请求 → 中间件改写 → 模型调用（流式/非流式）→ 聚合为 assistant 消息。
    pub(super) async fn reasoning(&self, ctx: &RunContext, streaming: bool) -> Result<Msg> {
        // system prompt 走管道模式（多个中间件依次串联）
        let sys_prompt = self
            .middlewares
            .apply_system_prompt(&ctx.runtime, self.sys_prompt.clone());
        let history = ctx.history();
        let mut messages = Vec::with_capacity(history.len() + 1);
        messages.push(Msg::system(&self.name, &sys_prompt));
        messages.extend(history);

        // onReasoning：改写本轮消息与生成参数
        // 工具 schema 按会话激活集过滤（ToolContextState.activated_groups 是真相，
        // 元工具上一轮的装备结果在这里生效；对应 Java `getToolSchemas(activeGroups)`）
        let active_groups: Vec<String> = ctx
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .tool_context
            .activated_groups()
            .to_vec();
        let reasoning = self.middlewares.apply_reasoning(
            &ctx.runtime,
            ReasoningInput {
                messages,
                options: GenerateOptions {
                    tools: self.toolkit.schemas_with(&active_groups),
                    ..Default::default()
                },
            },
        );

        // onModelCall：发出前的最后一道改写（可替换模型实例）
        let call = self.middlewares.apply_model_call(
            &ctx.runtime,
            ModelCallInput::new(reasoning.messages, reasoning.options, self.model.clone()),
        );
        let model = call.model;

        // 模型调用前拍一次状态快照（对应 Java prepareModel 的 `state/checkpoint{before_model}`）：
        // 请求发出后进程若消失，快照是判断「这轮是否已发生过」的唯一依据。
        ctx.capture("before_model")?;

        ctx.emit(AgentEventKind::ModelCallStart {
            reply_id: ctx.reply_id.clone(),
        })
        .await;

        let request = ChatRequest {
            messages: call.messages,
            options: call.options,
        };

        let content: Vec<ContentBlock> = if streaming {
            let mut rx = model.call_stream(request).await?;
            let mut aggregator = StreamAggregator::new();
            while let Some(event) = rx.recv().await {
                aggregator.absorb(ctx, event?).await;
            }
            aggregator.blocks
        } else {
            let response = model.call(request).await?;
            ctx.emit(AgentEventKind::ModelCallEnd {
                reply_id: ctx.reply_id.clone(),
                usage: response.usage,
            })
            .await;
            response.content
        };

        Ok(Msg::assistant(&self.name, content))
    }

    /// 一轮 acting：中间件改写待执行的工具调用后逐个���行，结果写回状态。
    ///
    /// 大批次检查点（`acting_batch_checkpoint`，0 = 关闭）：单条 assistant 消息
    /// 发起的调用数超过步长时，只执行前 N 个；其余调用本轮不执行，以「未执行」
    /// 占位结果收尾（保持 tool_use/result 配对合法），并注入一条框架事实快照。
    /// 每回合最多拆批一次：模型看过快照后重新发起的调用是明确决定，全量执行。
    /// 模型在下一轮 reasoning 看到快照后自行决定是否重新发起剩余调用——这是
    /// 自省时机（框架在批次中间递镜子），不是调用上限：没有调用被拒绝或丢弃。
    pub(super) async fn acting(&self, ctx: &RunContext, assistant: &Msg) -> Result<bool> {
        let tool_calls: Vec<ToolCallSpec> = assistant
            .tool_uses()
            .into_iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, name, input, .. } => Some(ToolCallSpec {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                }),
                _ => None,
            })
            .collect();
        let input = self
            .middlewares
            .apply_acting(&ctx.runtime, ActingInput { tool_calls });
        // 原地打转检测：本轮工具调用与上一条 assistant 的完全一致（name+input
        // 逐个相同）说明模型在重复同一动作——多半是工具反复失败后固执重试。
        // 给这轮的失败结果附加换策略提示，打破「思考→失败→同样思考」循环。
        let repeated_calls = {
            let state = ctx.state.lock().unwrap_or_else(|error| error.into_inner());
            let last_assistant = state
                .context
                .iter()
                .rev()
                .find(|msg| msg.role == crate::message::Role::Assistant);
            match last_assistant {
                Some(prev) => {
                    let prev_uses = prev.tool_uses();
                    !input.tool_calls.is_empty()
                        && prev_uses.len() == input.tool_calls.len()
                        && prev_uses.iter().zip(input.tool_calls.iter()).all(|(a, b)| {
                            matches!(
                                (a, b),
                                (
                                    ContentBlock::ToolUse { name: an, input: ai, .. },
                                    ToolCallSpec { name: bn, input: bi, .. }
                                ) if an == bn && ai == bi
                            )
                        })
                }
                None => false,
            }
        };
        // 大批次检查点（自省时机，每回合最多一次）：单条消息发起的调用数超过
        // 步长且本回合尚未拆过批时，只执行前 N 个；其余调用本轮不执行、以
        // 「未执行」占位结果收尾（见方法文档）。模型看过快照后的重发是它看完
        // 事实后的明确决定——全量执行，不再拆。
        let checkpoint = self.acting_batch_checkpoint;
        let batch_total = input.tool_calls.len();
        let checkpoint_used = {
            let state = ctx.state.lock().unwrap_or_else(|error| error.into_inner());
            turn_has_batch_checkpoint(&state.context)
        };
        let should_split = checkpoint > 0 && batch_total > checkpoint && !checkpoint_used;
        let (execute_now, deferred) = if should_split {
            let mut now = input.tool_calls;
            let deferred = now.split_off(checkpoint);
            (now, deferred)
        } else {
            (input.tool_calls, Vec::new())
        };
        let executed_names: Vec<String> =
            execute_now.iter().map(|call| call.name.clone()).collect();
        // 批量预裁决（对齐 Java `evaluatePermissions`）：RequireApproval 的调用
        // 标 ASKING 挂起、不执行；其余按裁决执行。
        let mut asking: Vec<ContentBlock> = Vec::new();
        for call in execute_now {
            let decision = self.decide_permission(ctx, &call.name, &call.input).await;
            if matches!(decision, PermissionDecision::RequireApproval) {
                self.mark_tool_call_state(ctx, &call.id, ToolCallState::Asking)?;
                asking.push(ContentBlock::ToolUse {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    input: call.input.clone(),
                    state: Some(ToolCallState::Asking),
                    content: None,
                });
                continue;
            }
            self.execute_tool(ctx, &call.id, &call.name, &call.input, decision, repeated_calls)
                .await?;
        }
        if !deferred.is_empty() {
            // 占位结果必须先于任何返回路径写回：协议要求每个 tool_use 都有
            // 配对结果，否则下一轮模型请求直接 400。
            self.defer_batch_checkpoint_calls(ctx, &deferred).await?;
        }
        if !asking.is_empty() {
            // 权限 HITL：挂起等待用户确认（对齐 Java `RequireUserConfirmEvent`）；
            // 确认结果经 metadata `CONFIRM_RESULTS` 随下一次 call 传入。
            // 确认挂起时不注入检查点快照（占位结果自带说明），避免两种
            // 「暂停」混在一起。
            ctx.emit(AgentEventKind::RequireUserConfirm {
                reply_id: ctx.reply_id.clone(),
                tool_calls: asking,
            })
            .await;
            return Ok(true);
        }
        if !deferred.is_empty() {
            ctx.push(self.render_batch_checkpoint_note(
                ctx,
                batch_total,
                &executed_names,
                &deferred,
            ));
        }
        Ok(false)
    }

    /// 为检查点未执行的调用写入占位结果并结算前端事件（不留悬挂的 started）。
    async fn defer_batch_checkpoint_calls(
        &self,
        ctx: &RunContext,
        deferred: &[ToolCallSpec],
    ) -> Result<()> {
        for call in deferred {
            ctx.emit(AgentEventKind::ToolResultStart {
                reply_id: ctx.reply_id.clone(),
                tool_call_id: call.id.clone(),
                tool_call_name: call.name.clone(),
            })
            .await;
            ctx.emit(AgentEventKind::ToolResultTextDelta {
                reply_id: ctx.reply_id.clone(),
                tool_call_id: call.id.clone(),
                tool_call_name: call.name.clone(),
                delta: DEFERRED_TOOL_RESULT_TEXT.to_string(),
            })
            .await;
            ctx.emit(AgentEventKind::ToolResultEnd {
                reply_id: ctx.reply_id.clone(),
                tool_call_id: call.id.clone(),
                tool_call_name: call.name.clone(),
                state: crate::message::ToolResultState::Error,
            })
            .await;
            ctx.push(Msg::new(
                Role::Tool,
                &self.name,
                vec![ContentBlock::ToolResult {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    output: vec![ContentBlock::Text {
                        text: DEFERRED_TOOL_RESULT_TEXT.to_string(),
                    }],
                    state: crate::message::ToolResultState::Error,
                    execution_details: None,
                }],
            ));
        }
        Ok(())
    }

    /// 批次检查点的事实快照（合成消息）：只陈述发生了什么，不下结论、
    /// 不下指令——怎么继续由模型自己决定。
    fn render_batch_checkpoint_note(
        &self,
        ctx: &RunContext,
        batch_total: usize,
        executed_names: &[String],
        deferred: &[ToolCallSpec],
    ) -> Msg {
        let executed = batch_total - deferred.len();
        // 只读与否来自工具自身声明；不在工具集里的名字按写操作保守标注。
        let describe = |name: &str| {
            let write = !self
                .toolkit
                .get(name)
                .map(|tool| tool.is_read_only())
                .unwrap_or(false);
            if write {
                format!("{name}（写）")
            } else {
                name.to_string()
            }
        };
        let executed_list = executed_names
            .iter()
            .map(|name| describe(name))
            .collect::<Vec<_>>()
            .join(", ");
        let deferred_names: Vec<String> =
            deferred.iter().map(|call| describe(&call.name)).collect();
        let deferred_list = if deferred_names.len() <= 12 {
            deferred_names.join(", ")
        } else {
            format!(
                "{}, …（共 {} 个）",
                deferred_names[..12].join(", "),
                deferred_names.len()
            )
        };
        let turn_total = {
            let state = ctx.state.lock().unwrap_or_else(|error| error.into_inner());
            count_tool_results_this_turn(&state.context)
        };
        let mut text = String::new();
        text.push_str("[批次检查点 · 框架注入的事实快照]\n");
        text.push_str("这不是用户新消息，也不是新指令——是运行时在大批次中间递给你的镜子。\n");
        text.push_str(&format!(
            "本步你一次性发起了 {batch_total} 个工具调用；前 {executed} 个已执行：{executed_list}。\n"
        ));
        text.push_str(&format!(
            "其余 {} 个未执行（历史里是占位结果，没有真实输出和副作用）：{deferred_list}。\n",
            deferred.len()
        ));
        text.push_str(&format!("本回合至今已写回 {turn_total} 个工具结果。\n"));
        text.push_str(
            "怎么继续由你决定：要执行剩余的就重新发起这些调用；看完结果想调整方向就直接做别的，\
             不必为了「发起了就要执行完」而继续。",
        );
        let mut note = Msg::user("system", text).with_metadata(serde_json::json!({
            (crate::message::metadata_keys::SYNTHETIC): true,
            (crate::message::metadata_keys::REMINDER_KIND): BATCH_CHECKPOINT_REMINDER_KIND,
        }));
        note.id = "agentscope:batch_checkpoint".to_string();
        note
    }
}

/// 未执行调用的占位结果文本：协议要求每个 tool_use 都有配对结果；这里明确
/// 告诉模型「没有执行、没有副作用」，避免被误读成工具失败。
const DEFERRED_TOOL_RESULT_TEXT: &str = "未执行（not executed）：本步发起的工具调用数超过批次检查点，运行时暂停了这批调用；这个调用没有执行，没有产生任何输出或副作用。要执行它请重新发起。";

/// 批次检查点快照的 reminder 类别（合成消息标记，压缩与持久化层可据此识别）。
const BATCH_CHECKPOINT_REMINDER_KIND: &str = "batch_checkpoint";

/// 本回合的消息切片（自最近一条真实用户消息起）。合成消息（框架注入）不算
/// 「真实用户消息」，不会截断回合。
fn this_turn(context: &[Msg]) -> &[Msg] {
    let is_synthetic = |msg: &Msg| {
        msg.metadata
            .as_ref()
            .and_then(|metadata| metadata.as_object())
            .and_then(|object| object.get(crate::message::metadata_keys::SYNTHETIC))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    let start = context
        .iter()
        .rposition(|msg| msg.role == Role::User && !is_synthetic(msg))
        .unwrap_or(0);
    &context[start..]
}

/// 统计本回合已写回历史的工具结果数。
fn count_tool_results_this_turn(context: &[Msg]) -> usize {
    this_turn(context)
        .iter()
        .filter(|msg| msg.role == Role::Tool)
        .count()
}

/// 本回合是否已经注入过批次检查点快照（每回合最多拆批一次：模型看过快照后
/// 的重发是明确决定，全量执行）。
fn turn_has_batch_checkpoint(context: &[Msg]) -> bool {
    this_turn(context).iter().any(|msg| {
        msg.metadata
            .as_ref()
            .and_then(|metadata| metadata.as_object())
            .and_then(|object| object.get(crate::message::metadata_keys::REMINDER_KIND))
            .and_then(Value::as_str)
            == Some(BATCH_CHECKPOINT_REMINDER_KIND)
    })
}
