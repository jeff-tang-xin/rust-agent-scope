//! 子代理构造的纯函数与工厂：提示组装、会话 id 派生、工作区 / 工具箱 / 模型解析，
//! 以及 `build_general_purpose_factory` / `build_declared_factory`。

use super::*;
// -----------------------------------------------------------------
//  纯函数（对应 HarnessAgentBuilderSupport 的静态方法）
// -----------------------------------------------------------------

/// 组装子代理系统提示：基础提示 + 上下文节；基础为空时只用上下文节
/// （对齐 Java `buildSubagentSysPrompt`）。
pub fn build_subagent_sys_prompt(base_prompt: &str) -> String {
    let base = base_prompt.trim_end();
    if base.is_empty() {
        SUBAGENT_CONTEXT_SECTION.to_string()
    } else {
        format!("{base}\n\n{SUBAGENT_CONTEXT_SECTION}")
    }
}

/// 标识符安全化：`null`/空白 → `None`；路径混淆字符（斜杠、反斜杠、空白、控制符）
/// 替换为下划线（对齐 Java `sanitizeIdentifier`）。
pub fn sanitize_identifier(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(
        trimmed
            .chars()
            .map(|c| {
                if c == '/' || c == '\\' || c.is_whitespace() || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect(),
    )
}

/// 组装子代理的持久化会话 id，按声明名与派生时的父身份分桶（对齐 Java
/// `deriveChildSessionId`）：`{name}[@{parentSessionId}][#{userId}]`。
///
/// 空/空白段丢弃；`SHARED` 子代理有意回落单桶形式（与父共享全部状态树）。
pub fn derive_child_session_id(decl: &SubagentDeclaration, parent_rc: &RuntimeContext) -> String {
    if decl.workspace_mode == WorkspaceMode::Shared {
        return decl.name.clone();
    }
    let sid = parent_rc.session_id().and_then(sanitize_identifier);
    let uid = parent_rc.user_id().and_then(sanitize_identifier);
    if sid.is_none() && uid.is_none() {
        return decl.name.clone();
    }
    let mut id = decl.name.clone();
    if let Some(sid) = &sid {
        id.push('@');
        id.push_str(sid);
    }
    if let Some(uid) = &uid {
        id.push('#');
        id.push_str(uid);
    }
    id
}

/// 解析声明式子代理的运行时 workspace 根；ISOLATED 且无路径时自动创建
/// `agents/<name>/workspace/`（对齐 Java `resolveDeclaredWorkspace`）。
pub fn resolve_declared_workspace(decl: &SubagentDeclaration, main_workspace: &Path) -> PathBuf {
    if let Some(path) = &decl.workspace_path {
        if decl.workspace_mode == WorkspaceMode::Shared {
            return main_workspace.to_path_buf();
        }
        return PathBuf::from(path);
    }
    if decl.workspace_mode == WorkspaceMode::Shared {
        return main_workspace.to_path_buf();
    }
    let isolated = main_workspace
        .join("agents")
        .join(&decl.name)
        .join("workspace");
    if let Err(error) = std::fs::create_dir_all(&isolated) {
        eprintln!(
            "failed to create isolated workspace for subagent '{}' at {}: {error}",
            decl.name,
            isolated.display()
        );
    }
    isolated
}

/// 解析声明式子代理的系统提示基础：声明目录的 `AGENTS.md` 内容，或 inline body
/// （对齐 Java `resolveDeclaredSysPromptBase`）。
pub fn resolve_declared_sys_prompt_base(decl: &SubagentDeclaration) -> String {
    if let Some(path) = &decl.workspace_path {
        let agents_md = PathBuf::from(path).join("AGENTS.md");
        if agents_md.is_file() {
            return std::fs::read_to_string(&agents_md).unwrap_or_default();
        }
        return String::new();
    }
    decl.inline_agents_body.clone().unwrap_or_default()
}

/// 继承父工具集并按可选白名单裁剪（防御性拷贝，对齐 Java
/// `allowlistedInheritedToolkit`）：白名单为空 → 全量继承；否则删除不在名单内的工具。
pub fn allowlisted_inherited_toolkit(
    parent_toolkit: Option<&Toolkit>,
    allowlist: &[String],
) -> Toolkit {
    let mut toolkit = match parent_toolkit {
        Some(parent) => parent.copy(),
        None => Toolkit::new(),
    };
    if allowlist.is_empty() {
        return toolkit;
    }
    let to_remove: Vec<String> = toolkit
        .schemas()
        .into_iter()
        .map(|schema| schema.name)
        .filter(|name| !allowlist.contains(name))
        .collect();
    for name in to_remove {
        toolkit.remove_tool(&name);
    }
    toolkit
}

/// 解析子代理生效模型：覆盖名缺失/解析失败回落父模型（对齐 Java `resolveModel`）。
fn resolve_model(
    model_override: Option<&str>,
    parent_model: &Arc<dyn Model>,
    resolver: Option<&ModelResolver>,
) -> Arc<dyn Model> {
    let Some(name) = model_override.map(str::trim).filter(|s| !s.is_empty()) else {
        return parent_model.clone();
    };
    if let Some(resolver) = resolver {
        if let Some(model) = resolver(name) {
            return model;
        }
    }
    parent_model.clone()
}

// -----------------------------------------------------------------
//  子代理工厂（构建 ReActAgent——有意差异，见模块文档）
// -----------------------------------------------------------------

/// `general-purpose` 工厂：共享父 workspace、继承父工具集与模型、短命无持久化
/// （对齐 Java `buildGeneralPurposeFactory` 的核心语义，裁剪到已实现组件）。
///
/// 权限：继承父的**初始**权限上下文快照（`HarnessAgentBuilder::permission_context`；
/// 父会话运行期批准追加的 allow 规则不向子代理传播），并固定
/// `without_permission_prompts(true)`——子代理跑在父的工具调用里，
/// `RequireUserConfirm` 没有人能应答，RequireApproval 只能降级为 Deny。
pub(crate) fn build_general_purpose_factory(
    parent_model: &Arc<dyn Model>,
    parent_toolkit: Option<&Toolkit>,
    max_iters: Option<usize>,
    enable_pending_tool_recovery: Option<bool>,
    parent_permission_context: Option<&PermissionContextState>,
) -> Arc<SubagentFactory> {
    let model = parent_model.clone();
    let toolkit = allowlisted_inherited_toolkit(parent_toolkit, &[]);
    let permission_context = parent_permission_context.cloned();
    Arc::new(move |_parent_rc: &RuntimeContext| {
        let mut builder = ReActAgent::builder()
            .name("general-purpose-subagent")
            .sys_prompt(build_subagent_sys_prompt(GENERAL_PURPOSE_BASE_PROMPT))
            .model(model.clone())
            .toolkit(toolkit.copy())
            .without_permission_prompts(true);
        if let Some(context) = permission_context.clone() {
            builder = builder.permission_context(context);
        }
        if let Some(max_iters) = max_iters {
            builder = builder.max_iters(max_iters);
        }
        // 声明里没写就继承父设置（tri-state：None = 继承）。
        if let Some(enable) = enable_pending_tool_recovery {
            builder = builder.enable_pending_tool_recovery(enable);
        }
        builder
            .build()
            .map(Arc::new)
            .map_err(|error| format!("failed to build general-purpose subagent: {error}"))
    })
}

/// 声明式子代理工厂（对齐 Java `buildDeclaredFactory` 的核心语义）：
/// 会话 id 分桶、AGENTS.md/inline 系统提示、workspace 决策表、工具白名单、
/// 模型覆盖、`persist_session` 持久化、`steps` 迭代上限。
/// 权限同 general-purpose：继承父初始权限上下文快照 + 无审批通道降级。
pub(crate) fn build_declared_factory(
    decl: &SubagentDeclaration,
    parent_model: &Arc<dyn Model>,
    parent_toolkit: Option<&Toolkit>,
    model_resolver: Option<&ModelResolver>,
    main_workspace: &Path,
    state_store: Option<Arc<dyn AgentStateStore>>,
    max_iters: Option<usize>,
    parent_enable_pending_tool_recovery: Option<bool>,
    parent_permission_context: Option<&PermissionContextState>,
) -> Arc<SubagentFactory> {
    let decl = decl.clone();
    let parent_model = parent_model.clone();
    let toolkit = allowlisted_inherited_toolkit(parent_toolkit, &decl.tools);
    let model_resolver = model_resolver.cloned();
    let main_workspace = main_workspace.to_path_buf();
    let permission_context = parent_permission_context.cloned();
    Arc::new(move |parent_rc: &RuntimeContext| {
        let child_session_id = derive_child_session_id(&decl, parent_rc);
        let base = resolve_declared_sys_prompt_base(&decl);
        let sys_prompt = build_subagent_sys_prompt(&base);
        let workspace = resolve_declared_workspace(&decl, &main_workspace);
        let model = resolve_model(decl.model.as_deref(), &parent_model, model_resolver.as_ref());

        // workspace 仅在 resolve_declared_workspace 里用于 AGENTS.md 解析与
        // 隔离目录创建；ReActAgent 本身无 workspace 概念（差异声明见模块文档）。
        let _ = &workspace;
        let mut builder = ReActAgent::builder()
            .name(&decl.name)
            .sys_prompt(sys_prompt)
            .model(model)
            .toolkit(toolkit.copy())
            // 子代理没有审批通道：RequireApproval 降级为 Deny（同 general-purpose）。
            .without_permission_prompts(true);
        if let Some(context) = permission_context.clone() {
            builder = builder.permission_context(context);
        }
        if decl.steps > 0 {
            builder = builder.max_iters(decl.steps as usize);
        } else if let Some(max_iters) = max_iters {
            builder = builder.max_iters(max_iters);
        }
        // 孤儿工具调用恢复：声明显式指定优先，否则继承父设置（tri-state）。
        let enable_pending_tool_recovery = decl
            .enable_pending_tool_recovery
            .or(parent_enable_pending_tool_recovery);
        if let Some(enable) = enable_pending_tool_recovery {
            builder = builder.enable_pending_tool_recovery(enable);
        }
        if decl.persist_session {
            if let Some(store) = &state_store {
                builder = builder.state_store(store.clone());
            }
            builder = builder.default_session_id(child_session_id);
        }
        builder
            .build()
            .map(Arc::new)
            .map_err(|error| format!("failed to build subagent '{}': {error}", decl.name))
    })
}
