use super::*;
use serde_json::json;
use std::sync::Mutex;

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
        json!({
            "type": "object",
            "properties": {
                "a": { "type": "number" },
                "b": { "type": "number" }
            },
            "required": ["a", "b"]
        })
    }
    async fn call(&self, input: Value) -> Result<ToolOutput> {
        let a = input["a"].as_f64().unwrap_or(0.0);
        let b = input["b"].as_f64().unwrap_or(0.0);
        Ok(ToolOutput::ok((a + b).to_string()))
    }
}

struct NamedTool(&'static str);

#[async_trait::async_trait]
impl Tool for NamedTool {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        "测试工具"
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    async fn call(&self, _input: Value) -> Result<ToolOutput> {
        Ok(ToolOutput::ok(self.0))
    }
}

#[tokio::test]
async fn register_and_call() {
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    assert!(toolkit.contains("add"));

    let schemas = toolkit.schemas();
    assert_eq!(schemas.len(), 1);
    assert_eq!(schemas[0].name, "add");

    let out = toolkit.call("add", json!({ "a": 1, "b": 2 })).await.unwrap();
    assert_eq!(out.content, "3");
    assert_eq!(out.state, ToolResultState::Success);
}

#[tokio::test]
async fn call_unregistered_tool() {
    let toolkit = Toolkit::new();
    let err = toolkit.call("nope", json!({})).await.unwrap_err();
    assert!(matches!(err, Error::Tool(_)));
}

/// 参数校验：缺 required 字段 → error 结果（不是 denied），模型可修正重试。
#[tokio::test]
async fn missing_required_parameter_returns_error() {
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    let out = toolkit.call("add", json!({ "a": 1 })).await.unwrap();
    assert_eq!(out.state, ToolResultState::Error);
    assert!(out.content.contains("missing required parameters: b"));
}

/// 分组可见性：inactive 组的工具不出现在 schema 中；未分组工具始终可见。
#[tokio::test]
async fn group_visibility() {
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    toolkit.register(Arc::new(NamedTool("admin_tool")));
    toolkit.create_group("admin", "管理工具", false, ToolGroupScope::Meta);
    toolkit.add_tool_to_group("admin", "admin_tool").unwrap();

    // admin 组 inactive → 只有 add 可见
    let names: Vec<String> = toolkit.schemas().into_iter().map(|s| s.name).collect();
    assert_eq!(names, vec!["add"]);

    // 激活后可见
    toolkit.set_group_active("admin", true).unwrap();
    assert_eq!(toolkit.schemas().len(), 2);
    assert_eq!(toolkit.active_groups(), vec!["admin"]);
}

/// setActiveGroups 替换语义：只保留列出的组为 active。
#[tokio::test]
async fn set_active_groups_is_replacement() {
    let mut toolkit = Toolkit::new();
    toolkit.create_group("g1", "", true, ToolGroupScope::Meta);
    toolkit.create_group("g2", "", true, ToolGroupScope::Meta);
    toolkit.set_active_groups(&["g2"]).unwrap();
    assert_eq!(toolkit.active_groups(), vec!["g2"]);

    let err = toolkit.set_active_groups(&["missing"]).unwrap_err();
    assert!(matches!(err, Error::Tool(_)));
}

/// 拦截器：deny 短路（结果状态为 Denied）、order 大的先执行、外层能观察短路结果。
struct DenyInterceptor {
    order: i32,
    /// 是否检查 `forbidden` 参数并拒绝（用于构造「内层拒绝、外层观察」场景）
    deny: bool,
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl ToolCallInterceptor for DenyInterceptor {
    fn order(&self) -> i32 {
        self.order
    }
    async fn before(&self, inv: &mut ToolInvocation) -> Option<ToolOutput> {
        self.log.lock().unwrap().push(format!("before({})", self.order));
        if self.deny && inv.input.get("forbidden").is_some() {
            return Some(ToolOutput::denied("策略拒绝"));
        }
        None
    }
    async fn after(&self, _inv: &ToolInvocation, output: ToolOutput) -> ToolOutput {
        self.log.lock().unwrap().push(format!("after({})", self.order));
        output
    }
}

#[tokio::test]
async fn interceptor_chain_order_and_short_circuit() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    // 先注册 order=1，再注册 order=5：链应为 5 → 1（大的在外层）
    toolkit.add_interceptor(Arc::new(DenyInterceptor {
        order: 1,
        deny: true,
        log: log.clone(),
    }));
    toolkit.add_interceptor(Arc::new(DenyInterceptor {
        order: 5,
        deny: false,
        log: log.clone(),
    }));

    // 正常放行：before 外层→内层，after 内层→外层
    let out = toolkit.call("add", json!({"a": 1, "b": 2})).await.unwrap();
    assert_eq!(out.state, ToolResultState::Success);
    assert_eq!(
        *log.lock().unwrap(),
        vec!["before(5)", "before(1)", "after(1)", "after(5)"]
    );

    // 内层拒绝（order=1 的 before 短路）：已进入链的外层 order=5 仍能观察到拒绝结果
    log.lock().unwrap().clear();
    let out = toolkit
        .call("add", json!({"a": 1, "b": 2, "forbidden": true}))
        .await
        .unwrap();
    assert_eq!(out.state, ToolResultState::Denied);
    assert_eq!(
        *log.lock().unwrap(),
        vec!["before(5)", "before(1)", "after(5)"]
    );
}

/// 拦截器改写参数：改写后的 input 传给工具，不再重新校验。
struct RewriteInterceptor;

#[async_trait::async_trait]
impl ToolCallInterceptor for RewriteInterceptor {
    async fn before(&self, inv: &mut ToolInvocation) -> Option<ToolOutput> {
        inv.input = json!({"a": 10, "b": 20});
        None
    }
}

#[tokio::test]
async fn interceptor_can_rewrite_input() {
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(AddTool));
    toolkit.add_interceptor(Arc::new(RewriteInterceptor));
    let out = toolkit.call("add", json!({"a": 1, "b": 2})).await.unwrap();
    assert_eq!(out.content, "30");
}

/// 外部工具（schema-only）：出现在 schema 列表，调用即挂起。
#[tokio::test]
async fn external_tool_suspends_on_call() {
    let mut toolkit = Toolkit::new();
    toolkit.register_schema(ToolSchema {
        name: "browser_click".into(),
        description: "浏览器点击".into(),
        parameters: json!({"type": "object"}),
    });
    assert!(toolkit.is_external("browser_click"));
    assert_eq!(toolkit.schemas().len(), 1);

    let err = toolkit.call("browser_click", json!({})).await.unwrap_err();
    assert!(matches!(err, Error::ToolSuspended(_)));
}

/// 工具通过 call_with_context 推送进度：ToolProgress 事件进入事件流。
struct ProgressTool;

#[async_trait::async_trait]
impl Tool for ProgressTool {
    fn name(&self) -> &str {
        "long_task"
    }
    fn description(&self) -> &str {
        "长任务"
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    async fn call(&self, _input: Value) -> Result<ToolOutput> {
        Ok(ToolOutput::ok("done"))
    }
    async fn call_with_context(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        ctx.emit_progress(ContentBlock::Text {
            text: "进度 50%".into(),
        })
        .await;
        self.call(input).await
    }
}

#[tokio::test]
async fn tool_emits_progress_events() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let ctx = ToolContext {
        reply_id: "reply_1".into(),
        emitter: Some(tx),
        ..ToolContext::new("call_1", "long_task")
    };
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(ProgressTool));

    let out = toolkit
        .call_with_context("long_task", json!({}), &ctx)
        .await
        .unwrap();
    assert_eq!(out.state, ToolResultState::Success);

    let event = rx.recv().await.expect("progress event");
    match event.kind {
        AgentEventKind::ToolProgress {
            reply_id,
            tool_call_id,
            tool_call_name,
            content,
        } => {
            assert_eq!(reply_id, "reply_1");
            assert_eq!(tool_call_id, "call_1");
            assert_eq!(tool_call_name, "long_task");
            assert!(matches!(content, ContentBlock::Text { text } if text == "进度 50%"));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

/// copy()：组状态独立，工具按 Arc 共享。
#[tokio::test]
async fn copy_is_independent_for_groups() {
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(NamedTool("t1")));
    toolkit.create_group("g", "", true, ToolGroupScope::Meta);
    toolkit.add_tool_to_group("g", "t1").unwrap();

    let mut cloned = toolkit.copy();
    cloned.set_group_active("g", false).unwrap();
    assert!(toolkit.get_group("g").unwrap().active);
    assert!(!cloned.get_group("g").unwrap().active);
}

/// 元工具：模型按任务重新装备工具组（替换语义），激活集写会话状态而非共享 Toolkit。
#[tokio::test]
async fn meta_tool_resets_equipped_groups() {
    let mut toolkit = Toolkit::new();
    toolkit.register(Arc::new(NamedTool("web_search_tool")));
    toolkit.register(Arc::new(NamedTool("db_query_tool")));
    toolkit.create_group("web", "联网检索", false, ToolGroupScope::Meta);
    toolkit.create_group("db", "数据库查询", false, ToolGroupScope::Meta);
    toolkit.add_tool_to_group("web", "web_search_tool").unwrap();
    toolkit.add_tool_to_group("db", "db_query_tool").unwrap();

    toolkit.register_meta_tool();
    let state = Arc::new(Mutex::new(crate::state::AgentState::with_session_id("s")));
    let groups = || {
        state
            .lock()
            .unwrap()
            .tool_context
            .activated_groups()
            .to_vec()
    };

    // 初始无激活组：只有未分组的元工具自身可见
    let names: Vec<String> = toolkit
        .schemas_with(&groups())
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, vec!["reset_equipped_tools"]);

    // 元工具参数枚举只含 META 组名
    let meta_tool = toolkit.get("reset_equipped_tools").unwrap();
    assert_eq!(
        meta_tool.parameters()["properties"]["to_activate"]["items"]["enum"],
        json!(["db", "web"])
    );

    // 装备 web 组（激活集写会话状态）
    let ctx = ToolContext {
        state: Some(state.clone()),
        ..ToolContext::new("call_1", "reset_equipped_tools")
    };
    let out = toolkit
        .call_with_context("reset_equipped_tools", json!({"to_activate": ["web"]}), &ctx)
        .await
        .unwrap();
    assert_eq!(out.state, ToolResultState::Success);
    assert!(out.content.contains("web"));
    assert!(out.content.contains("<tool-instructions>"));
    assert_eq!(groups(), vec!["web".to_string()]);

    let names: Vec<String> = toolkit
        .schemas_with(&groups())
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert!(names.contains(&"web_search_tool".to_string()));
    assert!(!names.contains(&"db_query_tool".to_string()));

    // 替换语义：只留 db
    toolkit
        .call_with_context("reset_equipped_tools", json!({"to_activate": ["db"]}), &ctx)
        .await
        .unwrap();
    assert_eq!(groups(), vec!["db".to_string()]);

    // 共享 Toolkit 的组激活状态未被元工具修改（激活状态属会话）
    assert!(!toolkit.get_group("web").unwrap().active);
    assert!(!toolkit.get_group("db").unwrap().active);

    // 空列表 → 全部 META 组停用
    let out = toolkit
        .call_with_context("reset_equipped_tools", json!({"to_activate": []}), &ctx)
        .await
        .unwrap();
    assert_eq!(out.content, "All META tool groups are currently deactivated.");
    assert!(groups().is_empty());

    // 不可管理的组名 → error 结果（不是 denied）
    let out = toolkit
        .call_with_context("reset_equipped_tools", json!({"to_activate": ["nope"]}), &ctx)
        .await
        .unwrap();
    assert_eq!(out.state, ToolResultState::Error);
    assert!(out.content.contains("not manageable"));
}

/// 元工具在无会话状态时报错而不是 panic。
#[tokio::test]
async fn meta_tool_without_state_returns_error() {
    let mut toolkit = Toolkit::new();
    toolkit.create_group("web", "联网检索", false, ToolGroupScope::Meta);
    toolkit.register_meta_tool();
    let ctx = ToolContext::new("call_1", "reset_equipped_tools");
    let out = toolkit
        .call_with_context("reset_equipped_tools", json!({"to_activate": ["web"]}), &ctx)
        .await
        .unwrap();
    assert_eq!(out.state, ToolResultState::Error);
    assert!(out.content.contains("No session state"), "{out:?}");
}

/// replace_meta 只替换 META 组，保留 EXTERNAL/skill 激活的组。
#[tokio::test]
async fn activation_replace_meta_keeps_external_groups() {
    let activation = ToolActivation::new(vec!["skill_group".into(), "web".into()]);
    activation
        .replace_meta(&["web".into(), "db".into()], &["db".into()])
        .await;
    let mut snapshot = activation.snapshot().await;
    snapshot.sort();
    assert_eq!(snapshot, vec!["db", "skill_group"]);
}
