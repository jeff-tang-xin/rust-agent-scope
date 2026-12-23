use super::*;
use crate::memory::InMemoryMemory;
use crate::message::ToolResultState;
use crate::message::Role;
use crate::middleware::FinalAnswerFilter;
use crate::tool::{Tool, ToolGroupScope, Toolkit};
use serde_json::{json, Value};
use std::sync::Mutex;

/// 预置响应序列的 Mock 模型：按序弹出响应。
struct MockModel {
    responses: Mutex<Vec<crate::model::ChatResponse>>,
}

#[async_trait::async_trait]
impl Model for MockModel {
    async fn call(&self, _request: ChatRequest) -> Result<crate::model::ChatResponse> {
        self.responses
            .lock()
            .unwrap()
            .pop()
            .ok_or_else(|| Error::Model("no more mock responses".into()))
    }
}

struct AddTool;

#[async_trait::async_trait]
impl Tool for AddTool {
    fn name(&self) -> &str {
        "add"
    }
    fn description(&self) -> &str {
        "两数相加"
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}}})
    }
    async fn call(&self, input: Value) -> Result<ToolOutput> {
        Ok(ToolOutput::ok((input["a"].as_f64().unwrap() + input["b"].as_f64().unwrap()).to_string()))
    }
}

/// 记录每次请求工具名的 Mock 模型（用于验证会话激活集影响模型可见工具）。
struct RecordingModel {
    responses: Mutex<Vec<crate::model::ChatResponse>>,
    requests: Arc<Mutex<Vec<Vec<String>>>>,
}

#[async_trait::async_trait]
impl Model for RecordingModel {
    async fn call(&self, request: ChatRequest) -> Result<crate::model::ChatResponse> {
        self.requests
            .lock()
            .unwrap()
            .push(request.options.tools.iter().map(|t| t.name.clone()).collect());
        self.responses
            .lock()
            .unwrap()
            .pop()
            .ok_or_else(|| Error::Model("no more mock responses".into()))
    }
}

struct WebSearchTool;

#[async_trait::async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "web_search"
    }
    fn description(&self) -> &str {
        "联网检索"
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"q": {"type": "string"}}})
    }
    async fn call(&self, _input: Value) -> Result<ToolOutput> {
        Ok(ToolOutput::ok("results"))
    }
}

fn agent_with(responses: Vec<crate::model::ChatResponse>) -> ReActAgent {
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    ReActAgent::builder()
        .name("assistant")
        .sys_prompt("你是计算助手")
        .model(Arc::new(MockModel { responses: Mutex::new(responses) }))
        .toolkit(toolkit)
        .memory(Arc::new(InMemoryMemory::new()))
        .max_iters(5)
        .permission(Arc::new(crate::permission::AllowAll))
        .build()
        .unwrap()
}

#[tokio::test]
async fn react_loop_with_tool_call() {
    // 第一轮：模型要求调用 add(1, 2)；第二轮：基于工具结果给出最终回复
    let agent = agent_with(vec![
        crate::model::ChatResponse::from_text("1 加 2 等于 3"),
        crate::model::ChatResponse {
            content: vec![
                ContentBlock::Text { text: "我来算一下".into() },
                ContentBlock::ToolUse {
                    id: "call_1".into(),
                    name: "add".into(),
                    input: json!({"a": 1, "b": 2}),
                    state: None,
                    content: None,
                },
            ],
            ..Default::default()
        },
    ]);

    let reply = agent.call(Msg::user("user", "1加2等于几？")).await.unwrap();
    assert_eq!(reply.text(), "1 加 2 等于 3");

    // 对话真相里应有 4 条：user / assistant(tool_use) / tool / assistant(final)
    let history = history(&agent);
    assert_eq!(history.len(), 4);
    assert!(history[1].has_tool_use());
    assert!(matches!(
        history[2].content[0],
        ContentBlock::ToolResult { ref output, state: ToolResultState::Success, .. }
            if matches!(output.as_slice(), [ContentBlock::Text { text }] if text == "3")
    ));
}

#[tokio::test]
async fn direct_answer_without_tool() {
    let agent = agent_with(vec![crate::model::ChatResponse::from_text("直接回答")]);
    let reply = agent.call(Msg::user("user", "你好")).await.unwrap();
    assert_eq!(reply.text(), "直接回答");
    assert_eq!(history(&agent).len(), 2);
}

#[tokio::test]
async fn empty_response_retries_once_then_answers() {
    // 第一轮：模型只产出 thinking、正文为空且无工具调用（空响应）——
    // 注入提示重试；第二轮：正常回答。最终回复不能是空。
    // 注意 MockModel 用 Vec::pop（LIFO）：序列按调用逆序书写。
    let agent = agent_with(vec![
        crate::model::ChatResponse::from_text("这次有正文了"),
        crate::model::ChatResponse {
            content: vec![ContentBlock::Thinking {
                thinking: "只想不说".into(),
            }],
            ..Default::default()
        },
    ]);
    let reply = agent.call(Msg::user("user", "你好")).await.unwrap();
    assert_eq!(reply.text(), "这次有正文了");
    // 空响应的 assistant 不入历史：user / system(重试提示) / assistant(最终)
    let history = history(&agent);
    assert_eq!(history.len(), 3);
    assert_eq!(history[1].role, Role::User);
    assert!(history[1].text().contains("没有正文内容"));
    assert_eq!(history[2].text(), "这次有正文了");
}

#[tokio::test]
async fn empty_response_twice_ends_with_empty_result() {
    // 两次都空：不再无限重试，回合以空正文结束（前端有占位兜底）。
    let empty = crate::model::ChatResponse {
        content: vec![ContentBlock::Thinking {
            thinking: "只想不说".into(),
        }],
        ..Default::default()
    };
    // 两个响应相同，pop 顺序无影响。
    let agent = agent_with(vec![empty.clone(), empty]);
    let reply = agent.call(Msg::user("user", "你好")).await.unwrap();
    assert_eq!(reply.text(), "");
    // user / system(重试提示) / assistant(空，第二次仍空照常结束)
    assert_eq!(history(&agent).len(), 3);
}

#[tokio::test]
async fn max_iterations_error() {
    // 模型永远要求调用工具 → 耗尽 max_iters
    let tool_use = crate::model::ChatResponse {
        content: vec![ContentBlock::ToolUse {
            id: "call_x".into(),
            name: "add".into(),
            input: json!({"a": 1, "b": 2}),
            state: None,
            content: None,
        }],
        ..Default::default()
    };
    let agent = agent_with(vec![tool_use.clone(), tool_use.clone(), tool_use.clone(), tool_use.clone(), tool_use]);
    let err = agent.call(Msg::user("user", "1加2")).await.unwrap_err();
    assert!(matches!(err, Error::MaxIterations(5)));
}

#[tokio::test]
async fn stream_events_flow() {
    let agent = agent_with(vec![
        crate::model::ChatResponse::from_text("最终回复"),
        crate::model::ChatResponse {
            content: vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "add".into(),
                input: json!({"a": 1, "b": 2}),
                state: None,
                content: None,
            }],
            ..Default::default()
        },
    ]);

    let mut rx = agent.stream_events(Msg::user("user", "1加2")).await.unwrap();
    let mut kinds = Vec::new();
    while let Some(event) = rx.recv().await {
        kinds.push(match event.kind {
            AgentEventKind::AgentStart { .. } => "agent_start",
            AgentEventKind::AgentEnd { .. } => "agent_end",
            AgentEventKind::AgentResult { .. } => "agent_result",
            AgentEventKind::ModelCallStart { .. } => "model_call_start",
            AgentEventKind::ModelCallEnd { .. } => "model_call_end",
            AgentEventKind::TextBlockStart { .. } => "text_block_start",
            AgentEventKind::TextBlockDelta { .. } => "text_block_delta",
            AgentEventKind::TextBlockEnd { .. } => "text_block_end",
            AgentEventKind::ToolCallStart { .. } => "tool_call_start",
            AgentEventKind::ToolCallDelta { .. } => "tool_call_delta",
            AgentEventKind::ToolCallEnd { .. } => "tool_call_end",
            AgentEventKind::ToolResultStart { .. } => "tool_result_start",
            AgentEventKind::ToolResultTextDelta { .. } => "tool_result_text_delta",
            AgentEventKind::ToolResultEnd { .. } => "tool_result_end",
            other => unreachable!("unexpected event in flow test: {other:?}"),
        });
    }
    // MockModel 走 call_stream 默认降级（整块单发）：
    // 第一轮 ToolUse 响应 → ToolCall 三段；第二轮纯文本 → TextBlock 三段
    assert_eq!(
        kinds,
        vec![
            "agent_start",
            "model_call_start",
            "tool_call_start",
            "tool_call_delta",
            "tool_call_end",
            "model_call_end",
            "tool_result_start",
            "tool_result_text_delta",
            "tool_result_end",
            "model_call_start",
            "text_block_start",
            "text_block_delta",
            "text_block_end",
            "model_call_end",
            "agent_result",
            "agent_end",
        ]
    );
}

/// replyId 贯穿：同一次执行的所有事件共享同一 reply_id。
#[tokio::test]
async fn reply_id_shared_across_events() {
    let agent = agent_with(vec![crate::model::ChatResponse::from_text("直接回答")]);
    let mut rx = agent.stream_events(Msg::user("user", "你好")).await.unwrap();
    let mut reply_ids = Vec::new();
    while let Some(event) = rx.recv().await {
        if let AgentEventKind::ModelCallStart { reply_id } = event.kind {
            reply_ids.push(reply_id);
        }
    }
    assert_eq!(reply_ids.len(), 1);
}

/// 思考块流：Thinking 块经默认 call_stream 降级映射为 ThinkingDelta，
/// 聚合器产出 ThinkingBlock 三段事件且先于文本块（对齐 Java chunk
/// 处理顺序 Thinking → Text），对话真相保留思考块。
#[tokio::test]
async fn stream_events_thinking_block_flow() {
    let agent = agent_with(vec![crate::model::ChatResponse {
        content: vec![
            ContentBlock::Thinking { thinking: "先想一想".into() },
            ContentBlock::Text { text: "答案是 3".into() },
        ],
        ..Default::default()
    }]);

    let mut rx = agent
        .stream_events(Msg::user("user", "1加2等于几？"))
        .await
        .unwrap();
    let mut kinds = Vec::new();
    while let Some(event) = rx.recv().await {
        kinds.push(match event.kind {
            AgentEventKind::AgentStart { .. } => "agent_start",
            AgentEventKind::AgentEnd { .. } => "agent_end",
            AgentEventKind::AgentResult { .. } => "agent_result",
            AgentEventKind::ModelCallStart { .. } => "model_call_start",
            AgentEventKind::ModelCallEnd { .. } => "model_call_end",
            AgentEventKind::ThinkingBlockStart { .. } => "thinking_start",
            AgentEventKind::ThinkingBlockDelta { .. } => "thinking_delta",
            AgentEventKind::ThinkingBlockEnd { .. } => "thinking_end",
            AgentEventKind::TextBlockStart { .. } => "text_start",
            AgentEventKind::TextBlockDelta { .. } => "text_delta",
            AgentEventKind::TextBlockEnd { .. } => "text_end",
            other => unreachable!("unexpected event in thinking flow test: {other:?}"),
        });
    }
    assert_eq!(
        kinds,
        vec![
            "agent_start",
            "model_call_start",
            "thinking_start",
            "thinking_delta",
            "thinking_end",
            "text_start",
            "text_delta",
            "text_end",
            "model_call_end",
            "agent_result",
            "agent_end",
        ]
    );

    // 对话真相保留思考块（存于记忆但不回传 LLM——formatter 跳过 Thinking）
    let history = history(&agent);
    assert!(matches!(
        &history[1].content[0],
        ContentBlock::Thinking { thinking } if thinking == "先想一想"
    ));
}

// ---------- middleware / permission ----------

/// 记录扩展点调用轨迹的中间件（新 Middleware API）
struct TracingMiddleware {
    name: &'static str,
    order: i32,
    log: Arc<Mutex<Vec<String>>>,
}

impl TracingMiddleware {
    fn new(name: &'static str, order: i32, log: Arc<Mutex<Vec<String>>>) -> Arc<Self> {
        Arc::new(Self { name, order, log })
    }
    fn record(&self, what: &str) {
        self.log.lock().unwrap().push(format!("{}:{}", self.name, what));
    }
}

impl Middleware for TracingMiddleware {
    fn name(&self) -> &str {
        self.name
    }
    fn order(&self) -> i32 {
        self.order
    }
    fn on_agent(&self, _ctx: &RuntimeContext, input: AgentInput) -> AgentInput {
        self.record("on_agent");
        input
    }
    fn on_reasoning(&self, _ctx: &RuntimeContext, input: ReasoningInput) -> ReasoningInput {
        self.record("on_reasoning");
        input
    }
    fn on_system_prompt(&self, _ctx: &RuntimeContext, current: String) -> String {
        self.record("on_system_prompt");
        format!("{current}[{}]", self.name)
    }
}

struct DenyAll;

#[async_trait::async_trait]
impl crate::permission::PermissionChecker for DenyAll {
    async fn check(
        &self,
        _tool_name: &str,
        _input: &Value,
    ) -> crate::permission::PermissionDecision {
        crate::permission::PermissionDecision::Deny("tool is not allowed".into())
    }
}

/// 全部要求确认（HITL 挂起）
struct AskAll;

#[async_trait::async_trait]
impl crate::permission::PermissionChecker for AskAll {
    async fn check(
        &self,
        _tool_name: &str,
        _input: &Value,
    ) -> crate::permission::PermissionDecision {
        crate::permission::PermissionDecision::RequireApproval
    }
}

/// 捕获每次请求消息的模型
struct CapturingModel {
    seen: Arc<Mutex<Vec<Vec<Msg>>>>,
    response: Mutex<Option<crate::model::ChatResponse>>,
}

#[async_trait::async_trait]
impl Model for CapturingModel {
    async fn call(&self, request: ChatRequest) -> Result<crate::model::ChatResponse> {
        self.seen.lock().unwrap().push(request.messages);
        self.response
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| Error::Model("no more mock responses".into()))
    }
}

fn build_agent(model: Arc<dyn Model>) -> ReActAgentBuilder {
    ReActAgent::builder()
        .name("assistant")
        .sys_prompt("base prompt")
        .model(model)
        .memory(Arc::new(InMemoryMemory::new()))
        .permission(Arc::new(crate::permission::AllowAll))
}

#[tokio::test]
async fn middleware_applies_higher_order_first() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let agent = build_agent(Arc::new(MockModel {
        responses: Mutex::new(vec![crate::model::ChatResponse::from_text("ok")]),
    }))
    .middleware(TracingMiddleware::new("low", 1, log.clone()))
    .middleware(TracingMiddleware::new("high", 5, log.clone()))
    .build()
    .unwrap();

    agent.call(Msg::user("user", "hi")).await.unwrap();
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "high:on_agent",
            "low:on_agent",
            "high:on_system_prompt",
            "low:on_system_prompt",
            "high:on_reasoning",
            "low:on_reasoning",
        ],
        "order 大者在外层：先于更小的应用"
    );
}

#[tokio::test]
async fn middleware_can_rewrite_prompt_and_reasoning_input() {
    struct Injector;
    impl Middleware for Injector {
        fn name(&self) -> &str {
            "injector"
        }
        fn on_system_prompt(&self, _ctx: &RuntimeContext, current: String) -> String {
            format!("{current} plus")
        }
        fn on_reasoning(&self, _ctx: &RuntimeContext, mut input: ReasoningInput) -> ReasoningInput {
            input.messages.push(Msg::user("system", "injected hint"));
            input
        }
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    let agent = build_agent(Arc::new(CapturingModel {
        seen: seen.clone(),
        response: Mutex::new(Some(crate::model::ChatResponse::from_text("ok"))),
    }))
    .middleware(Arc::new(Injector))
    .build()
    .unwrap();

    agent.call(Msg::user("user", "hi")).await.unwrap();
    let requests = seen.lock().unwrap();
    let messages = &requests[0];
    assert_eq!(messages[0].text(), "base prompt plus", "system prompt 管道生效");
    assert_eq!(messages.last().unwrap().text(), "injected hint", "注入消息位于末尾");
}

#[tokio::test]
async fn middleware_can_replace_model_in_model_call() {
    struct SwapModel(Arc<dyn Model>);
    impl Middleware for SwapModel {
        fn name(&self) -> &str {
            "swap-model"
        }
        fn on_model_call(&self, _ctx: &RuntimeContext, mut input: ModelCallInput) -> ModelCallInput {
            input.model = self.0.clone();
            input
        }
    }

    let original = Arc::new(MockModel {
        responses: Mutex::new(vec![crate::model::ChatResponse::from_text("original")]),
    });
    let replacement = Arc::new(MockModel {
        responses: Mutex::new(vec![crate::model::ChatResponse::from_text("replaced")]),
    });
    let agent = build_agent(original)
        .middleware(Arc::new(SwapModel(replacement)))
        .build()
        .unwrap();

    assert_eq!(agent.call(Msg::user("user", "hi")).await.unwrap().text(), "replaced");
}

#[tokio::test]
async fn runtime_context_flows_into_middleware_and_agent_start() {
    struct SessionProbe(Arc<Mutex<Vec<Option<String>>>>);
    impl Middleware for SessionProbe {
        fn name(&self) -> &str {
            "session-probe"
        }
        fn on_agent(&self, ctx: &RuntimeContext, input: AgentInput) -> AgentInput {
            self.0.lock().unwrap().push(ctx.session_id().map(str::to_string));
            ctx.put("probe", json!(true));
            input
        }
    }

    let probe = Arc::new(Mutex::new(Vec::new()));
    let agent = build_agent(Arc::new(MockModel {
        responses: Mutex::new(vec![crate::model::ChatResponse::from_text("ok")]),
    }))
    .middleware(Arc::new(SessionProbe(probe.clone())))
    .build()
    .unwrap();

    let runtime = RuntimeContext::new().with_session_id("session-42").with_user_id("u1");
    agent.call_with_context(runtime, Msg::user("user", "hi")).await.unwrap();

    assert_eq!(probe.lock().unwrap()[0].as_deref(), Some("session-42"));
}

#[tokio::test]
async fn agent_start_carries_session_id() {
    let agent = build_agent(Arc::new(MockModel {
        responses: Mutex::new(vec![crate::model::ChatResponse::from_text("ok")]),
    }))
    .build()
    .unwrap();

    let runtime = RuntimeContext::new().with_session_id("session-7");
    let (mut rx, _task) = agent
        .stream_events_with_context(runtime, Msg::user("user", "hi"))
        .await
        .unwrap();
    let mut seen = None;
    while let Some(event) = rx.recv().await {
        if let AgentEventKind::AgentStart { session_id, .. } = event.kind {
            seen = session_id;
        }
    }
    assert_eq!(seen.as_deref(), Some("session-7"));
}

#[tokio::test]
async fn final_answer_filter_suppresses_intermediate_round_text() {
    // 第一轮：文本 + 工具调用（中间产物）；第二轮：纯文本最终回复
    let agent = build_agent(Arc::new(MockModel {
        responses: Mutex::new(vec![
            crate::model::ChatResponse::from_text("最终回复"),
            crate::model::ChatResponse {
                content: vec![
                    ContentBlock::Text { text: "让我算一下".into() },
                    ContentBlock::ToolUse {
                        id: "call_1".into(),
                        name: "add".into(),
                        input: json!({"a": 1, "b": 2}),
                        state: None,
                        content: None,
                    },
                ],
                ..Default::default()
            },
        ]),
    }))
    .toolkit({
        let mut tk = Toolkit::new();
        tk.register(Arc::new(AddTool));
        tk
    })
    .middleware(Arc::new(FinalAnswerFilter))
    .build()
    .unwrap();

    let mut rx = agent.stream_events(Msg::user("user", "1加2")).await.unwrap();
    let mut deltas = Vec::new();
    while let Some(event) = rx.recv().await {
        if let AgentEventKind::TextBlockDelta { delta, .. } = event.kind {
            deltas.push(delta);
        }
    }
    assert_eq!(deltas, vec!["最终回复"], "中间轮的文本必须被抑制");
}

#[tokio::test]
async fn permission_deny_returns_error_to_model() {
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    let agent = ReActAgent::builder()
        .name("assistant")
        .model(Arc::new(MockModel {
            responses: Mutex::new(vec![
                crate::model::ChatResponse::from_text("好的，不调用了"),
                crate::model::ChatResponse {
                    content: vec![ContentBlock::ToolUse {
                        id: "call_1".into(),
                        name: "add".into(),
                        input: json!({"a": 1, "b": 2}),
                        state: None,
                        content: None,
                    }],
                    ..Default::default()
                },
            ]),
        }))
        .toolkit(toolkit)
        .memory(Arc::new(InMemoryMemory::new()))
        .permission(Arc::new(DenyAll))
        .build()
        .unwrap();

    let reply = agent.call(Msg::user("user", "1加2")).await.unwrap();
    assert_eq!(reply.text(), "好的，不调用了");

    // 被拒绝的工具调用以 denied 状态结果回传给模型（对齐 Java ToolResultState.DENIED）
    let history = history(&agent);
    assert!(
        matches!(history[2].content[0],
            ContentBlock::ToolResult { ref output, state: ToolResultState::Denied, .. }
            if output.iter().any(|b| matches!(b, ContentBlock::Text { text } if text.contains("denied"))))
    );
}

#[tokio::test]
async fn without_permission_prompts_denies_instead_of_suspending() {
    // 子代理/后台任务没有审批通道：RequireApproval 不挂起等确认，而是以
    // 带说明的 Deny 回传模型，模型据此收尾——调用不会卡在等一个不会来的
    // UserConfirmResult 上。
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    let agent = ReActAgent::builder()
        .name("subagent")
        .model(Arc::new(MockModel {
            responses: Mutex::new(vec![
                crate::model::ChatResponse::from_text("需要审批，交给主 agent"),
                crate::model::ChatResponse {
                    content: vec![ContentBlock::ToolUse {
                        id: "call_1".into(),
                        name: "add".into(),
                        input: json!({"a": 1, "b": 2}),
                        state: None,
                        content: None,
                    }],
                    ..Default::default()
                },
            ]),
        }))
        .toolkit(toolkit)
        .memory(Arc::new(InMemoryMemory::new()))
        .permission(Arc::new(AskAll))
        .without_permission_prompts(true)
        .build()
        .unwrap();

    // 一次 call 走完整个 ReAct 循环（没有在 RequireApproval 处挂起返回）
    let reply = agent.call(Msg::user("user", "1加2")).await.unwrap();
    assert_eq!(reply.text(), "需要审批，交给主 agent");

    let history = history(&agent);
    assert!(
        matches!(history[2].content[0],
            ContentBlock::ToolResult { ref output, state: ToolResultState::Denied, .. }
                if output.iter().any(|b| matches!(b, ContentBlock::Text { text }
                    if text.contains("requires user approval"))))
    );
}

#[tokio::test]
async fn approving_one_call_auto_approves_same_tool_in_batch() {
    // 同批同名工具（如并行发出的多个 edit_file）：批准一个，其余自动放行
    // 执行——同一批次权限语义相同，逐个确认只会逼用户连点 N 次「批准」。
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    let agent = ReActAgent::builder()
        .name("assistant")
        .model(Arc::new(MockModel {
            responses: Mutex::new(vec![
                crate::model::ChatResponse::from_text("好的，都执行完了"),
                crate::model::ChatResponse {
                    content: vec![
                        ContentBlock::ToolUse {
                            id: "call_1".into(),
                            name: "add".into(),
                            input: json!({"a": 1, "b": 2}),
                            state: None,
                            content: None,
                        },
                        ContentBlock::ToolUse {
                            id: "call_2".into(),
                            name: "add".into(),
                            input: json!({"a": 3, "b": 4}),
                            state: None,
                            content: None,
                        },
                    ],
                    ..Default::default()
                },
            ]),
        }))
        .toolkit(toolkit)
        .memory(Arc::new(InMemoryMemory::new()))
        .permission(Arc::new(AskAll))
        .build()
        .unwrap();

    // 第一轮：两个调用全部挂起（PermissionAsking 返回，等用户确认）
    let reply = agent.call(Msg::user("user", "1加2 和 3加4")).await.unwrap();
    assert_eq!(reply.text(), "");

    // 确认答复：只显式批准 call_1 → call_2 同名自动通过
    let confirm = crate::event::ConfirmResult {
        confirmed: true,
        tool_call: ContentBlock::ToolUse {
            id: "call_1".into(),
            name: "add".into(),
            input: json!({"a": 1, "b": 2}),
            state: None,
            content: None,
        },
        rules: None,
        reason: None,
    };
    let confirm_msg = Msg::new(Role::User, "user", Vec::new()).with_metadata(
        serde_json::json!({
            (crate::message::metadata_keys::CONFIRM_RESULTS):
                serde_json::to_value(vec![confirm]).unwrap(),
        }),
    );
    let reply2 = agent.call(confirm_msg).await.unwrap();
    assert_eq!(reply2.text(), "好的，都执行完了");

    // 两个调用都有 success 结果（call_2 被自动放行，不是 denied/缺失）
    let history = history(&agent);
    let states: Vec<ToolResultState> = history
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolResult { state, .. } => Some(state.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(states.len(), 2, "两个调用都应有结果: {:?}", states);
    assert!(
        states.iter().all(|s| *s == ToolResultState::Success),
        "全部 success（call_2 自动放行）: {:?}",
        states
    );
}

#[tokio::test]
async fn tool_error_does_not_break_loop() {
    // 模型调用未注册工具 → 错误结果回传 → 模型给出最终回复
    let agent = agent_with(vec![
        crate::model::ChatResponse::from_text("好的，那个工具不存在"),
        crate::model::ChatResponse {
            content: vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "not_registered".into(),
                input: json!({}),
                state: None,
                content: None,
            }],
            ..Default::default()
        },
    ]);
    let reply = agent.call(Msg::user("user", "调用一下")).await.unwrap();
    assert_eq!(reply.text(), "好的，那个工具不存在");

    let history = history(&agent);
    assert!(matches!(
        history[2].content[0],
        ContentBlock::ToolResult { state: ToolResultState::Error, .. }
    ));
}

/// 对话真相：`AgentState.context`。
fn history(agent: &ReActAgent) -> Vec<Msg> {
    agent
        .state()
        .unwrap()
        .expect("agent 总有默认会话")
        .context
}

#[test]
fn build_requires_model() {
    // 只有 model 是必填项：状态后端可以都不配（纯进程内）
    let err = ReActAgent::builder().build().unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)));
    assert!(ReActAgent::builder()
        .model(Arc::new(MockModel { responses: Mutex::new(Vec::new()) }))
        .build()
        .is_ok());
}

/// 元工具改变模型可见工具：第一轮调用 reset_equipped_tools 装备 web 组，
/// 第二轮请求的工具列表即包含该组工具（会话激活集生效）。
#[tokio::test]
async fn meta_tool_changes_visible_tools_between_turns() {
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    toolkit.register(Arc::new(WebSearchTool));
    toolkit.create_group("web", "联网检索", false, ToolGroupScope::Meta);
    toolkit.add_tool_to_group("web", "web_search").unwrap();

    toolkit.register_meta_tool();

    let requests = Arc::new(Mutex::new(Vec::new()));
    let agent = ReActAgent::builder()
        .name("assistant")
        .sys_prompt("你是助手")
        .permission(Arc::new(crate::permission::AllowAll))
        .model(Arc::new(RecordingModel {
            responses: Mutex::new(vec![
                // 后进先出：第二轮为最终回复
                crate::model::ChatResponse::from_text("done"),
                // 第一轮：模型要求装备 web 组
                crate::model::ChatResponse {
                    content: vec![ContentBlock::ToolUse {
                        id: "call_1".into(),
                        name: "reset_equipped_tools".into(),
                        input: json!({"to_activate": ["web"]}),
                        state: None,
                        content: None,
                    }],
                    ..Default::default()
                },
            ]),
            requests: requests.clone(),
        }))
        .toolkit(toolkit)
        .memory(Arc::new(InMemoryMemory::new()))
        .max_iters(5)
        .build()
        .unwrap();

    agent.call(Msg::user("user", "帮我查点资料")).await.unwrap();

    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    // 第一轮：未分组工具 + 元工具可见，web 组工具不可见
    assert!(reqs[0].contains(&"add".to_string()));
    assert!(reqs[0].contains(&"reset_equipped_tools".to_string()));
    assert!(!reqs[0].contains(&"web_search".to_string()));
    // 第二轮：装备后 web_search 可见
    assert!(reqs[1].contains(&"web_search".to_string()));
}

// ---------- 状态接线（AgentState 作为对话真相） ----------

use crate::session::store::{InMemorySessionLogStore, SessionLogStore};
use crate::session::{SessionKey, SessionProjection};
use crate::state::{AgentStateStore, InMemoryAgentStateStore};

fn plain(responses: Vec<crate::model::ChatResponse>) -> ReActAgentBuilder {
    ReActAgent::builder()
        .name("assistant")
        .sys_prompt("你是助手")
        .model(Arc::new(MockModel {
            responses: Mutex::new(responses),
        }))
        .max_iters(5)
        .permission(Arc::new(crate::permission::AllowAll))
}

#[tokio::test]
async fn repeated_calls_accumulate_history_in_one_slot() {
    let agent = plain(vec![
        crate::model::ChatResponse::from_text("第二轮回复"),
        crate::model::ChatResponse::from_text("第一轮回复"),
    ])
    .build()
    .unwrap();
    agent.call(Msg::user("user", "第一句")).await.unwrap();
    agent.call(Msg::user("user", "第二句")).await.unwrap();
    // 同一默认会话：两次调用的输入与回复都在同一份状态里
    let history = history(&agent);
    assert_eq!(history.len(), 4);
    assert_eq!(history[0].text(), "第一句");
    assert_eq!(history[3].text(), "第二轮回复");
}

#[tokio::test]
async fn legacy_state_store_survives_agent_rebuild() {
    let store: Arc<dyn AgentStateStore> = Arc::new(InMemoryAgentStateStore::new());
    let build = |text: &str| {
        plain(vec![crate::model::ChatResponse::from_text(text)])
            .state_store(store.clone())
            .default_session_id("session-1")
            .build()
            .unwrap()
    };

    build("第一次回复")
        .call(Msg::user("user", "第一次输入"))
        .await
        .unwrap();

    // 新实例、同一状态库：历史从 store 读回（不是进程内缓存）
    let second = build("第二次回复");
    assert_eq!(history(&second).len(), 2);
    second.call(Msg::user("user", "第二次输入")).await.unwrap();
    assert_eq!(history(&second).len(), 4);
}

/// 有持久层时空闲槽位被顺带淘汰（slots 缓存不无限增长）；无持久层时永不清理。
#[tokio::test]
async fn slots_evict_idle_entries_only_when_persistent() {
    // 有持久层：s1 的槽位在 s2 调用时被淘汰
    let store: Arc<dyn AgentStateStore> = Arc::new(InMemoryAgentStateStore::new());
    let agent = plain(vec![
        crate::model::ChatResponse::from_text("回复二"),
        crate::model::ChatResponse::from_text("回复一"),
    ])
    .state_store(store.clone())
    .build()
    .unwrap();
    agent
        .call_with_context(
            RuntimeContext::new().with_session_id("s1"),
            Msg::user("user", "一"),
        )
        .await
        .unwrap();
    assert_eq!(agent.slots.lock().unwrap().len(), 1);
    agent
        .call_with_context(
            RuntimeContext::new().with_session_id("s2"),
            Msg::user("user", "二"),
        )
        .await
        .unwrap();
    {
        let slots = agent.slots.lock().unwrap();
        assert_eq!(slots.len(), 1, "s1 空闲槽位应被 s2 调用顺带淘汰");
        assert!(slots.contains_key(&ReActAgent::slot_key(None, "s2")));
    }

    // 无持久层：两个会话的槽位都保留（state 只活在缓存里，清理即丢历史）
    let plain_agent = plain(vec![
        crate::model::ChatResponse::from_text("回复二"),
        crate::model::ChatResponse::from_text("回复一"),
    ])
    .build()
    .unwrap();
    plain_agent
        .call_with_context(
            RuntimeContext::new().with_session_id("s1"),
            Msg::user("user", "一"),
        )
        .await
        .unwrap();
    plain_agent
        .call_with_context(
            RuntimeContext::new().with_session_id("s2"),
            Msg::user("user", "二"),
        )
        .await
        .unwrap();
    assert_eq!(plain_agent.slots.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn event_log_records_run_and_replays_context() {
    let logs = Arc::new(InMemorySessionLogStore::new());
    let build = |text: &str| {
        plain(vec![crate::model::ChatResponse::from_text(text)])
            .session_log_store(logs.clone())
            .default_session_id("session-1")
            .build()
            .unwrap()
    };

    build("第一次回复")
        .call(Msg::user("user", "第一次输入"))
        .await
        .unwrap();

    let key = SessionKey::new(None::<String>, "assistant", "session-1").unwrap();
    let log = logs.open(&key, None).unwrap();
    let kinds: Vec<String> = {
        let head = log.head().unwrap();
        log.scan(0, head.seq)
            .unwrap()
            .into_iter()
            .map(|event| event.kind)
            .collect()
    };
    assert_eq!(kinds.first().map(String::as_str), Some("migration/baseline"));
    assert!(kinds.contains(&"run/start".to_string()));
    assert!(kinds.contains(&"turn/output".to_string()));
    assert_eq!(kinds.last().map(String::as_str), Some("run/end"));
    // 没有工具调用 → 没有悬念
    let projection = SessionProjection::read(log.as_ref()).unwrap();
    assert!(projection.uncertain_tool_calls().is_empty());
    assert_eq!(projection.restore().unwrap().context.len(), 2);

    // 换实例续跑：历史从日志重放
    let second = build("第二次回复");
    assert_eq!(history(&second).len(), 2);
    second.call(Msg::user("user", "第二次输入")).await.unwrap();
    assert_eq!(history(&second).len(), 4);
}

#[tokio::test]
async fn tool_call_leaves_no_unknown_outcome_in_log() {
    let logs = Arc::new(InMemorySessionLogStore::new());
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    let agent = ReActAgent::builder()
        .name("assistant")
        .permission(Arc::new(crate::permission::AllowAll))
        .model(Arc::new(MockModel {
            responses: Mutex::new(vec![
                crate::model::ChatResponse::from_text("算好了"),
                crate::model::ChatResponse {
                    content: vec![ContentBlock::ToolUse {
                        id: "call_1".into(),
                        name: "add".into(),
                        input: json!({"a": 1, "b": 2}),
                        state: None,
                        content: None,
                    }],
                    ..Default::default()
                },
            ]),
        }))
        .toolkit(toolkit)
        .session_log_store(logs.clone())
        .default_session_id("session-1")
        .max_iters(5)
        .build()
        .unwrap();
    agent.call(Msg::user("user", "1加2")).await.unwrap();

    let key = SessionKey::new(None::<String>, "assistant", "session-1").unwrap();
    let log = logs.open(&key, None).unwrap();
    let head = log.head().unwrap();
    let events = log.scan(0, head.seq).unwrap();
    let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
    // action/start 在 dispatch 之前，action/end 之后才清掉「结果未知」
    assert!(kinds.contains(&"action/start"));
    assert!(kinds.contains(&"tool/decision"));
    assert!(kinds.contains(&"tool/dispatch"));
    assert!(kinds.contains(&"action/end"));
    let start = kinds.iter().position(|k| *k == "action/start").unwrap();
    let dispatch = kinds.iter().position(|k| *k == "tool/dispatch").unwrap();
    let end = kinds.iter().position(|k| *k == "action/end").unwrap();
    assert!(start < dispatch && dispatch < end);

    let projection = SessionProjection::read(log.as_ref()).unwrap();
    assert!(projection.uncertain_tool_calls().is_empty());
}

#[tokio::test]
async fn execution_submit_drives_and_closes_the_turn() {
    use crate::session::execution::SessionExecution;
    use crate::session::inbox::SessionInbox;
    use crate::session::{Command, SessionKey};

    let logs = Arc::new(InMemorySessionLogStore::new());
    let agent = plain(vec![crate::model::ChatResponse::from_text("回复")])
        .session_log_store(logs.clone())
        .default_session_id("session-1")
        .build()
        .unwrap();
    let key = SessionKey::new(None::<String>, "assistant", "session-1").unwrap();
    let log = logs.open(&key, None).unwrap();
    let inbox = SessionInbox::new(log.as_ref()).unwrap();
    let command = inbox
        .locked(|tx| {
            tx.accept(
                Command::new("c1", "submit")
                    .with_turn("t1")
                    .with_messages(vec![Msg::user("user", "你好")]),
            )
        })
        .unwrap();

    let reply = agent
        .call_with_execution(
            SessionExecution::new(log.clone(), command),
            RuntimeContext::new().with_session_id("session-1"),
            vec![Msg::user("user", "你好")],
        )
        .await
        .unwrap();
    assert_eq!(reply.text(), "回复");
    // 回合已正常关闭
    assert!(inbox.snapshot().unwrap().turn_id.is_none());
    let kinds: Vec<String> = {
        let head = log.head().unwrap();
        log.scan(0, head.seq)
            .unwrap()
            .into_iter()
            .map(|event| event.kind)
            .collect()
    };
    assert!(kinds.contains(&"inbox/started".to_string()));
    // inbox/opened 与 inbox/closed 写在收件箱子日志（租约与主日志写者独立）
    let inbox_log = log.inbox().unwrap();
    let inbox_kinds: Vec<String> = {
        let head = inbox_log.head().unwrap();
        inbox_log
            .scan(0, head.seq)
            .unwrap()
            .into_iter()
            .map(|event| event.kind)
            .collect()
    };
    assert!(inbox_kinds.contains(&"inbox/opened".to_string()));
    assert!(inbox_kinds.contains(&"inbox/closed".to_string()));
    // 对话真相：输入 + 回复
    assert_eq!(history(&agent).len(), 2);
}

#[tokio::test]
async fn execution_rejects_resume_of_unknown_turn_and_keeps_command() {
    use crate::session::execution::SessionExecution;
    use crate::session::inbox::SessionInbox;
    use crate::session::{Command, SessionKey};

    let logs = Arc::new(InMemorySessionLogStore::new());
    let agent = plain(vec![crate::model::ChatResponse::from_text("不该出现")])
        .session_log_store(logs.clone())
        .default_session_id("session-1")
        .build()
        .unwrap();
    let key = SessionKey::new(None::<String>, "assistant", "session-1").unwrap();
    let log = logs.open(&key, None).unwrap();
    let inbox = SessionInbox::new(log.as_ref()).unwrap();
    let command = inbox
        .locked(|tx| tx.accept(Command::new("c1", "resume").with_turn("t-missing")))
        .unwrap();

    let error = agent
        .call_with_execution(
            SessionExecution::new(log.clone(), command),
            RuntimeContext::new().with_session_id("session-1"),
            vec![],
        )
        .await
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("unfinished"),
        "unexpected error: {error}"
    );
    // 校验失败时命令仍留在收件箱里（拒绝要由外部显式做），回合也没被打开
    let snapshot = inbox.snapshot().unwrap();
    assert_eq!(snapshot.commands.len(), 1);
    assert!(snapshot.turn_id.is_none());
}

/// 第一次模型调用时向收件箱投递转向指令（模拟运行中途用户转向）。
use crate::session::inbox::SessionInbox;
use crate::session::Command;

struct SteerOnFirstCall {
    responses: Mutex<Vec<crate::model::ChatResponse>>,
    log: Arc<dyn SessionLog>,
    injected: Mutex<bool>,
}

#[async_trait::async_trait]
impl Model for SteerOnFirstCall {
    async fn call(&self, _request: ChatRequest) -> Result<crate::model::ChatResponse> {
        {
            let mut injected = self.injected.lock().unwrap_or_else(|error| error.into_inner());
            if !*injected {
                *injected = true;
                drop(injected);
                let inbox = SessionInbox::new(self.log.as_ref()).unwrap();
                inbox
                    .locked(|tx| {
                        tx.accept(
                            Command::new("s1", "steer")
                                .with_turn("t1")
                                .with_messages(vec![Msg::user("user", "换个方向")]),
                        )
                    })
                    .unwrap();
            }
        }
        self.responses
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop()
            .ok_or_else(|| Error::Model("no more mock responses".into()))
    }
}

#[test]
fn steer_dedup_detects_identical_pending_message() {
    let agent = ReActAgent::builder()
        .name("assistant")
        .sys_prompt("p")
        .model(Arc::new(MockModel { responses: Mutex::new(vec![]) }))
        .build()
        .unwrap();
    agent.push_steer("s1", Msg::user("user", "不要吞异常"));
    assert!(agent.has_duplicate_steer("s1", "不要吞异常"));
    assert!(!agent.has_duplicate_steer("s1", "别的插话"));
    assert!(!agent.has_duplicate_steer("s2", "不要吞异常"));
    // 取走后不再重复
    assert_eq!(agent.take_steers("s1").len(), 1);
    assert!(!agent.has_duplicate_steer("s1", "不要吞异常"));
}

#[tokio::test]
async fn execution_steering_continues_the_turn() {
    use crate::session::execution::SessionExecution;
    use crate::session::SessionKey;

    let logs = Arc::new(InMemorySessionLogStore::new());
    let key = SessionKey::new(None::<String>, "assistant", "session-1").unwrap();
    let log = logs.open(&key, None).unwrap();
    // pop 从尾部弹出：第一轮拿到「第一版」，转向后的第二轮拿到「第二版」
    let agent = ReActAgent::builder()
        .name("assistant")
        .sys_prompt("你是助手")
        .model(Arc::new(SteerOnFirstCall {
            responses: Mutex::new(vec![
                crate::model::ChatResponse::from_text("第二版回复"),
                crate::model::ChatResponse::from_text("第一版回复"),
            ]),
            log: log.clone(),
            injected: Mutex::new(false),
        }))
        .session_log_store(logs.clone())
        .default_session_id("session-1")
        .max_iters(5)
        .build()
        .unwrap();
    let inbox = SessionInbox::new(log.as_ref()).unwrap();
    inbox
        .locked(|tx| tx.accept(Command::new("c1", "submit").with_turn("t1")))
        .unwrap();

    let reply = agent
        .call_with_execution(
            SessionExecution::new(log.clone(), Command::new("c1", "submit").with_turn("t1")),
            RuntimeContext::new().with_session_id("session-1"),
            vec![Msg::user("user", "你好")],
        )
        .await
        .unwrap();
    // 结算发现未消费的 steer → 继续一轮，最终回复是第二轮的
    assert_eq!(reply.text(), "第二版回复");
    assert!(inbox.snapshot().unwrap().turn_id.is_none());
    // steer 消息由下一轮 before_step 注入对话真相
    let context = history(&agent);
    assert_eq!(context.len(), 4);
    assert_eq!(context[2].text(), "换个方向");
}

#[tokio::test]
async fn legacy_memory_still_receives_a_history_mirror() {
    let memory = Arc::new(InMemoryMemory::new());
    let agent = plain(vec![crate::model::ChatResponse::from_text("回复")])
        .memory(memory.clone())
        .build()
        .unwrap();
    agent.call(Msg::user("user", "输入")).await.unwrap();
    // 镜像只为兼容旧读法，真相同样完整
    let mirrored = memory.get_messages().await.unwrap();
    assert_eq!(mirrored.len(), 2);
    assert_eq!(mirrored[1].text(), "回复");
    assert_eq!(history(&agent).len(), 2);
}

/// 中间件通过 `on_agent_state_ready` 拿到的必须是真实状态：能读也能改。
struct StateInjector;

#[async_trait::async_trait]
impl Middleware for StateInjector {
    fn name(&self) -> &str {
        "state-injector"
    }
    fn active_points(&self) -> &[crate::middleware::ExtensionPoint] {
        &[crate::middleware::ExtensionPoint::OnAgentStateReady]
    }
    fn on_agent_state_ready(
        &self,
        _ctx: &RuntimeContext,
        _input_msgs: &mut Vec<Msg>,
        state: &Arc<Mutex<crate::state::AgentState>>,
    ) {
        // 读：看到本次调用前的历史条数
        let existing = state.lock().unwrap().context.len();
        // 写：往上下文里塞一条提醒（对应 Java TaskReminderMiddleware）
        state
            .lock()
            .unwrap()
            .context
            .push(Msg::system("system", format!("提醒#{existing}")));
    }
}

#[tokio::test]
async fn middleware_state_ready_sees_and_mutates_real_state() {
    let agent = plain(vec![
        crate::model::ChatResponse::from_text("第二次"),
        crate::model::ChatResponse::from_text("第一次"),
    ])
    .middleware(Arc::new(StateInjector))
    .build()
    .unwrap();

    agent.call(Msg::user("user", "第一次输入")).await.unwrap();
    agent.call(Msg::user("user", "第二次输入")).await.unwrap();

    let history = history(&agent);
    // 第一次：0 条历史 → 提醒#0；第二次：3 条（提醒+输入+回复）→ 提醒#3
    let reminders: Vec<String> = history
        .iter()
        .filter(|message| message.text().starts_with("提醒#"))
        .map(|message| message.text())
        .collect();
    assert_eq!(reminders, vec!["提醒#0".to_string(), "提醒#3".to_string()]);
}

/// 慢模型：每次调用先睡一会，用来暴露并发下的状态交错。
struct SlowModel {
    delay: std::time::Duration,
    responses: Mutex<Vec<crate::model::ChatResponse>>,
}

#[async_trait::async_trait]
impl Model for SlowModel {
    async fn call(&self, _request: ChatRequest) -> Result<crate::model::ChatResponse> {
        tokio::time::sleep(self.delay).await;
        self.responses
            .lock()
            .unwrap()
            .pop()
            .ok_or_else(|| Error::Model("no more mock responses".into()))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_slot_calls_are_serialized() {
    let agent = Arc::new(
        ReActAgent::builder()
            .name("assistant")
            .sys_prompt("你是助手")
            .model(Arc::new(SlowModel {
                delay: std::time::Duration::from_millis(30),
                responses: Mutex::new(vec![
                    crate::model::ChatResponse::from_text("第二个回复"),
                    crate::model::ChatResponse::from_text("第一个回复"),
                ]),
            }))
            .default_session_id("shared")
            .max_iters(3)
            .build()
            .unwrap(),
    );

    let a = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.call(Msg::user("user", "第一句")).await })
    };
    let b = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.call(Msg::user("user", "第二句")).await })
    };
    a.await.unwrap().unwrap();
    b.await.unwrap().unwrap();

    // 串行的判据：输入与回复严格成对，不出现「两次输入挤出两次回复」的交错
    let history = history(&agent);
    assert_eq!(history.len(), 4);
    assert_eq!(history[0].role, crate::message::Role::User);
    assert_eq!(history[1].role, crate::message::Role::Assistant);
    assert_eq!(history[2].role, crate::message::Role::User);
    assert_eq!(history[3].role, crate::message::Role::Assistant);
}

// ---- 迭代边界钩子与 overflow 恢复（对应 Java CompactionMiddleware）----

/// 第一次调用报上下文溢出，之后正常响应。
struct OverflowThenOkModel {
    responses: Mutex<Vec<crate::model::ChatResponse>>,
    failed_once: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl Model for OverflowThenOkModel {
    async fn call(&self, _request: ChatRequest) -> Result<crate::model::ChatResponse> {
        use std::sync::atomic::Ordering;
        if !self.failed_once.swap(true, Ordering::SeqCst) {
            return Err(Error::Model(
                "This model's maximum context length is 4096 tokens. However, your messages resulted in 5000 tokens. Please reduce the length of the messages.".into(),
            ));
        }
        self.responses
            .lock()
            .unwrap()
            .pop()
            .ok_or_else(|| Error::Model("no more mock responses".into()))
    }
}

#[test]
fn overflow_error_patterns_match_java() {
    assert!(is_context_overflow_error(&Error::Model(
        "request failed: context_length_exceeded".into()
    )));
    assert!(is_context_overflow_error(&Error::Model(
        "the context length of 8192 tokens has been exceeded".into()
    )));
    assert!(is_context_overflow_error(&Error::Model(
        "maximum context size reached".into()
    )));
    assert!(is_context_overflow_error(&Error::Model(
        "token limit reached for this model".into()
    )));
    assert!(is_context_overflow_error(&Error::Model(
        "too many tokens in request".into()
    )));
    assert!(is_context_overflow_error(&Error::Model(
        "input exceeds the model's maximum context".into()
    )));
    assert!(is_context_overflow_error(&Error::Model(
        "please reduce the length of the messages".into()
    )));
    // 非溢出错误不命中
    assert!(!is_context_overflow_error(&Error::Model("connection refused".into())));
    assert!(!is_context_overflow_error(&Error::InvalidInput("bad input".into())));
}

#[tokio::test]
async fn iteration_hook_runs_before_each_reasoning() {
    // 两轮迭代（tool call → final）：钩子应在每轮 reasoning 前各调一次，forced=false
    let calls: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_for_hook = Arc::clone(&calls);
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    let agent = ReActAgent::builder()
        .name("assistant")
        .permission(Arc::new(crate::permission::AllowAll))
        .model(Arc::new(MockModel {
            responses: Mutex::new(vec![
                crate::model::ChatResponse::from_text("1 加 2 等于 3"),
                crate::model::ChatResponse {
                    content: vec![
                        ContentBlock::Text { text: "我来算一下".into() },
                        ContentBlock::ToolUse {
                            id: "call_1".into(),
                            name: "add".into(),
                            input: json!({"a": 1, "b": 2}),
                            state: None,
                            content: None,
                        },
                    ],
                    ..Default::default()
                },
            ]),
        }))
        .toolkit(toolkit)
        .memory(Arc::new(InMemoryMemory::new()))
        .iteration_hook(Arc::new(move |_rc, _state, forced, _sink| {
            calls_for_hook.lock().unwrap().push(forced);
            Box::pin(async { Ok(()) })
        }))
        .build()
        .unwrap();

    let reply = agent.call(Msg::user("user", "1加2等于几？")).await.unwrap();
    assert_eq!(reply.text(), "1 加 2 等于 3");
    assert_eq!(*calls.lock().unwrap(), vec![false, false]);
}

#[tokio::test]
async fn hook_context_change_is_persisted_before_reasoning() {
    // 钩子（压缩）改写上下文后必须立即落盘：步边界 persist 在钩子之前，
    // 若压缩结果只活在内存里，reasoning 期间进程重启会丢掉压缩，下次
    // 重载满上下文又触发压缩（「自动压缩刚完成，输入几个字又压缩」）。
    struct StorePeekingModel {
        store: Arc<dyn AgentStateStore>,
        seen_len: Arc<Mutex<Option<usize>>>,
    }
    #[async_trait::async_trait]
    impl Model for StorePeekingModel {
        async fn call(&self, _request: ChatRequest) -> Result<crate::model::ChatResponse> {
            let loaded = self
                .store
                .get::<AgentState>(None, "s-hook", slots::LEGACY_STATE_KEY)
                .unwrap();
            *self.seen_len.lock().unwrap() = loaded.map(|s| s.context.len());
            Ok(crate::model::ChatResponse::from_text("完成"))
        }
    }
    let store: Arc<dyn AgentStateStore> =
        Arc::new(crate::state::InMemoryAgentStateStore::new());
    let mut seeded = AgentState::new();
    seeded.session_id = "s-hook".to_string();
    seeded.context = (0..6).map(|i| Msg::user("user", &format!("m{i}"))).collect();
    store
        .save::<AgentState>(None, "s-hook", slots::LEGACY_STATE_KEY, &seeded)
        .unwrap();
    let seen = Arc::new(Mutex::new(None));
    let agent = ReActAgent::builder()
        .name("assistant")
        .model(Arc::new(StorePeekingModel {
            store: Arc::clone(&store),
            seen_len: Arc::clone(&seen),
        }))
        .memory(Arc::new(InMemoryMemory::new()))
        .state_store(Arc::clone(&store))
        .iteration_hook(Arc::new(|_rc, state, _forced, _sink| {
            // 模拟压缩提交：只保留最后一条。
            let mut guard = state.lock().unwrap();
            let keep = guard.context.last().cloned();
            guard.context.clear();
            if let Some(msg) = keep {
                guard.context.push(msg);
            }
            Box::pin(async { Ok(()) })
        }))
        .build()
        .unwrap();
    let reply = agent
        .call_with_context(
            RuntimeContext::new().with_session_id("s-hook"),
            Msg::user("user", "你好"),
        )
        .await
        .unwrap();
    assert_eq!(reply.text(), "完成");
    // reasoning 时持久层里已是压缩后的 1 条（而非钩子前的 7 条）。
    assert_eq!(*seen.lock().unwrap(), Some(1));
}

#[tokio::test]
async fn overflow_recovery_forces_compact_and_retries() {
    // 第一次 reasoning 报溢出 → 钩子以 forced=true 被调（模拟强制压缩：清空历史）
    // → 同轮重试成功。
    let forced_calls: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let forced_for_hook = Arc::clone(&forced_calls);
    let agent = ReActAgent::builder()
        .name("assistant")
        .model(Arc::new(OverflowThenOkModel {
            responses: Mutex::new(vec![crate::model::ChatResponse::from_text("恢复后的回答")]),
            failed_once: std::sync::atomic::AtomicBool::new(false),
        }))
        .memory(Arc::new(InMemoryMemory::new()))
        .iteration_hook(Arc::new(move |_rc, state, forced, _sink| {
            forced_for_hook.lock().unwrap().push(forced);
            if forced {
                // 模拟强制压缩：把对话真相清到只剩一条（真实实现是摘要替换）
                let mut guard = state.lock().unwrap();
                let keep = guard.context.last().cloned();
                guard.context.clear();
                if let Some(msg) = keep {
                    guard.context.push(msg);
                }
            }
            Box::pin(async { Ok(()) })
        }))
        .build()
        .unwrap();

    let reply = agent.call(Msg::user("user", "你好")).await.unwrap();
    assert_eq!(reply.text(), "恢复后的回答");
    // 第一次迭代边界（false）+ 溢出恢复（true）
    assert_eq!(*forced_calls.lock().unwrap(), vec![false, true]);
    // 恢复成功：历史里有 user + 最终回复
    let history = history(&agent);
    assert_eq!(history.len(), 2);
    assert_eq!(history[1].text(), "恢复后的回答");
}

#[tokio::test]
async fn non_overflow_error_propagates_without_hook_retry() {
    // 非溢出错误：即使有钩子也不做 forced 恢复，错误照常传播
    let calls: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_for_hook = Arc::clone(&calls);
    struct AlwaysErr;
    #[async_trait::async_trait]
    impl Model for AlwaysErr {
        async fn call(&self, _request: ChatRequest) -> Result<crate::model::ChatResponse> {
            Err(Error::Model("connection refused".into()))
        }
    }
    let agent = ReActAgent::builder()
        .name("assistant")
        .model(Arc::new(AlwaysErr))
        .memory(Arc::new(InMemoryMemory::new()))
        .iteration_hook(Arc::new(move |_rc, _state, forced, _sink| {
            calls_for_hook.lock().unwrap().push(forced);
            Box::pin(async { Ok(()) })
        }))
        .build()
        .unwrap();

    let result = agent.call(Msg::user("user", "你好")).await;
    assert!(result.is_err());
    // 只有迭代边界的常规调用，没有 forced 恢复
    assert_eq!(*calls.lock().unwrap(), vec![false]);
}

/// 预置一份「有 tool_use 无 tool_result」的历史（模拟工具执行前进程退出）。
fn seed_orphan_history(store: &Arc<dyn AgentStateStore>, session_id: &str) {
    let mut state = AgentState::new();
    state.session_id = session_id.to_string();
    state.context.push(Msg::user("user", "跑一下 ls"));
    state.context.push(Msg::assistant(
        "assistant",
        vec![ContentBlock::ToolUse {
            id: "call_1".into(),
            name: "shell".into(),
            input: json!({"cmd": "ls"}),
            state: None,
            content: None,
        }],
    ));
    store
        .save::<AgentState>(None, session_id, slots::LEGACY_STATE_KEY, &state)
        .unwrap();
}

/// 开启恢复后：历史里的孤儿 tool_use 被补上**错误**结果，
/// 模型请求里 tool_use 与 tool 消息重新配对（不再 400）。
#[tokio::test]
async fn pending_tool_recovery_patches_orphan_call_with_error_result() {
    let store: Arc<dyn AgentStateStore> = Arc::new(InMemoryAgentStateStore::new());
    seed_orphan_history(&store, "session-orphan");

    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_for_model = Arc::clone(&seen);
    struct Capturing {
        seen: Arc<Mutex<Vec<Vec<Msg>>>>,
    }
    #[async_trait::async_trait]
    impl Model for Capturing {
        async fn call(&self, request: ChatRequest) -> Result<crate::model::ChatResponse> {
            self.seen.lock().unwrap().push(request.messages);
            Ok(crate::model::ChatResponse::from_text("已恢复"))
        }
    }

    let agent = ReActAgent::builder()
        .name("assistant")
        .model(Arc::new(Capturing { seen }))
        .state_store(store)
        .default_session_id("session-orphan")
        .enable_pending_tool_recovery(true)
        .build()
        .unwrap();

    agent.call(Msg::user("user", "继续")).await.unwrap();

    // 模型收到的请求里：assistant 的 tool_use 有配对的 tool 消息
    let requests = seen_for_model.lock().unwrap();
    let first = &requests[0];
    let tool_use_ids: Vec<String> = first
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let result_ids: Vec<String> = first
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolResult { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_use_ids, vec!["call_1".to_string()]);
    assert_eq!(result_ids, vec!["call_1".to_string()]);

    // 补的是错误结果，不是成功——不伪造执行结论
    let result_state = first
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            ContentBlock::ToolResult { state, .. } => Some(*state),
            _ => None,
        })
        .unwrap();
    assert_eq!(result_state, ToolResultState::Error);
}

/// 恢复关闭时不动历史（默认保守：补齐等于替用户下「失败」的结论），
/// 并显式报错而不是把未配对的 tool_use 带进模型请求（协议层 400）。
#[tokio::test]
async fn pending_tool_recovery_is_off_by_default() {
    let store: Arc<dyn AgentStateStore> = Arc::new(InMemoryAgentStateStore::new());
    seed_orphan_history(&store, "session-no-recovery");

    let agent = plain(vec![crate::model::ChatResponse::from_text("回复")])
        .state_store(store)
        .default_session_id("session-no-recovery")
        .build()
        .unwrap();

    let error = agent.call(Msg::user("user", "继续")).await.unwrap_err();
    assert!(
        error.to_string().contains("pending tool calls exist without results"),
        "恢复关闭时应显式报错：{error}"
    );

    // 历史里仍然没有 tool_result：孤儿原样保留
    let has_result = history(&agent)
        .iter()
        .flat_map(|m| m.content.iter())
        .any(|b| matches!(b, ContentBlock::ToolResult { .. }));
    assert!(!has_result, "恢复关闭时不应补齐");
}

/// ASKING（等用户确认）的调用不算孤儿：补齐会破坏 HITL 语义。
///
/// 本次调用又没带确认结果 → 显式失败（对齐 Java `validateAndAcceptConfirmResults`
/// 的 IllegalStateException）：不能把未配对的 tool_use 带进模型请求。
#[tokio::test]
async fn pending_tool_recovery_skips_asking_tool_calls() {
    let store: Arc<dyn AgentStateStore> = Arc::new(InMemoryAgentStateStore::new());
    let mut state = AgentState::new();
    state.session_id = "session-asking".to_string();
    state.context.push(Msg::user("user", "跑一下 ls"));
    state.context.push(Msg::assistant(
        "assistant",
        vec![ContentBlock::ToolUse {
            id: "call_1".into(),
            name: "shell".into(),
            input: json!({"cmd": "ls"}),
            state: Some(ToolCallState::Asking),
            content: None,
        }],
    ));
    store
        .save::<AgentState>(None, "session-asking", slots::LEGACY_STATE_KEY, &state)
        .unwrap();

    let agent = plain(vec![crate::model::ChatResponse::from_text("回复")])
        .state_store(store)
        .default_session_id("session-asking")
        .enable_pending_tool_recovery(true)
        .build()
        .unwrap();

    let error = agent.call(Msg::user("user", "继续")).await.unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("awaiting approval"),
        "错误应指明待授权的调用：{message}"
    );

    // 历史里没有被补出来的 ToolResult：ASKING 的调用不被补齐。
    let has_result = history(&agent)
        .iter()
        .flat_map(|m| m.content.iter())
        .any(|b| matches!(b, ContentBlock::ToolResult { .. }));
    assert!(!has_result, "ASKING 的调用不应被补齐");
}

/// 恢复的会话 + ASKING + 本次无确认结果：报错的同时必须重新挂出
/// `RequireUserConfirm`——上一轮的确认卡片已随进程消失，前端不知道有
/// pending 调用；只报错不给入口，用户既不能继续对话也无法批准，死锁。
#[tokio::test]
async fn asking_without_confirm_input_reemits_require_user_confirm() {
    let store: Arc<dyn AgentStateStore> = Arc::new(InMemoryAgentStateStore::new());
    let mut state = AgentState::new();
    state.session_id = "session-asking-reemit".to_string();
    state.context.push(Msg::user("user", "跑一下 ls"));
    state.context.push(Msg::assistant(
        "assistant",
        vec![ContentBlock::ToolUse {
            id: "call_1".into(),
            name: "shell".into(),
            input: json!({"cmd": "ls"}),
            state: Some(ToolCallState::Asking),
            content: None,
        }],
    ));
    store
        .save::<AgentState>(None, "session-asking-reemit", slots::LEGACY_STATE_KEY, &state)
        .unwrap();

    let agent = plain(vec![crate::model::ChatResponse::from_text("回复")])
        .state_store(store)
        .default_session_id("session-asking-reemit")
        .enable_pending_tool_recovery(true)
        .build()
        .unwrap();

    let mut rx = agent
        .stream_events(Msg::user("user", "继续"))
        .await
        .unwrap();
    let mut saw_confirm = false;
    let mut saw_error = false;
    while let Some(event) = rx.recv().await {
        match event.kind {
            AgentEventKind::RequireUserConfirm { tool_calls, .. } => {
                saw_confirm = true;
                assert_eq!(tool_calls.len(), 1, "挂出的应是被卡住的调用");
                assert!(
                    matches!(&tool_calls[0], ContentBlock::ToolUse { id, .. } if id == "call_1"),
                    "挂出的调用应与历史 ASKING 一致: {:?}",
                    tool_calls[0]
                );
            }
            AgentEventKind::Error { .. } => saw_error = true,
            _ => {}
        }
    }
    assert!(
        saw_confirm,
        "必须重新挂出 RequireUserConfirm（前端据此重建审批卡片）"
    );
    assert!(saw_error, "报错语义保留：本轮仍以失败收场");
}

/// 部分批准：只覆盖了部分 ASKING 调用时，剩余的继续等授权，本轮重新挂起
/// （对齐 Java `resumeAgent` → `acting` → 权限门再次 ASK → 再次挂起）。
///
/// 关键：不能带着未配对的 `tool_use` 继续推理（协议层 400）。
#[tokio::test]
async fn partial_confirm_leaves_remaining_asking_calls_suspended() {
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    toolkit.register(Arc::new(WebSearchTool));
    let agent = ReActAgent::builder()
        .name("assistant")
        .model(Arc::new(MockModel {
            responses: Mutex::new(vec![
                crate::model::ChatResponse::from_text("都执行完了"),
                crate::model::ChatResponse {
                    content: vec![
                        ContentBlock::ToolUse {
                            id: "call_add".into(),
                            name: "add".into(),
                            input: json!({"a": 1, "b": 2}),
                            state: None,
                            content: None,
                        },
                        ContentBlock::ToolUse {
                            id: "call_web".into(),
                            name: "web_search".into(),
                            input: json!({"q": "rust"}),
                            state: None,
                            content: None,
                        },
                    ],
                    ..Default::default()
                },
            ]),
        }))
        .toolkit(toolkit)
        .memory(Arc::new(InMemoryMemory::new()))
        .permission(Arc::new(AskAll))
        .build()
        .unwrap();

    // 第一轮：两个调用都挂起
    let reply = agent.call(Msg::user("user", "算一下并搜一下")).await.unwrap();
    assert_eq!(reply.text(), "");

    // 只批准 add：web_search 名字不同，不自动放行，仍待授权
    let confirm = crate::event::ConfirmResult {
        confirmed: true,
        tool_call: ContentBlock::ToolUse {
            id: "call_add".into(),
            name: "add".into(),
            input: json!({"a": 1, "b": 2}),
            state: None,
            content: None,
        },
        rules: None,
        reason: None,
    };
    let confirm_msg = Msg::new(Role::User, "user", Vec::new()).with_metadata(
        serde_json::json!({
            (crate::message::metadata_keys::CONFIRM_RESULTS):
                serde_json::to_value(vec![confirm]).unwrap(),
        }),
    );
    let reply2 = agent.call(confirm_msg).await.unwrap();

    // 本轮重新挂起：不再发模型请求（模型只准备了一次响应，用完即证伪）
    assert!(
        reply2.text().is_empty(),
        "剩余调用待授权时应重新挂起，而不是继续推理：{}",
        reply2.text()
    );
    assert_eq!(
        reply2.generate_reason,
        Some(GenerateReason::PermissionAsking),
        "应带 PermissionAsking 停止原因"
    );

    // 已批准的调用有真实结果；未批准的调用仍无结果（不能被补齐成成功）
    let history = history(&agent);
    let results: Vec<(String, ToolResultState)> = history
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolResult { id, state, .. } => Some((id.clone(), state.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1, "只有已批准的调用该有结果: {results:?}");
    assert_eq!(results[0].0, "call_add");
    assert!(matches!(results[0].1, ToolResultState::Success));
}

/// 恢复关闭且历史里仍有孤儿调用 → 显式失败，而不是把未配对的 tool_use
/// 带进模型请求变成 400（对齐 Java `doCallInner` 末段的 IllegalStateException）。
#[tokio::test]
async fn pending_tool_recovery_disabled_fails_explicitly() {
    let store: Arc<dyn AgentStateStore> = Arc::new(InMemoryAgentStateStore::new());
    let mut state = AgentState::new();
    state.session_id = "session-orphan-off".to_string();
    state.context.push(Msg::user("user", "跑一下 ls"));
    state.context.push(Msg::assistant(
        "assistant",
        vec![ContentBlock::ToolUse {
            id: "call_1".into(),
            name: "shell".into(),
            input: json!({"cmd": "ls"}),
            state: None,
            content: None,
        }],
    ));
    store
        .save::<AgentState>(None, "session-orphan-off", slots::LEGACY_STATE_KEY, &state)
        .unwrap();

    let agent = plain(vec![crate::model::ChatResponse::from_text("回复")])
        .state_store(store)
        .default_session_id("session-orphan-off")
        .build()
        .unwrap();

    let error = agent.call(Msg::user("user", "继续")).await.unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("pending tool calls exist without results"),
        "错误应指明是孤儿调用未补齐：{message}"
    );
    assert!(message.contains("call_1"), "错误应列出孤儿调用 id：{message}");
}

/// 已有真实结果的调用不被覆盖（真实结果优先）。
#[tokio::test]
async fn pending_tool_recovery_keeps_existing_real_result() {
    let store: Arc<dyn AgentStateStore> = Arc::new(InMemoryAgentStateStore::new());
    let mut state = AgentState::new();
    state.session_id = "session-paired".to_string();
    state.context.push(Msg::user("user", "跑一下 ls"));
    state.context.push(Msg::assistant(
        "assistant",
        vec![ContentBlock::ToolUse {
            id: "call_1".into(),
            name: "shell".into(),
            input: json!({"cmd": "ls"}),
            state: None,
            content: None,
        }],
    ));
    state.context.push(Msg::tool_result(
        "assistant",
        "call_1",
        "shell",
        "file.txt",
        ToolResultState::Success,
    ));
    store
        .save::<AgentState>(None, "session-paired", slots::LEGACY_STATE_KEY, &state)
        .unwrap();

    let agent = plain(vec![crate::model::ChatResponse::from_text("回复")])
        .state_store(store)
        .default_session_id("session-paired")
        .enable_pending_tool_recovery(true)
        .build()
        .unwrap();

    agent.call(Msg::user("user", "继续")).await.unwrap();

    let results: Vec<(String, ToolResultState)> = history(&agent)
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolResult { id, state, .. } => Some((id.clone(), *state)),
            _ => None,
        })
        .collect();
    // 只有原来那一条成功结果，没有多出合成的错误结果
    assert_eq!(
        results,
        vec![("call_1".to_string(), ToolResultState::Success)]
    );
}

/// 模型调用失败时：事件流里出现 Error 事件，失败不再被静默吞掉。
#[tokio::test]
async fn model_failure_emits_error_event() {
    struct Failing;
    #[async_trait::async_trait]
    impl Model for Failing {
        async fn call(&self, _request: ChatRequest) -> Result<crate::model::ChatResponse> {
            Err(Error::Model("connection refused".into()))
        }
    }
    let agent = ReActAgent::builder()
        .name("assistant")
        .model(Arc::new(Failing))
        .memory(Arc::new(InMemoryMemory::new()))
        .build()
        .unwrap();

    let (mut rx, task) = agent
        .stream_events_with_context(RuntimeContext::new(), Msg::user("user", "你好"))
        .await
        .unwrap();
    let mut saw_error = false;
    while let Some(event) = rx.recv().await {
        if let AgentEventKind::Error { message, .. } = &event.kind {
            assert!(message.contains("connection refused"), "{message}");
            saw_error = true;
        }
    }
    task.await.unwrap();
    assert!(saw_error, "模型失败必须发出 Error 事件");
}

/// 大批次检查点：单条消息发起超过步长的调用时，只执行前 N 个，其余写入
/// 「未执行」占位结果并注入一条合成事实快照；下一轮由模型自行决定。
#[tokio::test]
async fn large_batch_splits_at_checkpoint_and_defers_rest() {
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    let tool_use = |id: &str, a: f64, b: f64| ContentBlock::ToolUse {
        id: id.to_string(),
        name: "add".to_string(),
        input: json!({"a": a, "b": b}),
        state: None,
        content: None,
    };
    let agent = ReActAgent::builder()
        .name("assistant")
        .permission(Arc::new(crate::permission::AllowAll))
        .toolkit(toolkit)
        .model(Arc::new(MockModel {
            // 后进先出：第二轮为最终回复，第一轮为 3 个调用
            responses: Mutex::new(vec![
                crate::model::ChatResponse::from_text("done"),
                crate::model::ChatResponse {
                    content: vec![
                        tool_use("call_1", 1.0, 1.0),
                        tool_use("call_2", 2.0, 2.0),
                        tool_use("call_3", 3.0, 3.0),
                    ],
                    ..Default::default()
                },
            ]),
        }))
        .memory(Arc::new(InMemoryMemory::new()))
        .acting_batch_checkpoint(2)
        .max_iters(5)
        .build()
        .unwrap();

    agent.call(Msg::user("user", "算三组数")).await.unwrap();

    let results: Vec<(String, ToolResultState)> = history(&agent)
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolResult { id, state, .. } => Some((id.clone(), *state)),
            _ => None,
        })
        .collect();
    // 前两个真实执行（成功），第三个是占位（「未执行」，错误态）
    assert_eq!(
        results,
        vec![
            ("call_1".to_string(), ToolResultState::Success),
            ("call_2".to_string(), ToolResultState::Success),
            ("call_3".to_string(), ToolResultState::Error),
        ]
    );
    let context = history(&agent);
    let note = context
        .iter()
        .find(|msg| {
            msg.metadata
                .as_ref()
                .and_then(|m| m.as_object())
                .map(|o| {
                    o.get(crate::message::metadata_keys::REMINDER_KIND).and_then(Value::as_str)
                        == Some("batch_checkpoint")
                })
                .unwrap_or(false)
        })
        .expect("应存在批次检查点快照");
    let text = note.text();
    assert!(text.contains("3 个工具调用"), "{text}");
    assert!(text.contains("1 个未执行"), "{text}");
    assert!(
        note.metadata
            .as_ref()
            .and_then(|m| m.as_object())
            .and_then(|o| o.get(crate::message::metadata_keys::SYNTHETIC))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        "快照必须是合成消息: {:?}",
        note.metadata
    );
    // 占位结果明确说明未执行
    let placeholder = history(&agent)
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolResult { id, output, .. } if id == "call_3" => Some(
                output
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(""),
            ),
            _ => None,
        })
        .find(|t| !t.is_empty())
        .expect("call_3 应有占位结果");
    assert!(placeholder.contains("未执行"), "{placeholder}");
}

/// 批次不超步长：全部执行，不注入快照（既有行为不变）。
#[tokio::test]
async fn batch_within_checkpoint_executes_all_without_note() {
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    let tool_use = |id: &str| ContentBlock::ToolUse {
        id: id.to_string(),
        name: "add".to_string(),
        input: json!({"a": 1.0, "b": 1.0}),
        state: None,
        content: None,
    };
    let agent = ReActAgent::builder()
        .name("assistant")
        .permission(Arc::new(crate::permission::AllowAll))
        .toolkit(toolkit)
        .model(Arc::new(MockModel {
            responses: Mutex::new(vec![
                crate::model::ChatResponse::from_text("done"),
                crate::model::ChatResponse {
                    content: vec![tool_use("call_1"), tool_use("call_2")],
                    ..Default::default()
                },
            ]),
        }))
        .memory(Arc::new(InMemoryMemory::new()))
        .max_iters(5)
        .build()
        .unwrap();

    agent.call(Msg::user("user", "算两组数")).await.unwrap();

    let results: Vec<(String, ToolResultState)> = history(&agent)
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolResult { id, state, .. } => Some((id.clone(), *state)),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        vec![
            ("call_1".to_string(), ToolResultState::Success),
            ("call_2".to_string(), ToolResultState::Success),
        ]
    );
    assert!(
        !history(&agent).iter().any(|msg| {
            msg.metadata
                .as_ref()
                .and_then(|m| m.as_object())
                .map(|o| o.contains_key(crate::message::metadata_keys::REMINDER_KIND))
                .unwrap_or(false)
        }),
        "步长内不注入检查点快照"
    );
}

/// 步长为 0：关闭检查点，大批次照旧全执行。
#[tokio::test]
async fn checkpoint_zero_disables_splitting() {
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    let tool_use = |id: &str| ContentBlock::ToolUse {
        id: id.to_string(),
        name: "add".to_string(),
        input: json!({"a": 1.0, "b": 1.0}),
        state: None,
        content: None,
    };
    let agent = ReActAgent::builder()
        .name("assistant")
        .permission(Arc::new(crate::permission::AllowAll))
        .toolkit(toolkit)
        .model(Arc::new(MockModel {
            responses: Mutex::new(vec![
                crate::model::ChatResponse::from_text("done"),
                crate::model::ChatResponse {
                    content: vec![tool_use("call_1"), tool_use("call_2"), tool_use("call_3")],
                    ..Default::default()
                },
            ]),
        }))
        .memory(Arc::new(InMemoryMemory::new()))
        .acting_batch_checkpoint(0)
        .max_iters(5)
        .build()
        .unwrap();

    agent.call(Msg::user("user", "算三组数")).await.unwrap();

    let results: Vec<ToolResultState> = history(&agent)
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolResult { state, .. } => Some(*state),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        vec![
            ToolResultState::Success,
            ToolResultState::Success,
            ToolResultState::Success,
        ]
    );
    assert!(
        !history(&agent).iter().any(|msg| {
            msg.metadata
                .as_ref()
                .and_then(|m| m.as_object())
                .map(|o| o.contains_key(crate::message::metadata_keys::REMINDER_KIND))
                .unwrap_or(false)
        }),
        "关闭检查点时不注入快照"
    );
}

/// 每回合只拆一次：模型看过快照后重新发起的大批次全量执行，不再注入第二张快照。
#[tokio::test]
async fn batch_checkpoint_splits_once_per_turn() {
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    let tool_use = |id: &str| ContentBlock::ToolUse {
        id: id.to_string(),
        name: "add".to_string(),
        input: json!({"a": 1.0, "b": 1.0}),
        state: None,
        content: None,
    };
    let agent = ReActAgent::builder()
        .name("assistant")
        .permission(Arc::new(crate::permission::AllowAll))
        .toolkit(toolkit)
        .model(Arc::new(MockModel {
            // 后进先出：第一轮 3 个调用（拆批），第二轮重发 3 个（不拆），第三轮收尾。
            responses: Mutex::new(vec![
                crate::model::ChatResponse::from_text("done"),
                crate::model::ChatResponse {
                    content: vec![tool_use("call_4"), tool_use("call_5"), tool_use("call_6")],
                    ..Default::default()
                },
                crate::model::ChatResponse {
                    content: vec![tool_use("call_1"), tool_use("call_2"), tool_use("call_3")],
                    ..Default::default()
                },
            ]),
        }))
        .memory(Arc::new(InMemoryMemory::new()))
        .acting_batch_checkpoint(2)
        .max_iters(5)
        .build()
        .unwrap();

    agent.call(Msg::user("user", "算多组数")).await.unwrap();

    let context = history(&agent);
    let notes = context
        .iter()
        .filter(|msg| {
            msg.metadata
                .as_ref()
                .and_then(|m| m.as_object())
                .and_then(|o| o.get(crate::message::metadata_keys::REMINDER_KIND))
                .and_then(Value::as_str)
                == Some("batch_checkpoint")
        })
        .count();
    assert_eq!(notes, 1, "每回合最多注入一张快照");
    // 结果序列：第一批前 2 个真实执行，call_3 占位（Error），重发批全量执行。
    let states: Vec<ToolResultState> = context
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolResult { state, .. } => Some(*state),
            _ => None,
        })
        .collect();
    assert_eq!(
        states,
        vec![
            ToolResultState::Success,
            ToolResultState::Success,
            ToolResultState::Error,
            ToolResultState::Success,
            ToolResultState::Success,
            ToolResultState::Success,
        ]
    );
}
