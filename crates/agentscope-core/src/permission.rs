//! 权限系统（对应 Java `io.agentscope.core.permission`）。
//!
//! 分三层：
//! - **裁决契约**：[`PermissionChecker`]（`Allow / Deny / RequireApproval`），已接入工具执行路径；
//! - **状态数据**：[`PermissionMode`] / [`PermissionBehavior`] / [`PermissionRule`] /
//!   [`AdditionalWorkingDirectory`] / [`PermissionContextState`]——会话级权限配置，
//!   随 [`crate::state::AgentState`] 一起持久化；
//! - **规则引擎**（Java `PermissionEngine`）：见 [`PermissionEngine`]——七级裁决链
//!   （deny → 工具自检硬拒 → ask → 工具自检其余结论 → allow → Bypass → 默认），
//!   带单元测试。
//!
//! 两处默认值都是 fail-closed：[`PermissionChecker`] 的默认实现与
//! [`crate::agent::ReActAgentBuilder`] 的默认检查器都是「每条调用都要审批」，
//! 引擎对「默认模式 + 无规则」的兜底同样是 RequireApproval。没有审批通道的
//! agent（子代理、后台任务）用 [`PermissionDecision::without_prompt`] 把
//! RequireApproval 降级为带说明的 Deny，而不是挂在等一个不会来的确认上。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 对一次工具调用的裁决。
#[derive(Debug, Clone, PartialEq)]
pub enum PermissionDecision {
    /// 放行。
    Allow,
    /// 拒绝，携带原因（会作为错误结果回传给模型）。
    Deny(String),
    /// 需要用户审批（human-in-the-loop）：agent 挂起该调用并发出
    /// `RequireUserConfirm`，调用方以 `UserConfirmResult` 回传决定后续跑；
    /// 没有审批通道的 agent 用 [`PermissionDecision::without_prompt`]
    /// 降级为 `Deny`。
    RequireApproval,
}

impl PermissionDecision {
    /// 没有审批通道时的降级：`RequireApproval` 转成带说明的 `Deny`，
    /// `Allow` / `Deny` 原样返回。
    ///
    /// 子代理、后台任务这类 agent 的「问一下」没有人能应答——原样返回只会让
    /// 调用永远挂在等确认上。转成拒绝后模型拿到的是可读的工具错误，能把需要
    /// 审批的步骤交回有审批通道的主 agent / 用户，而不是静默卡死。
    pub fn without_prompt(self, tool_name: &str) -> Self {
        match self {
            Self::RequireApproval => Self::Deny(format!(
                "tool {tool_name} requires user approval, but this agent has no interactive \
                 approver (subagents and background agents cannot prompt); hand the step back \
                 to the parent agent or the user instead of retrying"
            )),
            other => other,
        }
    }
}

/// 权限检查器。
///
/// **默认实现是 fail-closed 的 `RequireApproval`**：实现者忘了写 `check` 时，
/// 得到的是「每条调用都要人确认」，而不是静默放行。要「全部放行」必须显式用
/// [`AllowAll`]，把危险选择留在调用点可见。
#[async_trait::async_trait]
pub trait PermissionChecker: Send + Sync {
    async fn check(&self, _tool_name: &str, _input: &Value) -> PermissionDecision {
        PermissionDecision::RequireApproval
    }
}

/// 显式「全部放行」检查器。**只应在测试、离线批处理等「用户明确知道自己在干什么」
/// 的场景使用**；把它设成 builder 默认值等于把「忘了配权限」变成「全放行」。
pub struct AllowAll;

#[async_trait::async_trait]
impl PermissionChecker for AllowAll {
    async fn check(&self, _tool_name: &str, _input: &Value) -> PermissionDecision {
        PermissionDecision::Allow
    }
}

/// 显式「全部需要审批」检查器：[`crate::agent::ReActAgentBuilder`] 的默认值。
/// 忘了装配权限时，得到的是每条工具调用都要人确认（fail-closed），而不是静默放行；
/// 与规则引擎对「Default 模式 + 无规则」的默认策略（RequireApproval）保持一致。
pub struct RequireApprovalAll;

#[async_trait::async_trait]
impl PermissionChecker for RequireApprovalAll {
    async fn check(&self, _tool_name: &str, _input: &Value) -> PermissionDecision {
        PermissionDecision::RequireApproval
    }
}

// ---------- 规则引擎（对应 Java `PermissionEngine`） ----------

/// 会话级权限规则引擎：按固定优先级裁决一次工具调用。
///
/// 裁决顺序（对齐 Java `PermissionEngine.check`，工具自身检查 bypass-immune）：
/// ① deny 规则 → ② 工具自身检查的**硬 Deny**（EXPLORE 模式拒绝 + `Tool::check_permissions`
/// 返回的 Deny，任何 ask/allow 规则都不能降级）→ ③ ask 规则 → ④ 工具自身检查的其余
/// 结论（ACCEPT_EDITS 只读放行 / RequireApproval）→ ⑤ allow 规则 → ⑥ BYPASS 兜底放行 →
/// ⑦ 默认策略（DontAsk → Deny，否则 RequireApproval）。
///
/// 与 Java 的差异：Java 先跑 ask 规则再跑工具自检，工具硬拒可被 ask 规则降级成
/// 「问一下」、用户一点批准就绕过；这里把硬 Deny 提到 ask 之前（见
/// `tool_hard_deny_cannot_be_downgraded_by_ask_rule`）。
///
/// 引擎持有 [`PermissionContextState`] 快照：调用方在锁内 clone 出快照后构造引擎，
/// 引擎内部不再碰锁（避免 std Mutex 跨 await 持有）。
pub struct PermissionEngine {
    context: PermissionContextState,
}

impl PermissionEngine {
    pub fn new(context: PermissionContextState) -> Self {
        Self { context }
    }

    /// 引擎持有的权限上下文快照。
    pub fn context(&self) -> &PermissionContextState {
        &self.context
    }

    /// 裁决一次工具调用。
    ///
    /// `tool` 为 `None`（工具未注册 / schema-only 外部工具）时对齐 Java 非
    /// `ToolBase` 工具：跳过工具自身检查，仅按规则表（以 `tool_name` 查表）与
    /// 模式裁决；带内容的规则因无法验证内容，deny / ask 视为命中、allow 视为不命中。
    pub async fn check(
        &self,
        tool: Option<&dyn crate::tool::Tool>,
        tool_name: &str,
        input: &Value,
    ) -> PermissionDecision {
        // ① deny 规则（最高优先级，命中即拒）
        if let Some(decision) = self.check_rule_table(
            &self.context.deny_rules,
            PermissionBehavior::Deny,
            tool,
            tool_name,
            input,
        ) {
            return decision;
        }
        // ② 工具自身检查（模式级只读处理 + 工具覆写的 check_permissions），只算一次：
        //    硬 Deny 立即返回且排在 ask 规则之前——工具自己钉死的红线不能被任何
        //    ask/allow 规则降级成「问一下」（否则用户一点批准就绕过）；其余结论
        //    （Allow / RequireApproval）留到 ask 规则之后再生效，保持既有优先级。
        let tool_decision = match tool {
            Some(tool) => match self.mode_check(tool) {
                Some(decision) => Some(decision),
                None => tool.check_permissions(input, &self.context).await,
            },
            None => None,
        };
        if let Some(deny @ PermissionDecision::Deny(_)) = tool_decision {
            return deny;
        }
        // ③ ask 规则（命中即要求审批）
        if let Some(decision) = self.check_rule_table(
            &self.context.ask_rules,
            PermissionBehavior::Ask,
            tool,
            tool_name,
            input,
        ) {
            return decision;
        }
        // ④ 工具自身检查的其余结论（优先级仍高于 allow 规则）
        if let Some(decision) = tool_decision {
            return decision;
        }
        // ⑤ allow 规则
        if let Some(decision) = self.check_rule_table(
            &self.context.allow_rules,
            PermissionBehavior::Allow,
            tool,
            tool_name,
            input,
        ) {
            return decision;
        }
        // ⑥ BYPASS 兜底放行（工具自身检查的 Deny 已在第 ② 步 bypass-immune 地拦截过）
        if self.context.mode == PermissionMode::Bypass {
            return PermissionDecision::Allow;
        }
        // ⑦ 默认策略：DontAsk 模式用户不可用 → 拒绝；否则要求审批
        if self.context.mode == PermissionMode::DontAsk {
            return PermissionDecision::Deny(format!(
                "tool {tool_name} is not allowed (dont_ask mode: user is not available)"
            ));
        }
        PermissionDecision::RequireApproval
    }

    /// 按规则表裁决：命中返回对应行为，未命中返回 `None` 交给下一层。
    ///
    /// 规则按工具名匹配（已注册工具用 `tool.name()`，未注册工具用调用方的
    /// `tool_name`）；内容为 `None` 或空串匹配整个工具，非空时交给
    /// [`crate::tool::Tool::matches_rule`]。**工具不存在**（未注册 / schema-only
    /// 外部工具）时内容规则无法验证，按 fail-closed 处理：deny / ask 视为命中
    /// （宁可多问一次），allow 视为不命中（不放行无法验证的调用）。
    fn check_rule_table(
        &self,
        rules: &BTreeMap<String, Vec<PermissionRule>>,
        behavior: PermissionBehavior,
        tool: Option<&dyn crate::tool::Tool>,
        tool_name: &str,
        input: &Value,
    ) -> Option<PermissionDecision> {
        let name = tool.map(|tool| tool.name()).unwrap_or(tool_name);
        let matched = rules
            .get(name)
            .into_iter()
            .flatten()
            .any(|rule| match rule.rule_content.as_deref() {
                None | Some("") => true,
                Some(content) => match tool {
                    Some(tool) => tool.matches_rule(content, input),
                    None => !matches!(behavior, PermissionBehavior::Allow),
                },
            });
        matched.then(|| match behavior {
            PermissionBehavior::Deny => {
                PermissionDecision::Deny("denied by permission rule".into())
            }
            PermissionBehavior::Ask => PermissionDecision::RequireApproval,
            _ => PermissionDecision::Allow,
        })
    }

    /// 模式级只读处理（对齐 Java `checkExploreMode`）：
    /// EXPLORE 下非只读工具直接拒绝；ACCEPT_EDITS 下只读工具自动放行。
    fn mode_check(&self, tool: &dyn crate::tool::Tool) -> Option<PermissionDecision> {
        match self.context.mode {
            PermissionMode::Explore => {
                if tool.is_read_only() {
                    Some(PermissionDecision::Allow)
                } else {
                    Some(PermissionDecision::Deny(
                        "explore mode does not allow modifications".into(),
                    ))
                }
            }
            PermissionMode::AcceptEdits if tool.is_read_only() => {
                Some(PermissionDecision::Allow)
            }
            _ => None,
        }
    }
}

// ---------- 状态数据（对应 Java permission 包的纯数据类） ----------

/// 权限模式（对应 Java `PermissionMode`，wire 值为小写下划线）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// 默认：按规则表裁决，未命中则询问。
    #[default]
    Default,
    /// 自动接受文件编辑类工具。
    AcceptEdits,
    /// 只读探查模式。
    Explore,
    /// 全部放行（绕过规则表）。
    Bypass,
    /// 不问用户：未命中规则一律拒绝。
    DontAsk,
}

/// 规则行为（对应 Java `PermissionBehavior`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionBehavior {
    Allow,
    Deny,
    Ask,
    /// 交给下一层（更宽的规则集或默认策略）裁决。
    Passthrough,
}

/// 一条权限规则（对应 Java `PermissionRule`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRule {
    #[serde(rename = "tool_name")]
    pub tool_name: String,
    /// 规则内容（如 `Bash(git commit:*)` 的命令前缀），`None` 表示匹配整个工具。
    #[serde(rename = "rule_content", default, skip_serializing_if = "Option::is_none")]
    pub rule_content: Option<String>,
    pub behavior: PermissionBehavior,
    /// 规则来源（`user` / `project` / `session` 等，仅用于审计）。
    pub source: String,
}

/// 额外允许访问的工作目录（对应 Java `AdditionalWorkingDirectory`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdditionalWorkingDirectory {
    pub path: String,
    pub source: String,
}

/// 会话级权限配置快照（对应 Java `PermissionContextState`）。
///
/// 规则按「工具名 → 规则列表」组织。Java 用 `LinkedHashMap` 保留插入顺序，
/// Rust 用 `BTreeMap` 让序列化结果稳定（差异仅在遍历顺序）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PermissionContextState {
    #[serde(default)]
    pub mode: PermissionMode,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub working_directories: BTreeMap<String, AdditionalWorkingDirectory>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub allow_rules: BTreeMap<String, Vec<PermissionRule>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub deny_rules: BTreeMap<String, Vec<PermissionRule>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ask_rules: BTreeMap<String, Vec<PermissionRule>>,
}

impl PermissionContextState {
    /// 是否为空配置（默认模式且无任何规则/目录）。
    pub fn is_trivial(&self) -> bool {
        self.mode == PermissionMode::Default
            && self.working_directories.is_empty()
            && self.allow_rules.is_empty()
            && self.deny_rules.is_empty()
            && self.ask_rules.is_empty()
    }

    /// 切换模式（对应 Java `withMode`；值不变时原样返回）。
    pub fn with_mode(&self, mode: PermissionMode) -> Self {
        if mode == self.mode {
            return self.clone();
        }
        let mut next = self.clone();
        next.mode = mode;
        next
    }

    /// 追加一条 allow 规则。
    ///
    /// 同时移除同工具的 ask 规则：裁决序 ask 先于 allow，不移除的话用户
    /// 显式授权（「始终允许」/永久允许）对 ask 工具永不生效。
    pub fn add_allow_rule(&mut self, rule: PermissionRule) {
        self.ask_rules.remove(&rule.tool_name);
        self.allow_rules
            .entry(rule.tool_name.clone())
            .or_default()
            .push(rule);
    }

    /// 追加一条 deny 规则。
    pub fn add_deny_rule(&mut self, rule: PermissionRule) {
        self.deny_rules
            .entry(rule.tool_name.clone())
            .or_default()
            .push(rule);
    }

    /// 追加一条 ask 规则。
    pub fn add_ask_rule(&mut self, rule: PermissionRule) {
        self.ask_rules
            .entry(rule.tool_name.clone())
            .or_default()
            .push(rule);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 测试用工具：可配置只读性与自检裁决。
    struct EchoTool {
        read_only: bool,
        self_decision: Option<PermissionDecision>,
    }

    #[async_trait::async_trait]
    impl crate::tool::Tool for EchoTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "回声"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        async fn call(
            &self,
            _input: Value,
        ) -> crate::error::Result<crate::tool::ToolOutput> {
            Ok(crate::tool::ToolOutput::ok("echo"))
        }
        fn is_read_only(&self) -> bool {
            self.read_only
        }
        async fn check_permissions(
            &self,
            _input: &Value,
            _context: &PermissionContextState,
        ) -> Option<PermissionDecision> {
            self.self_decision.clone()
        }
    }

    fn rule(tool: &str, content: Option<&str>, behavior: PermissionBehavior) -> PermissionRule {
        PermissionRule {
            tool_name: tool.into(),
            rule_content: content.map(str::to_string),
            behavior,
            source: "user".into(),
        }
    }

    #[tokio::test]
    async fn deny_rule_beats_allow_rule() {
        let mut context = PermissionContextState::default();
        context.add_allow_rule(rule("echo", None, PermissionBehavior::Allow));
        context.add_deny_rule(rule("echo", None, PermissionBehavior::Deny));
        let engine = PermissionEngine::new(context);
        let tool = EchoTool { read_only: false, self_decision: None };
        let decision = engine.check(Some(&tool), "echo", &json!({})).await;
        assert!(matches!(decision, PermissionDecision::Deny(_)));
    }

    #[tokio::test]
    async fn ask_rule_requires_approval() {
        let mut context = PermissionContextState::default();
        context.add_ask_rule(rule("echo", None, PermissionBehavior::Ask));
        let engine = PermissionEngine::new(context);
        let tool = EchoTool { read_only: false, self_decision: None };
        let decision = engine.check(Some(&tool), "echo", &json!({})).await;
        assert_eq!(decision, PermissionDecision::RequireApproval);
    }

    #[tokio::test]
    async fn without_prompt_turns_approval_into_explained_deny() {
        let mut context = PermissionContextState::default();
        context.add_ask_rule(rule("echo", None, PermissionBehavior::Ask));
        let engine = PermissionEngine::new(context);
        let tool = EchoTool { read_only: false, self_decision: None };
        // 子代理没有审批通道：ask 规则不能原样返回 RequireApproval（会挂起），
        // 必须是带工具名与原因的拒绝。
        let reason = match engine
            .check(Some(&tool), "echo", &json!({}))
            .await
            .without_prompt("echo")
        {
            PermissionDecision::Deny(reason) => reason,
            other => panic!("ask rule without a prompt channel must be denied, got {other:?}"),
        };
        assert!(
            reason.contains("echo") && reason.contains("approval"),
            "reason: {reason}"
        );
    }

    #[tokio::test]
    async fn without_prompt_keeps_allow_and_deny() {
        let tool = EchoTool { read_only: false, self_decision: None };
        // 已有的放行与拒绝决定原样透传（Deny 的原因不被覆盖）。
        assert_eq!(
            PermissionDecision::Allow.without_prompt("echo"),
            PermissionDecision::Allow
        );
        let engine = PermissionEngine::new(
            PermissionContextState::default().with_mode(PermissionMode::DontAsk),
        );
        let deny = engine.check(Some(&tool), "echo", &json!({})).await;
        assert_eq!(deny.clone().without_prompt("echo"), deny);
    }

    #[tokio::test]
    async fn allow_rule_allows() {
        let mut context = PermissionContextState::default();
        context.add_allow_rule(rule("echo", None, PermissionBehavior::Allow));
        let engine = PermissionEngine::new(context);
        let tool = EchoTool { read_only: false, self_decision: None };
        let decision = engine.check(Some(&tool), "echo", &json!({})).await;
        assert_eq!(decision, PermissionDecision::Allow);
    }

    #[tokio::test]
    async fn unmatched_rule_content_falls_to_default() {
        // 默认 matches_rule 对非空 rule_content 不命中（对齐 Java matchRule），
        // 未命中任何规则 → Default 模式默认策略 → RequireApproval
        let mut context = PermissionContextState::default();
        context.add_allow_rule(rule("echo", Some("git commit"), PermissionBehavior::Allow));
        let engine = PermissionEngine::new(context);
        let tool = EchoTool { read_only: false, self_decision: None };
        let decision = engine.check(Some(&tool), "echo", &json!({})).await;
        assert_eq!(decision, PermissionDecision::RequireApproval);
    }

    #[tokio::test]
    async fn bypass_mode_allows_unmatched() {
        let engine = PermissionEngine::new(PermissionContextState::default().with_mode(PermissionMode::Bypass));
        let tool = EchoTool { read_only: false, self_decision: None };
        let decision = engine.check(Some(&tool), "echo", &json!({})).await;
        assert_eq!(decision, PermissionDecision::Allow);
    }

    #[tokio::test]
    async fn dont_ask_denies_unmatched() {
        let engine = PermissionEngine::new(PermissionContextState::default().with_mode(PermissionMode::DontAsk));
        let tool = EchoTool { read_only: false, self_decision: None };
        let decision = engine.check(Some(&tool), "echo", &json!({})).await;
        assert!(matches!(decision, PermissionDecision::Deny(_)));
    }

    #[tokio::test]
    async fn explore_mode_gates_read_only() {
        let engine = PermissionEngine::new(PermissionContextState::default().with_mode(PermissionMode::Explore));
        let read_only = EchoTool { read_only: true, self_decision: None };
        assert_eq!(
            engine.check(Some(&read_only), "echo", &json!({})).await,
            PermissionDecision::Allow
        );
        let mutating = EchoTool { read_only: false, self_decision: None };
        assert!(matches!(
            engine.check(Some(&mutating), "echo", &json!({})).await,
            PermissionDecision::Deny(_)
        ));
    }

    #[tokio::test]
    async fn accept_edits_allows_read_only_only() {
        let engine = PermissionEngine::new(PermissionContextState::default().with_mode(PermissionMode::AcceptEdits));
        let read_only = EchoTool { read_only: true, self_decision: None };
        assert_eq!(
            engine.check(Some(&read_only), "echo", &json!({})).await,
            PermissionDecision::Allow
        );
        // 非只读：模式层不拦截，落到默认策略
        let mutating = EchoTool { read_only: false, self_decision: None };
        assert_eq!(
            engine.check(Some(&mutating), "echo", &json!({})).await,
            PermissionDecision::RequireApproval
        );
    }

    #[tokio::test]
    async fn tool_self_check_is_bypass_immune() {
        // 工具自检 Deny 优先于 allow 规则与 BYPASS 模式（对齐 Java bypass-immune）
        let mut context = PermissionContextState::default();
        context.add_allow_rule(rule("echo", None, PermissionBehavior::Allow));
        let engine = PermissionEngine::new(context.with_mode(PermissionMode::Bypass));
        let tool = EchoTool {
            read_only: false,
            self_decision: Some(PermissionDecision::Deny("sandbox violation".into())),
        };
        let decision = engine.check(Some(&tool), "echo", &json!({})).await;
        assert_eq!(decision, PermissionDecision::Deny("sandbox violation".into()));
    }

    #[tokio::test]
    async fn unregistered_tool_skips_self_check() {
        // 工具未注册（None）：跳过工具自身检查；规则表按 tool_name 查，
        // 别名的 allow 规则不命中 → 默认策略
        let mut context = PermissionContextState::default();
        context.add_allow_rule(rule("other", None, PermissionBehavior::Allow));
        let engine = PermissionEngine::new(context);
        let decision = engine.check(None, "echo", &json!({})).await;
        assert_eq!(decision, PermissionDecision::RequireApproval);
    }

    #[tokio::test]
    async fn unregistered_tool_matches_rules_by_name() {
        // 未注册工具（MCP / schema-only 外部工具）的 deny 规则必须生效：
        // 旧实现用空串查表，这类工具连 deny 规则都绕过。
        let mut context = PermissionContextState::default();
        context.add_deny_rule(rule("Bash", None, PermissionBehavior::Deny));
        let engine = PermissionEngine::new(context);
        let decision = engine.check(None, "Bash", &json!({"command": "ls"})).await;
        assert!(matches!(decision, PermissionDecision::Deny(_)));
    }

    #[tokio::test]
    async fn content_rule_fails_closed_when_tool_unregistered() {
        // 带内容的 deny 规则对未注册工具无法验证内容：视为命中（fail-closed）
        let mut context = PermissionContextState::default();
        context.add_deny_rule(rule("Bash", Some("rm -rf"), PermissionBehavior::Deny));
        let engine = PermissionEngine::new(context);
        let decision = engine.check(None, "Bash", &json!({"command": "ls"})).await;
        assert!(matches!(decision, PermissionDecision::Deny(_)));
        // 带内容的 allow 规则则不能放行无法验证的调用
        let mut context = PermissionContextState::default();
        context.add_allow_rule(rule("Bash", Some("ls"), PermissionBehavior::Allow));
        let engine = PermissionEngine::new(context);
        let decision = engine.check(None, "Bash", &json!({"command": "ls"})).await;
        assert_eq!(decision, PermissionDecision::RequireApproval);
    }

    #[tokio::test]
    async fn tool_hard_deny_cannot_be_downgraded_by_ask_rule() {
        // 工具自检 Deny 是硬策略：ask 规则排在它之后，不能把它降级成「问一下」
        let mut context = PermissionContextState::default();
        context.add_ask_rule(rule("echo", None, PermissionBehavior::Ask));
        let engine = PermissionEngine::new(context);
        let tool = EchoTool {
            read_only: false,
            self_decision: Some(PermissionDecision::Deny("prod write".into())),
        };
        let decision = engine.check(Some(&tool), "echo", &json!({})).await;
        assert_eq!(decision, PermissionDecision::Deny("prod write".into()));
        // 对照：工具自检 RequireApproval 仍服从 ask 规则（既有优先级不变）
        let tool = EchoTool {
            read_only: false,
            self_decision: Some(PermissionDecision::RequireApproval),
        };
        let decision = engine.check(Some(&tool), "echo", &json!({})).await;
        assert_eq!(decision, PermissionDecision::RequireApproval);
        // EXPLORE 模式对非只读工具的硬拒同样不可被 ask 规则降级
        let mut explore = PermissionContextState::default().with_mode(PermissionMode::Explore);
        explore.add_ask_rule(rule("echo", None, PermissionBehavior::Ask));
        let engine = PermissionEngine::new(explore);
        let tool = EchoTool { read_only: false, self_decision: None };
        let decision = engine.check(Some(&tool), "echo", &json!({})).await;
        assert!(matches!(decision, PermissionDecision::Deny(_)));
    }

    #[tokio::test]
    async fn tool_require_approval_beats_allow_rule() {
        // 工具自检的 RequireApproval 优先于 allow 规则（既有优先级：自检在 allow 之前）
        let mut context = PermissionContextState::default();
        context.add_allow_rule(rule("echo", None, PermissionBehavior::Allow));
        let engine = PermissionEngine::new(context);
        let tool = EchoTool {
            read_only: false,
            self_decision: Some(PermissionDecision::RequireApproval),
        };
        let decision = engine.check(Some(&tool), "echo", &json!({})).await;
        assert_eq!(decision, PermissionDecision::RequireApproval);
    }

    #[tokio::test]
    async fn default_checker_is_fail_closed() {
        // 忘了实现 check 的检查器：每条调用都要审批，而不是静默放行
        struct Forgot;
        #[async_trait::async_trait]
        impl PermissionChecker for Forgot {}
        let decision = Forgot.check("echo", &json!({})).await;
        assert_eq!(decision, PermissionDecision::RequireApproval);
        // 显式 AllowAll 才放行
        let decision = AllowAll.check("echo", &json!({})).await;
        assert_eq!(decision, PermissionDecision::Allow);
    }

    #[test]
    fn mode_wire_values_are_snake_case() {
        let json = serde_json::to_string(&PermissionMode::AcceptEdits).unwrap();
        assert_eq!(json, "\"accept_edits\"");
        let back: PermissionMode = serde_json::from_str("\"dont_ask\"").unwrap();
        assert_eq!(back, PermissionMode::DontAsk);
    }

    #[test]
    fn trivial_state_serializes_compactly() {
        let state = PermissionContextState::default();
        assert!(state.is_trivial());
        assert_eq!(
            serde_json::to_string(&state).unwrap(),
            "{\"mode\":\"default\"}"
        );
    }

    #[test]
    fn allow_rule_overrides_ask_rule() {
        let mut state = PermissionContextState::default();
        state.add_ask_rule(PermissionRule {
            tool_name: "echo".into(),
            rule_content: None,
            behavior: PermissionBehavior::Ask,
            source: "project".into(),
        });
        // 用户显式授权：同工具 ask 被移除，allow 生效。
        state.add_allow_rule(PermissionRule {
            tool_name: "echo".into(),
            rule_content: None,
            behavior: PermissionBehavior::Allow,
            source: "user".into(),
        });
        assert!(state.ask_rules.is_empty());
        let engine = PermissionEngine::new(state);
        let tool = EchoTool {
            read_only: false,
            self_decision: None,
        };
        let decision = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(engine.check(Some(&tool), "add", &serde_json::json!({})));
        assert!(matches!(decision, PermissionDecision::Allow));
    }

    #[test]
    fn with_mode_keeps_rules() {
        let mut state = PermissionContextState::default();
        state.add_deny_rule(PermissionRule {
            tool_name: "Bash".into(),
            rule_content: Some("rm -rf".into()),
            behavior: PermissionBehavior::Deny,
            source: "user".into(),
        });
        let next = state.with_mode(PermissionMode::Bypass);
        assert_eq!(next.mode, PermissionMode::Bypass);
        assert_eq!(next.deny_rules.len(), 1);
    }
}
