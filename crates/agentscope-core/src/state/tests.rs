use super::*;
use crate::message::Msg;

// ---------- AgentState ----------

#[test]
fn agent_state_json_roundtrip_fills_defaults() {
    let mut state = AgentState::with_session_id("s-1");
    state.summary = "滚动摘要".into();
    state.cur_iter = 3;
    state.push_context(Msg::user("user", "你好"));

    let json = state.to_json().unwrap();
    let back = AgentState::from_json_str(&json).unwrap();
    assert_eq!(back.session_id, "s-1");
    assert_eq!(back.summary, "滚动摘要");
    assert_eq!(back.cur_iter, 3);
    assert_eq!(back.context.len(), 1);
    assert_eq!(back.reply_id, state.reply_id);

    // 旧版本 JSON 缺字段时应全部走默认值，不报错。
    let legacy = AgentState::from_json_str("{\"session_id\":\"s-2\"}").unwrap();
    assert_eq!(legacy.session_id, "s-2");
    assert_eq!(legacy.cur_iter, 0);
    assert!(!legacy.shutdown_interrupted);
    assert!(legacy.tool_context.activated_groups().is_empty());
    assert_eq!(legacy.tasks_context.revision(), 0);
    assert!(!legacy.plan_mode_context.plan_active);
}

#[test]
fn rotate_reply_id_changes_id() {
    let mut state = AgentState::new();
    let before = state.reply_id.clone();
    state.rotate_reply_id();
    assert_ne!(state.reply_id, before);
    assert_eq!(state.reply_id.len(), 32);
}

// ---------- TaskContextState ----------

fn confirmed_scope(state: &mut TaskContextState) {
    state
        .begin_task(TaskScope::new("t-1", "修好登录", "user:req").unwrap(), 0)
        .unwrap();
}

#[test]
fn task_revision_guards_writes() {
    let mut state = TaskContextState::default();
    confirmed_scope(&mut state);
    assert_eq!(state.revision(), 1);
    // 用过期的修订号写，必须失败。
    let err = state
        .replace_tasks(vec![Task::new("a", "b")], 0)
        .unwrap_err();
    assert!(matches!(err, StateError::ConcurrentModification(_)));
    state.replace_tasks(vec![Task::new("a", "b")], 1).unwrap();
    assert_eq!(state.tasks().len(), 1);
    assert_eq!(state.revision(), 2);
}

#[test]
fn begin_task_requires_new_identity_and_clears_progress() {
    let mut state = TaskContextState::default();
    confirmed_scope(&mut state);
    state
        .replace_tasks(vec![Task::new("旧任务", "d")], state.revision())
        .unwrap();
    // 同 taskId 换目标：拒绝，避免新旧证据混用。
    let err = state
        .begin_task(TaskScope::new("t-1", "换个目标", "user:req").unwrap(), 2)
        .unwrap_err();
    assert!(matches!(err, StateError::Invalid(_)));
    // 新 taskId：清空进度与需求，契约版本递增。
    let contract_before = state.contract_version();
    state
        .begin_task(TaskScope::new("t-2", "新目标", "user:req2").unwrap(), 2)
        .unwrap();
    assert!(state.tasks().is_empty());
    assert!(state.requirements().is_empty());
    assert_eq!(state.contract_version(), contract_before + 1);
}

#[test]
fn propose_is_idempotent_and_decide_bumps_contract() {
    let mut state = TaskContextState::default();
    confirmed_scope(&mut state);
    let first = state
        .propose(TaskRequirementKind::AcceptanceCriterion, "能登录", "model:1")
        .unwrap();
    assert_eq!(first.status, TaskRequirementStatus::Candidate);
    let rev = state.revision();
    let again = state
        .propose(TaskRequirementKind::AcceptanceCriterion, "能登录", "model:1")
        .unwrap();
    assert_eq!(again.id, first.id);
    assert_eq!(state.revision(), rev, "重复提出不应推进修订号");

    let contract_before = state.contract_version();
    state
        .decide(
            &first.id,
            TaskRequirementStatus::Confirmed,
            TaskDecision {
                authority: TaskAuthority::User,
                source_ref: "user:ok".into(),
            },
            rev,
        )
        .unwrap();
    assert_eq!(state.contract_version(), contract_before + 1);
    assert_eq!(
        state.requirements()[0].status,
        TaskRequirementStatus::Confirmed
    );
}

#[test]
fn record_verification_requires_confirmed_criterion_and_matching_binding() {
    let mut state = TaskContextState::default();
    confirmed_scope(&mut state);
    let requirement = state
        .propose(TaskRequirementKind::AcceptanceCriterion, "能登录", "model:1")
        .unwrap();
    state
        .decide(
            &requirement.id,
            TaskRequirementStatus::Confirmed,
            TaskDecision {
                authority: TaskAuthority::User,
                source_ref: "user:ok".into(),
            },
            state.revision(),
        )
        .unwrap();
    state
        .set_subject_version("commit-abc", state.revision())
        .unwrap();
    let binding = state.evidence_binding().unwrap();

    let report = TaskVerification {
        id: "v-1".into(),
        requirement_id: requirement.id.clone(),
        action_id: "a-1".into(),
        verifier_id: "tester".into(),
        outcome: VerificationOutcome::Passed,
        reason: "登录成功".into(),
        binding: binding.clone(),
        recorded_at: 1_700_000_000_000,
    };
    state
        .record_verification(report.clone(), state.revision())
        .unwrap();
    assert_eq!(state.verifications().len(), 1);

    // 被检对象版本变化 → 旧绑定失效，再记录必须冲突。
    let rev = state.revision();
    state.invalidate_subject(rev).unwrap();
    let err = state
        .record_verification(report, state.revision())
        .unwrap_err();
    assert!(matches!(err, StateError::ConcurrentModification(_)));
}

#[test]
fn task_requirement_decision_consistency_is_enforced() {
    let mut requirement =
        TaskRequirement::candidate(TaskRequirementKind::Constraint, "别动线上库", "model:1");
    assert!(requirement.validate().is_ok());
    requirement.status = TaskRequirementStatus::Confirmed;
    // 已裁决但缺 decision：非法。
    assert!(requirement.validate().is_err());
}

// ---------- ToolContextState ----------

#[test]
fn activated_groups_keep_order_and_dedupe() {
    let mut ctx = ToolContextState::default();
    ctx.add_activated_groups(Some(&["b".to_string(), "a".to_string()]));
    ctx.add_activated_groups(Some(&["a".to_string(), "c".to_string()]));
    assert_eq!(ctx.activated_groups(), ["b", "a", "c"]);
    ctx.replace_activated_groups(Some(&["b".to_string()]), Some(&["d".to_string()]));
    assert_eq!(ctx.activated_groups(), ["a", "c", "d"]);
    ctx.set_activated_groups(Some(&["x".to_string()]));
    assert_eq!(ctx.activated_groups(), ["x"]);
    ctx.remove_activated_groups(Some(&["x".to_string()]));
    assert!(ctx.activated_groups().is_empty());
}

#[test]
fn tool_context_rejects_invalid_limits() {
    assert!(ToolContextState::with_limits(1, 20_000.0).is_err());
    assert!(ToolContextState::with_limits(10, 5_000.0).is_err());
    assert!(ToolContextState::with_limits(10, 20_000.0).is_ok());
}

#[test]
fn read_cache_evicts_by_count_and_invalidates_on_mtime_change() {
    let dir = std::env::temp_dir().join(format!("as-state-cache-{}", new_hex_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut ctx = ToolContextState::with_limits(2, 25_000.0).unwrap();

    for index in 0..3 {
        let path = dir.join(format!("f{index}.txt"));
        std::fs::write(&path, format!("line {index}\n")).unwrap();
        ctx.cache_file(path.to_str().unwrap(), vec![format!("line {index}")]);
    }
    // 数量上限 2：最旧的 f0 被淘汰。
    assert_eq!(ctx.read_file_cache().len(), 2);
    let f0 = dir.join("f0.txt");
    assert!(ctx.get_cache(f0.to_str().unwrap()).is_none());

    // 命中正常返回。
    let f2 = dir.join("f2.txt");
    assert!(ctx.get_cache(f2.to_str().unwrap()).is_some());

    // 文件被改写（mtime 变化）→ 缓存失效。
    std::thread::sleep(std::time::Duration::from_millis(1100));
    std::fs::write(&f2, "changed\n").unwrap();
    assert!(ctx.get_cache(f2.to_str().unwrap()).is_none());
    assert_eq!(ctx.read_file_cache().len(), 1);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn read_cache_is_not_serialized() {
    let dir = std::env::temp_dir().join(format!("as-state-cache2-{}", new_hex_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.txt");
    std::fs::write(&path, "x\n").unwrap();
    let mut ctx = ToolContextState::default();
    ctx.cache_file(path.to_str().unwrap(), vec!["x".into()]);
    let json = ctx.to_json().unwrap();
    let back: ToolContextState = serde_json::from_str(&json).unwrap();
    assert!(back.read_file_cache().is_empty());
    assert_eq!(back.max_cache_files(), 100);
    std::fs::remove_dir_all(&dir).ok();
}

// ---------- InMemoryAgentStateStore ----------

#[test]
fn in_memory_store_roundtrips_values_and_lists() {
    let store = InMemoryAgentStateStore::new();
    let state = AgentState::with_session_id("s-1");
    store.save(None, "s-1", "agent_state", &state).unwrap();
    let loaded: AgentState = store.get(None, "s-1", "agent_state").unwrap().unwrap();
    assert_eq!(loaded.session_id, "s-1");

    store
        .save_list(None, "s-1", "messages", &[Msg::user("user", "a"), Msg::user("user", "b")])
        .unwrap();
    let messages: Vec<Msg> = store.get_list(None, "s-1", "messages").unwrap();
    assert_eq!(messages.len(), 2);

    assert!(store.exists(None, "s-1").unwrap());
    assert_eq!(store.list_session_ids(None).unwrap(), vec!["s-1".to_string()]);
    store.delete_key(None, "s-1", "messages").unwrap();
    assert!(store.get_list::<Msg>(None, "s-1", "messages").unwrap().is_empty());
    store.delete_session(None, "s-1").unwrap();
    assert!(!store.exists(None, "s-1").unwrap());
}

#[test]
fn in_memory_store_buckets_anonymous_and_named_users() {
    let store = InMemoryAgentStateStore::new();
    store.save(None, "s-1", "k", &1i64).unwrap();
    store.save(Some("alice"), "s-1", "k", &2i64).unwrap();
    assert_eq!(store.get::<i64>(None, "s-1", "k").unwrap(), Some(1));
    assert_eq!(store.get::<i64>(Some("alice"), "s-1", "k").unwrap(), Some(2));
    assert_eq!(store.session_count(), 2);
    // 匿名会话落在 __anon__ 桶，不会与同名用户冲突。
    assert_eq!(store.list_session_ids(None).unwrap().len(), 1);
    assert_eq!(store.list_session_ids(Some("alice")).unwrap().len(), 1);
}

#[test]
fn in_memory_store_cas_semantics() {
    let store = InMemoryAgentStateStore::new();
    assert!(store.supports_versioning());

    // 不存在 → 版本 0；create-if-absent 成功写入版本 1。
    let absent: VersionedState<i64> = store.get_versioned(None, "s", "k").unwrap();
    assert!(!absent.is_present());
    assert_eq!(absent.version, 0);
    assert_eq!(store.save_if_version(None, "s", "k", &10i64, 0).unwrap(), 1);

    // 版本不匹配 → 冲突，返回 UNVERSIONED 且不写入。
    assert_eq!(
        store.save_if_version(None, "s", "k", &99i64, 0).unwrap(),
        UNVERSIONED
    );
    assert_eq!(store.get::<i64>(None, "s", "k").unwrap(), Some(10));

    // 版本匹配 → 写入并推进。
    assert_eq!(store.save_if_version(None, "s", "k", &11i64, 1).unwrap(), 2);
    // UNVERSIONED 期望值 = 无条件覆盖。
    assert_eq!(store.save_if_version(None, "s", "k", &12i64, UNVERSIONED).unwrap(), 3);
    assert_eq!(store.get::<i64>(None, "s", "k").unwrap(), Some(12));
}

#[test]
fn blank_session_id_is_rejected() {
    let store = InMemoryAgentStateStore::new();
    let err = store.save(None, "  ", "k", &1i64).unwrap_err();
    assert!(matches!(err, StateError::InvalidSessionId));
}

#[test]
fn type_mismatch_reports_serde_error() {
    let store = InMemoryAgentStateStore::new();
    store.save(None, "s", "k", &"text".to_string()).unwrap();
    let err = store.get::<i64>(None, "s", "k").unwrap_err();
    assert!(matches!(err, StateError::Serde(_)));
}

// ---------- JsonFileAgentStateStore ----------

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("as-state-{tag}-{}", new_hex_id()));
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn json_file_store_roundtrips_state_and_lists() {
    let root = temp_root("rt");
    let store = JsonFileAgentStateStore::new(&root).unwrap();
    let mut state = AgentState::with_session_id("s-1");
    state.summary = "摘要".into();
    store.save(Some("alice"), "s-1", "agent_state", &state).unwrap();
    let loaded: AgentState = store
        .get(Some("alice"), "s-1", "agent_state")
        .unwrap()
        .unwrap();
    assert_eq!(loaded.summary, "摘要");
    assert!(root.join("alice").join("s-1").join("agent_state.json").exists());

    store
        .save_list(Some("alice"), "s-1", "messages", &[Msg::user("user", "a")])
        .unwrap();
    store
        .save_list(Some("alice"), "s-1", "messages", &[Msg::user("user", "a"), Msg::user("user", "b")])
        .unwrap();
    let messages: Vec<Msg> = store.get_list(Some("alice"), "s-1", "messages").unwrap();
    assert_eq!(messages.len(), 2);
    // 追加写生效：jsonl 里是两行。
    let text = std::fs::read_to_string(root.join("alice").join("s-1").join("messages.jsonl")).unwrap();
    assert_eq!(text.lines().count(), 2);

    // 缩短列表 → 整表重写。
    store
        .save_list(Some("alice"), "s-1", "messages", &[Msg::user("user", "c")])
        .unwrap();
    let messages: Vec<Msg> = store.get_list(Some("alice"), "s-1", "messages").unwrap();
    assert_eq!(messages.len(), 1);

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn json_file_store_encodes_unsafe_segments() {
    let root = temp_root("seg");
    let store = JsonFileAgentStateStore::new(&root).unwrap();
    let session = "会话/带空格:1";
    store.save(None, session, "k", &42i64).unwrap();
    assert_eq!(store.get::<i64>(None, session, "k").unwrap(), Some(42));
    // 目录名不该包含原始非法字符，且能反解回来。
    let user_dir = root.join(ANON_USER);
    let names: Vec<String> = std::fs::read_dir(&user_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(names.len(), 1);
    assert!(!names[0].contains('/'));
    assert!(names[0].starts_with('~'), "编码段应带可逆前缀: {}", names[0]);
    assert_eq!(store::decode_segment(&names[0]), session);
    assert_eq!(store.list_session_ids(None).unwrap(), vec![session.to_string()]);

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn json_file_store_delete_and_session_info() {
    let root = temp_root("del");
    let store = JsonFileAgentStateStore::new(&root).unwrap();
    store.save(Some("bob"), "s-1", "k", &1i64).unwrap();
    store.save(Some("bob"), "s-2", "k", &2i64).unwrap();
    assert!(store.exists(Some("bob"), "s-1").unwrap());

    let infos = store.list_sessions(Some("bob")).unwrap();
    assert_eq!(infos.len(), 2);
    assert!(infos.iter().all(|info| info.component_count == 1 && info.size > 0));

    store.delete_key(Some("bob"), "s-1", "k").unwrap();
    assert!(store.get::<i64>(Some("bob"), "s-1", "k").unwrap().is_none());
    store.delete_session(Some("bob"), "s-1").unwrap();
    assert!(!store.exists(Some("bob"), "s-1").unwrap());
    assert_eq!(store.list_session_ids(Some("bob")).unwrap(), vec!["s-2".to_string()]);

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn json_file_store_is_not_versioned() {
    let root = temp_root("cas");
    let store = JsonFileAgentStateStore::new(&root).unwrap();
    assert!(!store.supports_versioning());
    // 非版本化后端：CAS 退化为无条件写，返回 UNVERSIONED。
    assert_eq!(
        store.save_if_version(None, "s", "k", &1i64, 7).unwrap(),
        UNVERSIONED
    );
    assert_eq!(store.get::<i64>(None, "s", "k").unwrap(), Some(1));
    std::fs::remove_dir_all(&root).ok();
}
