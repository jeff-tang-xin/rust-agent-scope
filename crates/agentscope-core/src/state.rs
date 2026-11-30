//! 会话状态与状态存储（对应 Java `io.agentscope.core.state`，19 个类）。
//!
//! 三块内容：
//! 1. **状态数据结构**：会话的单一真相 [`AgentState`]，内含对话缓冲、滚动摘要、reply 标识、
//!    以及四组子上下文（权限 / 工具 / 任务 / 计划模式）；
//! 2. **存储契约**：[`AgentStateStore`]——按 `(userId, sessionId) → key → 值` 存取，
//!    附带列表存取与可选乐观并发（CAS）；
//! 3. **存储实现**：[`InMemoryAgentStateStore`]（进程内）与 [`JsonFileAgentStateStore`]
//!    （每 key 一个 JSON 文件，跨进程可恢复）。
//!
//! ## 形态映射（Java → Rust）
//!
//! | Java | Rust |
//! |------|------|
//! | `interface State {}` 标记接口 | [`State`] trait（要求 serde 可序列化），blanket impl |
//! | `Class<T> type` 运行时反序列化 | 泛型 `T: State` + serde 编译期生成 |
//! | `VersionedState<T>` record | [`VersionedState<T>`] 结构体 |
//! | `synchronized` + `revision` 乐观锁 | 修订号字段 + [`StateError::ConcurrentModification`] |
//!
//! ## 与 Java 的已知差异
//!
//! - Java 的 `JsonFileAgentStateStore` 对列表做**增量追加**（每批元素按其哈希落到独立文件，
//!   见 `ListHashUtil`）；Rust 版整表重写 + 原子 rename，语义等价、写入放大更明显。
//! - Java 的 `LegacyStateLoader`（旧版快照迁移）未复刻：本项目尚无历史数据格式需要迁移。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::message::Msg;
use crate::permission::PermissionContextState;

// 模块布局：本文件保留状态契约与各上下文状态（`State`、`AgentState`、`ToolContextState`、
// `AgentStateStore` 等）；任务族在 `state/task.rs`，两个内置实现在 `state/store.rs`。
// 子模块通过 `use super::*` 共享上面的导入；对外路径不变。
mod store;
mod task;

pub use store::{InMemoryAgentStateStore, JsonFileAgentStateStore};
pub use task::{
    EvidenceBinding, Task, TaskAuthority, TaskContextState, TaskDecision, TaskRequirement,
    TaskRequirementKind, TaskRequirementStatus, TaskScope, TaskState, TaskVerification,
    VerificationOutcome,
};

/// 可持久化的状态值。
///
/// 对应 Java 的空标记接口 `State`；Rust 里把「可序列化」这一隐含前提写进 trait bound，
/// 于是存储层不再需要 `Class<T>` 做运行时类型判断（Java 的 `type.cast` 校验在 Rust 中
/// 由 serde 反序列化失败直接报错）。
pub trait State: Serialize + DeserializeOwned + Send + Sync + 'static {}

impl<T> State for T where T: Serialize + DeserializeOwned + Send + Sync + 'static {}

/// 不支持版本化的后端（或 CAS 冲突时）返回的哨兵版本号。
pub const UNVERSIONED: i64 = -1;

/// 带存储版本的状态读取结果（对应 Java `VersionedState`）。
#[derive(Debug, Clone, PartialEq)]
pub struct VersionedState<T> {
    /// 键不存在时为 `None`。
    pub value: Option<T>,
    /// 存储版本；键不存在时为 `0`，非版本化后端为 [`UNVERSIONED`]。
    pub version: i64,
}

impl<T> VersionedState<T> {
    /// 构造一个「不存在」的结果。
    pub fn absent(version: i64) -> Self {
        Self {
            value: None,
            version,
        }
    }

    /// 是否存在值。
    pub fn is_present(&self) -> bool {
        self.value.is_some()
    }
}

/// 冲突处理策略（对应 Java `ConflictPolicy`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConflictPolicy {
    /// 直接覆盖（last-writer-wins）。
    #[default]
    Overwrite,
    /// 版本不匹配时报错。
    Fail,
    /// 列表追加合并。
    AppendMerge,
}

/// 会话概要（对应 Java `SessionInfo`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub session_id: String,
    /// 该会话持久化数据的总字节数。
    pub size: u64,
    /// 最近修改时间（Unix 毫秒）。
    pub last_modified: i64,
    /// 已持久化的状态条目数。
    pub component_count: usize,
}

/// 状态层错误。
#[derive(Debug)]
pub enum StateError {
    /// 修订号不匹配（对应 Java `ConcurrentSessionModificationException`）。
    ConcurrentModification(String),
    /// sessionId 为空。
    InvalidSessionId,
    /// 序列化 / 反序列化失败。
    Serde(String),
    /// 底层 IO 失败。
    Io(String),
    /// 参数非法。
    Invalid(String),
}

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StateError::ConcurrentModification(msg) => write!(f, "concurrent modification: {msg}"),
            StateError::InvalidSessionId => write!(f, "sessionId must not be blank"),
            StateError::Serde(msg) => write!(f, "state serde error: {msg}"),
            StateError::Io(msg) => write!(f, "state io error: {msg}"),
            StateError::Invalid(msg) => write!(f, "invalid state: {msg}"),
        }
    }
}

impl std::error::Error for StateError {}

impl From<serde_json::Error> for StateError {
    fn from(e: serde_json::Error) -> Self {
        StateError::Serde(e.to_string())
    }
}

/// 状态层统一 `Result`。
pub type StateResult<T> = Result<T, StateError>;

/// 生成 32 位十六进制标识（对应 Java `UUID.randomUUID().toString().replace("-","")`）。
fn new_hex_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// 校验文本字段（对应 Java `TaskRequirement.requireText`）。
fn require_text(value: &str, label: &str, max_len: usize) -> StateResult<()> {
    if value.trim().is_empty() || value.chars().count() > max_len {
        return Err(StateError::Invalid(format!(
            "{label} must be nonblank and at most {max_len} characters"
        )));
    }
    Ok(())
}

// ---------- 工具上下文（对应 Java ToolContextState） ----------

/// 文件读缓存条目（对应 Java `ReadCacheEntry`）。
///
/// `bytes` 是「千字节近似值」（对文件中各行的 UTF-8 字节数求和后除以 1000），
/// 沿用 Java 的口径，便于与 Java 版持久化数据互换。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadCacheEntry {
    pub lines: Vec<String>,
    #[serde(rename = "updated_at")]
    pub updated_at: f64,
    pub bytes: f64,
    #[serde(rename = "file_path")]
    pub file_path: String,
}

/// 已派生 subagent 的可序列化登记项（对应 Java `ToolContextState.SpawnEntry`）。
///
/// 目的是会话恢复或跨副本路由后 `agent_send` 能懒重建活的 Agent 实例。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnEntry {
    pub key: String,
    #[serde(rename = "agent_id")]
    pub agent_id: String,
    #[serde(rename = "session_id")]
    pub session_id: String,
    pub label: String,
    pub depth: i32,
}

/// 工具上下文（对应 Java `ToolContextState`）。
///
/// 只有配置字段参与序列化：`activated_groups`（会话级工具激活集）与 `spawn_registry`；
/// 文件读缓存是运行态，反序列化后为空。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolContextState {
    #[serde(default = "default_max_cache_files", rename = "max_cache_files")]
    max_cache_files: usize,
    #[serde(default = "default_max_cache_bytes", rename = "max_cache_bytes")]
    max_cache_bytes: f64,
    #[serde(default, rename = "activated_groups")]
    activated_groups: Vec<String>,
    #[serde(default, rename = "spawn_registry")]
    spawn_registry: std::collections::BTreeMap<String, SpawnEntry>,
    /// 运行态 LRU（旧 → 新），不序列化。
    #[serde(skip)]
    read_file_cache: Vec<ReadCacheEntry>,
}

fn default_max_cache_files() -> usize {
    100
}

fn default_max_cache_bytes() -> f64 {
    25_000.0
}

impl Default for ToolContextState {
    fn default() -> Self {
        Self {
            max_cache_files: default_max_cache_files(),
            max_cache_bytes: default_max_cache_bytes(),
            activated_groups: Vec::new(),
            spawn_registry: std::collections::BTreeMap::new(),
            read_file_cache: Vec::new(),
        }
    }
}

impl ToolContextState {
    /// 指定缓存上限构造（对应 Java builder 校验：文件数 > 1，字节 > 10000）。
    pub fn with_limits(
        max_cache_files: usize,
        max_cache_bytes: f64,
    ) -> StateResult<Self> {
        if max_cache_files <= 1 {
            return Err(StateError::Invalid("maxCacheFiles must be > 1".into()));
        }
        if max_cache_bytes <= 10_000.0 {
            return Err(StateError::Invalid("maxCacheBytes must be > 10000".into()));
        }
        Ok(Self {
            max_cache_files,
            max_cache_bytes,
            ..Default::default()
        })
    }

    pub fn max_cache_files(&self) -> usize {
        self.max_cache_files
    }

    pub fn max_cache_bytes(&self) -> f64 {
        self.max_cache_bytes
    }

    /// 缓存内容快照（旧 → 新）。
    pub fn read_file_cache(&self) -> &[ReadCacheEntry] {
        &self.read_file_cache
    }

    /// 会话级激活工具组。
    pub fn activated_groups(&self) -> &[String] {
        &self.activated_groups
    }

    /// 整体替换激活组（保持顺序、去重、忽略空值）。
    pub fn set_activated_groups(&mut self, groups: Option<&[String]>) {
        self.activated_groups.clear();
        self.add_activated_groups(groups);
    }

    /// 追加激活组（原子读改写：并发调用不会互相覆盖）。
    pub fn add_activated_groups(&mut self, groups: Option<&[String]>) {
        let Some(groups) = groups else { return };
        for group in groups {
            if !group.is_empty() && !self.activated_groups.contains(group) {
                self.activated_groups.push(group.clone());
            }
        }
    }

    /// 移除激活组。
    pub fn remove_activated_groups(&mut self, groups: Option<&[String]>) {
        let Some(groups) = groups else { return };
        self.activated_groups.retain(|group| !groups.contains(group));
    }

    /// 单次读改写：先移除 `to_remove` 再加入 `to_add`。
    ///
    /// Java 这样做是为了让「重置装备」与「增量激活」并发时不会互相吞掉对方的写。
    pub fn replace_activated_groups(&mut self, to_remove: Option<&[String]>, to_add: Option<&[String]>) {
        if let Some(to_remove) = to_remove {
            self.activated_groups.retain(|group| !to_remove.contains(group));
        }
        self.add_activated_groups(to_add);
    }

    /// subagent 登记表快照。
    pub fn spawn_registry(&self) -> &std::collections::BTreeMap<String, SpawnEntry> {
        &self.spawn_registry
    }

    /// 登记一个派生的 subagent。
    pub fn put_spawn_entry(&mut self, entry: SpawnEntry) {
        if !entry.key.is_empty() {
            self.spawn_registry.insert(entry.key.clone(), entry);
        }
    }

    /// 移除登记项。
    pub fn remove_spawn_entry(&mut self, key: &str) {
        self.spawn_registry.remove(key);
    }

    /// 查询文件读缓存；文件 mtime 变化或文件已消失则淘汰并返回 `None`。
    pub fn get_cache(&mut self, file_path: &str) -> Option<ReadCacheEntry> {
        let index = self
            .read_file_cache
            .iter()
            .position(|entry| entry.file_path == file_path)?;
        match current_mtime(file_path) {
            Some(current) if current == self.read_file_cache[index].updated_at => {
                Some(self.read_file_cache[index].clone())
            }
            _ => {
                self.read_file_cache.remove(index);
                None
            }
        }
    }

    /// 插入文件读缓存，按文件数与总字节双上限淘汰最旧条目。
    ///
    /// 文件 mtime 不可读时静默跳过（对应 Java `cacheFile`）。
    pub fn cache_file(&mut self, file_path: &str, lines: Vec<String>) {
        let Some(updated_at) = current_mtime(file_path) else {
            return;
        };
        let new_bytes = approximate_kilobytes(&lines);
        self.read_file_cache
            .retain(|entry| entry.file_path != file_path);
        while self.read_file_cache.len() >= self.max_cache_files {
            self.read_file_cache.remove(0);
        }
        let mut current_bytes: f64 = self.read_file_cache.iter().map(|e| e.bytes).sum();
        while !self.read_file_cache.is_empty()
            && current_bytes + new_bytes > self.max_cache_bytes
        {
            current_bytes -= self.read_file_cache.remove(0).bytes;
        }
        self.read_file_cache.push(ReadCacheEntry {
            lines,
            updated_at,
            bytes: new_bytes,
            file_path: file_path.to_string(),
        });
    }

    /// 序列化（对应 Java `toJson`）。
    pub fn to_json(&self) -> StateResult<String> {
        serde_json::to_string_pretty(self).map_err(Into::into)
    }
}

/// 文件最后修改时间（对齐 Java：`FileTime.toMillis() / 1000.0`）；不可读时返回 `None`。
fn current_mtime(file_path: &str) -> Option<f64> {
    let metadata = std::fs::metadata(file_path).ok()?;
    let modified = metadata.modified().ok()?;
    let since_epoch = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(since_epoch.as_millis() as f64 / 1000.0)
}

/// 千字节近似值（对齐 Java `approximateKilobytes`：UTF-8 字节和 / 1000）。
fn approximate_kilobytes(lines: &[String]) -> f64 {
    let bytes: usize = lines.iter().map(|line| line.len()).sum();
    bytes as f64 / 1000.0
}

// ---------- 计划模式（对应 Java PlanModeContextState） ----------

/// 计划模式状态（对应 Java `PlanModeContextState`）。
///
/// 计划模式是「先设计、不改动」的只读阶段：`plan_active` 为真时
/// `PlanModeMiddleware` 拒绝所有写操作类工具调用。它必须随 [`AgentState`] 持久化，
/// 因为 agent 是可恢复、可跨节点接管的。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PlanModeContextState {
    #[serde(default, rename = "plan_active")]
    pub plan_active: bool,
    /// 工作区相对路径的计划文件。
    #[serde(default, rename = "current_plan_file", skip_serializing_if = "Option::is_none")]
    pub current_plan_file: Option<String>,
}

// ---------- 会话总状态（对应 Java AgentState） ----------

/// 一个会话的单一真相（对应 Java `AgentState`）。
///
/// 承载：对话缓冲 `context`、滚动摘要 `summary`、当前回复标识 `reply_id`、
/// 迭代计数 `cur_iter`、中断标记 `shutdown_interrupted`，以及四组子上下文。
///
/// Java 用 builder 保证「字段缺省即填默认值」；Rust 用 [`Default`] + `serde` 的
/// `#[serde(default)]` 达到同样效果：旧版本 JSON 缺字段也能读。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentState {
    #[serde(default = "new_hex_id", rename = "session_id")]
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "user_id")]
    pub user_id: Option<String>,
    /// 滚动摘要（长对话压缩后替代被裁掉的历史）。
    #[serde(default)]
    pub summary: String,
    /// 对话缓冲（全部消息，含工具调用与结果）。
    #[serde(default)]
    pub context: Vec<Msg>,
    #[serde(default = "new_hex_id", rename = "reply_id")]
    pub reply_id: String,
    #[serde(default, rename = "cur_iter")]
    pub cur_iter: i32,
    #[serde(default, rename = "shutdown_interrupted")]
    pub shutdown_interrupted: bool,
    #[serde(default, rename = "permission_context")]
    pub permission_context: PermissionContextState,
    #[serde(default, rename = "tool_context")]
    pub tool_context: ToolContextState,
    #[serde(default, rename = "tasks_context")]
    pub tasks_context: TaskContextState,
    #[serde(default, rename = "plan_mode_context")]
    pub plan_mode_context: PlanModeContextState,
}

impl AgentState {
    /// 新建会话状态（自动生成 session_id 与 reply_id）。
    pub fn new() -> Self {
        Self {
            session_id: new_hex_id(),
            user_id: None,
            summary: String::new(),
            context: Vec::new(),
            reply_id: new_hex_id(),
            cur_iter: 0,
            shutdown_interrupted: false,
            permission_context: PermissionContextState::default(),
            tool_context: ToolContextState::default(),
            tasks_context: TaskContextState::default(),
            plan_mode_context: PlanModeContextState::default(),
        }
    }

    /// 指定会话标识新建（对应 Java builder 的 `sessionId`）。
    pub fn with_session_id(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            ..Self::new()
        }
    }

    /// 绑定用户标识（`None` = 匿名会话）。
    pub fn with_user_id(mut self, user_id: Option<String>) -> Self {
        self.user_id = user_id;
        self
    }

    /// 追加一条消息到对话缓冲。
    pub fn push_context(&mut self, msg: Msg) {
        self.context.push(msg);
    }

    /// 换一个新的回复标识（每次 agent 调用开始时刷新）。
    pub fn rotate_reply_id(&mut self) {
        self.reply_id = new_hex_id();
    }

    /// 序列化（对应 Java `toJson`，pretty 输出）。
    pub fn to_json(&self) -> StateResult<String> {
        serde_json::to_string_pretty(self).map_err(Into::into)
    }

    /// 反序列化（对应 Java `fromJsonString`）。
    pub fn from_json_str(json: &str) -> StateResult<Self> {
        serde_json::from_str(json).map_err(Into::into)
    }
}

impl Default for AgentState {
    fn default() -> Self {
        Self::new()
    }
}

// ---------- 存储契约（对应 Java AgentStateStore） ----------

/// 匿名用户桶名：`userId` 为空时归到此桶，避免与真的叫 `""` 的用户冲突。
pub const ANON_USER: &str = "__anon__";

/// 状态存储（对应 Java `AgentStateStore`）。
///
/// 寻址单位是 `(userId, sessionId) → key → 值`。`userId` 为 `None` 表示匿名调用者
/// （CLI、测试），所有匿名会话共享一个命名空间；`sessionId` 必须非空。
/// 实现方决定如何把二元组落成物理键（文件路径 / Redis 前缀 / SQL 列），
/// **调用方不要自己拼接**。
///
/// ## 为什么方法收 `serde_json::Value` 而不是泛型
///
/// Java 接口靠 `Class<T>` 在运行时反序列化，是反射；Rust 里若把 `T: State` 写进方法签名，
/// trait 就带泛型方法、失去 object safety，无法 `Arc<dyn AgentStateStore>` 运行时换后端。
/// 所以底层收 `Value`（object-safe），类型安全的便利方法放进
/// [`AgentStateStoreExt`]——编译期由 serde 完成，不碰 `Any`/downcast。
pub trait AgentStateStore: Send + Sync {
    /// 写入单个状态值（整体替换）。
    fn save_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
        value: Value,
    ) -> StateResult<()>;

    /// 写入列表状态值（调用方**总是**传完整列表，存储策略由实现决定）。
    fn save_list_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
        values: Vec<Value>,
    ) -> StateResult<()>;

    /// 读取单个状态值。
    fn get_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
    ) -> StateResult<Option<Value>>;

    /// 读取列表状态值（不存在时返回空列表）。
    fn get_list_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
    ) -> StateResult<Vec<Value>>;

    /// 是否支持乐观并发（CAS）。默认 `false`：`save_if_version_raw` 退化为无条件写。
    fn supports_versioning(&self) -> bool {
        false
    }

    /// 带版本的读取。默认实现把 `get_raw` 包一层并报 [`UNVERSIONED`]。
    fn get_versioned_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
    ) -> StateResult<VersionedState<Value>> {
        Ok(VersionedState {
            value: self.get_raw(user_id, session_id, key)?,
            version: UNVERSIONED,
        })
    }

    /// 比较并交换写入。
    ///
    /// - `expected == 0`：不存在才创建（键存在但版本仍为 0 时 CAS 视为满足，写入版本 1）；
    /// - `expected == UNVERSIONED`：无条件覆盖（等同 `save_raw`）；
    /// - 其余：仅当存储版本等于 `expected` 时写入。
    ///
    /// 成功返回新版本；冲突返回 [`UNVERSIONED`] 且不写入。
    fn save_if_version_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
        value: Value,
        expected_version: i64,
    ) -> StateResult<i64> {
        let _ = expected_version;
        self.save_raw(user_id, session_id, key, value)?;
        Ok(UNVERSIONED)
    }

    /// 会话是否存在（有任何持久化状态）。
    fn exists(&self, user_id: Option<&str>, session_id: &str) -> StateResult<bool>;

    /// 删除整个会话。
    fn delete_session(&self, user_id: Option<&str>, session_id: &str) -> StateResult<()>;

    /// 删除会话内的单个键。默认空实现（不支持按键删除的后端不必覆写）。
    fn delete_key(
        &self,
        _user_id: Option<&str>,
        _session_id: &str,
        _key: &str,
    ) -> StateResult<()> {
        Ok(())
    }

    /// 列出某用户命名空间下的会话标识（`None` 列匿名会话）。
    fn list_session_ids(&self, user_id: Option<&str>) -> StateResult<Vec<String>>;

    /// 释放资源。默认空实现。
    fn close(&self) {}
}

/// 类型安全便利方法（对应 Java 接口里 `Class<T> type` 的那部分能力）。
///
/// 对任意 [`AgentStateStore`] 自动可用，方法名与 Java 接口保持一致。
pub trait AgentStateStoreExt: AgentStateStore {
    /// 写入单个状态值。
    fn save<T: State>(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
        value: &T,
    ) -> StateResult<()> {
        let raw = serde_json::to_value(value)?;
        self.save_raw(user_id, session_id, key, raw)
    }

    /// 写入列表状态值。
    fn save_list<T: State>(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
        values: &[T],
    ) -> StateResult<()> {
        let raw = values
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?;
        self.save_list_raw(user_id, session_id, key, raw)
    }

    /// 读取单个状态值（类型不匹配即报 serde 错误）。
    fn get<T: State>(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
    ) -> StateResult<Option<T>> {
        match self.get_raw(user_id, session_id, key)? {
            Some(value) => Ok(Some(serde_json::from_value(value)?)),
            None => Ok(None),
        }
    }

    /// 读取列表状态值。
    fn get_list<T: State>(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
    ) -> StateResult<Vec<T>> {
        self.get_list_raw(user_id, session_id, key)?
            .into_iter()
            .map(|value| serde_json::from_value(value).map_err(Into::into))
            .collect()
    }

    /// 带版本的读取。
    fn get_versioned<T: State>(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
    ) -> StateResult<VersionedState<T>> {
        let raw = self.get_versioned_raw(user_id, session_id, key)?;
        let value = match raw.value {
            Some(value) => Some(serde_json::from_value(value)?),
            None => None,
        };
        Ok(VersionedState {
            value,
            version: raw.version,
        })
    }

    /// 比较并交换写入。
    fn save_if_version<T: State>(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
        value: &T,
        expected_version: i64,
    ) -> StateResult<i64> {
        let raw = serde_json::to_value(value)?;
        self.save_if_version_raw(user_id, session_id, key, raw, expected_version)
    }
}

impl<S: AgentStateStore + ?Sized> AgentStateStoreExt for S {}

/// 校验并规范化会话标识。
fn require_session_id(session_id: &str) -> StateResult<&str> {
    if session_id.trim().is_empty() {
        return Err(StateError::InvalidSessionId);
    }
    Ok(session_id)
}

/// 规范化用户命名空间（`None`/空白 → 匿名桶）。
fn normalize_user(user_id: Option<&str>) -> String {
    match user_id {
        Some(user) if !user.trim().is_empty() => user.to_string(),
        _ => ANON_USER.to_string(),
    }
}

#[cfg(test)]
mod tests;
