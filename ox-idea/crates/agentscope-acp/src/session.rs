//! ACP 会话 ↔ agentscope agent 的桥。
//!
//! - `session/new`：按 ACP 的 cwd 装配 [`HarnessAgent`]（文件工具 + 本地 shell
//!   锚定该目录；模型从环境变量读取）；
//! - `session/prompt`：驱动 agent 事件流并映射为 `session/update` 通知；
//!   权限 HITL（`RequireUserConfirm`）映射为 ACP `session/request_permission`，
//!   答复以确认消息元数据回灌 agent 续跑（对齐 agentscope 的确认协议）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentscope_core::event::{AgentEventKind, ConfirmResult};
use agentscope_core::message::{Role, ToolResultState};
use agentscope_core::AgentStateStore;
use agentscope_core::{ContentBlock, Model, Msg, RuntimeContext, Toolkit};
use agentscope_harness::agent::{HarnessAgent, HarnessAgentBuilder};
use agentscope_harness::compaction::{CompactionConfig, EvictLargeResultsConfig};
use agentscope_harness::blackboard::{BlackboardAppendTool, BlackboardReadTool, BlackboardStore};
use agentscope_harness::middleware_memory::{MemoryFlushMiddleware, MemoryMaintenanceMiddleware};
use agentscope_harness::tools::{LocalShellBackend, ShellExecuteTool};
use agentscope_harness::tools_filesystem::FilesystemToolSet;
use agentscope_harness::skill::WorkspaceSkillRepository;
use agentscope_harness::tools_memory::MemoryToolSet;
use agentscope_harness::workspace::WorkspaceManager;
use agentscope_harness::{FlushTrigger, LoadSkillTool, MemoryConfig, ProposeSkillTool, SkillManageConfig, SkillManageTool};
use agentscope_harness::{Filesystem, LocalFilesystem, LocalFsMode, PathPolicy};
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::protocol;
use crate::rpc::RpcConn;
use crate::RpcError;

/// prompt 的终局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptOutcome {
    /// 正常结束（模型给出最终回复）。
    EndTurn,
    /// 模型拒绝执行。
    Refusal,
    /// 被取消（MVP 预留，当前协议面不触发）。
    Cancelled,
    /// 执行失败（转 JSON-RPC error）。
    Error(String),
}

/// 一个 ACP 会话：一个装配好的 agent + 它的工作目录。
struct AcpSession {
    agent: Arc<HarnessAgent>,
    #[allow(dead_code)]
    cwd: PathBuf,
    /// turn 是否在跑：steer 只在运行中接受（空闲时插队没有消费者，消息会
    /// 泄漏在队列里），prompt 防重入也靠它。
    busy: std::sync::atomic::AtomicBool,
    /// 取消信号：`session/cancel` 置 true，drive_turn 的 select 竞争感知。
    /// watch 保留最新值——通知到达时 drive_turn 即使还没进入等待也不会丢。
    cancel_tx: watch::Sender<bool>,
    /// `/` 面板的 skill 声明（availableCommands 条目）：装配时算好，
    /// session/new 与 session/load 幂等返回共用一份。
    skill_commands: SkillCommands,
    /// 每轮 IDE 现场快照提供者（宿主注入）：drive_turn 首轮用户消息首部注入
    /// 当前聚焦文件/选区/诊断；None 时不注入。
    ide_snapshot: Option<crate::IdeSnapshot>,
    /// 当前选中的模型 profile 与思考档位句柄：Composer 的 model / thought_level 下拉
    /// 据此渲染与切换（切模型重建 agent，切档位只改句柄）。
    selection: ModelSelection,
}

/// 会话当前选中的模型 profile 与它的思考档位句柄（`ProfileModel` 每次请求现读）。
struct ModelSelection {
    profile: crate::profile::ModelProfile,
    reasoning: crate::profile::ReasoningHandle,
}

impl ModelSelection {
    /// 不带 profile 的占位（不涉及模型切换的测试用例用）。
    #[cfg(test)]
    fn detached() -> Self {
        Self {
            profile: crate::profile::ModelProfile::default(),
            reasoning: Arc::new(std::sync::RwLock::new(None)),
        }
    }
}

/// 会话表：sessionId → 会话。
pub struct AcpSessionHub {
    sessions: Mutex<HashMap<String, Arc<AcpSession>>>,
    /// 模型配置（profile 清单 `AGENTSCOPE_MODEL_PROFILES`，或旧的单组 provider/api key/
    /// model/base_url），进程内模式下由宿主注入，独立进程模式下来自进程环境。
    env: Vec<(String, String)>,
    /// 已派发子智能体事件转发器的会话 → 派发时的 agent。切模型会重建 agent
    /// （新的 AgentSpawnCore / 事件总线），prompt 时按 `Arc::ptr_eq` 比对决定是否
    /// 重新派发；旧转发器随旧 agent 的 sender 被 drop 而退出。
    forwarders: Mutex<HashMap<String, Arc<HarnessAgent>>>,
}

/// `/` 面板的 skill 声明条目（availableCommands，装配时算好随会话存取，
/// session/new 与 session/load 幂等返回共用一份）。
type SkillCommands = Vec<Value>;

impl AcpSessionHub {
    pub fn new(env: Vec<(String, String)>) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            env,
            forwarders: Mutex::new(HashMap::new()),
        }
    }

    /// 模型 profile 清单（`AGENTSCOPE_MODEL_PROFILES`；缺省折算旧单组 `AGENTSCOPE_*`）。
    fn profiles(&self) -> Result<Vec<crate::profile::ModelProfile>, String> {
        crate::profile::profiles_from_env(&self.env)
    }

    /// profile 派生的 configOptions（model / thought_level）：模型下拉列出全部主力
    /// profile，思考档位下拉列当前 profile 的档位（无档位不出现）。
    fn profile_options(&self, selection: &ModelSelection) -> Result<Vec<Value>, String> {
        let profiles = self.profiles()?;
        let mut options = Vec::new();
        if let Some(option) =
            crate::profile::model_config_option(&profiles, &selection.profile.id)
        {
            options.push(option);
        }
        let current = crate::profile::current_effort(&selection.reasoning);
        if let Some(option) = crate::profile::thought_level_config_option(
            &selection.profile.reasoning_efforts(),
            current.as_ref().map(|e| e.effort.as_str()),
        ) {
            options.push(option);
        }
        Ok(options)
    }

    /// `session/new`：解析 cwd → 装配 agent → 登记。模型取首个主力 profile
    /// （Composer 的模型下拉可随时切换）。
    pub async fn create_session(&self, params: Value) -> Result<Value, RpcError> {
        let cwd = protocol::parse_new_session(&params)?;
        let (profile, built) =
            build_session_model(&self.profiles().map_err(RpcError::internal)?, None, &self.env)
                .map_err(RpcError::internal)?;
        let session_id = uuid::Uuid::new_v4().to_string();
        let mcp = connect_mcp(&cwd).await;
        let (agent, skill_commands, ide_snapshot) =
            assemble_agent(&cwd, Arc::clone(&built.model), built.aux.clone(), &self.env, mcp).map_err(RpcError::internal)?;
        let (cancel_tx, _cancel_rx) = watch::channel(false);
        let session = Arc::new(AcpSession {
            agent,
            cwd: PathBuf::from(&cwd),
            busy: std::sync::atomic::AtomicBool::new(false),
            cancel_tx,
            skill_commands,
            ide_snapshot,
            selection: ModelSelection {
                profile,
                reasoning: built.reasoning,
            },
        });
        self.sessions
            .lock()
            .unwrap()
            .insert(session_id.clone(), Arc::clone(&session));
        // 新会话固定 Code 态：plan 由用户切换，装配时不预设。
        let extras = self
            .profile_options(&session.selection)
            .map_err(RpcError::internal)?;
        Ok(protocol::session_result(
            &session_id,
            false,
            &extras,
            session.selection.profile.supports_images(),
            &session.skill_commands,
        ))
    }

    /// `session/load`：按 sessionId 重建 agent，Legacy state store 自动重放
    /// 对话历史（模型上下文恢复；ide-agent 侧 timeline 自有持久化，历史
    /// update 帧无需重放）。同进程还活着的会话幂等返回；持久层里没有的
    /// 会话报错——client 收到错误会 fallback `session/new` 开新会话。
    pub async fn load_session(&self, params: Value) -> Result<Value, RpcError> {
        let (session_id, cwd) = protocol::parse_load_session(&params)?;
        let existing = self.sessions.lock().unwrap().get(&session_id).cloned();
        if let Some(existing) = existing {
            let extras = self
                .profile_options(&existing.selection)
                .map_err(RpcError::internal)?;
            return Ok(protocol::session_result(
                &session_id,
                false,
                &extras,
                existing.selection.profile.supports_images(),
                &existing.skill_commands,
            ));
        }
        let root = sessions_root(&cwd).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "会话 {session_id} 无持久层（宿主未注入记忆锚点），无法恢复"
            ))
        })?;
        let store = agentscope_core::state::JsonFileAgentStateStore::new(root)
            .map_err(|e| RpcError::internal(format!("打开会话存储失败: {e}")))?;
        let known = store
            .list_session_ids(None)
            .map_err(|e| RpcError::internal(format!("读取会话列表失败: {e}")))?
            .into_iter()
            .any(|id| id == session_id);
        if !known {
            return Err(RpcError::invalid_params(format!("未知会话: {session_id}")));
        }
        let (profile, built) =
            build_session_model(&self.profiles().map_err(RpcError::internal)?, None, &self.env)
                .map_err(RpcError::internal)?;
        let mcp = connect_mcp(&cwd).await;
        let (agent, skill_commands, ide_snapshot) =
            assemble_agent(&cwd, Arc::clone(&built.model), built.aux.clone(), &self.env, mcp).map_err(RpcError::internal)?;
        let (cancel_tx, _cancel_rx) = watch::channel(false);
        let session = Arc::new(AcpSession {
            agent: Arc::clone(&agent),
            cwd: PathBuf::from(&cwd),
            busy: std::sync::atomic::AtomicBool::new(false),
            cancel_tx,
            skill_commands,
            ide_snapshot,
            selection: ModelSelection {
                profile,
                reasoning: built.reasoning,
            },
        });
        self.sessions
            .lock()
            .unwrap()
            .insert(session_id.clone(), Arc::clone(&session));
        // 恢复会话的 plan 态随 AgentState 持久化（plan_mode_context），重建后
        // 如实上报——前端下拉与真实拦截状态一致。
        let plan_active = agent.is_plan_mode_active(None, &session_id);
        let extras = self
            .profile_options(&session.selection)
            .map_err(RpcError::internal)?;
        Ok(protocol::session_result(
            &session_id,
            plan_active,
            &extras,
            session.selection.profile.supports_images(),
            &session.skill_commands,
        ))
    }

    /// `session/set_config_option`：Composer 三个下拉的切换，均幂等，响应带更新后的完整
    /// configOptions 并推 config_option_update 通知（前端下拉同步）：
    /// - mode（code/plan）：plan 是用户手动开启的硬约束（写操作由 PlanModeMiddleware
    ///   确定性拦截），agent 不自行进入；
    /// - model（profile id）：换模型实例重建 agent——skill/工具/持久层不变，plan 态带过去，
    ///   同一 sessionId 的历史由 state store 在下一轮自动重放；思考档位回到新 profile 的缺省档；
    /// - thought_level（档位 id）：只改模型包装器的当前档位，不重建 agent。
    pub async fn set_config_option<W>(
        &self,
        params: Value,
        conn: &RpcConn<W>,
    ) -> Result<Value, RpcError>
    where
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (session_id, kind) = protocol::parse_set_config_option(&params)?;
        let mut session = match self.sessions.lock().unwrap().get(&session_id).cloned() {
            Some(session) => session,
            None => {
                return Err(RpcError::invalid_params(format!(
                    "未知 sessionId: {session_id}"
                )))
            }
        };
        // 执行中拒绝切换：plan 标志立即生效，turn 中途切换会让模型下一步
        // 突然被锁写/解锁，行为怪异。等当前回合结束再切。
        if session.busy.load(std::sync::atomic::Ordering::Acquire) {
            return Err(RpcError::new(
                -32000,
                "会话正在执行中，请等当前回合结束再切换 Code/Plan 模式",
            ));
        }
        let plan_active = match kind {
            protocol::ConfigOptionKind::Mode(value) => {
                let switch = if value == "plan" {
                    session.agent.enter_plan_mode(None, &session_id).map(|_| ())
                } else {
                    session.agent.exit_plan_mode(None, &session_id).map(|_| ())
                };
                switch.map_err(RpcError::internal)?;
                value == "plan"
            }
            protocol::ConfigOptionKind::Model(profile_id) => {
                let profiles = self.profiles().map_err(RpcError::internal)?;
                let (profile, built) = build_session_model(&profiles, Some(&profile_id), &self.env)
                    .map_err(RpcError::invalid_params)?;
                // plan 态带过去：新 agent 的内存态是干净的（有持久层时下一轮重载），
                // 这里显式进入一次，保证无持久层的进程内会话切模型后模式不掉。
                let plan_before = session.agent.is_plan_mode_active(None, &session_id);
                let mcp = connect_mcp(session.cwd.to_str().unwrap_or_default()).await;
                let (agent, skill_commands, ide_snapshot) =
                    assemble_agent(session.cwd.to_str().unwrap_or_default(), Arc::clone(&built.model), built.aux.clone(), &self.env, mcp)
                        .map_err(RpcError::internal)?;
                if plan_before {
                    agent.enter_plan_mode(None, &session_id).map_err(RpcError::internal)?;
                }
                let (cancel_tx, _cancel_rx) = watch::channel(false);
                let rebuilt = Arc::new(AcpSession {
                    agent,
                    cwd: session.cwd.clone(),
                    busy: std::sync::atomic::AtomicBool::new(false),
                    cancel_tx,
                    skill_commands,
                    ide_snapshot,
                    selection: ModelSelection {
                        profile,
                        reasoning: built.reasoning,
                    },
                });
                self.sessions
                    .lock()
                    .unwrap()
                    .insert(session_id.clone(), Arc::clone(&rebuilt));
                session = rebuilt;
                plan_before
            }
            protocol::ConfigOptionKind::ThoughtLevel(effort_id) => {
                let Some(effort) = session
                    .selection
                    .profile
                    .reasoning_efforts()
                    .into_iter()
                    .find(|e| e.effort == effort_id)
                else {
                    return Err(RpcError::invalid_params(format!(
                        "模型 `{}` 没有思考档位 `{effort_id}`",
                        session.selection.profile.id
                    )));
                };
                crate::profile::set_effort(&session.selection.reasoning, Some(effort));
                session.agent.is_plan_mode_active(None, &session_id)
            }
        };
        let extras = self
            .profile_options(&session.selection)
            .map_err(RpcError::internal)?;
        let mut options = protocol::mode_config_options(plan_active);
        if let Some(list) = options.as_array_mut() {
            list.extend(extras);
        }
        conn.notify(
            "session/update",
            protocol::config_option_update(&session_id, &options),
        )
        .await;
        Ok(json!({ "configOptions": options }))
    }

    /// 子智能体生命周期转发：订阅 [`HarnessAgent::subagent_events`]，把每个
    /// [`agentscope_harness::SubagentEvent`] 映射成 `subagent_update` 通知（外层
    /// sessionId 是本会话，update.sessionId 是子会话——与外部 agent 的子智能体
    /// 同一形态，IDE 时间线可见）。每个 (会话, agent) 只派一次，任务跨 turn 存活：
    /// timeout_promoted / 后台任务的终态在 turn 结束后才到。
    fn ensure_subagent_forwarder<W>(
        &self,
        session_id: &str,
        session: &AcpSession,
        conn: &Arc<RpcConn<W>>,
    ) where
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let already = self
            .forwarders
            .lock()
            .unwrap()
            .get(session_id)
            .is_some_and(|spawned_for| Arc::ptr_eq(spawned_for, &session.agent));
        if already {
            return;
        }
        let Some(mut events) = session.agent.subagent_events() else {
            // 子代理禁用 / 叶子模式：没有事件源，不派发。
            return;
        };
        self.forwarders
            .lock()
            .unwrap()
            .insert(session_id.to_owned(), Arc::clone(&session.agent));
        let conn = Arc::clone(conn);
        let owner = session_id.to_owned();
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(event) => {
                        conn.notify(
                            "session/update",
                            protocol::subagent_update_frame(&owner, &event),
                        )
                        .await;
                    }
                    // 唯一的错误是 Closed：事件源（AgentSpawnCore）已随旧 agent drop，
                    // 转发器退役。慢消费者积压的旧帧 recv 会自动跳过（终态多半还在
                    // 后面），不构成错误。
                    Err(_) => break,
                }
            }
        });
    }

    /// `session/prompt`：驱动一轮完整 ReAct（含权限 HITL 往返），期间把
    /// 事件流映射为 `session/update` 通知。串行语义：同一会话的 prompt
    /// 由 agentscope 的槽位门串行化，ACP 层不再加锁。
    pub async fn prompt<W>(
        &self,
        params: Value,
        conn: &Arc<RpcConn<W>>,
    ) -> Result<Value, RpcError>
    where
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (session_id, content) = protocol::parse_prompt(&params)?;
        let session = match self.sessions.lock().unwrap().get(&session_id).cloned() {
            Some(session) => session,
            None => {
                return Err(RpcError::invalid_params(format!(
                    "未知 sessionId: {}",
                    session_id
                )))
            }
        };
        // 防重入：上一 turn 未结束时拒绝新 prompt（ide-agent 的 run 循环串行
        // 发 prompt，这里是 spawn 化后主循环不再串行化的防御）。
        if session.busy.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return Err(RpcError::invalid_params("该会话已有 turn 在运行"));
        }
        // 清掉上一 turn 可能残留的取消信号。
        let _ = session.cancel_tx.send(false);
        // 子智能体生命周期 → session/update：首个 prompt 派发，必须先于 drive_turn
        // （Started 在 turn 内同步发出）。
        self.ensure_subagent_forwarder(&session_id, &session, conn);
        let outcome = drive_turn(&session, &session_id, content, conn.as_ref()).await;
        session.busy.store(false, std::sync::atomic::Ordering::Release);
        crate::prompt_response(outcome)
    }

    /// `_oxidea/steer`：运行中插队。消息进 agent 的 steer 队列，ReAct 循环在
    /// 下一步开始前注入（`steer_injected`）。空闲会话拒绝——没有消费者，
    /// 消息会泄漏在队列里；ide-agent 收到错误后把消息退回排队队列。
    pub fn steer(&self, params: &Value) -> Result<Value, RpcError> {
        let (session_id, content) = protocol::parse_steer(params)?;
        let session = match self.sessions.lock().unwrap().get(&session_id).cloned() {
            Some(session) => session,
            None => {
                return Err(RpcError::invalid_params(format!(
                    "未知 sessionId: {}",
                    session_id
                )))
            }
        };
        if !session.busy.load(std::sync::atomic::Ordering::Acquire) {
            return Err(RpcError::invalid_params("会话空闲，无需插队"));
        }
        // 命令类 prompt 不能插队：steer 路径没有命令拦截，/compact 会被当
        // 普通文本喂给模型（压缩从不发生，模型只回一句确认），/skill 调用
        // 丢失加载包装。拒绝后 ide-agent 把消息退回排队队列，turn 结束走
        // prompt 路径正确执行（与空闲时发命令的行为一致）。
        if is_compact_command(&content)
            || skill_invocation(&content, &session.skill_commands).is_some()
        {
            return Err(RpcError::invalid_params(
                "命令不支持运行中插队，已退回排队，将在当前回合结束后执行",
            ));
        }
        // 插队消息加引导块：模型看到裸的用户消息时容易把它当新指令处理完
        // 就停（EndTurn），用户观感是「介入就结束」。引导它吸收反馈继续当前
        // 工作；方向变更时先简要说明调整再继续，不要只回复确认就停下。
        // 引导是消息首部的独立 Text 块，原始内容块（文本/图片）原样保留，
        // UI 显示不受影响（ide-agent 的 User entry 用 prompt 原文）。
        let mut guided = vec![ContentBlock::Text {
            text: "[用户在任务执行中插入的消息]（运行中插队：吸收以下反馈并继续当前工作。\
若它改变需求方向，先简要说明调整再继续执行；不要只回复确认就停下。）"
                .to_owned(),
        }];
        guided.extend(content);
        session
            .agent
            .push_steer(session_id.clone(), Msg::new(Role::User, "user", guided));
        Ok(json!({}))
    }

    /// `session/cancel` 通知：置取消信号，drive_turn 的 select 竞争感知后
    /// 以 `stopReason: "cancelled"` 结束当前 turn。
    pub fn cancel(&self, params: &Value) {
        let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        if let Some(session) = self.sessions.lock().unwrap().get(session_id).cloned() {
            let _ = session.cancel_tx.send(true);
        }
    }
}

/// ReAct 迭代上限：`AGENTSCOPE_MAX_ITERS` 可配（设置界面写入 env），缺省 100。
/// 一轮 = 一次模型调用 + 工具执行；真实工程任务（追调用链、多文件改动、编译验证）
/// 几十轮很常见，上限太低会在任务中途以 "max iterations exceeded" 截断。
fn max_iters_from(env: &[(String, String)]) -> usize {
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("AGENTSCOPE_MAX_ITERS"))
        .map(|(_, v)| v.trim().parse::<usize>().ok())
        .flatten()
        .filter(|n| *n > 0)
        .unwrap_or(100)
}

/// 上下文压缩配置：`AGENTSCOPE_COMPACT_*` 可配（设置界面写入 env），未设或非法值用
/// 压缩器缺省（见 `CompactionConfig::default`）。压缩窗口取模型 profile 的
/// `maxInputTokens`（`ProfileModel::context_window_size`），这里只调阈值：
/// - `AGENTSCOPE_COMPACT_TRIGGER_MESSAGES`：消息条数触发阈值，`0` = 不按条数触发；
/// - `AGENTSCOPE_COMPACT_TRIGGER_TOKENS`：token 触发阈值，`0` = 动态（窗口 − reserved）；
/// - `AGENTSCOPE_COMPACT_RESERVED`：动态模式下为输出预留的 token（须 > 0）。
/// 超大工具结果卸载落盘目录锚 `.oxidea/evicted`（与截图同域；harness 缺省是 `.ox/evicted`）。
fn compaction_config_from(env: &[(String, String)], cwd: &str) -> CompactionConfig {
    let number = |name: &str| -> Option<usize> {
        env.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).and_then(|(_, v)| v.trim().parse::<usize>().ok())
    };
    let mut config = CompactionConfig {
        evict_large_results: Some(EvictLargeResultsConfig {
            dir: Some(PathBuf::from(cwd).join(".oxidea/evicted")),
            ..Default::default()
        }),
        ..Default::default()
    };
    if let Some(n) = number("AGENTSCOPE_COMPACT_TRIGGER_MESSAGES") {
        config.trigger_messages = n;
    }
    if let Some(n) = number("AGENTSCOPE_COMPACT_TRIGGER_TOKENS") {
        config.trigger_tokens = n;
    }
    if let Some(n) = number("AGENTSCOPE_COMPACT_RESERVED").filter(|n| *n > 0) {
        config.reserved = n;
    }
    config
}

/// 记忆 flush 节流策略：`AGENTSCOPE_MEMORY_FLUSH_EVERY` 可配（设置界面写入 env），
/// 单位秒：
/// - 缺省 / 空 / `0` → `FlushTrigger::Always`（每次 agent 调用后都 flush，框架缺省）；
/// - `never`（大小写不敏感）→ `FlushTrigger::Never`（禁用每次调用的 flush）；
/// - 正整数 N → `FlushTrigger::Throttled(Duration::from_secs(N))`（每 N 秒至多一次）。
/// 非法值静默回落 `Always`（与压缩阈值同样的容错口径）。
fn memory_flush_trigger_from(env: &[(String, String)]) -> FlushTrigger {
    let raw = env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("AGENTSCOPE_MEMORY_FLUSH_EVERY"))
        .map(|(_, v)| v.trim())
        .unwrap_or_default();
    if raw.eq_ignore_ascii_case("never") {
        return FlushTrigger::Never;
    }
    match raw.parse::<u64>() {
        Ok(0) | Err(_) => FlushTrigger::Always,
        Ok(secs) => FlushTrigger::Throttled(Duration::from_secs(secs)),
    }
}

/// prompt 是否为 `/compact` 命令：全部文本块拼接后 trim 等于命令名。
/// 纯函数便于测试；带附件/图片的 prompt 不算命令（原样进模型）。
fn is_compact_command(content: &[ContentBlock]) -> bool {
    let text = content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    text.trim().eq_ignore_ascii_case("/compact")
}

/// 斜杠 skill 调用识别（prompt 包装与 steer 命令拦截共用）：首个 Text 块
/// `/name 需求` 前缀匹配已知 skill 名，最长名优先（design / design-pro 取更
/// 具体的那个）；只有命令没有需求时不算调用。返回 (skill 名, 需求)。
fn skill_invocation<'a>(content: &[ContentBlock], skills: &'a [Value]) -> Option<(&'a str, String)> {
    let text = content.iter().find_map(|block| match block {
        ContentBlock::Text { text } => Some(text.as_str()),
        _ => None,
    })?;
    let rest = text.trim_start().strip_prefix('/')?;
    let mut names: Vec<&str> = skills
        .iter()
        .filter_map(|c| c.get("name").and_then(Value::as_str))
        .filter(|name| !name.is_empty())
        .collect();
    names.sort_by_key(|name| std::cmp::Reverse(name.len()));
    let (name, demand) = names
        .iter()
        .find_map(|name| rest.strip_prefix(*name).map(|tail| (*name, tail.trim())))?;
    if demand.is_empty() {
        return None;
    }
    Some((name, demand.to_owned()))
}

/// `/skill-name` 前缀的调用包装：用户从 `/` 面板选 skill 后继续输入需求，
/// 发来的是「/name 需求」纯文本——在这里包装成明确指示（先 load_skill 加载
/// 该 skill，再按其指引处理需求），不依赖模型对裸 `/name` 文本的遵循度。
/// 匹配规则见 [`skill_invocation`]；未声明的 `/` 前缀文本（如路径）不受影响。
fn apply_skill_invocation(content: Vec<ContentBlock>, skills: &[Value]) -> Vec<ContentBlock> {
    let Some((name, demand)) = skill_invocation(&content, skills) else {
        return content;
    };
    let Some(index) = content
        .iter()
        .position(|block| matches!(block, ContentBlock::Text { .. }))
    else {
        return content;
    };
    let wrapped = format!(
        "用户通过斜杠命令调用了 skill「{name}」。请先调用 load_skill 工具加载该 skill，然后严格按照 skill 的指引处理下面的需求。\n\n{demand}"
    );
    let mut content = content;
    content[index] = ContentBlock::Text { text: wrapped };
    content
}

/// 执行 `/compact`：强制压缩会话上下文，进度与结果以 v1 工具卡片帧
/// （「Compact conversation」）通知 client。不调模型——压缩摘要由
/// harness 的辅助压缩模型完成。
async fn compact_command<W>(
    session: &AcpSession,
    session_id: &str,
    conn: &RpcConn<W>,
) -> PromptOutcome
where
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    // 每次命令一个新 id：client 按 toolCallId 记录卡片状态，复用固定 id 会让
    // 第二次 /compact 被当成旧卡片的更新而丢失。
    let compaction_id = format!(
        "manual-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    conn.notify(
        "session/update",
        protocol::compaction_tool_call(session_id, &compaction_id),
    )
    .await;
    let outcome = match session.agent.compact_now(None, session_id).await {
        Ok(Some(detail)) => {
            conn.notify(
                "session/update",
                protocol::compaction_tool_result(session_id, &compaction_id, "completed", &detail),
            )
            .await;
            PromptOutcome::EndTurn
        }
        Ok(None) => {
            conn.notify(
                "session/update",
                protocol::compaction_tool_result(
                    session_id,
                    &compaction_id,
                    "completed",
                    "对话为空，无需压缩",
                ),
            )
            .await;
            PromptOutcome::EndTurn
        }
        Err(error) => {
            conn.notify(
                "session/update",
                protocol::compaction_tool_result(session_id, &compaction_id, "failed", &error),
            )
            .await;
            PromptOutcome::EndTurn
        }
    };
    outcome
}

/// 会话持久层根：`<memory_root>/sessions/`（与记忆/黑板同域锚定项目根，
/// 跨 worktree 共享）。宿主未注入 memory_root 时返回 None（不持久化）。
fn sessions_root(cwd: &str) -> Option<PathBuf> {
    crate::ox_context_for(Path::new(cwd))
        .memory_root
        .map(|r| r.join("sessions"))
}

/// IDE 注入的系统提示词节：项目环境简报（宿主预计算的开局事实）在前，常驻核心
/// 操作手册在后。没有 IDE 工具时整节为空（降级为纯文件 + shell 时提 IDE 只会
/// 误导）。独立成纯函数便于测试断言简报确实进入提示词。
fn ide_section_text(ide_tool_count: usize, brief: Option<&str>) -> String {
    if ide_tool_count == 0 {
        return String::new();
    }
    let mut section = brief.unwrap_or("").to_owned();
    if let Some(skill) = crate::oxidea_skill::oxidea_core_skill() {
        section.push_str("\n## OXidea 操作指南（核心操作手册：常驻核心，场景细节按索引 load_skill）\n\n");
        section.push_str(skill.skill_content());
        section.push('\n');
    }
    section
}

/// plan 态场景提示词（用户手动开启 Plan 模式后由 PlanModeMiddleware 注入，
/// 替换内置英文 banner）。基础提示词不含 Plan 专属内容，这里只讲 Plan 态的任务、
/// 产出与审批节奏；文档流程（目录约定、spec/tasks 模板）在 spec-workflow skill。
const PLAN_PROMPT: &str = r#"## 当前模式：Plan（用户已开启）

当前任务：把用户给出的工程任务做成一份可执行的书面计划；本模式下不修改任何文件。
标准：按行业最顶尖的工程师做方案的方式——事实查清再下结论，缺口问用户而不猜；计划要让另一个人能照着做。

- 每一步都动手查（读文件、搜索），不只叙述。
- 计划写进计划文件（plan_write）：目标、分步步骤（每步有可检验的完成标准）、涉及文件、验证方式、风险与回滚。写完 plan_exit 请用户批准。
- 批准前计划只是设计记录；批准后回到执行态，按计划逐步实施，不跳步、不做计划外的事。
- 文档流程（目录约定、spec/tasks 模板、bugs.json）加载 spec-workflow skill。
"#;

/// 连接两层 MCP 目录（用户级 + 项目级覆盖）：目录为空/全部禁用返回 None，
/// 宿主据此跳过 MCP 装配；单 server 连接失败只记日志不阻断其它。
/// 连接随装配走——切模型/恢复会话会重建 agent，届时按新配置重连。
async fn connect_mcp(cwd: &str) -> Option<Arc<agentscope_mcp::McpManager>> {
    if cwd.is_empty() {
        return None;
    }
    agentscope_mcp::McpManager::build(agentscope_mcp::McpCatalog::load(Some(Path::new(cwd)))).await
}

/// 装配一个面向 ACP 会话的 agent：文件工具 + 本地 shell 锚定 cwd，
/// 系统提示词声明工作目录与能力边界。`mcp` 先经 [`connect_mcp`] 建好
/// （测试传 None 跳过 MCP 装配）。`memory_model` 是记忆管线（flush / consolidation）
/// 的专用模型——profile 配了 `auxModel` 时传辅助模型，未配置时传 None 回落主模型。
fn assemble_agent(
    cwd: &str,
    model: Arc<dyn Model>,
    memory_model: Option<Arc<dyn Model>>,
    env: &[(String, String)],
    mcp: Option<Arc<agentscope_mcp::McpManager>>,
) -> Result<(Arc<HarnessAgent>, Vec<Value>, Option<crate::IdeSnapshot>), String> {
    // 本地磁盘文件系统层（Sandboxed：文件工具的绝对路径一律拒绝，锚定 cwd）。
    let sandboxed = |root: PathBuf| {
        Arc::new(LocalFilesystem::new(
            root.clone(),
            LocalFsMode::Sandboxed,
            PathPolicy::empty(),
        )) as Arc<dyn Filesystem>
    };
    let workspace = Arc::new(WorkspaceManager::with_filesystem(
        PathBuf::from(cwd),
        sandboxed(PathBuf::from(cwd)),
    ));
    let fs = workspace
        .filesystem()
        .cloned()
        .ok_or_else(|| "workspace has no filesystem layer".to_string())?;
    // IDE 宿主注入：语义工具（进程内直调）+ 记忆锚点（`<项目根>/.oxidea/agent`，跨 worktree 共享）。
    // 提前获取：fs 层同名工具跳过注册需要它的工具名清单。
    let host_ctx = crate::ox_context_for(Path::new(cwd));
    let ide_snapshot = host_ctx.ide_snapshot.clone();
    let mut toolkit = Toolkit::new();
    // IDE 语义工具优先：与 IDE 工具同名的 fs 层工具跳过注册（`read_file`、
    // `edit_file`——IDE 版支持 jar/zip 内读取、文档层编辑与 post-edit 诊断反馈，
    // 比 fs 层沙箱版更强）。Toolkit::register 是同名后者胜，靠注册顺序隐式覆盖
    // 会让行为依赖注册次序，这里显式跳过保持工具面无重名。
    let mut skipped: std::collections::HashSet<String> = host_ctx
        .tools
        .iter()
        .map(|t| t.name().to_owned())
        .collect();
    // fs 层其余工具与 IDE 语义工具重复，一并跳过：grep_files→search_text/search_regex、
    // glob_files→search_file（同为 glob 匹配但走 IDE 索引）、list_files→list_directory_tree、
    // write_file→create_new_file。至此 fs 层全部工具不进内置 agent 工具面，文件读写
    // 与搜索收敛到 IDE 门禁与文档层之下；harness 未来新增、IDE 未覆盖的工具仍会
    // 照常注册，不因这份清单丢失。
    for name in ["write_file", "grep_files", "glob_files", "list_files"] {
        skipped.insert(name.to_owned());
    }
    for tool in FilesystemToolSet::new(Arc::clone(&fs), None).all() {
        if skipped.contains(tool.name()) {
            continue;
        }
        toolkit.register(tool);
    }
    toolkit.register(Arc::new(ShellExecuteTool::new(Arc::new(
        LocalShellBackend::new_anchored(PathBuf::from(cwd)),
    ))));
    // IDE 宿主注入：语义工具（进程内直调）+ 记忆锚点（`<项目根>/.oxidea/agent`，跨 worktree 共享）。
    // host_ctx 已在上方提前获取（fs 层同名工具跳过注册需要它的工具名清单）。
    // IDE 节 = 项目环境简报 + 常驻核心操作手册（见 ide_section_text）。仅 IDE 工具
    // 在场时注入——降级为纯文件 + shell 时注入 IDE 指南反而误导。工具数量由基础
    // 提示词的「IDE 语义工具」行按实际数量写，不再逐条列用法（都在工具定义里）。
    let ide_tool_count = host_ctx.tools.len();
    for tool in host_ctx.tools {
        toolkit.register(tool);
    }
    let ide_section = ide_section_text(ide_tool_count, host_ctx.project_brief.as_deref());
    // 黑板报（与记忆同域锚定 `<项目根>/.oxidea/agent/blackboard.json`）：工作现场的
    // 信号流（发现/结论/风险/提醒），跨会话共享、只增不改——长任务上下文被压缩后
    // 仍可读回的持久化通道。与记忆管线同进退（宿主注入 memory_root 才启用）。
    let mut has_blackboard = false;
    if let Some(root) = &host_ctx.memory_root {
        let store = BlackboardStore::new(root.join("blackboard.json"));
        toolkit.register(Arc::new(BlackboardAppendTool::new(store.clone())));
        toolkit.register(Arc::new(BlackboardReadTool::new(store)));
        has_blackboard = true;
    }
    // 记忆管线（仅宿主注入 memory_root 时启用）：memory_save/get/search 工具 +
    // flush（Layer1 每日台账）与 maintenance（Layer2 MEMORY.md 合并）两个中间件。
    // MEMORY.md 的启动注入在 harness 层统一做（HarnessAgentBuilder::build）。
    let memory_ws = host_ctx
        .memory_root
        .as_ref()
        .map(|root| {
            Arc::new(WorkspaceManager::with_filesystem(
                root.clone(),
                sandboxed(root.clone()),
            ))
        });
    // 全局记忆工作区（用户级 ~/.oxidea/agent，跨项目）：未命中项目也装配——
    // 跨项目常识（USER.md/全局 MEMORY.md）随处可用。flush/consolidation 不挂
    // 全局层（全局无台账；写入只来自 memory_save scope=global 与审核分流）。
    let user_memory_ws = host_ctx
        .user_memory_root
        .as_ref()
        .map(|root| {
            Arc::new(WorkspaceManager::with_filesystem(
                root.clone(),
                sandboxed(root.clone()),
            ))
        });
    if let Some(ws) = &memory_ws {
        let tools = MemoryToolSet::new(Arc::clone(ws), user_memory_ws.as_ref().map(Arc::clone));
        toolkit.register(Arc::new(tools.memory_save));
        toolkit.register(Arc::new(tools.memory_get));
        toolkit.register(Arc::new(tools.memory_search));
    }
    // 浏览器工具集（CDP 驱动本机 Chromium 系浏览器，headless）：与 studio 共用
    // 框架级 crate。全部 is_read_only=true → 自动进权限白名单免确认；截图存
    // `.oxidea/screenshots/`。浏览器懒启动：首次工具调用或面板打开才拉起进程。
    // 进程级共享会话：agent 工具与浏览器直播面板用同一实例——agent 操作的
    // 页面就是用户面板里看到的页面。
    let browser_ctx = Arc::new(agentscope_browser::BrowserCtx {
        session: agentscope_browser::BrowserSession::shared(),
        screenshots_dir: Path::new(cwd).join(".oxidea/screenshots"),
    });
    macro_rules! register_browser {
        ($($tool:ident),+ $(,)?) => {
            $(toolkit.register(Arc::new(agentscope_browser::$tool { ctx: Arc::clone(&browser_ctx) }));)+
        };
    }
    register_browser!(
        BrowserNavigate, BrowserSnapshot, BrowserClick, BrowserType, BrowserScreenshot,
        BrowserClose, BrowserEvaluate, BrowserHover, BrowserScrollAt, BrowserDrag,
    );    // Skill 生态（对齐 Anthropic Agent Skills 通用原则）：项目级 `.claude/skills/`
    // 可写（跟项目走、可提交版本库），用户级 `~/.claude/skills/` 只读（跨项目
    // 复用；安装只落项目级——工作区红线不放宽）。skill_manage 自带静态安全扫描
    // （危险内容拒绝落盘并归档），auto_promote 直写正式根（个人用途，安装即生效）。
    let skill_main = Arc::new(WorkspaceSkillRepository::writable(
        Arc::clone(&fs),
        ".claude/skills",
        Some("project"),
    ));
    let skill_drafts = Arc::new(WorkspaceSkillRepository::writable(
        Arc::clone(&fs),
        ".claude/skills/_drafts",
        Some("project"),
    ));
    let skill_manage = Arc::new(SkillManageTool::new(
        Arc::clone(&skill_main),
        skill_drafts,
        SkillManageConfig::defaults()
            .with_main_dir(".claude/skills")
            .with_drafts_dir(".claude/skills/_drafts")
            .with_auto_promote(true),
    ));
    toolkit.register(Arc::new(ProposeSkillTool::new(Arc::clone(&skill_manage))));
    toolkit.register(skill_manage);
    let skill_home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(PathBuf::from);
    let mut skill_repos: Vec<Arc<WorkspaceSkillRepository>> = vec![skill_main];
    if let Some(home) = &skill_home {
        skill_repos.push(Arc::new(WorkspaceSkillRepository::new(
            sandboxed(home.clone()),
            ".claude/skills",
            Some("user"),
            false,
        )));
    }
    // 场景手册（调查/编码/运行调试/Java 启动/Git/浏览器/界面操作）是宿主内置 skill：
    // 挂到 load_skill 按需加载，不进 L1 清单（索引在常驻核心里）。仓库检索优先，
    // 外置同名 skill 可覆盖——与框架内置的回退顺序一致。
    toolkit.register(Arc::new(
        LoadSkillTool::new(skill_repos).with_extra_builtins(crate::oxidea_skill::oxidea_scenario_skills()),
    ));
    // 记忆 / 黑板两节按能力有无条件注入（有才提）；文本在 sys_prompt.rs。
    let blackboard_section: &str = if has_blackboard { crate::sys_prompt::BLACKBOARD_SECTION } else { "" };
    let memory_section: &str = if memory_ws.is_some() { crate::sys_prompt::MEMORY_SECTION } else { "" };
    // 项目数据源探测：一次扫描同时拿提示词数据与连接档案。提取出完整连接
    // 信息的库注册 db 工具（db_query 只读免确认 / db_dml 变更走人工确认，
    // 与 studio 共用框架级 agentscope-db crate）；没有档案的库保持走 shell
    // 客户端（提示词节里说明）。没有发现就不注入、不提。
    let (datasources, db_configs) = crate::datasource::probe_full(Path::new(cwd));
    let datasource_section = if datasources.is_empty() {
        String::new()
    } else {
        crate::datasource::render_section(&datasources)
    };
    // Skill 清单（L1 元数据，渐进披露第一层）：项目级在前、用户级在后，同名项目级
    // 优先——与 load_skill 的仓库检索顺序一致。IDE 操作指南不在此清单：常驻核心
    // 正文已注入 sys_prompt「OXidea 操作指南」节；场景手册是宿主内置 skill（挂在
    // load_skill 的 extra_builtins），索引在常驻核心里，不重复列（也不进 / 面板）。
    let skill_summaries =
        agentscope_harness::skill::collect_skill_summaries(Path::new(cwd), skill_home.as_deref());
    // Skill 清单（L1 元数据，渐进披露第一层）：外置清单由上方扫描得出；
    // 内置分组、渐进披露与冲突裁决引导都在 harness 的 skill_section_markdown
    // 里统一渲染（框架行为，acp 只做产品化组装）。
    let skill_section =
        agentscope_harness::skill::skill_section_markdown(&skill_summaries, true);
    // `/` 面板的 skill 声明（availableCommands，source=skill）：与 sys_prompt
    // 的 L1 清单同源——磁盘扫描 + 宿主专属内置；框架内置（spec-workflow 等）
    // 同名时外置优先（与 load_skill 的仓库优先检索一致）。ide-agent 的
    // on_setup 把它转成 available_commands_update，前端 Skills 分组才有数据。
    let mut skill_commands: Vec<Value> = skill_summaries
        .iter()
        .map(|(name, desc)| {
            json!({ "name": name, "description": desc, "source": "skill" })
        })
        .collect();
    for (name, desc, _mode) in agentscope_harness::skill::builtin_skill_summaries() {
        if !skill_summaries.iter().any(|(n, _)| *n == name) {
            skill_commands.push(json!({ "name": name, "description": desc, "source": "skill" }));
        }
    }
    if !db_configs.is_empty() {
        let catalog = Arc::new(agentscope_db::DbCatalog::new());
        catalog.replace_all(&db_configs);
        toolkit.register(Arc::new(agentscope_db::DbQueryTool::new(
            Arc::clone(&catalog),
            None,
            None,
        )));
        toolkit.register(Arc::new(agentscope_db::DbDmlTool::new(catalog, None, None)));
    }
    if let Some(mcp) = &mcp {
        // MCP 工具：`mcp__<server>__<tool>` 命名；信任分级决定只读标记
        // （is_read_only → 权限白名单自动放行，其余走 HITL 确认）。
        for tool in mcp.registration_tools() {
            toolkit.register(tool);
        }
    }
    let report_items = if has_blackboard {
        "做了什么、关键改动、如何验证、遗留风险、黑板更新"
    } else {
        "做了什么、怎么验证的、还剩什么风险"
    };
    let sys_prompt = crate::sys_prompt::render_sys_prompt(&crate::sys_prompt::SysPromptParts {
        cwd,
        ide_tool_count,
        report_items,
        skill_section: &skill_section,
        ide_section: &ide_section,
        datasource_section: &datasource_section,
        memory_section,
        blackboard_section,
    });
    // 权限上下文：只读工具免确认（按 is_read_only 动态收集，新只读工具无需改这里），
    // 写工具（write/edit/execute 类）走 HITL 往返；`AGENTSCOPE_PERMISSION_MODE=bypass`
    // 时全放行（对齐 Claude bypassPermissions 语义，ide-agent 随任务启动注入）。
    let mut permission = agentscope_core::permission::PermissionContextState::default();
    for name in toolkit.tool_names() {
        if toolkit.get(&name).is_some_and(|tool| tool.is_read_only()) {
            permission.add_allow_rule(agentscope_core::permission::PermissionRule {
                tool_name: name,
                rule_content: None,
                behavior: agentscope_core::permission::PermissionBehavior::Allow,
                source: "project".to_owned(),
            });
        }
    }
    if env.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("AGENTSCOPE_PERMISSION_MODE") && v.trim().eq_ignore_ascii_case("bypass")
    }) {
        permission = permission.with_mode(agentscope_core::permission::PermissionMode::Bypass);
    }
    // 会话持久层（Legacy 模式）：`<memory_root>/sessions/` 下的
    // JsonFileAgentStateStore，会话键 = ACP sessionId（drive_turn 的 runtime
    // 携带，Legacy 有持久层时每次 run 自动重载）。IDE 重启后 session/load 按
    // sessionId 重建 agent 即恢复对话历史；宿主未注入记忆锚点（独立 stdio
    // 进程）时不持久化，session/load 会报错让 client fallback 新会话。
    let state_store = host_ctx
        .memory_root
        .as_ref()
        .map(|root| root.join("sessions"))
        .map(|root| {
            agentscope_core::state::JsonFileAgentStateStore::new(root).map(|s| {
                Arc::new(s) as Arc<dyn agentscope_core::state::AgentStateStore>
            })
        })
        .transpose()
        .map_err(|e| format!("打开会话存储失败: {e}"))?;
    let mut builder = HarnessAgentBuilder::new()
        .name("ox-hareness")
        .sys_prompt(sys_prompt)
        .model(Arc::clone(&model))
        .toolkit(toolkit)
        .workspace(PathBuf::from(cwd))
        // ReAct 迭代上限（一轮 = 一次模型调用 + 工具执行）：`AGENTSCOPE_MAX_ITERS`
        // 可配（设置界面），缺省 100——真实工程任务 30 轮经常不够，跑到一半被截断。
        .max_iters(max_iters_from(env))
        // plan 模式：用户经 Composer 模式下拉手动开启（session/set_config_option），
        // agent 不自行进入。写操作由 PlanModeMiddleware 确定性拦截（白名单不放
        // shell）。spec 模式：按需求分目录（`.oxidea/agent/specs/<NNN-短名>/`，
        // 内含 spec.md + tasks.md），完成整目录归档 archived/；记忆同域（版本库外）。
        .enable_plan_mode()
        .plan_file_directory(".oxidea/agent/specs")
        .plan_prompt(PLAN_PROMPT)
        .permission_context(permission)
        // 压缩阈值可配（`AGENTSCOPE_COMPACT_*`，设置界面写入 env）；超大工具结果
        // 卸载落盘目录与截图同域（`.oxidea/`）——不显式给的话 harness 默认锚
        // `<workspace>/.ox/evicted/`，ox-idea 的隐藏目录域是 .oxidea。
        .compaction(compaction_config_from(env, cwd));
    if let Some(ws) = &memory_ws {
        // 黑板存储：memory 审核候选与压缩恢复包共用同一数据源（同根 blackboard.json）。
        let board_store = BlackboardStore::new(ws.root().join("blackboard.json"));
        // 记忆管线参数化：抽取 / 合并提示词换成内置 agent 专用版（带证据的过程性
        // 教训、用户纠正优先）；模型用 profile 的辅助模型（`auxModel`，与图片描述同一
        // 实例），没配则 config.model 为 None → middleware 回落主模型；flush 节流由
        // `AGENTSCOPE_MEMORY_FLUSH_EVERY` 控制，缺省每轮调用后都 flush（框架默认）。
        let memory_config = MemoryConfig {
            model: memory_model,
            // 「轻量处理、主力审核」：抽取与合并用辅助模型（auxModel），晋升前
            // 的候选条目批量审核用主力模型把关——记忆污染是跨会话伤害，审核
            // 只在 consolidation 候选出现时触发，成本可控。
            review_model: Some(Arc::clone(&model)),
            flush_prompt: Some(crate::sys_prompt::MEMORY_FLUSH_PROMPT.to_owned()),
            consolidation_prompt: Some(crate::sys_prompt::MEMORY_CONSOLIDATION_PROMPT.to_owned()),
            flush_trigger: memory_flush_trigger_from(env),
            // 全局层 + 黑板候选：审核分流的 global/用户档案条目写入 ~/.oxidea/agent，
            // 黑板 conclusion/finding 并入审核候选（结论统一策展进档案柜）。
            user_workspace: user_memory_ws.clone(),
            blackboard: Some(board_store.clone()),
            ..MemoryConfig::default()
        };
        builder = builder
            .with_memory_workspace(Arc::clone(ws))
            // 压缩恢复包数据源（蓝本 §7）：压缩提交后注入黑板最近结论 + 自查引导。
            .with_blackboard(board_store)
            .middleware(Arc::new(MemoryFlushMiddleware::new(Arc::clone(ws), Arc::clone(&model), &memory_config)))
            .middleware(Arc::new(MemoryMaintenanceMiddleware::new(Arc::clone(ws), Arc::clone(&model), &memory_config)));
    }
    // 全局记忆层挂载（独立于项目层：未命中项目的会话也有跨项目常识）。
    if let Some(ws) = &user_memory_ws {
        builder = builder.with_user_memory_workspace(Arc::clone(ws));
    }
    if let Some(store) = &state_store {
        builder = builder.state_store(Arc::clone(store));
    }
    let agent = builder.build().map_err(|e| format!("装配 agent 失败: {e}"))?;
    Ok((Arc::new(agent), skill_commands, ide_snapshot))
}

/// 构建会话模型：`profile_id` 为 None 取首个主力 profile（新会话缺省），否则按 id 取
/// （Composer 切换）。主力 profile 声明的 `auxModel`（辅助小模型，如 `qwen-vl-plus`）先
/// 构建好交给 `ProfileModel` 做图片描述——辅助只是辅助，找不到或构建失败只记 warn 并按
/// 「未配置辅助模型」继续，不让会话创建失败；返回 profile 本体（下拉渲染用）与模型实例 +
/// 思考档位句柄。能力/扩展参数的生效方式见 [`crate::profile`]。
pub fn build_session_model(
    profiles: &[crate::profile::ModelProfile],
    profile_id: Option<&str>,
    env: &[(String, String)],
) -> Result<(crate::profile::ModelProfile, crate::profile::BuiltModel), String> {
    let profile = match profile_id {
        Some(id) => crate::profile::pick_profile(profiles, id)
            .ok_or_else(|| format!("未知模型 profile: {id}"))?,
        None => crate::profile::primary_profiles(profiles)
            .into_iter()
            .next()
            .ok_or_else(|| {
                "尚未配置模型：请在设置的模型供应商里添加一个，或设置 AGENTSCOPE_MODEL（如 qwen3-coder-plus）"
                    .to_string()
            })?,
    };
    if profile.is_auxiliary() {
        return Err(format!(
            "profile `{}` 是辅助模型（auxiliary），不能作为会话主力模型",
            profile.id
        ));
    }
    // 辅助模型严格非阻塞：找不到/构建失败都只记 warn，按未配置继续（配置解析阶段已校验过
    // auxModel 引用与 provider，这里是运行期兜底）。
    let aux = match profile
        .aux_model
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
    {
        Some(aux_id) => match crate::profile::pick_profile(profiles, aux_id) {
            Some(aux_profile) => match crate::profile::build_aux_model(aux_profile, env) {
                Ok(model) => Some(model),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "profile `{}` 的辅助模型 `{aux_id}` 构建失败，本会话按未配置辅助模型继续",
                        profile.id
                    );
                    None
                }
            },
            None => {
                tracing::warn!(
                    "profile `{}` 的 auxModel `{aux_id}` 不存在，本会话按未配置辅助模型继续",
                    profile.id
                );
                None
            }
        },
        None => None,
    };
    let built = crate::profile::build_model_from_profile(profile, env, aux)?;
    Ok((profile.clone(), built))
}

/// 驱动一轮 prompt：外层循环处理「权限挂起 → 确认回灌 → 续跑」的往返；
/// 内层把事件流映射为 ACP 通知。事件流结束即本轮终局。
/// delta 微批的攒批阈值（字节）：同块连续增量攒到这个量再发一帧。
const DELTA_FLUSH_BYTES: usize = 256;

/// delta 微批的时间窗口（毫秒）：首个增量到达后最多等这么久就 flush——
/// 只有字节阈值时，慢速输出（中文 256 字节 ≈ 85 字）要 2-8 秒才见一帧，
/// 感知远慢于 studio 的 16ms 微批。50ms（20 帧/秒）在流式流畅与
/// agentscope-acp → ide-agent → IDE 两跳 JSON-RPC 开销之间取平衡。
const DELTA_FLUSH_MS: u64 = 50;

/// flush 一块增量；写失败（消费者断开，如 ide-agent abort/kill）→ 置取消
/// 终局并返回 false，drive_turn 据此终止而非对着断开的连接空转。
async fn flush_chunk<W>(
    conn: &RpcConn<W>,
    session_id: &str,
    buffer: &mut String,
    thought: bool,
    outcome: &mut Option<PromptOutcome>,
) -> bool
where
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    if buffer.is_empty() {
        return true;
    }
    let update = if thought {
        protocol::agent_thought_chunk(session_id, buffer)
    } else {
        protocol::agent_message_chunk(session_id, buffer)
    };
    if conn.try_notify("session/update", update).await.is_err() {
        if outcome.is_none() {
            *outcome = Some(PromptOutcome::Cancelled);
        }
        buffer.clear();
        return false;
    }
    buffer.clear();
    true
}

async fn drive_turn<W>(
    session: &AcpSession,
    session_id: &str,
    content: Vec<ContentBlock>,
    conn: &RpcConn<W>,
) -> PromptOutcome
where
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    // `/compact` 命令：手动压缩上下文，不进模型。ide-agent 的命令列表只是
    // composer 补全展示，发过来的是纯文本 prompt——在这里拦截执行，否则
    // "/compact" 会被当成普通消息喂给 LLM，真正的压缩从不发生（前端也就
    // 永远看不到压缩卡片）。
    if is_compact_command(&content) {
        return compact_command(session, session_id, conn).await;
    }
    // `/skill` 前缀调用包装：/compact 拦截之后、进模型之前——用户从 `/` 面板
    // 选 skill 后继续输入需求，发来的是「/name 需求」纯文本；在这里包装成
    // 「先 load_skill 再按指引处理需求」的明确指示，不依赖模型对裸 /name
    // 文本的遵循度。skills 清单与前端 / 面板同源（availableCommands 条目）。
    let content = apply_skill_invocation(content, &session.skill_commands);
    // 每轮 IDE 现场快照（B7）：当前聚焦文件/选区/诊断作为独立 Text 块 prepend
    // 到首轮用户消息首部——agent 开局即知用户在看什么，不必先调 get_current_file。
    // UI 用 prompt 原文显示不受影响（参照 steer 引导块）；仅首轮注入，权限
    // 回灌的续跑消息不带快照。
    let content = match session.ide_snapshot.as_ref().and_then(|s| s()) {
        Some(text) => {
            let mut guided = vec![ContentBlock::Text { text }];
            guided.extend(content);
            guided
        }
        None => content,
    };
    // 首条：用户消息（文本 + 可选图片，多模态模型直接看图）；权限往返后：
    // 确认答复消息（带 agentscope_confirm_results 元数据，agent 侧 apply 后续跑，
    // 不会重放成聊天内容）。
    let mut msg = Msg::new(Role::User, "user", content);
    loop {
        let runtime = RuntimeContext::new().with_session_id(session_id.to_owned());
        // 拿执行句柄（detach 版会留下继续跑的执行 task——LLM 调用/工具执行/
        // 状态写入全继续，表现为「停了还在后台跑」，新 prompt 还会与它并发
        // 写同一 AgentState）。取消时必须 abort 这个句柄。
        let (mut rx, exec_task) = match session
            .agent
            .delegate()
            .stream_events_with_context(runtime, msg.clone())
            .await
        {
            Ok(pair) => pair,
            Err(error) => return PromptOutcome::Error(error.to_string()),
        };
        let mut confirm_reply_id: Option<String> = None;
        let mut confirm_results: Vec<ConfirmResult> = Vec::new();
        let mut outcome: Option<PromptOutcome> = None;
        // 工具参数/结果累积：core 的事件序列是 Start → Delta(完整 JSON) → End →
        // 执行 → ResultStart → ResultTextDelta(完整文本) → ResultEnd(state)。
        // Start/End 帧本身不带参数与结果文本，靠这两张表在 Delta 时攒、终态时取。
        let mut pending_inputs: HashMap<String, String> = HashMap::new();
        let mut pending_outputs: HashMap<String, String> = HashMap::new();
        // 工具名表（Start 记、终态查）：update_plan 的 plan_update 帧要在
        // ResultEnd(Success) 才发——End 时工具还没执行（校验可能失败），提前发
        // 会让前端显示一份工具实际拒绝的清单。
        let mut tool_names: HashMap<String, String> = HashMap::new();
        let mut pending_plan_inputs: HashMap<String, Value> = HashMap::new();
        // delta 微批 buffer：同块连续增量攒到 ~256 字节再发一帧，块切换或
        // 其它事件时先清空——把每 token 一帧 JSON 压成更少的帧流。
        let mut pending_text = String::new();
        let mut pending_thought = String::new();
        // 攒批 deadline（绝对时间点）：首个 delta 到达时设定，flush 后清空。
        // select 每轮重建 sleep_until(同一 Instant)——语义正确；None 时永挂
        // 不参与竞争（studio 的 take() 坑：flush 后必须清干净，残留的过期
        // deadline 会让下一条 delta 立即 flush，退化成逐条发帧）。
        let mut flush_deadline: Option<tokio::time::Instant> = None;
        let mut cancel_rx = session.cancel_tx.subscribe();
        'events: while let Some(event) = tokio::select! {
            biased;
            // `session/cancel`：置终局 Cancelled（循环后的公共收尾把攒住的
            // 增量发完），prompt 响应 stopReason=cancelled，ide-agent 据此
            // 把会话状态归位。watch 保留最新值，通知先到也不丢。
            changed = cancel_rx.changed() => match changed {
                Ok(()) if *cancel_rx.borrow() => {
                    outcome = Some(PromptOutcome::Cancelled);
                    break 'events;
                }
                // 取消信号被重置（新 turn 开始）：继续等事件。
                Ok(()) => continue 'events,
                // 发送端没了（会话销毁）：按事件流关闭处理。
                Err(_) => None,
            },
            // 攒批时间窗口到期：强制 flush（字节阈值未到也发，保证慢速
            // 输出的流式感知）。没有 pending 时永挂，不参与竞争。
            _ = async {
                match flush_deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                if !flush_chunk(conn, session_id, &mut pending_text, false, &mut outcome).await {
                    break 'events;
                }
                if !flush_chunk(conn, session_id, &mut pending_thought, true, &mut outcome).await {
                    break 'events;
                }
                flush_deadline = None;
                continue 'events;
            }
            event = rx.recv() => event,
        } {
            match event.kind {
                AgentEventKind::TextBlockDelta { delta, .. } => {
                    if !pending_thought.is_empty()
                        && !flush_chunk(conn, session_id, &mut pending_thought, true, &mut outcome)
                            .await
                    {
                        break 'events;
                    }
                    pending_text.push_str(&delta);
                    if flush_deadline.is_none() {
                        flush_deadline = Some(
                            tokio::time::Instant::now()
                                + std::time::Duration::from_millis(DELTA_FLUSH_MS),
                        );
                    }
                    if pending_text.len() >= DELTA_FLUSH_BYTES
                        && !flush_chunk(conn, session_id, &mut pending_text, false, &mut outcome)
                            .await
                    {
                        break 'events;
                    }
                    if pending_text.is_empty() && pending_thought.is_empty() {
                        flush_deadline = None;
                    }
                    continue;
                }
                AgentEventKind::ThinkingBlockDelta { delta, .. } => {
                    if !pending_text.is_empty()
                        && !flush_chunk(conn, session_id, &mut pending_text, false, &mut outcome)
                            .await
                    {
                        break 'events;
                    }
                    pending_thought.push_str(&delta);
                    if flush_deadline.is_none() {
                        flush_deadline = Some(
                            tokio::time::Instant::now()
                                + std::time::Duration::from_millis(DELTA_FLUSH_MS),
                        );
                    }
                    if pending_thought.len() >= DELTA_FLUSH_BYTES
                        && !flush_chunk(conn, session_id, &mut pending_thought, true, &mut outcome)
                            .await
                    {
                        break 'events;
                    }
                    if pending_text.is_empty() && pending_thought.is_empty() {
                        flush_deadline = None;
                    }
                    continue;
                }
                _ => {}
            }
            // 非 delta 事件：先把攒住的增量发完，保持时间线顺序。
            if !flush_chunk(conn, session_id, &mut pending_text, false, &mut outcome).await {
                break 'events;
            }
            if !flush_chunk(conn, session_id, &mut pending_thought, true, &mut outcome).await {
                break 'events;
            }
            flush_deadline = None;
            match event.kind {
                AgentEventKind::ToolCallStart {
                    tool_call_id,
                    tool_call_name,
                    ..
                } => {
                    tool_names.insert(tool_call_id.clone(), tool_call_name.clone());
                    conn.notify(
                        "session/update",
                        protocol::tool_call_started(
                            session_id,
                            &tool_call_id,
                            &tool_call_name,
                            protocol::tool_kind(&tool_call_name),
                            json!({}),
                        ),
                    )
                    .await;
                }
                AgentEventKind::ToolCallDelta {
                    tool_call_id,
                    delta,
                    ..
                } => {
                    // 参数分片（当前为一次完整 JSON）：攒到 End 时随 update 补发。
                    pending_inputs.entry(tool_call_id).or_default().push_str(&delta);
                }
                AgentEventKind::ToolCallEnd { tool_call_id, .. } => {
                    // 参数到位：补发 rawInput，前端卡片展开即可见完整参数。
                    if let Some(input) = pending_inputs.remove(&tool_call_id) {
                        let raw = serde_json::from_str::<Value>(&input)
                            .unwrap_or(Value::String(input));
                        // update_plan / plan_write：各留一份入参，ResultEnd(Success)
                        // 时分别转 items / markdown 形态的 plan_update 帧。
                        if matches!(
                            tool_names.get(&tool_call_id).map(String::as_str),
                            Some("update_plan") | Some("plan_write")
                        ) {
                            pending_plan_inputs.insert(tool_call_id.clone(), raw.clone());
                        }
                        conn.notify(
                            "session/update",
                            protocol::tool_call_input(session_id, &tool_call_id, raw),
                        )
                        .await;
                    }
                }
                AgentEventKind::ToolProgress {
                    tool_call_id,
                    content,
                    ..
                } => {
                    let text = content_block_text(&content);
                    conn.notify(
                        "session/update",
                        protocol::tool_call_progress(session_id, &tool_call_id, &text),
                    )
                    .await;
                }
                AgentEventKind::ToolResultTextDelta {
                    tool_call_id,
                    delta,
                    ..
                } => {
                    // 结果文本（当前为一次完整文本）：攒到 End 时随终态发出。
                    pending_outputs.entry(tool_call_id).or_default().push_str(&delta);
                }
                AgentEventKind::ToolResultEnd {
                    tool_call_id,
                    state,
                    ..
                } => {
                    let (status, note) = match state {
                        ToolResultState::Success => ("completed", String::new()),
                        ToolResultState::Error => ("failed", "工具执行失败".to_string()),
                        ToolResultState::Denied => ("failed", "用户拒绝了该操作".to_string()),
                        ToolResultState::Interrupted => ("failed", "执行被用户中断".to_string()),
                        // Running/Suspended 不会出现在终态事件里，兜底按失败上报。
                        ToolResultState::Running | ToolResultState::Suspended => {
                            ("failed", format!("工具处于异常终态: {state:?}"))
                        }
                    };
                    // 结果文本优先用工具真实输出；没有输出时退回状态说明。
                    let output = pending_outputs.remove(&tool_call_id).unwrap_or(note.clone());
                    let output = if output.is_empty() { note } else { output };
                    // update_plan 成功：把入参条目转 plan_update 帧推给前端
                    // （失败/被拒不发——前端清单保持上一次成功状态）。解析失败
                    // 只丢帧不报错：工具侧已校验过，这里兜底不该打断 turn。
                    // plan_write 成功：spec 全文转 markdown 形态帧——卡片实时
                    // 展示实现方案；随后 update_plan 的 items 帧全量替换为
                    // 执行清单（一张卡片贯穿 spec → plan → 归档）。
                    if let Some(raw) = pending_plan_inputs.remove(&tool_call_id) {
                        let name = tool_names.get(&tool_call_id).map(String::as_str);
                        if state == ToolResultState::Success {
                            if name == Some("update_plan")
                                && let Ok(entries) = protocol::parse_plan_entries(&raw)
                            {
                                conn.notify(
                                    "session/update",
                                    protocol::plan_update_frame(session_id, &entries),
                                )
                                .await;
                            }
                            if name == Some("plan_write")
                                && let Some(markdown) = raw.get("content").and_then(Value::as_str)
                            {
                                conn.notify(
                                    "session/update",
                                    protocol::plan_update_markdown_frame(session_id, markdown),
                                )
                                .await;
                            }
                        }
                    }
                    conn.notify(
                        "session/update",
                        protocol::tool_call_finished(session_id, &tool_call_id, status, &output),
                    )
                    .await;
                }
                AgentEventKind::ContextCompactionStart { reply_id } => {
                    // 压缩开始：摘要由模型生成，可能耗时数秒——先给前端
                    // 「压缩中」状态，避免误判为卡死。v1 形态（工具卡片），
                    // compaction_update 是 v2 类型、v1 通知不走 normalizer。
                    conn.notify(
                        "session/update",
                        protocol::compaction_tool_call(session_id, &reply_id),
                    )
                    .await;
                }
                AgentEventKind::ContextCompactionEnd { reply_id, detail } => {
                    // 压缩结束：detail（如「57 条消息合并为 1 条摘要」）作为
                    // 卡片摘要文本；失败降级时不发 End，卡片停在 in_progress
                    // 由后续轮次的新事件覆盖。
                    conn.notify(
                        "session/update",
                        protocol::compaction_tool_result(
                            session_id,
                            &reply_id,
                            "completed",
                            detail.as_deref().unwrap_or(""),
                        ),
                    )
                    .await;
                }
                AgentEventKind::ContextCompactionFailed { reply_id, error } => {
                    // 压缩失败：卡片落定 failed + 真实错误原因。此前失败静默
                    // 降级，卡片永远停在「压缩中」，用户误以为压缩完成，而
                    // 上下文原封未动，下一条消息立刻再次触发自动压缩。
                    conn.notify(
                        "session/update",
                        protocol::compaction_tool_result(session_id, &reply_id, "failed", &error),
                    )
                    .await;
                }
                AgentEventKind::RequireUserConfirm {
                    reply_id,
                    tool_calls,
                } => {
                    // 权限 HITL：逐个工具调用向 client 请求授权。
                    for call in &tool_calls {
                        if let ContentBlock::ToolUse {
                            id, name, input, ..
                        } = call
                        {
                            let response = conn
                                .request(
                                    "session/request_permission",
                                    protocol::request_permission_params(
                                        session_id,
                                        id,
                                        name,
                                        protocol::tool_kind(name),
                                        input.clone(),
                                    ),
                                )
                                .await;
                            let confirmed = match response {
                                Ok(value) => {
                                    option_allows(value.get("outcome").unwrap_or(&Value::Null))
                                }
                                Err((_, message)) => {
                                    tracing::warn!(%message, "acp: 授权请求失败，按拒绝处理");
                                    false
                                }
                            };
                            confirm_results.push(ConfirmResult {
                                confirmed,
                                tool_call: call.clone(),
                                rules: None,
                                reason: None,
                            });
                        }
                    }
                    confirm_reply_id = Some(reply_id);
                    break;
                }
                AgentEventKind::AgentResult { .. } => {
                    // 最终回复已通过 TextBlockDelta 流式推送过，这里只定终局。
                    outcome = Some(PromptOutcome::EndTurn);
                }
                AgentEventKind::Error { message, .. } => {
                    outcome = Some(PromptOutcome::Error(message));
                }
                // 其余事件（AgentStart/ModelCall*/块边界/ToolCallDelta/ToolResultStart/
                // 中断/子代理转发）MVP 不映射——client 侧时间线已够用。
                _ => {}
            }
        }
        // 事件流关闭：把攒住的增量发完再定终局。
        // 收尾 flush：写失败只置取消终局（flush_chunk 内部处理），不再 break。
        let _ = flush_chunk(conn, session_id, &mut pending_text, false, &mut outcome).await;
        let _ = flush_chunk(conn, session_id, &mut pending_thought, true, &mut outcome).await;
        // 取消终局（session/cancel 或写失败断连）：abort 执行 task，真正中断
        // agent——否则旧 turn 继续跑（烧 token、写状态），新 prompt 与它并发。
        if matches!(outcome, Some(PromptOutcome::Cancelled)) {
            exec_task.abort();
        }
        match (outcome, confirm_reply_id) {
            // 事件流自然结束：本轮终局。
            (Some(outcome), _) => return outcome,
            // 事件流在权限挂起后结束（agent ASKING 挂起返回）：回灌确认结果续跑。
            (None, Some(reply_id)) => {
                // 权限往返期间收到取消：不回灌续跑，直接终局（agent 侧停在
                // ASKING，未决工具由 pending recovery 兜底）。
                if *session.cancel_tx.subscribe().borrow() {
                    return PromptOutcome::Cancelled;
                }
                msg = confirm_message(&reply_id, confirm_results);
            }
            // 事件流关闭但既无终局也无权限挂起：视为异常中断。
            (None, None) => {
                return PromptOutcome::Error("agent 事件流在无终局的情况下关闭".into());
            }
        }
    }
}

/// 构造确认答复消息：确认结果放元数据键 `agentscope_confirm_results`
/// （对齐 core `metadata_keys::CONFIRM_RESULTS`，值直接是 `Vec<ConfirmResult>`），
/// 文本为空——agent 侧 `has_confirm_results` 判定后不进对话历史。
fn confirm_message(_reply_id: &str, results: Vec<ConfirmResult>) -> Msg {
    let payload = json!({ "agentscope_confirm_results": results });
    Msg::user("user", String::new()).with_metadata(payload)
}

/// ACP 授权响应的 outcome → 是否放行：
/// `{ "outcome": { "outcome": "selected", "optionId": "allow_once" } }`。
fn option_allows(outcome: &Value) -> bool {
    match outcome.get("outcome").and_then(Value::as_str) {
        Some("selected") => outcome
            .get("optionId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .starts_with("allow"),
        // cancelled / 未知 → 拒绝。
        _ => false,
    }
}

/// 取 content block 的文本（ToolProgress 的内容块）。
fn content_block_text(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text { text } => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::event::AgentEvent;
    use agentscope_core::message::Role;
    use agentscope_core::permission::{PermissionBehavior, PermissionContextState, PermissionRule};
    use agentscope_core::tool::{Tool, Toolkit};
    use agentscope_core::{ChatResponse, Error};
    use serde_json::json;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    /// IDE 节（仅 IDE 工具在场时非空）：项目环境简报在前、常驻核心手册在后；无简报
    /// 时手册仍在；没有 IDE 工具时整节为空，工具名清单不再逐个进提示词。
    #[test]
    fn ide_section_embeds_project_brief() {
        let brief = "\n## 当前项目环境（IDE 检测）\n- [cargo] ox-idea — `cargo build`\n";
        let section = ide_section_text(3, Some(brief));
        assert!(section.contains("当前项目环境"), "brief missing: {section}");
        assert!(section.contains("cargo build"));
        assert!(section.contains("## OXidea 操作指南"), "core manual missing: {section}");
        // 简报在核心手册之前（开局事实优先）
        let brief_pos = section.find("当前项目环境").unwrap();
        let manual_pos = section.find("## OXidea 操作指南").unwrap();
        assert!(brief_pos < manual_pos);

        let plain = ide_section_text(1, None);
        assert!(!plain.contains("当前项目环境"));
        assert!(plain.contains("## OXidea 操作指南"));
        // 没有 IDE 工具：整节为空（降级为纯文件 + shell 时不提 IDE）
        assert!(ide_section_text(0, Some(brief)).is_empty());
    }

    /// 预置响应序列的 Mock 模型（对齐 core 测试的形态）。
    struct MockModel {
        responses: Mutex<Vec<ChatResponse>>,
        /// 每次调用收到的消息文本（验证 steer 注入等输入侧行为）。
        seen: Mutex<Vec<Vec<String>>>,
    }

    impl MockModel {
        fn new(responses: Vec<ChatResponse>) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(responses),
                seen: Mutex::new(Vec::new()),
            })
        }

        /// 第 `n` 次调用（0 起）收到的消息文本列表。
        fn seen_texts(&self, call: usize) -> Vec<String> {
            self.seen
                .lock()
                .unwrap()
                .get(call)
                .cloned()
                .unwrap_or_default()
        }
    }

    #[async_trait::async_trait]
    impl Model for MockModel {
        async fn call(
            &self,
            request: agentscope_core::ChatRequest,
        ) -> Result<ChatResponse, Error> {
            let texts: Vec<String> = request
                .messages
                .iter()
                .filter_map(|m| match m.content.first() {
                    Some(ContentBlock::Text { text }) => Some(text.clone()),
                    _ => None,
                })
                .collect();
            self.seen.lock().unwrap().push(texts);
            self.responses
                .lock()
                .unwrap()
                .pop()
                .ok_or_else(|| Error::Model("no more mock responses".into()))
        }
    }

    /// 测试用 echo 工具。
    struct EchoTool;

    #[async_trait::async_trait]
    impl Tool for EchoTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "原样返回输入"
        }
        fn parameters(&self) -> Value {
            json!({ "type": "object", "properties": { "text": { "type": "string" } } })
        }
        async fn call(&self, input: Value) -> Result<agentscope_core::ToolOutput, Error> {
            Ok(agentscope_core::ToolOutput::ok(format!(
                "echo: {}",
                input.get("text").and_then(Value::as_str).unwrap_or("")
            )))
        }
    }

    /// 构造最小 HarnessAgent：MockModel + 可选工具 + 可选 ask 规则。
    fn build_agent(
        responses: Vec<ChatResponse>,
        with_echo: bool,
        ask_echo: bool,
    ) -> (Arc<HarnessAgent>, Arc<MockModel>) {
        let mut toolkit = Toolkit::new();
        if with_echo {
            toolkit.register(Arc::new(EchoTool));
        }
        let model = MockModel::new(responses);
        let mut builder = HarnessAgentBuilder::new()
            .name("test")
            .sys_prompt("test")
            .model(model.clone())
            .toolkit(toolkit)
            .max_iters(5);
        if ask_echo {
            let state = PermissionContextState {
                ask_rules: std::collections::BTreeMap::from([(
                    "echo".to_string(),
                    vec![PermissionRule {
                        tool_name: "echo".to_string(),
                        rule_content: None,
                        behavior: PermissionBehavior::Ask,
                        source: "test".to_string(),
                    }],
                )]),
                ..Default::default()
            };
            builder = builder.permission_context(state);
        } else {
            // 不测 ask 的用例显式放行（Bypass 模式）：框架默认是 fail-closed 的
            // RequireApprovalAll，不设权限 echo 会卡在等审批。
            builder = builder.permission_context(
                agentscope_core::permission::PermissionContextState::default()
                    .with_mode(agentscope_core::permission::PermissionMode::Bypass),
            );
        }
        let agent = Arc::new(builder.build().expect("build agent"));
        (agent, model)
    }

    /// 模拟 ACP client 端：读 agent 发出的帧；遇到 request_permission
    /// 就回指定 optionId 的响应；收集全部通知供断言。
    /// 同时起读循环消费 server 端入站帧（响应帧 → resolve_pending 配对）。
    /// 返回 (收集的通知帧列表, drive 终局)。
    async fn run_drive_turn(
        agent: Arc<HarnessAgent>,
        text: &str,
        grant_option: Option<&str>,
        cancel_before_grant: bool,
        steer_text: Option<&str>,
    ) -> (Vec<Value>, PromptOutcome) {
        let (client, server) = tokio::io::duplex(256 * 1024);
        let (server_read, server_write) = tokio::io::split(server);
        let conn = Arc::new(RpcConn::new(server_write));
        let (mut client_read, mut client_write) = tokio::io::split(client);

        let (cancel_tx, _cancel_rx) = tokio::sync::watch::channel(false);
        let session = AcpSession {
            agent,
            cwd: PathBuf::from("."),
            busy: std::sync::atomic::AtomicBool::new(false),
            cancel_tx,
            skill_commands: Vec::new(),
            ide_snapshot: None,
            selection: ModelSelection::detached(),
        };

        // 读循环：消费 server 端入站帧（client 回的响应），配对给等待者。
        let reader_conn = Arc::clone(&conn);
        let reader_loop = async move {
            use tokio::io::AsyncBufReadExt;
            let mut reader = tokio::io::BufReader::new(server_read);
            let mut buf = String::new();
            loop {
                buf.clear();
                let n = reader.read_line(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                let frame: Value = match serde_json::from_str(buf.trim()) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if frame.get("id").is_some() && frame.get("method").is_none() {
                    reader_conn
                        .resolve_pending(frame["id"].clone(), frame)
                        .await;
                }
            }
        };
        tokio::spawn(reader_loop);

        let drive = drive_turn(
            &session,
            "sess-1",
            vec![ContentBlock::Text { text: text.to_string() }],
            conn.as_ref(),
        );

        // client 端循环：读帧 → request_permission 时回响应。
        let cancel_tx = session.cancel_tx.clone();
        let steer_agent = session.agent.clone();
        let client_loop = async move {
            let mut reader = tokio::io::BufReader::new(&mut client_read);
            let mut notifications = Vec::new();
            use tokio::io::AsyncBufReadExt;
            loop {
                let mut line = String::new();
                match tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
                    .await
                {
                    Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
                    Ok(Ok(_)) => {}
                }
                let frame: Value = match serde_json::from_str(line.trim()) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if frame.get("method").and_then(Value::as_str) == Some("session/request_permission")
                {
                    // 模拟 serve 主循环转发 cancel 通知：权限答复前置取消信号
                    // （真实链路里通知先于答复帧到达）。
                    if cancel_before_grant {
                        let _ = cancel_tx.send(true);
                    }
                    // 模拟 _oxidea/steer：权限挂起（busy）窗口内插队。走真实
                    // hub.steer() 路径（含引导块包装），消息进 agent 的 steer
                    // 队列，续跑后应出现在下一轮模型输入里。
                    if let Some(steer) = steer_text {
                        let hub = crate::AcpSessionHub::new(Vec::new());
                        hub.sessions.lock().unwrap().insert(
                            "sess-1".to_string(),
                            Arc::new(AcpSession {
                                agent: Arc::clone(&steer_agent),
                                cwd: PathBuf::from("."),
                                busy: std::sync::atomic::AtomicBool::new(true),
                                cancel_tx: cancel_tx.clone(),
                                skill_commands: Vec::new(),
                                ide_snapshot: None,
                                selection: ModelSelection::detached(),
                            }),
                        );
                        hub.steer(&json!({
                            "sessionId": "sess-1",
                            "prompt": [{ "type": "text", "text": steer }]
                        }))
                        .unwrap();
                    }
                    let id = frame["id"].clone();
                    let option_id = grant_option.unwrap_or("reject_once");
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "outcome": { "outcome": "selected", "optionId": option_id } },
                    });
                    client_write
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .unwrap();
                } else if frame.get("method").is_some() {
                    notifications.push(frame);
                }
            }
            notifications
        };

        // 整体 30s 超时兜底：任何挂死都让测试失败而非卡住。
        let (outcome, notifications) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(drive, client_loop)
        })
        .await
        .expect("drive_turn 测试整体超时（疑似挂死）");
        (notifications, outcome)
    }

    fn update_of(frame: &Value) -> &Value {
        &frame["params"]["update"]
    }

    /// update_plan 端到端：模型调用成功 → plan_update 帧（entries 规范化，
    /// priority 缺省 medium）；调用失败（非法 status）→ 不发 plan_update 帧，
    /// 前端清单保持上一次成功状态。
    #[tokio::test]
    async fn update_plan_tool_emits_plan_update_frames() {
        let build = |responses: Vec<ChatResponse>| {
            let mut toolkit = Toolkit::new();
            toolkit.register(Arc::new(EchoTool));
            toolkit.register(Arc::new(agentscope_harness::tools::UpdatePlanTool));
            let model = MockModel::new(responses);
            Arc::new(
                HarnessAgentBuilder::new()
                    .name("test")
                    .sys_prompt("test")
                    .model(model.clone())
                    .toolkit(toolkit)
                    .max_iters(5)
                    // update_plan 非只读：显式放行（Bypass），专注验证计划更新事件。
                    .permission_context(
                        agentscope_core::permission::PermissionContextState::default()
                            .with_mode(agentscope_core::permission::PermissionMode::Bypass),
                    )
                    .build()
                    .expect("build agent"),
            )
        };
        let tool_use = |id: &str, input: Value| ChatResponse {
            content: vec![ContentBlock::ToolUse {
                id: id.into(),
                name: "update_plan".into(),
                input,
                state: None,
                content: None,
            }],
            usage: None,
            finish_reason: None,
        };

        // MockModel.pop() 从尾部弹出：执行顺序 call_ok（成功）→ call_bad（非法）
        // → 文本收尾，故数组倒着放。
        let agent = build(vec![
            ChatResponse::from_text("完成"),
            tool_use(
                "call_bad",
                json!({"entries": [{"content": "x", "status": "done"}]}),
            ),
            tool_use(
                "call_ok",
                json!({"entries": [
                    {"content": "read code", "status": "completed"},
                    {"content": "fix bug", "status": "in_progress"}
                ]}),
            ),
        ]);
        let (notifications, outcome) = run_drive_turn(agent, "更新任务清单", None, false, None).await;
        assert_eq!(outcome, PromptOutcome::EndTurn);
        let updates: Vec<&Value> = notifications.iter().map(update_of).collect();
        let plan_frames: Vec<&Value> = updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "plan_update")
            .copied()
            .collect();
        assert_eq!(plan_frames.len(), 1, "只应有一次成功的 plan_update: {updates:?}");
        let plan = &plan_frames[0]["plan"];
        assert_eq!(plan["type"], "items");
        assert_eq!(plan["planId"], "tasks");
        let entries = plan["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["content"], "read code");
        assert_eq!(entries[0]["status"], "completed");
        assert_eq!(entries[1]["priority"], "medium", "priority 缺省 medium");
        // 失败调用（非法 status）：ToolOutput::error → Error 终态（failed 卡片），
        // 不产生 plan_update——前端清单保持上一次成功状态。
        assert!(
            updates.iter().any(|u| {
                u["sessionUpdate"] == "tool_call_update"
                    && u["toolCallId"] == "call_bad"
                    && u["status"] == "failed"
            }),
            "非法调用应有 failed 终态卡片，实际帧序列: {updates:?}"
        );
    }

    /// plan_write 端到端：写入成功 → markdown 形态 plan_update 帧（spec 全文
    /// 实时上卡片）；feature 参数按需求分目录落盘（spec 模式）。
    #[tokio::test]
    async fn plan_write_emits_markdown_plan_frame() {
        let tmp = std::env::temp_dir().join(format!("oxidea-acp-planwrite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let build = |responses: Vec<ChatResponse>| {
            let manager = Arc::new(agentscope_harness::PlanModeManager::with_dir(
                ".oxidea/agent/specs",
            ));
            let fs = Arc::new(LocalFilesystem::new(
                tmp.clone(),
                LocalFsMode::Sandboxed,
                PathPolicy::empty(),
            )) as Arc<dyn Filesystem>;
            let workspace = Arc::new(WorkspaceManager::with_filesystem(tmp.clone(), fs));
            let mut toolkit = Toolkit::new();
            toolkit.register(Arc::new(
                agentscope_harness::tools::PlanWriteTool::new(manager, workspace),
            ));
            let model = MockModel::new(responses);
            Arc::new(
                HarnessAgentBuilder::new()
                    .name("test")
                    .sys_prompt("test")
                    .model(model.clone())
                    .toolkit(toolkit)
                    .max_iters(5)
                    // plan_write 非只读：显式放行（Bypass），专注验证 plan 文件落盘。
                    .permission_context(
                        agentscope_core::permission::PermissionContextState::default()
                            .with_mode(agentscope_core::permission::PermissionMode::Bypass),
                    )
                    .build()
                    .expect("build agent"),
            )
        };
        let tool_use = |id: &str, input: Value| ChatResponse {
            content: vec![ContentBlock::ToolUse {
                id: id.into(),
                name: "plan_write".into(),
                input,
                state: None,
                content: None,
            }],
            usage: None,
            finish_reason: None,
        };
        let agent = build(vec![
            ChatResponse::from_text("已写入"),
            tool_use("call_ok", json!({"feature": "001-login", "content": "# 登录方案"})),
        ]);
        let (notifications, outcome) = run_drive_turn(agent, "写 spec", None, false, None).await;
        assert_eq!(outcome, PromptOutcome::EndTurn);
        let updates: Vec<&Value> = notifications.iter().map(update_of).collect();
        let frames: Vec<&Value> = updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "plan_update")
            .copied()
            .collect();
        assert_eq!(frames.len(), 1, "plan_write 成功应发一个 plan_update 帧: {updates:?}");
        let plan = &frames[0]["plan"];
        assert_eq!(plan["type"], "markdown");
        assert_eq!(plan["planId"], "tasks");
        assert_eq!(plan["markdown"], "# 登录方案");
        // feature 分目录落盘（spec 模式：每个需求一个目录）
        assert!(
            tmp.join(".oxidea/agent/specs/001-login/spec.md").exists(),
            "feature 目录应落盘"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn plain_text_reply_streams_chunks_and_ends_turn() {
        let (agent, _model) = build_agent(vec![ChatResponse::from_text("你好，世界")], false, false);
        let (notifications, outcome) = run_drive_turn(agent, "打个招呼", None, false, None).await;
        assert_eq!(outcome, PromptOutcome::EndTurn);
        let chunks: Vec<&Value> = notifications.iter().map(update_of).collect();
        let text: String = chunks
            .iter()
            .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
            .map(|u| u["content"]["text"].as_str().unwrap_or(""))
            .collect();
        assert!(text.contains("你好，世界"), "实际通知: {notifications:?}");
    }

    #[tokio::test]
    async fn tool_call_maps_to_started_and_completed() {
        // 注意：MockModel.pop() 从尾部弹出，故先弹的（工具调用）放后面。
        let (agent, _model) = build_agent(
            vec![
                ChatResponse::from_text("工具跑完了"),
                ChatResponse {
                    content: vec![ContentBlock::ToolUse {
                        id: "call_1".into(),
                        name: "echo".into(),
                        input: json!({ "text": "hi" }),
                        state: None,
                        content: None,
                    }],
                    usage: None,
                    finish_reason: None,
                },
            ],
            true,
            false,
        );
        let (notifications, outcome) = run_drive_turn(agent, "echo 一下", None, false, None).await;
        assert_eq!(outcome, PromptOutcome::EndTurn);
        let updates: Vec<&Value> = notifications.iter().map(update_of).collect();
        let started = updates
            .iter()
            .find(|u| u["sessionUpdate"] == "tool_call")
            .expect("缺 tool_call 开始帧");
        assert_eq!(started["toolCallId"], "call_1");
        assert_eq!(started["title"], "echo");
        assert_eq!(started["status"], "in_progress");
        let finished = updates
            .iter()
            .find(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "completed")
            .expect("缺 tool_call 完成帧");
        assert_eq!(finished["toolCallId"], "call_1");
        // 参数补全帧：ToolCallEnd 时 rawInput 已完整（前端卡片展开可见参数）。
        let input_frame = updates
            .iter()
            .find(|u| u["sessionUpdate"] == "tool_call_update" && u.get("rawInput").is_some())
            .expect("缺 rawInput 补全帧");
        assert_eq!(input_frame["rawInput"], json!({ "text": "hi" }));
        // 完成帧携带工具真实输出（不再是空的/纯状态说明）。
        assert!(
            finished["content"].as_array().map(|c| !c.is_empty()).unwrap_or(false),
            "完成帧应携带工具输出: {finished}"
        );
        // content 必须是 v2 包裹形态（外层 type:"content"）：ide-agent 的
        // timeline.merge_tool 只认它，裸 {type:"text"} 会被丢弃、output 永远为空。
        assert_eq!(
            finished["content"][0]["type"], "content",
            "content 须为 v2 包裹形态: {finished}"
        );
        assert_eq!(
            finished["content"][0]["content"]["text"],
            "echo: hi",
            "工具输出文本须在内层 content.text: {finished}"
        );
    }

    #[tokio::test]
    async fn permission_ask_round_trip_grants_and_continues() {
        // pop 从尾部弹出：先弹工具调用，后弹最终回复。
        let (agent, _model) = build_agent(
            vec![
                ChatResponse::from_text("授权后完成"),
                ChatResponse {
                    content: vec![ContentBlock::ToolUse {
                        id: "call_9".into(),
                        name: "echo".into(),
                        input: json!({ "text": "需要授权" }),
                        state: None,
                        content: None,
                    }],
                    usage: None,
                    finish_reason: None,
                },
            ],
            true,
            true, // echo 配 ask 规则 → 触发 RequireUserConfirm
        );
        let (notifications, outcome) = run_drive_turn(agent, "跑 echo", Some("allow_once"), false, None).await;
        assert_eq!(outcome, PromptOutcome::EndTurn, "授权后应续跑到终局");
        let updates: Vec<&Value> = notifications.iter().map(update_of).collect();
        // 工具最终 completed（授权生效）
        assert!(
            updates
                .iter()
                .any(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "completed"),
            "授权后工具应完成: {updates:?}"
        );
        // 最终回复也送达
        assert!(updates
            .iter()
            .any(|u| u["sessionUpdate"] == "agent_message_chunk"));
    }

    #[tokio::test]
    async fn permission_rejection_marks_tool_failed() {
        // pop 从尾部弹出：先弹工具调用，后弹最终回复。
        let (agent, _model) = build_agent(
            vec![
                ChatResponse::from_text("那就算了"),
                ChatResponse {
                    content: vec![ContentBlock::ToolUse {
                        id: "call_9".into(),
                        name: "echo".into(),
                        input: json!({ "text": "需要授权" }),
                        state: None,
                        content: None,
                    }],
                    usage: None,
                    finish_reason: None,
                },
            ],
            true,
            true,
        );
        let (notifications, outcome) = run_drive_turn(agent, "跑 echo", Some("reject_once"), false, None).await;
        assert_eq!(outcome, PromptOutcome::EndTurn);
        let updates: Vec<&Value> = notifications.iter().map(update_of).collect();
        assert!(
            updates
                .iter()
                .any(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "failed"),
            "拒绝后工具应标记失败: {updates:?}"
        );
    }

    #[tokio::test]
    async fn cancel_during_permission_round_trip_ends_turn_cancelled() {
        // pop 从尾部弹出：先弹工具调用，后弹最终回复。
        let (agent, _model) = build_agent(
            vec![
                ChatResponse::from_text("授权后完成"),
                ChatResponse {
                    content: vec![ContentBlock::ToolUse {
                        id: "call_c".into(),
                        name: "echo".into(),
                        input: json!({ "text": "需要授权" }),
                        state: None,
                        content: None,
                    }],
                    usage: None,
                    finish_reason: None,
                },
            ],
            true,
            true,
        );
        // 权限答复前注入取消信号（模拟 session/cancel 通知先到）→ 不回灌
        // 续跑，直接终局 cancelled；第二轮回复不应出现。
        let (notifications, outcome) =
            run_drive_turn(agent, "跑 echo", Some("allow_once"), true, None).await;
        assert_eq!(outcome, PromptOutcome::Cancelled);
        let updates: Vec<&Value> = notifications.iter().map(update_of).collect();
        assert!(
            !updates
                .iter()
                .any(|u| u["sessionUpdate"] == "agent_message_chunk"
                    && u["content"]["text"] == "授权后完成"),
            "取消后不应有第二轮回复: {updates:?}"
        );
    }

    #[tokio::test]
    async fn steer_joins_running_turn_and_reaches_model() {
        // pop 从尾部弹出：先弹工具调用，后弹最终回复。
        let (agent, model) = build_agent(
            vec![
                ChatResponse::from_text("授权后完成"),
                ChatResponse {
                    content: vec![ContentBlock::ToolUse {
                        id: "call_s".into(),
                        name: "echo".into(),
                        input: json!({ "text": "需要授权" }),
                        state: None,
                        content: None,
                    }],
                    usage: None,
                    finish_reason: None,
                },
            ],
            true,
            true,
        );
        // 权限挂起（busy）窗口内插队 → 续跑后消息应出现在下一轮模型输入里。
        let (notifications, outcome) =
            run_drive_turn(agent, "跑 echo", Some("allow_once"), false, Some("插队：改跑两次"))
                .await;
        assert_eq!(outcome, PromptOutcome::EndTurn);
        let second_call = model.seen_texts(1);
        // seen 只抽样每条消息的首个 Text 块：引导块随 steer 消息注入且位于
        // 首块，它的出现即证明 steer 消息到达模型（原文块跟在引导块后，
        // 模型输入是完整消息列表，不受 seen 抽样影响）。
        assert!(
            second_call.iter().any(|t| t.contains("运行中插队")),
            "steer 消息应注入下一轮模型输入（引导块为到达标记）: {second_call:?}"
        );
        let updates: Vec<&Value> = notifications.iter().map(update_of).collect();
        assert!(
            updates
                .iter()
                .any(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "completed"),
            "插队不应影响工具完成: {updates:?}"
        );
    }

    /// session/load 幂等：同进程还活着的会话直接返回，不重建。
    #[tokio::test]
    async fn load_session_reuses_live_session() {
        let hub = crate::AcpSessionHub::new(Vec::new());
        let (agent, _model) = build_agent(vec![], false, false);
        let (cancel_tx, _rx) = tokio::sync::watch::channel(false);
        hub.sessions.lock().unwrap().insert(
            "s1".to_string(),
            Arc::new(AcpSession {
                agent,
                cwd: PathBuf::from("."),
                busy: std::sync::atomic::AtomicBool::new(false),
                cancel_tx,
                skill_commands: Vec::new(),
                ide_snapshot: None,
                selection: ModelSelection::detached(),
            }),
        );
        let params = json!({ "sessionId": "s1", "cwd": "/p", "mcpServers": [] });
        let result = hub.load_session(params).await.unwrap();
        assert_eq!(result["sessionId"], "s1");
    }

    /// session/load 拒绝未知会话（无持久层或 store 里没有）——client 收到
    /// 错误会 fallback session/new。
    #[tokio::test]
    async fn load_session_rejects_unknown_session() {
        let hub = crate::AcpSessionHub::new(Vec::new());
        let params = json!({ "sessionId": "nope", "cwd": ".", "mcpServers": [] });
        assert!(hub.load_session(params).await.is_err());
    }

    /// set_config_option 切换 plan/code：plan 态由用户开启（enter_plan_mode），
    /// 切换幂等；响应 configOptions 的 currentValue 如实反映，agent 侧
    /// is_plan_mode_active 同步。
    #[tokio::test]
    async fn set_config_option_switches_plan_mode() {
        let hub = crate::AcpSessionHub::new(Vec::new());
        let model = MockModel::new(vec![]);
        let agent = Arc::new(
            HarnessAgentBuilder::new()
                .name("test")
                .sys_prompt("test")
                .model(model.clone())
                .max_iters(5)
                .enable_plan_mode()
                .build()
                .expect("build agent"),
        );
        let (cancel_tx, _rx) = tokio::sync::watch::channel(false);
        hub.sessions.lock().unwrap().insert(
            "s1".to_string(),
            Arc::new(AcpSession {
                agent,
                cwd: PathBuf::from("."),
                busy: std::sync::atomic::AtomicBool::new(false),
                cancel_tx,
                skill_commands: Vec::new(),
                ide_snapshot: None,
                selection: ModelSelection::detached(),
            }),
        );
        let (_client, server) = tokio::io::duplex(64 * 1024);
        let (_server_read, server_write) = tokio::io::split(server);
        let conn = RpcConn::new(server_write);

        // 切 plan：响应 currentValue=plan，agent 真实进入 plan 态
        let params = json!({ "sessionId": "s1", "configId": "mode", "value": "plan" });
        let result = hub.set_config_option(params, &conn).await.unwrap();
        assert_eq!(result["configOptions"][0]["currentValue"], "plan");
        assert!(hub.sessions.lock().unwrap()["s1"]
            .agent
            .is_plan_mode_active(None, "s1"));

        // 切回 code：幂等退出
        let params = json!({ "sessionId": "s1", "configId": "mode", "value": "code" });
        let result = hub.set_config_option(params, &conn).await.unwrap();
        assert_eq!(result["configOptions"][0]["currentValue"], "code");
        assert!(!hub.sessions.lock().unwrap()["s1"]
            .agent
            .is_plan_mode_active(None, "s1"));

        // busy（执行中）拒绝切换：plan 标志立即生效，turn 中途切换会让模型
        // 下一步突然被锁写/解锁——等当前回合结束再切。
        hub.sessions.lock().unwrap()["s1"]
            .busy
            .store(true, std::sync::atomic::Ordering::Release);
        let params = json!({ "sessionId": "s1", "configId": "mode", "value": "plan" });
        let error = hub.set_config_option(params, &conn).await.unwrap_err();
        assert!(error.message.contains("执行中"), "busy 拒绝: {}", error.message);
        hub.sessions.lock().unwrap()["s1"]
            .busy
            .store(false, std::sync::atomic::Ordering::Release);

        // 未知配置项 / 未知值 → invalid params
        let params = json!({ "sessionId": "s1", "configId": "model", "value": "m1" });
        assert!(hub.set_config_option(params, &conn).await.is_err());
        let params = json!({ "sessionId": "s1", "configId": "mode", "value": "yolo" });
        assert!(hub.set_config_option(params, &conn).await.is_err());
        let params = json!({ "sessionId": "ghost", "configId": "mode", "value": "plan" });
        assert!(hub.set_config_option(params, &conn).await.is_err());
    }

    /// plan 态随 AgentState 持久化：enter_plan_mode 落盘后，全新装配的 agent
    /// （模拟 IDE 重启）同 sessionId 能读到 plan 态——session/load 的
    /// configOptions 据此如实上报。
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn plan_mode_state_survives_reassembly() {
        use crate::{set_ox_tool_provider, OxHostContext};
        // 有意持锁跨 await：串行化对全局 provider 的切换，防止并行测试互扰
        //（lint 报告点在 await 处，allow 标注在测试函数上）。
        let _guard = crate::OX_PROVIDER_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("ox-acp-plan-{}", std::process::id()));
        let cwd = root.join("proj");
        std::fs::create_dir_all(&cwd).unwrap();
        let memory_root = root.join("memory-anchor");
        set_ox_tool_provider(Arc::new(move |_| OxHostContext {
            tools: Vec::new(),
            memory_root: Some(memory_root.clone()),
            project_brief: None,
            user_memory_root: None,
            ide_snapshot: None,
        }));
        let env = vec![("AGENTSCOPE_MAX_ITERS".to_owned(), "5".to_owned())];

        let model1 = MockModel::new(vec![]);
        let agent1 = assemble_agent(cwd.to_str().unwrap(), model1, None, &env, None).unwrap().0;
        assert!(!agent1.is_plan_mode_active(None, "s-plan"));
        agent1.enter_plan_mode(None, "s-plan").unwrap();
        assert!(agent1.is_plan_mode_active(None, "s-plan"));

        let model2 = MockModel::new(vec![]);
        let agent2 = assemble_agent(cwd.to_str().unwrap(), model2, None, &env, None).unwrap().0;
        assert!(
            agent2.is_plan_mode_active(None, "s-plan"),
            "plan 态应随 AgentState 持久化并在重建后恢复"
        );
        agent2.exit_plan_mode(None, "s-plan").unwrap();
        assert!(!agent2.is_plan_mode_active(None, "s-plan"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 会话持久化端到端：assemble_agent（宿主注入 memory_root）跑一轮后
    /// 历史落盘；全新 agent（模拟 IDE 重启）同 sessionId 再跑一轮，模型
    /// 输入应包含第一轮的问答历史。
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn assemble_agent_persists_and_reloads_history() {
        use crate::{set_ox_tool_provider, OxHostContext};
        // 有意持锁跨 await：串行化对全局 provider 的切换，防止并行测试互扰
        //（lint 报告点在 await 处，allow 标注在测试函数上）。
        let _guard = crate::OX_PROVIDER_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("ox-acp-load-{}", std::process::id()));
        let cwd = root.join("proj");
        std::fs::create_dir_all(&cwd).unwrap();
        let memory_root = root.join("memory-anchor");
        set_ox_tool_provider(Arc::new(move |_| OxHostContext {
            tools: Vec::new(),
            memory_root: Some(memory_root.clone()),
            project_brief: None,
            user_memory_root: None,
            ide_snapshot: None,
        }));
        let env = vec![("AGENTSCOPE_MAX_ITERS".to_owned(), "5".to_owned())];

        let model1 = MockModel::new(vec![ChatResponse::from_text("第一轮回复")]);
        let agent1 = assemble_agent(cwd.to_str().unwrap(), model1.clone(), None, &env, None).unwrap().0;
        let (_n1, outcome1) = run_drive_turn(agent1, "第一轮提问", None, false, None).await;
        assert_eq!(outcome1, PromptOutcome::EndTurn);

        let model2 = MockModel::new(vec![ChatResponse::from_text("第二轮回复")]);
        let agent2 = assemble_agent(cwd.to_str().unwrap(), model2.clone(), None, &env, None).unwrap().0;
        let (_n2, outcome2) = run_drive_turn(agent2, "第二轮提问", None, false, None).await;
        assert_eq!(outcome2, PromptOutcome::EndTurn);
        let seen = model2.seen_texts(0);
        assert!(
            seen.iter().any(|t| t.contains("第一轮提问")),
            "重载后模型输入应含第一轮用户消息: {seen:?}"
        );
        assert!(
            seen.iter().any(|t| t.contains("第一轮回复")),
            "重载后模型输入应含第一轮助手回复: {seen:?}"
        );
    }

    #[test]
    fn steer_rejects_idle_session() {
        let hub = crate::AcpSessionHub::new(Vec::new());
        let (agent, _model) = build_agent(vec![], false, false);
        let (cancel_tx, _rx) = tokio::sync::watch::channel(false);
        hub.sessions.lock().unwrap().insert(
            "s1".to_string(),
            Arc::new(AcpSession {
                agent,
                cwd: PathBuf::from("."),
                busy: std::sync::atomic::AtomicBool::new(false),
                cancel_tx,
                skill_commands: Vec::new(),
                ide_snapshot: None,
                selection: ModelSelection::detached(),
            }),
        );
        let params = json!({
            "sessionId": "s1",
            "prompt": [{ "type": "text", "text": "插队" }],
        });
        // 空闲会话拒绝插队（没有消费者，消息会泄漏在队列里）。
        assert!(hub.steer(&params).is_err());
        // busy 后接受。
        if let Some(session) = hub.sessions.lock().unwrap().get("s1") {
            session
                .busy
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        assert!(hub.steer(&params).is_ok());
    }

    #[test]
    fn steer_rejects_command_prompts_for_queue_fallback() {
        let hub = crate::AcpSessionHub::new(Vec::new());
        let (agent, _model) = build_agent(vec![], false, false);
        let (cancel_tx, _rx) = tokio::sync::watch::channel(false);
        hub.sessions.lock().unwrap().insert(
            "s1".to_string(),
            Arc::new(AcpSession {
                agent,
                cwd: PathBuf::from("."),
                busy: std::sync::atomic::AtomicBool::new(true),
                cancel_tx,
                skill_commands: vec![json!({ "name": "oxidea-usage" })],
                ide_snapshot: None,
                selection: ModelSelection::detached(),
            }),
        );
        let steer = |text: &str| {
            hub.steer(&json!({
                "sessionId": "s1",
                "prompt": [{ "type": "text", "text": text }],
            }))
        };
        // 命令插队被拒（ide-agent 据此退回排队，turn 结束走 prompt 路径执行）。
        assert!(steer("/compact").is_err());
        assert!(steer("/oxidea-usage 帮我调查这个模块").is_err());
        // 普通消息与裸 skill 名（无需求，prompt 路径也原样放行）照常插队。
        assert!(steer("改用另一个方案").is_ok());
        assert!(steer("/oxidea-usage").is_ok());
    }

    #[test]
    fn option_allows_semantics() {
        let selected_allow = json!({ "outcome": "selected", "optionId": "allow_once" });
        let selected_reject = json!({ "outcome": "selected", "optionId": "reject_once" });
        let cancelled = json!({ "outcome": "cancelled" });
        assert!(option_allows(&selected_allow));
        assert!(!option_allows(&selected_reject));
        assert!(!option_allows(&cancelled));
        assert!(!option_allows(&Value::Null));
    }

    #[test]
    fn confirm_message_carries_metadata_without_text() {
        let results = vec![ConfirmResult {
            confirmed: true,
            tool_call: ContentBlock::ToolUse {
                id: "c1".into(),
                name: "echo".into(),
                input: json!({}),
                state: None,
                content: None,
            },
            rules: None,
            reason: None,
        }];
        let msg = confirm_message("reply-1", results);
        assert_eq!(msg.role, Role::User);
        assert!(
            msg.metadata
                .as_ref()
                .and_then(|m| m.get("agentscope_confirm_results"))
                .is_some(),
            "确认结果应在元数据里: {:?}",
            msg.metadata
        );
    }

    #[test]
    fn content_block_text_extracts_text() {
        let block = ContentBlock::Text {
            text: "进度 50%".into(),
        };
        assert_eq!(content_block_text(&block), "进度 50%");
        let other = ContentBlock::ToolUse {
            id: "c".into(),
            name: "n".into(),
            input: json!({ "k": 1 }),
            state: None,
            content: None,
        };
        assert!(
            content_block_text(&other).contains("\"k\":1")
                || content_block_text(&other).contains("\"k\": 1")
        );
    }

    #[test]
    fn max_iters_reads_env_with_sane_fallback() {
        let env = |v: &str| vec![("AGENTSCOPE_MAX_ITERS".to_owned(), v.to_owned())];
        assert_eq!(max_iters_from(&env("200")), 200);
        assert_eq!(max_iters_from(&env(" 50 ")), 50);
        // 非法与无意义值回落缺省；空 env 同。
        assert_eq!(max_iters_from(&env("abc")), 100);
        assert_eq!(max_iters_from(&env("0")), 100);
        assert_eq!(max_iters_from(&env("-5")), 100);
        assert_eq!(max_iters_from(&[]), 100);
        // 大小写不敏感（env 键约定大写，宿主注入路径不保证）。
        assert_eq!(max_iters_from(&[("agentscope_max_iters".to_owned(), "30".to_owned())]), 30);
    }

    #[test]
    fn compaction_reads_env_with_sane_fallback() {
        let env = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
        };
        // 空 env：压缩器缺省，卸载目录仍锚 .oxidea/evicted。
        let defaults = compaction_config_from(&[], "C:/proj");
        assert_eq!(defaults.trigger_messages, 200);
        assert_eq!(defaults.trigger_tokens, 0);
        assert_eq!(defaults.reserved, 20_000);
        assert!(
            defaults
                .evict_large_results
                .as_ref()
                .and_then(|c| c.dir.as_deref())
                .is_some_and(|d| d.ends_with("evicted"))
        );
        // 三项都可配，键大小写不敏感、值容忍空白。
        let tuned = compaction_config_from(
            &env(&[
                ("AGENTSCOPE_COMPACT_TRIGGER_MESSAGES", "600"),
                ("agentscope_compact_trigger_tokens", " 500000 "),
                ("AGENTSCOPE_COMPACT_RESERVED", "64000"),
            ]),
            "C:/proj",
        );
        assert_eq!((tuned.trigger_messages, tuned.trigger_tokens, tuned.reserved), (600, 500_000, 64_000));
        // 0 条数阈值 = 关闭条数触发；非法值与 0 reserved 回落缺省。
        let off = compaction_config_from(
            &env(&[
                ("AGENTSCOPE_COMPACT_TRIGGER_MESSAGES", "0"),
                ("AGENTSCOPE_COMPACT_TRIGGER_TOKENS", "abc"),
                ("AGENTSCOPE_COMPACT_RESERVED", "0"),
            ]),
            "C:/proj",
        );
        assert_eq!((off.trigger_messages, off.trigger_tokens, off.reserved), (0, 0, 20_000));
    }

    #[test]
    fn memory_flush_trigger_reads_env_with_sane_fallback() {
        let env = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
        };
        // 缺省 / 空 / 0 / 非法值 → Always（框架缺省：每次调用后都 flush）。
        for raw in ["", "0", "abc", "-5"] {
            assert_eq!(
                memory_flush_trigger_from(&env(&[("AGENTSCOPE_MEMORY_FLUSH_EVERY", raw)])),
                FlushTrigger::Always,
                "raw={raw:?} 应回落 Always"
            );
        }
        assert_eq!(memory_flush_trigger_from(&[]), FlushTrigger::Always);
        // 正整数秒 → Throttled；键大小写不敏感、值容忍空白；never → Never。
        assert_eq!(
            memory_flush_trigger_from(&env(&[("agentscope_memory_flush_every", " 300 ")])),
            FlushTrigger::Throttled(Duration::from_secs(300))
        );
        assert_eq!(
            memory_flush_trigger_from(&env(&[("AGENTSCOPE_MEMORY_FLUSH_EVERY", "Never")])),
            FlushTrigger::Never
        );
    }

    #[test]
    fn compact_command_matches_bare_slash_only() {
        let text = |s: &str| vec![ContentBlock::Text { text: s.into() }];
        assert!(is_compact_command(&text("/compact")));
        // 前后空白容忍（composer 回车带空格）。
        assert!(is_compact_command(&text(" /compact ")));
        // 其他文本不是命令——原样进模型。
        assert!(!is_compact_command(&text("/compact 压缩一下")));
        assert!(!is_compact_command(&text("请帮我 /compact")));
        assert!(!is_compact_command(&text("")));
        // 带图片的 prompt 仍是命令：敲了 /compact 就是想压缩，图片块被忽略
        // （压缩的是已有上下文，当前 prompt 不进模型）。
        let with_image = vec![
            ContentBlock::Text { text: "/compact".into() },
            ContentBlock::Image {
                source: agentscope_core::message::Source::Base64 {
                    media_type: "image/png".into(),
                    data: "aGk=".into(),
                },
                min_pixels: None,
                max_pixels: None,
            },
        ];
        assert!(is_compact_command(&with_image));
    }

    // AgentEvent 构造引用（防 import 漂移）。
    #[allow(dead_code)]
    fn event_type_is_stable(event: &AgentEvent) -> &str {
        &event.id
    }

    // ---------- Skill 生态接线 ----------

    /// 项目级 + 用户级技能根的扫描：项目级优先、同名去重、用户级补充。
    #[test]
    fn collect_skill_summaries_scans_project_and_user() {
        let root = std::env::temp_dir().join(format!("ox-acp-skills-{}", std::process::id()));
        let proj = root.join("proj");
        let home = root.join("home");
        for base in [&proj, &home] {
            std::fs::create_dir_all(base.join(".claude").join("skills")).unwrap();
        }
        for d in [
            proj.join(".claude").join("skills").join("demo"),
            home.join(".claude").join("skills").join("demo"),
            home.join(".claude").join("skills").join("lint"),
        ] {
            std::fs::create_dir_all(&d).unwrap();
        }
        std::fs::write(
            proj.join(".claude").join("skills").join("demo").join("SKILL.md"),
            "---\nname: demo\ndescription: Project demo skill\n---\n# Demo\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".claude").join("skills").join("demo").join("SKILL.md"),
            "---\nname: demo\ndescription: User demo skill\n---\n# Demo\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".claude").join("skills").join("lint").join("SKILL.md"),
            "---\nname: lint\ndescription: Lint the code\n---\n# Lint\n",
        )
        .unwrap();
        let got = agentscope_harness::skill::collect_skill_summaries(&proj, Some(&home));
        assert_eq!(
            got,
            vec![
                ("demo".to_owned(), "Project demo skill".to_owned()),
                ("lint".to_owned(), "Lint the code".to_owned()),
            ],
            "项目级在前且同名优先，用户级补充"
        );
        // 无技能根 → 空清单。
        let empty = agentscope_harness::skill::collect_skill_summaries(&root.join("nope"), Some(&root.join("nohome")));
        assert!(empty.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 端到端：assemble_agent 注册 skill 工具 + sys_prompt 注入 L1 清单 +
    /// load_skill 真实执行（模型 tool_call → 工具结果回灌）。
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn assemble_agent_wires_skills_end_to_end() {
        use crate::{set_ox_tool_provider, OxHostContext};
        // 有意持锁跨 await：串行化对全局 provider 的切换，防止并行测试互扰
        //（lint 报告点在 await 处，allow 标注在测试函数上）。
        let _guard = crate::OX_PROVIDER_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("ox-acp-skill-e2e-{}", std::process::id()));
        let cwd = root.join("proj");
        std::fs::create_dir_all(cwd.join(".claude").join("skills").join("demo")).unwrap();
        std::fs::write(
            cwd.join(".claude").join("skills").join("demo").join("SKILL.md"),
            "---\nname: demo\ndescription: Demo skill for e2e\n---\n# Demo Body\nStep one.\n",
        )
        .unwrap();
        set_ox_tool_provider(Arc::new(move |_| OxHostContext {
            tools: Vec::new(),
            memory_root: None,
            project_brief: None,
            user_memory_root: None,
            ide_snapshot: None,
        }));
        let env = vec![("AGENTSCOPE_MAX_ITERS".to_owned(), "5".to_owned())];

        let tool_use = ChatResponse {
            content: vec![ContentBlock::ToolUse {
                id: "call_load".into(),
                name: "load_skill".into(),
                input: json!({ "skill": "demo" }),
                state: None,
                content: None,
            }],
            usage: None,
            finish_reason: None,
        };
        let model = MockModel::new(vec![ChatResponse::from_text("完成"), tool_use]);
        let agent = assemble_agent(cwd.to_str().unwrap(), model.clone(), None, &env, None).unwrap().0;
        let (notifications, outcome) =
            run_drive_turn(agent, "用 demo skill", None, false, None).await;
        assert_eq!(outcome, PromptOutcome::EndTurn);

        // 第一轮输入：sys_prompt 含 L1 清单（skill 不超过 30 个全列 name: description，超过阈值只列名字）。
        let first = model.seen_texts(0).join("\n");
        assert!(
            first.lines().any(|l| l == "  - demo" || l == "  - demo: Demo skill for e2e"),
            "sys_prompt 应含 skill 清单里的 demo: {first}"
        );
        // 内置 skill 单独分组并标注适用模式（分模式加载）。
        assert!(
            first.contains("spec-workflow [plan 模式]"),
            "sys_prompt 应含内置 skill 分组: {first}"
        );
        // 工具与能力：Shell / Skill 即能力 / MCP 各讲一段；本用例宿主没注入 IDE
        // 工具，提示词就不提 IDE 语义工具（有才按数量点名）。
        assert!(
            first.contains("## 工具与能力")
                && first.contains("**Skill 即能力**")
                && first.contains("**MCP**：宿主接入的外部服务"),
            "sys_prompt 应含工具与能力: {first}"
        );
        assert!(
            !first.contains("**IDE 语义工具**"),
            "无 IDE 工具时不应提 IDE 语义工具: {first}"
        );
        // load_skill 真实执行：完成帧携带 SKILL.md 正文（工具结果回灌走
        // ToolResult 块，不进 MockModel 的 seen 文本，故从事件帧断言）。
        let updates: Vec<&Value> = notifications.iter().map(update_of).collect();
        let finished = updates
            .iter()
            .find(|u| {
                u["sessionUpdate"] == "tool_call_update"
                    && u["toolCallId"] == "call_load"
                    && u["status"] == "completed"
            })
            .expect("load_skill 应完成");
        let out_text = serde_json::to_string(&finished["content"]).unwrap();
        assert!(
            out_text.contains("Demo Body") && out_text.contains("Step one."),
            "load_skill 输出应含 SKILL.md 正文: {out_text}"
        );
        // 模型确实被第二次调用（工具结果入历史后继续推理）。
        assert!(!model.seen_texts(1).is_empty(), "模型应被第二次调用");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 路A：常驻核心手册——IDE 工具在场时正文注入 sys_prompt（含场景手册索引），
    /// 但不进 L1 skill 清单（不作按需加载的 skill，也不进 / 面板）；场景手册
    /// 是 load_skill 可加载的宿主内置 skill，同样不进 L1 清单。
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn oxidea_usage_is_core_manual_not_catalog_skill() {
        use crate::{OxHostContext, set_ox_tool_provider};
        let _guard = crate::OX_PROVIDER_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("ox-acp-core-manual-{}", std::process::id()));
        let cwd = root.join("proj");
        std::fs::create_dir_all(&cwd).unwrap();
        set_ox_tool_provider(Arc::new(move |_| OxHostContext {
            tools: vec![Arc::new(EchoTool)],
            memory_root: None,
            project_brief: None,
            user_memory_root: None,
            ide_snapshot: None,
        }));
        let env = vec![("AGENTSCOPE_MAX_ITERS".to_owned(), "5".to_owned())];
        let model = MockModel::new(vec![ChatResponse::from_text("完成")]);
        let agent = assemble_agent(cwd.to_str().unwrap(), model.clone(), None, &env, None).unwrap().0;
        let (_notifications, outcome) = run_drive_turn(agent, "你好", None, false, None).await;
        assert_eq!(outcome, PromptOutcome::EndTurn);
        let first = model.seen_texts(0).join("\n");
        // 核心手册正文已注入（标题 + 正文场景标记）。
        assert!(first.contains("核心操作手册"), "sys_prompt 应注入核心手册标题: {first}");
        assert!(first.contains("一、调查"), "sys_prompt 应含手册正文: {first}");
        // IDE 工具按实际数量点名（这里宿主注入了 1 个工具）。
        assert!(
            first.contains("**IDE 语义工具**（1 个）"),
            "sys_prompt 应按数量点名 IDE 工具: {first}"
        );
        assert!(
            first.contains("`oxidea-run-debug`") && first.contains("`oxidea-java-launch`"),
            "sys_prompt 应含场景手册索引: {first}"
        );
        // 但不作 L1 清单条目（清单格式 name: description）——常驻核心与场景手册都不进。
        assert!(!first.contains("oxidea-usage: OXidea IDE 操作指南"), "oxidea-usage 不应进 skill 清单: {first}");
        assert!(!first.contains("oxidea-git: OXidea IDE Git 手册"), "场景手册不应进 skill 清单: {first}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 多供应商：新会话缺省取首个主力 profile；Composer 按 id 切换；辅助 profile
    /// （auxiliary）不能当主力；旧单组 env 折算为 `default`；什么都没配给出可操作的报错。
    #[test]
    fn build_session_model_follows_profiles() {
        let env = vec![(
            "AGENTSCOPE_MODEL_PROFILES".to_owned(),
            r#"[
                {"id":"glm","model":"glm-5.3","supportsImages":false,"auxModel":"vl",
                 "reasoning":{"effortParam":"reasoning_effort","supportedEfforts":["low","high"]}},
                {"id":"vl","provider":"dashscope","model":"qwen-vl-plus","auxiliary":true,"supportsToolCall":false}
            ]"#
            .to_owned(),
        )];
        let profiles = crate::profile::profiles_from_env(&env).unwrap();
        // 辅助 profile 不驱动 agent：supportsToolCall=false 照样能当辅助模型，不影响会话创建。
        let (profile, built) = build_session_model(&profiles, None, &env).unwrap();
        assert_eq!(profile.id, "glm", "缺省取首个主力 profile");
        assert!(!profile.supports_images());
        assert_eq!(
            crate::profile::current_effort(&built.reasoning).map(|e| e.effort),
            Some("low".into()),
            "档位句柄初始为 profile 的缺省档"
        );
        let err = build_session_model(&profiles, Some("vl"), &env).err().expect("应失败");
        assert!(err.contains("辅助模型"), "{err}");
        let err = build_session_model(&profiles, Some("ghost"), &env).err().expect("应失败");
        assert!(err.contains("未知模型 profile"), "{err}");

        let legacy = vec![("AGENTSCOPE_MODEL".to_owned(), "qwen3-coder-plus".to_owned())];
        let profiles = crate::profile::profiles_from_env(&legacy).unwrap();
        let (profile, _) = build_session_model(&profiles, None, &legacy).unwrap();
        assert_eq!(profile.id, "default");
        assert_eq!(profile.provider_name(), "dashscope", "旧配置 provider 缺省 dashscope");
        let err = build_session_model(&[], None, &[]).err().expect("应失败");
        assert!(err.contains("尚未配置模型"), "{err}");
    }
}
