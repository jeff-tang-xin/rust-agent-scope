//! 任务族：`Task` / `TaskRequirement` / `TaskVerification` 及会话里的任务上下文状态
//! （对应 Java Task / TaskRequirement / TaskVerification / TaskContextState）。

use super::*;
// ---------- 任务（对应 Java Task / TaskRequirement / TaskVerification） ----------

/// 任务状态的 wire 值（对应 Java `Task.State`，小写下划线）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    #[default]
    Pending,
    InProgress,
    Completed,
}

/// 一条用户可见的工作项（对应 Java `Task`）。
///
/// 依赖关系用两个方向表达：`blocks`（等我的下游任务）与 `blocked_by`（卡我的上游任务）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub subject: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub metadata: serde_json::Map<String, Value>,
    /// ISO-8601 创建时间（由 [`Task::new`] 自动填充）。
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub state: TaskState,
    #[serde(default)]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", rename = "blocked_by")]
    pub blocked_by: Vec<String>,
}

impl Task {
    /// 创建一条 `pending` 任务，自动生成 id 与创建时间。
    pub fn new(subject: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            subject: subject.into(),
            description: description.into(),
            metadata: serde_json::Map::new(),
            created_at: crate::event::epoch_to_iso8601(now_millis() / 1000),
            state: TaskState::Pending,
            id: new_hex_id(),
            owner: None,
            blocks: Vec::new(),
            blocked_by: Vec::new(),
        }
    }

    /// 设置状态（builder 风格，便于链式构造）。
    pub fn with_state(mut self, state: TaskState) -> Self {
        self.state = state;
        self
    }

    /// 设置归属者。
    pub fn with_owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = Some(owner.into());
        self
    }

    /// 设置上游依赖。
    pub fn with_blocked_by(mut self, ids: Vec<String>) -> Self {
        self.blocked_by = ids;
        self
    }
}

/// 需求的来源可信度（对应 Java `TaskRequirement.Authority`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TaskAuthority {
    /// 用户本人确认。
    User,
    /// 调用方（上层系统）确认。
    Caller,
}

/// 需求裁决记录（对应 Java `TaskRequirement.Decision`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDecision {
    pub authority: TaskAuthority,
    pub source_ref: String,
}

/// 需求类型（对应 Java `TaskRequirement.Kind`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TaskRequirementKind {
    /// 约束（必须遵守的规则）。
    Constraint,
    /// 验收标准（完成判定依据）。
    AcceptanceCriterion,
}

/// 需求状态（对应 Java `TaskRequirement.Status`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TaskRequirementStatus {
    /// 模型提出、尚未被可信方确认的候选。
    Candidate,
    Confirmed,
    Rejected,
}

/// 一条任务需求（对应 Java `TaskRequirement`）。
///
/// `proposed_source_ref` 是**不可信声明**，只有 `decision` 里的 `source_ref` 才算可信来源。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRequirement {
    pub id: String,
    pub kind: TaskRequirementKind,
    pub text: String,
    #[serde(rename = "proposedSourceRef")]
    pub proposed_source_ref: String,
    pub status: TaskRequirementStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<TaskDecision>,
}

impl TaskRequirement {
    /// 构造候选需求（对应 Java `TaskContextState.propose` 里 new 出来的对象）。
    pub fn candidate(
        kind: TaskRequirementKind,
        text: impl Into<String>,
        proposed_source_ref: impl Into<String>,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            kind,
            text: text.into(),
            proposed_source_ref: proposed_source_ref.into(),
            status: TaskRequirementStatus::Candidate,
            decision: None,
        }
    }

    /// 校验字段（对应 Java compact constructor）。
    pub(super) fn validate(&self) -> StateResult<()> {
        require_text(&self.id, "id", 200)?;
        require_text(&self.text, "requirement", 2000)?;
        require_text(&self.proposed_source_ref, "proposed source", 2000)?;
        let decided = self.status != TaskRequirementStatus::Candidate;
        if decided != self.decision.is_some() {
            return Err(StateError::Invalid(
                "only decided requirements must have a decision source".into(),
            ));
        }
        if let Some(decision) = &self.decision {
            require_text(&decision.source_ref, "decision source", 2000)?;
        }
        Ok(())
    }
}

/// 验证结论（对应 Java `TaskVerification.Outcome`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum VerificationOutcome {
    Passed,
    Failed,
    Unknown,
    Error,
}

/// 证据绑定：把结论钉在「哪份任务契约 + 哪个被检对象版本」上（对应 Java `EvidenceBinding`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceBinding {
    pub task_id: String,
    pub contract_version: i64,
    pub subject_version: String,
}

impl EvidenceBinding {
    fn validate(&self) -> StateResult<()> {
        require_text(&self.task_id, "task ID", 200)?;
        if self.contract_version < 0 {
            return Err(StateError::Invalid("negative contract version".into()));
        }
        require_text(&self.subject_version, "subject version", 2000)
    }
}

/// 一次验证记录（对应 Java `TaskVerification`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskVerification {
    pub id: String,
    pub requirement_id: String,
    pub action_id: String,
    pub verifier_id: String,
    pub outcome: VerificationOutcome,
    pub reason: String,
    pub binding: EvidenceBinding,
    pub recorded_at: i64,
}

impl TaskVerification {
    /// 校验字段（对应 Java compact constructor）。
    fn validate(&self) -> StateResult<()> {
        require_text(&self.id, "verification ID", 200)?;
        require_text(&self.requirement_id, "requirement ID", 200)?;
        require_text(&self.action_id, "action ID", 200)?;
        require_text(&self.verifier_id, "verifier ID", 200)?;
        require_text(&self.reason, "reason", 2000)?;
        self.binding.validate()
    }
}

/// 当前 Unix 毫秒时间戳。
fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ---------- 任务上下文（对应 Java TaskContextState） ----------

/// 任务范围：一次应用级任务的标识与目标（对应 Java `TaskContextState.Scope`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskScope {
    #[serde(rename = "taskId")]
    pub task_id: String,
    pub objective: String,
    #[serde(rename = "sourceRef")]
    pub source_ref: String,
}

impl TaskScope {
    /// 构造并校验范围。
    pub fn new(
        task_id: impl Into<String>,
        objective: impl Into<String>,
        source_ref: impl Into<String>,
    ) -> StateResult<Self> {
        let scope = Self {
            task_id: task_id.into(),
            objective: objective.into(),
            source_ref: source_ref.into(),
        };
        scope.validate()?;
        Ok(scope)
    }

    fn validate(&self) -> StateResult<()> {
        require_text(&self.task_id, "task ID", 200)?;
        require_text(&self.objective, "objective", 4000)?;
        require_text(&self.source_ref, "objective source", 2000)
    }
}

/// 会话任务聚合（对应 Java `TaskContextState`）。
///
/// 进度（tasks）与需求（requirements）共享同一个 `revision`：任何一方变更都会推进修订号，
/// 调用方必须带上自己读到的 `expected_revision`，不匹配即
/// [`StateError::ConcurrentModification`]。
///
/// `contract_version` 在「契约」变化时递增（换任务、需求被裁决、被检对象版本重钉），
/// 验证结论用 [`EvidenceBinding`] 钉住「任务 + 契约版本 + 被检对象版本」，
/// 三者任一变化都让旧结论失效。**任务完成度不由验证记录推断**。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskContextState {
    #[serde(default)]
    tasks: Vec<Task>,
    #[serde(default)]
    requirements: Vec<TaskRequirement>,
    #[serde(default)]
    revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<TaskScope>,
    #[serde(default, rename = "contractVersion")]
    contract_version: i64,
    #[serde(default, rename = "subjectVersion", skip_serializing_if = "Option::is_none")]
    subject_version: Option<String>,
    #[serde(default)]
    verifications: Vec<TaskVerification>,
}

impl TaskContextState {
    /// 当前修订号。
    pub fn revision(&self) -> i64 {
        self.revision
    }

    /// 契约版本。
    pub fn contract_version(&self) -> i64 {
        self.contract_version
    }

    /// 任务范围。
    pub fn scope(&self) -> Option<&TaskScope> {
        self.scope.as_ref()
    }

    /// 被检对象版本。
    pub fn subject_version(&self) -> Option<&str> {
        self.subject_version.as_deref()
    }

    /// 任务列表快照。
    pub fn tasks(&self) -> &[Task] {
        &self.tasks
    }

    /// 需求列表快照。
    pub fn requirements(&self) -> &[TaskRequirement] {
        &self.requirements
    }

    /// 验证记录快照。
    pub fn verifications(&self) -> &[TaskVerification] {
        &self.verifications
    }

    /// 当前证据绑定（缺范围或缺被检对象版本时为 `None`）。
    pub fn evidence_binding(&self) -> Option<EvidenceBinding> {
        match (&self.scope, &self.subject_version) {
            (Some(scope), Some(subject)) => Some(EvidenceBinding {
                task_id: scope.task_id.clone(),
                contract_version: self.contract_version,
                subject_version: subject.clone(),
            }),
            _ => None,
        }
    }

    /// 显式切换任务：**同时清空**旧任务的进度与需求，并推进契约版本。
    ///
    /// 目标变化时必须换一个新 taskId（同 id 换目标会报错），避免新旧证据混用。
    pub fn begin_task(&mut self, next: TaskScope, expected_revision: i64) -> StateResult<()> {
        self.check_revision(expected_revision)?;
        next.validate()?;
        if self.scope.as_ref() == Some(&next) {
            return Ok(());
        }
        if let Some(current) = &self.scope {
            if current.task_id == next.task_id {
                return Err(StateError::Invalid(
                    "use a new task identity when changing the objective".into(),
                ));
            }
        }
        self.scope = Some(next);
        self.tasks.clear();
        self.requirements.clear();
        self.verifications.clear();
        self.subject_version = None;
        self.contract_version += 1;
        self.revision += 1;
        Ok(())
    }

    /// 原子替换进度列表，**不动需求**。
    pub fn replace_tasks(
        &mut self,
        replacement: Vec<Task>,
        expected_revision: i64,
    ) -> StateResult<()> {
        self.check_revision(expected_revision)?;
        self.tasks = replacement;
        self.revision += 1;
        Ok(())
    }

    /// 提出一条需求（去重：同类型 + 同文本 + 同来源已存在则原样返回）。
    ///
    /// 此处传入的来源是**不可信声明**（`proposed_source_ref`），需 [`Self::decide`] 才可信。
    pub fn propose(
        &mut self,
        kind: TaskRequirementKind,
        text: impl Into<String>,
        proposed_source_ref: impl Into<String>,
    ) -> StateResult<TaskRequirement> {
        let text = text.into();
        let proposed_source_ref = proposed_source_ref.into();
        let candidate = TaskRequirement::candidate(kind, text.clone(), proposed_source_ref.clone());
        candidate.validate()?;
        if let Some(existing) = self.requirements.iter().find(|existing| {
            existing.kind == kind
                && existing.text == text
                && existing.proposed_source_ref == proposed_source_ref
        }) {
            return Ok(existing.clone());
        }
        if self.requirements.len() >= 64 {
            return Err(StateError::Invalid("task requirement limit reached".into()));
        }
        self.requirements.push(candidate.clone());
        self.revision += 1;
        Ok(candidate)
    }

    /// 可信裁决入口（应用侧 API，不注册为模型可调用工具）。
    pub fn decide(
        &mut self,
        id: &str,
        status: TaskRequirementStatus,
        decision: TaskDecision,
        expected_revision: i64,
    ) -> StateResult<()> {
        self.check_revision(expected_revision)?;
        if status == TaskRequirementStatus::Candidate {
            return Err(StateError::Invalid(
                "decision must confirm or reject".into(),
            ));
        }
        for index in 0..self.requirements.len() {
            let existing = &self.requirements[index];
            if existing.id != id {
                continue;
            }
            if existing.status == status && existing.decision.as_ref() == Some(&decision) {
                return Ok(());
            }
            let mut updated = existing.clone();
            updated.status = status;
            updated.decision = Some(decision);
            updated.validate()?;
            self.requirements[index] = updated;
            self.revision += 1;
            self.contract_version += 1;
            return Ok(());
        }
        Err(StateError::Invalid(format!("unknown requirement: {id}")))
    }

    /// 深拷贝快照。
    pub fn snapshot(&self) -> Self {
        self.clone()
    }

    /// 更新被检对象版本（工作区/产物变化后、执行前调用）。
    pub fn set_subject_version(
        &mut self,
        version: impl Into<String>,
        expected_revision: i64,
    ) -> StateResult<()> {
        self.check_revision(expected_revision)?;
        let version = version.into();
        require_text(&version, "subject version", 2000)?;
        if self.scope.is_none() {
            return Err(StateError::Invalid(
                "task scope required for evidence".into(),
            ));
        }
        if self.subject_version.as_deref() == Some(version.as_str()) {
            return Ok(());
        }
        self.subject_version = Some(version);
        self.contract_version += 1;
        self.revision += 1;
        Ok(())
    }

    /// 让证据失效（相关变更开始时立刻调用，落定后再重新钉版本）。
    pub fn invalidate_subject(&mut self, expected_revision: i64) -> StateResult<()> {
        self.check_revision(expected_revision)?;
        self.subject_version = None;
        self.contract_version += 1;
        self.revision += 1;
        Ok(())
    }

    /// 记录一条验证结论（须在验证结果已持久化后调用）。
    ///
    /// 只登记结论，**不**顺手把任务标记完成。绑定不匹配 = 契约或被检对象已变，视为并发冲突。
    pub fn record_verification(
        &mut self,
        report: TaskVerification,
        expected_revision: i64,
    ) -> StateResult<()> {
        self.check_revision(expected_revision)?;
        report.validate()?;
        if Some(&report.binding) != self.evidence_binding().as_ref() {
            return Err(StateError::ConcurrentModification(
                "verification subject or contract changed".into(),
            ));
        }
        let confirmed = self.requirements.iter().any(|requirement| {
            requirement.id == report.requirement_id
                && requirement.kind == TaskRequirementKind::AcceptanceCriterion
                && requirement.status == TaskRequirementStatus::Confirmed
        });
        if !confirmed {
            return Err(StateError::Invalid(
                "confirmed acceptance criterion required".into(),
            ));
        }
        self.verifications
            .retain(|previous| previous.requirement_id != report.requirement_id);
        self.verifications.push(report);
        self.revision += 1;
        Ok(())
    }

    /// 序列化（对应 Java `toJson`）。
    pub fn to_json(&self) -> StateResult<String> {
        serde_json::to_string_pretty(self).map_err(Into::into)
    }

    /// 反序列化（对应 Java `fromJsonString`）。
    pub fn from_json_str(json: &str) -> StateResult<Self> {
        serde_json::from_str(json).map_err(Into::into)
    }

    fn check_revision(&self, expected_revision: i64) -> StateResult<()> {
        if self.revision != expected_revision {
            return Err(StateError::ConcurrentModification(format!(
                "task revision changed: expected {expected_revision}, actual {}",
                self.revision
            )));
        }
        Ok(())
    }
}
