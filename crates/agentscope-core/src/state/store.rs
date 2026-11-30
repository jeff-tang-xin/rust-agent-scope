//! `AgentStateStore` 的两个内置实现：内存版与 JSON 文件版（含路径段编解码、原子写）。

use super::*;
/// 内存存储（对应 Java `InMemoryAgentStateStore`）。
///
/// 适合单进程、无需跨重启持久化的场景；进程退出即丢失，内存随会话数增长。
#[derive(Default)]
pub struct InMemoryAgentStateStore {
    /// users → (sessionId → SessionData)
    users: RwLock<HashMap<String, HashMap<String, SessionData>>>,
}

#[derive(Default, Clone)]
struct SessionData {
    singles: HashMap<String, VersionedValue>,
    lists: HashMap<String, Vec<Value>>,
}

#[derive(Clone)]
struct VersionedValue {
    value: Value,
    version: i64,
}

impl InMemoryAgentStateStore {
    /// 新建空存储。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前存活的 `(userId, sessionId)` 槽位总数。
    pub fn session_count(&self) -> usize {
        self.users
            .read()
            .unwrap()
            .values()
            .map(HashMap::len)
            .sum()
    }

    /// 清空全部数据（测试用）。
    pub fn clear_all(&self) {
        self.users.write().unwrap().clear();
    }
}

impl AgentStateStore for InMemoryAgentStateStore {
    fn save_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
        value: Value,
    ) -> StateResult<()> {
        let session = require_session_id(session_id)?.to_string();
        let user = normalize_user(user_id);
        let mut guard = self.users.write().unwrap();
        let slot = guard
            .entry(user)
            .or_default()
            .entry(session)
            .or_default();
        let next = match slot.singles.get(key) {
            Some(prev) => prev.version + 1,
            None => 1,
        };
        slot.singles
            .insert(key.to_string(), VersionedValue { value, version: next });
        Ok(())
    }

    fn save_list_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
        values: Vec<Value>,
    ) -> StateResult<()> {
        let session = require_session_id(session_id)?.to_string();
        let user = normalize_user(user_id);
        let mut guard = self.users.write().unwrap();
        guard
            .entry(user)
            .or_default()
            .entry(session)
            .or_default()
            .lists
            .insert(key.to_string(), values);
        Ok(())
    }

    fn get_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
    ) -> StateResult<Option<Value>> {
        let session = require_session_id(session_id)?.to_string();
        let user = normalize_user(user_id);
        let guard = self.users.read().unwrap();
        Ok(guard
            .get(&user)
            .and_then(|bucket| bucket.get(&session))
            .and_then(|slot| slot.singles.get(key))
            .map(|entry| entry.value.clone()))
    }

    fn get_list_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
    ) -> StateResult<Vec<Value>> {
        let session = require_session_id(session_id)?.to_string();
        let user = normalize_user(user_id);
        let guard = self.users.read().unwrap();
        Ok(guard
            .get(&user)
            .and_then(|bucket| bucket.get(&session))
            .and_then(|slot| slot.lists.get(key))
            .cloned()
            .unwrap_or_default())
    }

    fn supports_versioning(&self) -> bool {
        true
    }

    fn get_versioned_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
    ) -> StateResult<VersionedState<Value>> {
        let session = require_session_id(session_id)?.to_string();
        let user = normalize_user(user_id);
        let guard = self.users.read().unwrap();
        let entry = guard
            .get(&user)
            .and_then(|bucket| bucket.get(&session))
            .and_then(|slot| slot.singles.get(key));
        Ok(match entry {
            Some(entry) => VersionedState {
                value: Some(entry.value.clone()),
                version: entry.version,
            },
            None => VersionedState::absent(0),
        })
    }

    fn save_if_version_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
        value: Value,
        expected_version: i64,
    ) -> StateResult<i64> {
        let session = require_session_id(session_id)?.to_string();
        let user = normalize_user(user_id);
        let mut guard = self.users.write().unwrap();
        let slot = guard
            .entry(user)
            .or_default()
            .entry(session)
            .or_default();
        // 读版本与写入在同一把写锁内完成，避免和并发写者交错。
        let current = slot
            .singles
            .get(key)
            .map(|entry| entry.version)
            .unwrap_or(0);
        if expected_version == UNVERSIONED {
            let next = current + 1;
            slot.singles
                .insert(key.to_string(), VersionedValue { value, version: next });
            return Ok(next);
        }
        if current != expected_version {
            return Ok(UNVERSIONED);
        }
        let next = expected_version + 1;
        slot.singles
            .insert(key.to_string(), VersionedValue { value, version: next });
        Ok(next)
    }

    fn exists(&self, user_id: Option<&str>, session_id: &str) -> StateResult<bool> {
        let session = require_session_id(session_id)?.to_string();
        let user = normalize_user(user_id);
        let guard = self.users.read().unwrap();
        Ok(guard
            .get(&user)
            .map(|bucket| bucket.contains_key(&session))
            .unwrap_or(false))
    }

    fn delete_session(&self, user_id: Option<&str>, session_id: &str) -> StateResult<()> {
        let session = require_session_id(session_id)?.to_string();
        let user = normalize_user(user_id);
        let mut guard = self.users.write().unwrap();
        if let Some(bucket) = guard.get_mut(&user) {
            bucket.remove(&session);
        }
        Ok(())
    }

    fn delete_key(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
    ) -> StateResult<()> {
        let session = require_session_id(session_id)?.to_string();
        let user = normalize_user(user_id);
        let mut guard = self.users.write().unwrap();
        if let Some(slot) = guard
            .get_mut(&user)
            .and_then(|bucket| bucket.get_mut(&session))
        {
            slot.singles.remove(key);
            slot.lists.remove(key);
        }
        Ok(())
    }

    fn list_session_ids(&self, user_id: Option<&str>) -> StateResult<Vec<String>> {
        let user = normalize_user(user_id);
        let guard = self.users.read().unwrap();
        let mut ids: Vec<String> = guard
            .get(&user)
            .map(|bucket| bucket.keys().cloned().collect())
            .unwrap_or_default();
        ids.sort();
        Ok(ids)
    }
}

// ---------- 文件存储（对应 Java JsonFileAgentStateStore） ----------

/// 基于文件系统的状态存储（对应 Java `JsonFileAgentStateStore`）。
///
/// 布局 `<root>/<user>/<session>/`：
/// - 单值键：`<key>.json`（pretty JSON）
/// - 列表键：`<key>.jsonl`（每行一条 JSON）
///
/// 目录名走 `safe_segment`：只允许 `[A-Za-z0-9_.-]`，其余字符用 `~` 前缀 + URL-safe
/// Base64（无 padding）编码，读取时反向解码。正常命名的用户/会话目录与 Java 版布局一致。
///
/// ## 与 Java 的差异
///
/// - **列表写入**：Java 用 `.hash` 文件判断能否增量追加；Rust 版读回既有行、判断「新列表以旧列表
///   为前缀」后决定追加还是整表重写，省掉一个旁路文件，语义等价。
/// - **版本化**：Java 版不覆写 `supportsVersioning()`（即不支持 CAS），Rust 版保持一致。
/// - 写入走 `临时文件 + rename`，避免半截文件。
pub struct JsonFileAgentStateStore {
    root: PathBuf,
}

impl JsonFileAgentStateStore {
    /// 以默认根目录 `~/.agentscope/state` 构造（对应 Java 无参构造）。
    pub fn with_default_root() -> StateResult<Self> {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .map_err(|_| StateError::Io("cannot resolve home directory".into()))?;
        Self::new(Path::new(&home).join(".agentscope").join("state"))
    }

    /// 以指定根目录构造（自动创建目录）。
    pub fn new(root: impl Into<PathBuf>) -> StateResult<Self> {
        let root = root.into();
        std::fs::create_dir_all(&root)
            .map_err(|e| StateError::Io(format!("failed to create root {root:?}: {e}")))?;
        Ok(Self { root })
    }

    /// 根目录。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 会话目录。
    fn session_dir(&self, user_id: Option<&str>, session_id: &str) -> StateResult<PathBuf> {
        let session = require_session_id(session_id)?;
        Ok(self
            .root
            .join(safe_segment(&normalize_user(user_id)))
            .join(safe_segment(session)))
    }

    fn state_path(&self, user_id: Option<&str>, session_id: &str, key: &str) -> StateResult<PathBuf> {
        Ok(self.session_dir(user_id, session_id)?.join(format!("{key}.json")))
    }

    fn list_path(&self, user_id: Option<&str>, session_id: &str, key: &str) -> StateResult<PathBuf> {
        Ok(self.session_dir(user_id, session_id)?.join(format!("{key}.jsonl")))
    }
}

impl AgentStateStore for JsonFileAgentStateStore {
    fn save_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
        value: Value,
    ) -> StateResult<()> {
        let path = self.state_path(user_id, session_id, key)?;
        let json = serde_json::to_string_pretty(&value)?;
        atomic_write(&path, &json)
    }

    fn save_list_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
        values: Vec<Value>,
    ) -> StateResult<()> {
        let path = self.list_path(user_id, session_id, key)?;
        let existing = read_jsonl(&path)?;
        let can_append = values.len() >= existing.len()
            && values[..existing.len()]
                .iter()
                .zip(existing.iter())
                .all(|(new, old)| new == old);
        if can_append && !existing.is_empty() {
            if values.len() == existing.len() {
                return Ok(()); // 无变化，跳过写入
            }
            let mut appended = std::fs::read_to_string(&path)
                .map_err(|e| StateError::Io(format!("failed to read {path:?}: {e}")))?;
            if !appended.ends_with('\n') && !appended.is_empty() {
                appended.push('\n');
            }
            for value in &values[existing.len()..] {
                appended.push_str(&serde_json::to_string(value)?);
                appended.push('\n');
            }
            return atomic_write(&path, &appended);
        }
        let mut content = String::new();
        for value in &values {
            content.push_str(&serde_json::to_string(value)?);
            content.push('\n');
        }
        atomic_write(&path, &content)
    }

    fn get_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
    ) -> StateResult<Option<Value>> {
        let path = self.state_path(user_id, session_id, key)?;
        if !path.exists() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| StateError::Io(format!("failed to read {path:?}: {e}")))?;
        Ok(Some(serde_json::from_str(&text)?))
    }

    fn get_list_raw(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
    ) -> StateResult<Vec<Value>> {
        read_jsonl(&self.list_path(user_id, session_id, key)?)
    }

    fn exists(&self, user_id: Option<&str>, session_id: &str) -> StateResult<bool> {
        Ok(self.session_dir(user_id, session_id)?.is_dir())
    }

    fn delete_session(&self, user_id: Option<&str>, session_id: &str) -> StateResult<()> {
        let dir = self.session_dir(user_id, session_id)?;
        if dir.exists() {
            std::fs::remove_dir_all(&dir)
                .map_err(|e| StateError::Io(format!("failed to delete {dir:?}: {e}")))?;
        }
        Ok(())
    }

    fn delete_key(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        key: &str,
    ) -> StateResult<()> {
        for path in [
            self.state_path(user_id, session_id, key)?,
            self.list_path(user_id, session_id, key)?,
        ] {
            if path.exists() {
                std::fs::remove_file(&path)
                    .map_err(|e| StateError::Io(format!("failed to delete {path:?}: {e}")))?;
            }
        }
        Ok(())
    }

    fn list_session_ids(&self, user_id: Option<&str>) -> StateResult<Vec<String>> {
        let dir = self.root.join(safe_segment(&normalize_user(user_id)));
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        for entry in std::fs::read_dir(&dir)
            .map_err(|e| StateError::Io(format!("failed to list {dir:?}: {e}")))?
        {
            let entry = entry.map_err(|e| StateError::Io(e.to_string()))?;
            if entry.path().is_dir() {
                if let Some(name) = entry.file_name().to_str() {
                    ids.push(decode_segment(name));
                }
            }
        }
        ids.sort();
        Ok(ids)
    }

    fn close(&self) {}
}

/// 目录/文件名安全化（对应 Java `safeSegment`）。
///
/// 与 Java 的差异：Java 直接输出 Base64URL 结果，而 Base64URL 的字符集本身就是
/// 「安全字符」，于是 `decodeSegment` 无法把它与普通名字区分开（原样返回，不还原）。
/// Rust 版给编码结果加 `~` 前缀（`~` 不属于安全字符集），使编解码可逆。
fn safe_segment(value: &str) -> String {
    if is_safe_segment(value) {
        return value.to_string();
    }
    format!("~{}", base64_url_no_pad(value.as_bytes()))
}

/// 反解 [`safe_segment`]（对应 Java `decodeSegment`）。
pub(super) fn decode_segment(segment: &str) -> String {
    match segment.strip_prefix('~') {
        Some(encoded) => base64_url_decode(encoded).unwrap_or_else(|| segment.to_string()),
        None => segment.to_string(),
    }
}

fn is_safe_segment(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// URL-safe Base64（无 padding）编码。
fn base64_url_no_pad(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// URL-safe Base64 解码。
fn base64_url_decode(text: &str) -> Option<String> {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

/// 原子写：先写 `.tmp` 再 rename 覆盖。
fn atomic_write(path: &Path, content: &str) -> StateResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| StateError::Io(format!("failed to create {parent:?}: {e}")))?;
    }
    let tmp = path.with_extension(format!(
        "{}tmp",
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| format!("{ext}."))
            .unwrap_or_default()
    ));
    std::fs::write(&tmp, content)
        .map_err(|e| StateError::Io(format!("failed to write {tmp:?}: {e}")))?;
    std::fs::rename(&tmp, path)
        .map_err(|e| StateError::Io(format!("failed to rename {tmp:?}: {e}")))
}

/// 读取 jsonl 文件（不存在返回空；空行跳过）。
fn read_jsonl(path: &Path) -> StateResult<Vec<Value>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| StateError::Io(format!("failed to read {path:?}: {e}")))?;
    let mut values = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        values.push(serde_json::from_str(line)?);
    }
    Ok(values)
}

/// 汇总会话概要（对应 Java `SessionInfo` 的装配逻辑；文件后端才有的能力）。
impl JsonFileAgentStateStore {
    /// 列出某用户下所有会话的概要（大小、最近修改、条目数）。
    pub fn list_sessions(&self, user_id: Option<&str>) -> StateResult<Vec<SessionInfo>> {
        let mut infos = Vec::new();
        for session_id in self.list_session_ids(user_id)? {
            let dir = self.session_dir(user_id, &session_id)?;
            let mut size = 0u64;
            let mut count = 0usize;
            let mut last_modified = 0i64;
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    if let Ok(metadata) = entry.metadata() {
                        size += metadata.len();
                        count += 1;
                        if let Ok(modified) = metadata.modified() {
                            if let Ok(since) = modified.duration_since(std::time::UNIX_EPOCH) {
                                last_modified = last_modified.max(since.as_millis() as i64);
                            }
                        }
                    }
                }
            }
            infos.push(SessionInfo {
                session_id,
                size,
                last_modified,
                component_count: count,
            });
        }
        Ok(infos)
    }
}
