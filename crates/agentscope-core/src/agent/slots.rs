//! 会话槽位：`(userId, sessionId)` → 活状态 + 排队门（同槽位调用串行）；
//! 状态的加载/持久化/清空与 steer（插话）队列。

use super::*;

/// `LEGACY` 模式下整份状态在状态库里的键名（对应 Java `"agent_state"`）。
pub(super) const LEGACY_STATE_KEY: &str = "agent_state";

/// 一次调用绑定到的会话槽位（对应 Java 的 `slotKey(userId, sessionId)` 解析结果）。
pub(super) struct Slot {
    pub(super) user_id: Option<String>,
    pub(super) session_id: String,
}

/// 槽位缓存里的一项：活状态 + 该槽位的排队门（同槽位调用串行）。
#[derive(Clone)]
pub(super) struct SlotEntry {
    pub(super) state: Arc<Mutex<AgentState>>,
    /// 异步互斥：等锁期间不阻塞 runtime 线程（Java 侧是对 slot 对象加 `synchronized`）。
    pub(super) gate: Arc<tokio::sync::Mutex<()>>,
    /// `EVENT_LOG` 模式的投影快照缓存：上次重放到的游标 + 状态基线 + 未决集合。
    /// 下次 reload 从这里增量续放，避免每次 call 全量扫日志（O(会话长度) → O(增量)）。
    pub(super) snapshot: Arc<Mutex<Option<SessionSnapshot>>>,
}

impl SlotEntry {
    pub(super) fn new(state: AgentState) -> Self {
        Self {
            state: Arc::new(Mutex::new(state)),
            gate: Arc::new(tokio::sync::Mutex::new(())),
            snapshot: Arc::new(Mutex::new(None)),
        }
    }
}

impl ReActAgent {
    /// 槽位键：`(userId, sessionId)`，用户标识为空表示匿名。
    pub(super) fn slot_key(user_id: Option<&str>, session_id: &str) -> String {
        format!("{}\u{1f}{}", user_id.unwrap_or(""), session_id)
    }

    /// 是否配置了持久层（决定要不要每次调用都重载状态）。
    pub(super) fn persistent(&self) -> bool {
        self.state_store.is_some() || self.session_log_store.is_some()
    }

    /// 打开某会话的日志读视图（未配置日志后端时返回 `None`）。
    pub(super) fn open_log(&self, user_id: Option<&str>, session_id: &str) -> Result<Option<Arc<dyn SessionLog>>> {
        let Some(store) = &self.session_log_store else {
            return Ok(None);
        };
        let key = SessionKey::new(
            user_id.map(str::to_string),
            self.name.clone(),
            session_id.to_string(),
        )?;
        Ok(Some(store.open(&key, None)?))
    }

    /// 加载状态：`EVENT_LOG` 走日志重放（有快照时增量续放），`LEGACY` 走状态库整份读取。
    pub(super) fn load_state(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        entry: &SlotEntry,
    ) -> Result<Option<AgentState>> {
        if self.history_mode == SessionHistoryMode::EventLog {
            let Some(log) = self.open_log(user_id, session_id)? else {
                return Ok(None);
            };
            // 增量重放：槽位缓存着上次投影快照（游标 + 基线），从游标续放即可，
            // 不必每次 call 从头扫整条日志。快照缺失（新槽位）时全量重放并落快照。
            let projection = {
                let mut cached = entry
                    .snapshot
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let previous = cached.take();
                match previous {
                    Some(snapshot) => SessionProjection::advance(log.as_ref(), &snapshot)?,
                    None => SessionProjection::read(log.as_ref())?,
                }
            };
            *entry
                .snapshot
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(projection.snapshot());
            return Ok(projection.restore());
        }
        let Some(store) = &self.state_store else {
            return Ok(None);
        };
        Ok(store.get::<AgentState>(user_id, session_id, LEGACY_STATE_KEY)?)
    }

    /// 原子地取得（或创建）本次调用的槽位项（对应 Java `activateSlot` 的槽位定位）。
    ///
    /// 返回的第三项表示「这次是新建的槽位项」。**状态的加载不在这里做**：加载需要
    /// 先排队拿到槽位门，否则两个并发调用会各自加载、各自写入，最后一份覆盖另一份。
    pub(super) async fn slot_entry(&self, runtime: &RuntimeContext) -> Result<(Slot, SlotEntry, bool)> {
        let session_id = runtime
            .session_id()
            .map(str::to_string)
            .filter(|id| !id.trim().is_empty())
            .or_else(|| self.default_session_id.clone())
            .ok_or_else(|| {
                Error::InvalidInput(
                    "session id is required: set RuntimeContext.session_id or default_session_id"
                        .into(),
                )
            })?;
        let user_id = runtime.user_id().map(str::to_string);
        let key = Self::slot_key(user_id.as_deref(), &session_id);
        let mut slots = self.slots.lock().unwrap_or_else(|error| error.into_inner());
        // 顺带淘汰空闲槽位：有持久层时，历史可随时从后端重放回来，进程内槽位只是缓存，
        // 长跑多会话不能无限增长。只清理「无外部引用且未被持有」的槽位
        // （state 强计数 = 1 且 gate 空闲），活跃会话不受影响；
        // 无持久层时 state 只活在缓存里，清理即丢历史，绝不清理。
        if self.persistent() {
            slots.retain(|_, entry| {
                Arc::strong_count(&entry.state) > 1 || entry.gate.try_lock().is_err()
            });
        }
        let is_new = !slots.contains_key(&key);
        let initial_permission = self.permission_context.clone();
        let entry = slots
            .entry(key)
            .or_insert_with(|| {
                let mut state =
                    AgentState::with_session_id(&session_id).with_user_id(user_id.clone());
                // 新会话注入 builder 的初始权限上下文（对应 Java initialPermissionContext）；
                // 已有会话由 reload_state 从持久层恢复，不受影响。
                if let Some(context) = initial_permission {
                    state.permission_context = context;
                }
                SlotEntry::new(state)
            })
            .clone();
        Ok((
            Slot {
                user_id,
                session_id,
            },
            entry,
            is_new,
        ))
    }

    /// 持槽位门加载状态（对应 Java `activateSlot` 的「从 store 重新加载」）。
    ///
    /// 有持久层时**每次都重载**：分布式部署下同一 `sessionId` 可能已被别的实例推进过，
    /// 用本地缓存会写出一份陈旧状态把它覆盖掉。无持久层时才复用进程内缓存，
    /// 否则每次调用都会从零开始，历史直接丢掉。
    pub(super) fn reload_state(&self, slot: &Slot, entry: &SlotEntry, is_new: bool) -> Result<()> {
        if !is_new && !self.persistent() {
            return Ok(());
        }
        let Some(loaded) = self.load_state(slot.user_id.as_deref(), &slot.session_id, entry)? else {
            return Ok(());
        };
        *entry.state.lock().unwrap_or_else(|error| error.into_inner()) = loaded;
        Ok(())
    }

    /// 为本次运行打开记录器（仅 `EVENT_LOG` 模式 + 配置了日志后端）。
    ///
    /// `turn_id`：执行命令驱动时用命令的回合 id（记录器与收件箱对上同一回合）；
    /// 普通调用传 `None`，由记录器自动生成。
    pub(super) fn open_recorder(
        &self,
        slot: &Slot,
        turn_id: Option<String>,
    ) -> Result<Option<Arc<SessionRecorder>>> {
        if self.history_mode != SessionHistoryMode::EventLog {
            return Ok(None);
        }
        let Some(log) = self.open_log(slot.user_id.as_deref(), &slot.session_id)? else {
            return Ok(None);
        };
        Ok(Some(Arc::new(SessionRecorder::new(
            log,
            turn_id,
            Uuid::new_v4().to_string(),
        )?)))
    }

    /// `LEGACY` 模式下把整份状态写回状态库（CAS，冲突即失败）。
    pub(super) fn persist_state(&self, state: &AgentState) -> Result<()> {
        if self.history_mode != SessionHistoryMode::Legacy {
            return Ok(());
        }
        let Some(store) = &self.state_store else {
            return Ok(());
        };
        let user_id = state.user_id.as_deref();
        // CAS 冲突重试：并发写者（被 abort 的残留 task 与新 turn）交错时，
        // JsonFile 后端冲突即返回 UNVERSIONED 静默丢弃——整份最新历史（含
        // steer 介入消息）不落盘，下次重载回退，表现为「介入后失忆」。
        // 重读-重存循环几次；耗尽后强制覆盖：状态是单写者语义，覆盖者持有
        // 更新的快照，历史完整性优先于严格 CAS。
        for _ in 0..3 {
            let current =
                store.get_versioned::<AgentState>(user_id, &state.session_id, LEGACY_STATE_KEY)?;
            let version = store.save_if_version(
                user_id,
                &state.session_id,
                LEGACY_STATE_KEY,
                state,
                current.version,
            )?;
            if version != crate::state::UNVERSIONED {
                return Ok(());
            }
        }
        store.save(user_id, &state.session_id, LEGACY_STATE_KEY, state)?;
        Ok(())
    }

    /// 某会话当前的状态快照（只读用途：外部查询、测试、管理面展示）。
    ///
    /// 有持久层时以持久层为准（只读查询不写投影缓存，直接全量重放）；
    /// 否则返回槽位缓存里的活状态。
    pub fn state_for(&self, user_id: Option<&str>, session_id: &str) -> Result<Option<AgentState>> {
        if self.history_mode == SessionHistoryMode::EventLog {
            let Some(log) = self.open_log(user_id, session_id)? else {
                // 未配置日志后端：对话真相只在槽位缓存里
                return Ok(self.slot_state(user_id, session_id));
            };
            let projection = SessionProjection::read(log.as_ref())?;
            return Ok(projection.restore());
        }
        let Some(store) = &self.state_store else {
            return Ok(self.slot_state(user_id, session_id));
        };
        Ok(store.get::<AgentState>(user_id, session_id, LEGACY_STATE_KEY)?)
    }

    /// 槽位缓存里的活状态副本（无持久层时的对话真相）。
    pub(super) fn slot_state(&self, user_id: Option<&str>, session_id: &str) -> Option<AgentState> {
        let key = Self::slot_key(user_id, session_id);
        self.slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&key)
            .map(|entry| entry.state.lock().unwrap_or_else(|error| error.into_inner()).clone())
    }

    /// 取或建某会话的 `AgentState`（管理性用途，对应 Java `getAgentState(uid, sid)`）。
    ///
    /// 仅支持 `LEGACY` 模式（状态库 / 槽位缓存）；`EVENT_LOG` 模式的对话真相在
    /// 事实日志里，管理性变更须走 `SessionStateAccess` 围栏（未接线），此处明确报错。
    pub fn agent_state_for(&self, user_id: Option<&str>, session_id: &str) -> Result<AgentState> {
        // EventLog + 已配置日志后端：对话真相在事实日志里，管理性变更须走
        // SessionStateAccess 围栏（未接线），此处明确报错而不是绕过不变式。
        if self.history_mode == SessionHistoryMode::EventLog && self.session_log_store.is_some() {
            return Err(Error::InvalidInput(
                "agent_state_for with a session log store requires SessionStateAccess \
                 fences (not wired yet); drop the log store or use Legacy mode"
                    .into(),
            ));
        }
        if let Some(state) = self.slot_state(user_id, session_id) {
            return Ok(state);
        }
        if let Some(store) = &self.state_store {
            if let Some(loaded) = store.get::<AgentState>(user_id, session_id, LEGACY_STATE_KEY)? {
                return Ok(loaded);
            }
        }
        // 新建状态放进槽位缓存（对齐 Java `getAgentState` 的 computeIfAbsent）：
        // 后续 save_agent_state_for / 运行中 call 都以这份缓存为准。
        let mut state = AgentState::with_session_id(session_id);
        state.user_id = user_id.map(str::to_string);
        self.slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(Self::slot_key(user_id, session_id))
            .or_insert_with(|| SlotEntry {
                state: Arc::new(std::sync::Mutex::new(state.clone())),
                gate: Arc::new(tokio::sync::Mutex::new(())),
                snapshot: Arc::new(std::sync::Mutex::new(None)),
            });
        Ok(state)
    }

    /// 保存某会话的 `AgentState`（管理性变更后写回，对应 Java `saveAgentState(uid, sid)`）：
    /// CAS 写入状态库并同步槽位缓存。仅 Legacy 模式。
    pub fn save_agent_state_for(
        &self,
        user_id: Option<&str>,
        session_id: &str,
        state: &AgentState,
    ) -> Result<()> {
        if self.history_mode == SessionHistoryMode::EventLog && self.session_log_store.is_some() {
            return Err(Error::InvalidInput(
                "save_agent_state_for with a session log store requires SessionStateAccess \
                 fences (not wired yet); drop the log store or use Legacy mode"
                    .into(),
            ));
        }
        if let Some(store) = &self.state_store {
            let current = store.get_versioned::<AgentState>(user_id, session_id, LEGACY_STATE_KEY)?;
            store.save_if_version(user_id, session_id, LEGACY_STATE_KEY, state, current.version)?;
        }
        // 同步槽位缓存（存在才更新；不主动建槽位——那会绕过 gate 语义）
        let key = Self::slot_key(user_id, session_id);
        if let Some(entry) = self
            .slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&key)
        {
            *entry.state.lock().unwrap_or_else(|error| error.into_inner()) = state.clone();
        }
        Ok(())
    }

    /// 清空某会话的对话上下文（身份与非对话状态保留，对应 Java `clearContext(uid, sid)`）。
    ///
    /// 状态库与槽位缓存都没有该会话时是空操作（与 Java 一致）。
    /// 不取消进行中的调用。
    pub fn clear_context_for(&self, user_id: Option<&str>, session_id: &str) -> Result<()> {
        if self.history_mode == SessionHistoryMode::EventLog && self.session_log_store.is_some() {
            return Err(Error::InvalidInput(
                "clear_context_for with a session log store requires SessionStateAccess \
                 fences (not wired yet); drop the log store or use Legacy mode"
                    .into(),
            ));
        }
        // 槽位缓存有 → 直接改活状态；否则看状态库；都没有 → 空操作
        let key = Self::slot_key(user_id, session_id);
        let cached = self
            .slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&key)
            .map(|entry| entry.state.clone());
        if let Some(state_cell) = cached {
            let mut state = state_cell.lock().unwrap_or_else(|error| error.into_inner());
            state.context.clear();
            state.summary.clear();
            drop(state);
            if let Some(store) = &self.state_store {
                let guard = self
                    .slots
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get(&key)
                    .map(|entry| entry.state.clone());
                if let Some(cell) = guard {
                    let state = cell.lock().unwrap_or_else(|error| error.into_inner());
                    let current =
                        store.get_versioned::<AgentState>(user_id, session_id, LEGACY_STATE_KEY)?;
                    store.save_if_version(
                        user_id,
                        session_id,
                        LEGACY_STATE_KEY,
                        &*state,
                        current.version,
                    )?;
                }            }
            return Ok(());
        }
        let Some(store) = &self.state_store else {
            return Ok(());
        };
        let Some(mut state) = store.get::<AgentState>(user_id, session_id, LEGACY_STATE_KEY)? else {
            return Ok(());
        };
        state.context.clear();
        state.summary.clear();
        let current = store.get_versioned::<AgentState>(user_id, session_id, LEGACY_STATE_KEY)?;
        store.save_if_version(user_id, session_id, LEGACY_STATE_KEY, &state, current.version)?;
        Ok(())
    }

    /// 淘汰全部槽位缓存（持久层保留，对应 Java `clearStateCache()`）。
    pub fn clear_state_cache(&self) {
        self.slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }

    /// 淘汰指定槽位缓存（对应 Java `clearStateCache(uid, sid)`）。
    pub fn clear_state_cache_for(&self, user_id: Option<&str>, session_id: &str) {
        let key = Self::slot_key(user_id, session_id);
        self.slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&key);
    }

    /// 运行中插入一条转向消息（steer，对应 Java `AgentSession.steer`）。
    ///
    /// 在该会话**当前调用的下一个步边界**注入对话真相（beforeStep 语义）；
    /// 若调用已结束则留在队列里，由调用方结算时经 [`Self::take_steers`] 取走。
    pub fn push_steer(&self, session_id: impl Into<String>, msg: Msg) {
        self.steers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(session_id.into())
            .or_default()
            .push(msg);
    }

    /// 该会话是否已有内容完全相同的未消费 steer（重复入队防御：
    /// IME 连击等极端竞态下同一句插话入队两次，模型会当两轮指令各处理一遍）。
    pub fn has_duplicate_steer(&self, session_id: &str, text: &str) -> bool {
        self.steers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(session_id)
            .map(|queue| queue.iter().any(|m| m.text() == text))
            .unwrap_or(false)
    }

    /// 丢弃该会话全部未消费的 steer 消息（中断/删除会话时调用）：
    /// 中断后残留的 steer 不应再驱动后续续轮。
    pub fn clear_steers(&self, session_id: &str) {
        self.steers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(session_id);
    }

    /// 取走该会话全部未消费的 steer 消息（turn 结算时调用）。
    pub fn take_steers(&self, session_id: &str) -> Vec<Msg> {
        self.steers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(session_id)
            .unwrap_or_default()
    }

    /// 步边界取走本调用的待注入 steer（无 session id 的调用不会有入队）。
    pub(super) fn take_steers_for(&self, session_id: Option<&str>) -> Vec<Msg> {
        let Some(session_id) = session_id else {
            return Vec::new();
        };
        self.take_steers(session_id)
    }

    /// 默认会话（`default_session_id`）的状态快照。
    pub fn state(&self) -> Result<Option<AgentState>> {
        match &self.default_session_id {
            Some(session_id) => self.state_for(None, session_id),
            None => Ok(None),
        }
    }
}
