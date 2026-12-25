//! ACP（Agent Client Protocol）server 适配器：把 agentscope agent 以 ACP v1
//! 协议暴露给 ACP client（OXidea / Zed 等）。
//!
//! 分层：
//! - [`rpc`]：行分帧 JSON-RPC 连接（读分发 / 写串行 / 出站请求 id 配对）；
//! - [`protocol`]：ACP v1 帧构造与入参解析（宽松解析，必要字段校验）；
//! - [`session`]：ACP 会话 ↔ agentscope agent 的桥（事件流映射 + 权限 HITL 映射）。
//!
//! 协议面（v1 子集）：
//! - client → agent：`initialize`、`session/new`、`session/load`、`session/prompt`、`session/cancel`；
//! - agent → client：通知 `session/update`（agent_message_chunk / agent_thought_chunk /
//!   tool_call / tool_call_update），请求 `session/request_permission`。
//!
//! `session/load` 已声明（`loadSession: true`）：按 sessionId 经 Legacy state
//! store 重建 agent 恢复模型上下文（ide-agent 侧 timeline 自有持久化，历史
//! update 帧无需重放）；同进程活会话幂等返回，持久层没有的会话报错让 client
//! fallback `session/new`。

pub mod datasource;
pub mod oxidea_skill;
pub mod profile;
pub mod protocol;
pub mod rpc;
pub mod session;
mod sys_prompt;

use agentscope_core::Tool;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, RwLock};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};

use crate::rpc::RpcConn;
use crate::session::{AcpSessionHub, PromptOutcome};

/// 单个 ACP 连接的服务循环：读入站消息 → 分发到会话/协议处理 → 写响应。
/// 泛型 IO 便于测试与进程内宿主用内存 duplex 替代 stdio。
/// 每轮 IDE 现场快照提供者：prompt 时查询当前聚焦文件/选区/诊断，返回一段
/// 注入用户消息首部的现场描述；无聚焦编辑器时返回 None。回调须 Send+Sync
/// （在 agent 异步运行时跨线程查询宿主状态）。
pub type IdeSnapshot = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// IDE 宿主按任务工作目录提供的上下文：语义工具 + 记忆锚点。
pub struct OxHostContext {
    /// IDE 语义工具（搜索/符号/补丁/构建/VCS 等），注册进 agent 的 Toolkit。
    pub tools: Vec<Arc<dyn Tool>>,
    /// 记忆工作区锚点（`<项目根>/.oxidea/agent`，与 memory_save 工具同根，跨
    /// worktree 共享项目记忆）；`None` 时该会话不接记忆管线。
    pub memory_root: Option<std::path::PathBuf>,
    /// 全局记忆锚点（用户级 `~/.oxidea/agent`，跨项目共享）：注入 USER.md +
    /// 全局 MEMORY.md，memory_save 的 `scope: "global"` 写到这里。未命中项目
    /// 的会话也应提供（跨项目常识随处可用）；`None` 时该会话不接全局层。
    pub user_memory_root: Option<std::path::PathBuf>,
    /// 项目环境简报（宿主预计算：语言/构建系统/可跑配置清单），拼进系统提示词——
    /// agent 开局即知「这是什么项目、有哪些牌可打」，不必拿目录树瞎摸。
    /// `None` 时该节省略（独立 stdio 进程或未命中项目）。
    pub project_brief: Option<String>,
    /// 每轮 IDE 现场快照（当前聚焦文件/选区/诊断），prompt 时现查注入用户消息
    /// 首部——agent 开局即知用户在看什么，不必先调 get_current_file。
    /// `None` 时不注入（独立 stdio 进程或未命中项目）。
    pub ide_snapshot: Option<IdeSnapshot>,
}

/// IDE 语义工具与记忆锚点的提供者：按任务工作目录返回上下文。
/// 宿主（IDE）在启动时通过 [`set_ox_tool_provider`] 注册一次；进程内会话
/// 装配 agent 时按 cwd 取用（worktree 目录会命中其所属项目）。
pub type OxToolProvider = Arc<dyn Fn(&Path) -> OxHostContext + Send + Sync>;

static OX_TOOLS: RwLock<Option<OxToolProvider>> = RwLock::new(None);

/// 宿主启动时注册 IDE 语义工具的来源。重复注册以最后一次为准——生产只注册
/// 一次（行为等同单例）；测试并行各自注册，可覆盖避免 OnceLock「第一次赢」
/// 导致的跨测试串味（历史写进别人的 memory_anchor）。
pub fn set_ox_tool_provider(provider: OxToolProvider) {
    *OX_TOOLS.write().unwrap() = Some(provider);
}

/// 测试串行化守卫：provider 相关测试各自注册不同的 memory_anchor，必须
/// 串行执行（set → assemble → 断言全程持锁），否则并行互相覆盖 provider，
/// 历史会写进别人的目录导致重载断言偶现失败。
pub static OX_PROVIDER_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 全局记忆锚兜底（独立 stdio 进程无宿主时）：USERPROFILE/HOME 下的
/// `~/.oxidea/agent`（std-only，不引 dirs 依赖）。生产路径由 ide-host 注入。
fn fallback_user_memory_root() -> Option<std::path::PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|home| std::path::PathBuf::from(home).join(".oxidea").join("agent"))
}

/// 装配 agent 时取用：未注册或调用失败都返回空上下文，agent 优雅降级为文件 + shell 工具。
///
/// 记忆锚点兜底：宿主未注册 provider（独立 stdio 进程）或 provider 未命中项目时，
/// 自推导 `<cwd>/.oxidea/agent`——与 IDE 宿主注入的锚点同路径。记忆/黑板/会话
/// 持久化是 agent 的标准能力，不随宿主接线方式降级：丢了它们，agent 无状态
/// （重启即失忆）、无沉淀（黑板报/记忆工具消失、提示词记忆段为空）。
pub(crate) fn ox_context_for(cwd: &Path) -> OxHostContext {
    let fallback_root = cwd.join(".oxidea").join("agent");
    OX_TOOLS
        .read()
        .unwrap()
        .as_ref()
        .map(|provider| {
            let mut ctx = provider(cwd);
            if ctx.memory_root.is_none() {
                ctx.memory_root = Some(fallback_root.clone());
            }
            ctx
        })
        .unwrap_or(OxHostContext {
            tools: Vec::new(),
            memory_root: Some(fallback_root),
            user_memory_root: fallback_user_memory_root(),
            project_brief: None,
            ide_snapshot: None,
        })
}

/// `env` 是模型配置（`AGENTSCOPE_*`），独立进程模式传进程环境，进程内模式由宿主注入。
pub async fn serve<R, W>(reader: R, writer: W, env: Vec<(String, String)>) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let conn = Arc::new(RpcConn::new(writer));
    let hub = Arc::new(AcpSessionHub::new(env));
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(error) => {
                // 无法解析的行：无法取 id，只能记日志丢弃（JSON-RPC 无 id 错误帧意义有限）。
                tracing::warn!(%error, "acp: 丢弃无法解析的入站行");
                continue;
            }
        };
        let id = msg.get("id").cloned().filter(|v| !v.is_null());
        let method = msg.get("method").and_then(Value::as_str).map(str::to_owned);
        match (method, id) {
            // 入站请求 → 分发
            (Some(method), Some(id)) => {
                let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
                if method == "session/prompt" {
                    // spawn：一个 turn 可能跑很久，主循环必须继续读帧——
                    // session/cancel 通知与 _oxidea/steer 请求都在 turn 期间
                    // 到达，阻塞读帧它们就永远进不来（stop 失效的根因）。
                    // 同会话防重入由 hub.prompt 的 busy 标志兜住。
                    let hub = hub.clone();
                    let conn = conn.clone();
                    tokio::spawn(async move {
                        match handle_request(&hub, &conn, "session/prompt", params).await {
                            Ok(result) => conn.respond(id, result).await,
                            Err(error) => {
                                conn.respond_error(id, error.code, &error.message).await
                            }
                        }
                    });
                } else {
                    match handle_request(&hub, &conn, &method, params).await {
                        Ok(result) => {
                            conn.respond(id, result.clone()).await;
                            // v1 agent 的命令声明：session/new|load 响应里的
                            // availableCommands 随后以通知重发——ide-agent 对
                            // v1 agent 的 setup 响应不走 on_setup（那是 v2
                            // 路径），命令只能靠 available_commands_update
                            // 通知到达（见 protocol::available_commands_update）。
                            if matches!(method.as_str(), "session/new" | "session/load") {
                                if let Some(commands) =
                                    result.get("availableCommands").filter(|c| c.is_array())
                                {
                                    let session = result
                                        .get("sessionId")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_owned();
                                    conn.notify(
                                        "session/update",
                                        protocol::available_commands_update(
                                            &session,
                                            commands.as_array().unwrap(),
                                        ),
                                    )
                                    .await;
                                }
                            }
                        }
                        Err(error) => conn.respond_error(id, error.code, &error.message).await,
                    }
                }
            }
            // 通知（无 id）：`session/cancel` 置取消信号，drive_turn 的 select
            // 竞争感知后以 cancelled 终局；其余记录后忽略。
            (Some(method), None) => {
                if method == "session/cancel" {
                    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
                    hub.cancel(&params);
                } else {
                    tracing::debug!(%method, "acp: 收到通知（当前协议面不处理）");
                }
            }
            // 出站请求的响应（有 id 无 method）→ 配对回等待者
            (None, Some(id)) => conn.resolve_pending(id, msg).await,
            (None, None) => tracing::warn!("acp: 丢弃既无 method 也无 id 的帧"),
        }
    }
    Ok(())
}

/// 入站请求处理结果错误：JSON-RPC error code + message。
#[derive(Debug)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(-32602, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(-32603, message)
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(-32601, format!("method not found: {method}"))
    }
}

/// 分发一个入站 ACP 请求。`conn` 以 `Arc` 传入：`session/prompt` 要把连接交给
/// 跨 turn 存活的子智能体事件转发任务（`RpcConn` 持写端锁，不可 Clone）。
async fn handle_request<W>(
    hub: &AcpSessionHub,
    conn: &Arc<RpcConn<W>>,
    method: &str,
    params: Value,
) -> Result<Value, RpcError>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    match method {
        "initialize" => Ok(protocol::initialize_result()),
        "authenticate" => {
            // 模型凭证来自环境变量，无需 ACP 认证握手；authMethods 为空时
            // client 本不该调用，回空对象兜底。
            Ok(json!({}))
        }
        "session/new" => hub.create_session(params).await,
        "session/prompt" => hub.prompt(params, conn).await,
        // 运行中插队（ide-agent 的 ⌘↵ / steer 能力）：消息进 agent 的 steer
        // 队列，ReAct 下一步开始前注入。
        "_oxidea/steer" => hub.steer(&params),
        "session/load" => hub.load_session(params).await,
        // 用户切换 Code/Plan 模式（Composer 模式下拉）：plan 态由用户手动开启，
        // agent 不自行进入；切换幂等，响应带更新后的 configOptions。
        "session/set_config_option" => hub.set_config_option(params, conn.as_ref()).await,
        other => Err(RpcError::method_not_found(other)),
    }
}

/// prompt 的终局转 ACP 响应：正常结束给 stopReason，失败转 JSON-RPC error。
pub fn prompt_response(outcome: PromptOutcome) -> Result<Value, RpcError> {
    match outcome {
        PromptOutcome::EndTurn => Ok(json!({ "stopReason": "end_turn" })),
        PromptOutcome::Refusal => Ok(json!({ "stopReason": "refusal" })),
        PromptOutcome::Cancelled => Ok(json!({ "stopReason": "cancelled" })),
        PromptOutcome::Error(message) => Err(RpcError::internal(message)),
    }
}
