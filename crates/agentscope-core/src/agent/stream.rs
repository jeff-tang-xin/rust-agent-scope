//! 一次执行的运行上下文（`RunContext`）、事件出口封装（`EventOut`）与模型流式事件
//! 聚合器（`StreamAggregator`）。

use super::*;

/// 事件出口封装：`None` 时静默丢弃（非流式 `call()` 无事件流）。
/// （与 [`EventSink`] 的区别：这是 run 内部的出口封装，EventSink 是对外
/// pub 的发送端别名，供 IterationHook 等扩展点注入事件。）
pub(super) struct EventOut(pub(super) Option<mpsc::Sender<AgentEvent>>);

/// 一次执行的运行上下文：reply_id 贯穿本次执行的所有事件
/// （对齐 Java：一次 streamEvents() 调用产生一个 replyId），
/// 同时持有本次调用的 [`RuntimeContext`] 与中间件事件过滤器。
pub(super) struct RunContext {
    pub(super) reply_id: String,
    pub(super) runtime: RuntimeContext,
    pub(super) events: EventOut,
    /// 本次调用的事件过滤器（由中间件在调用开始时新建，对齐 Java 在 `Flux.defer`
    /// 内建状态的做法）。锁只在过滤期间持有，发送事件时已释放。
    pub(super) filters: Mutex<Vec<Box<dyn EventFilter>>>,
    /// 本次调用的活状态——**对话真相**。对应 Java 每次调用从 store 加载后
    /// 挂在调用作用域上的 `AgentState`（`ctx.setAgentState(scope.state)`）。
    pub(super) state: Arc<Mutex<AgentState>>,
    /// 会话日志记录器；`LEGACY` 模式或未配置日志后端时为 `None`。
    pub(super) recorder: Option<Arc<SessionRecorder>>,
    /// 会话执行命令（对应 Java 挂在 RuntimeContext 上的 `SessionExecution`）。
    pub(super) execution: Option<Arc<Mutex<SessionExecution>>>,
    /// 1.x 兼容的历史镜像（只在调用结束时同步）。
    pub(super) memory: Option<Arc<dyn Memory>>,
}

impl RunContext {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        runtime: RuntimeContext,
        events: Option<mpsc::Sender<AgentEvent>>,
        filters: Vec<Box<dyn EventFilter>>,
        state: Arc<Mutex<AgentState>>,
        recorder: Option<Arc<SessionRecorder>>,
        execution: Option<Arc<Mutex<SessionExecution>>>,
        memory: Option<Arc<dyn Memory>>,
    ) -> Self {
        Self {
            reply_id: runtime.reply_id().to_string(),
            runtime,
            events: EventOut(events),
            filters: Mutex::new(filters),
            state,
            recorder,
            execution,
            memory,
        }
    }

    /// 活状态的共享句柄（中间件可读可改）。
    pub(super) fn state_handle(&self) -> Arc<Mutex<AgentState>> {
        self.state.clone()
    }

    /// 当前状态的独立副本。
    pub(super) fn snapshot(&self) -> AgentState {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// 追加一条消息到对话真相。
    pub(super) fn push(&self, msg: Msg) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .context
            .push(msg);
    }

    /// 当前历史（对话真相互制副本）。
    pub(super) fn history(&self) -> Vec<Msg> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .context
            .clone()
    }

    /// 把当前状态写进会话日志（无记录器时是 no-op）。
    pub(super) fn capture(&self, reason: &str) -> Result<()> {
        if let Some(recorder) = &self.recorder {
            recorder.capture_state(&self.snapshot(), reason)?;
        }
        Ok(())
    }

    /// 记录一步开始（无记录器时是 no-op）。
    pub(super) fn step(&self, iteration: usize) -> Result<()> {
        if let Some(recorder) = &self.recorder {
            recorder.step(iteration)?;
        }
        Ok(())
    }

    /// 追加一条会话事件（无记录器时是 no-op）。
    pub(super) fn record(&self, kind: &str, payload: Value) -> Result<()> {
        if let Some(recorder) = &self.recorder {
            recorder.append(kind, payload)?;
        }
        Ok(())
    }

    /// 把最终历史同步进 1.x 兼容镜像（尽力而为：镜像失败不该毁掉整次调用）。
    pub(super) async fn mirror_history(&self) {
        let Some(memory) = &self.memory else {
            return;
        };
        let history = self.history();
        if memory.clear().await.is_err() {
            return;
        }
        for message in history {
            if memory.add(message).await.is_err() {
                return;
            }
        }
    }

    pub(super) async fn emit(&self, kind: AgentEventKind) {
        self.emit_event(AgentEvent::new(kind)).await;
    }

    /// 发出事件：先过中间件过滤器链，再写事件出口。
    pub(super) async fn emit_event(&self, event: AgentEvent) {
        let filtered = {
            let mut out = vec![event];
            if let Ok(mut guard) = self.filters.lock() {
                for filter in guard.iter_mut() {
                    out = out.into_iter().flat_map(|e| filter.filter(e)).collect();
                    if out.is_empty() {
                        break;
                    }
                }
            }
            out
        };
        if let Some(tx) = &self.events.0 {
            for event in filtered {
                let _ = tx.send(event).await;
            }
        }
    }

    /// 调用结束：清理各过滤器的状态（对应 `doFinally`）。
    pub(super) fn finish_filters(&self) {
        if let Ok(mut guard) = self.filters.lock() {
            for filter in guard.iter_mut() {
                filter.finish();
            }
        }
    }

    /// 工具执行的事件出口（对应 Java ToolEmitter 注入；`None` 时进度静默丢弃）。
    pub(super) fn tool_emitter(&self) -> Option<AgentEventEmitter> {
        self.events.0.clone()
    }
}

/// 流式聚合器：把模型事件流转换为内容块，同时转发块级 agent 事件。
///
/// 对应 Java `agent.accumulator` 包的设计（分片聚合与事件转发一体）；
/// Java 按 Text/Thinking/ToolCalls 拆分累加器类，Rust 用枚举 match 统一分派。
pub(super) struct StreamAggregator {
    pub(super) blocks: Vec<ContentBlock>,
    pub(super) current_block_id: Option<String>,
    /// 当前思考块的 block id（思考与文本块可交替，各自独立开合）。
    pub(super) current_thinking_id: Option<String>,
}

impl StreamAggregator {
    pub(super) fn new() -> Self {
        Self {
            blocks: Vec::new(),
            current_block_id: None,
            current_thinking_id: None,
        }
    }

    /// 吸收一个模型事件：更新聚合状态并转发对应 agent 事件。
    pub(super) async fn absorb(&mut self, ctx: &RunContext, event: ModelEvent) {
        match event {
            ModelEvent::TextDelta { text } => {
                // 文本块与思考块互斥开合：文本到来前先闭合思考块。
                self.close_thinking_block(ctx).await;
                let block_id = match self.current_block_id.clone() {
                    Some(id) => id,
                    None => {
                        let id = Uuid::new_v4().simple().to_string();
                        ctx.emit(AgentEventKind::TextBlockStart {
                            reply_id: ctx.reply_id.clone(),
                            block_id: id.clone(),
                        })
                        .await;
                        self.current_block_id = Some(id.clone());
                        id
                    }
                };
                ctx.emit(AgentEventKind::TextBlockDelta {
                    reply_id: ctx.reply_id.clone(),
                    block_id: block_id.clone(),
                    delta: text.clone(),
                })
                .await;
                match self.blocks.last_mut() {
                    Some(ContentBlock::Text { text: acc }) => acc.push_str(&text),
                    _ => self.blocks.push(ContentBlock::Text { text }),
                }
            }
            ModelEvent::ThinkingDelta { text } => {
                // 思考块与文本块互斥开合：思考到来前先闭合文本块。
                self.close_text_block(ctx).await;
                let block_id = match self.current_thinking_id.clone() {
                    Some(id) => id,
                    None => {
                        let id = Uuid::new_v4().simple().to_string();
                        ctx.emit(AgentEventKind::ThinkingBlockStart {
                            reply_id: ctx.reply_id.clone(),
                            block_id: id.clone(),
                        })
                        .await;
                        self.current_thinking_id = Some(id.clone());
                        id
                    }
                };
                ctx.emit(AgentEventKind::ThinkingBlockDelta {
                    reply_id: ctx.reply_id.clone(),
                    block_id: block_id.clone(),
                    delta: text.clone(),
                })
                .await;
                match self.blocks.last_mut() {
                    Some(ContentBlock::Thinking { thinking: acc }) => acc.push_str(&text),
                    _ => self.blocks.push(ContentBlock::Thinking { thinking: text }),
                }
            }
            ModelEvent::ToolUse { id, name, input } => {
                self.close_text_block(ctx).await;
                self.close_thinking_block(ctx).await;
                ctx.emit(AgentEventKind::ToolCallStart {
                    reply_id: ctx.reply_id.clone(),
                    tool_call_id: id.clone(),
                    tool_call_name: name.clone(),
                })
                .await;
                // 参数以一次完整 JSON 分片发出（对齐 Java：非流式场景聚合后单发）
                ctx.emit(AgentEventKind::ToolCallDelta {
                    reply_id: ctx.reply_id.clone(),
                    tool_call_id: id.clone(),
                    tool_call_name: name.clone(),
                    delta: input.to_string(),
                })
                .await;
                ctx.emit(AgentEventKind::ToolCallEnd {
                    reply_id: ctx.reply_id.clone(),
                    tool_call_id: id.clone(),
                    tool_call_name: name.clone(),
                })
                .await;
                self.blocks.push(ContentBlock::ToolUse {
                    id,
                    name,
                    input,
                    state: None,
                    content: None,
                });
            }
            ModelEvent::Done { usage, .. } => {
                self.close_text_block(ctx).await;
                self.close_thinking_block(ctx).await;
                ctx.emit(AgentEventKind::ModelCallEnd {
                    reply_id: ctx.reply_id.clone(),
                    usage,
                })
                .await;
            }
        }
    }

    /// 关闭当前文本块（块切换或流结束时调用，发 TextBlockEnd）。
    pub(super) async fn close_text_block(&mut self, ctx: &RunContext) {
        if let Some(block_id) = self.current_block_id.take() {
            ctx.emit(AgentEventKind::TextBlockEnd {
                reply_id: ctx.reply_id.clone(),
                block_id,
            })
            .await;
        }
    }

    /// 关闭当前思考块（块切换或流结束时调用，发 ThinkingBlockEnd）。
    pub(super) async fn close_thinking_block(&mut self, ctx: &RunContext) {
        if let Some(block_id) = self.current_thinking_id.take() {
            ctx.emit(AgentEventKind::ThinkingBlockEnd {
                reply_id: ctx.reply_id.clone(),
                block_id,
            })
            .await;
        }
    }
}
