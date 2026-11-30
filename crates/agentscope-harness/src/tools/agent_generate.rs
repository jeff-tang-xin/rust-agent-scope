//! 子代理规格生成：`SubagentSpecGenerator` 抽象与 `AgentGenerateTool`。

use super::*;
// ===========================================================================
// 子代理规格生成（对应 Java AgentGenerateTool + SubagentSpecGenerator）
// ===========================================================================

/// 生成的子代理规格（对应 Java `GeneratedSubagentSpec`）。
#[derive(Debug, Clone)]
pub struct GeneratedSpec {
    /// 子代理名（kebab-case）。
    pub name: String,
    /// 规格正文（markdown，含 frontmatter）。
    pub markdown: String,
}

/// 子代理规格生成器（对应 Java `SubagentSpecGenerator`；LLM 生成由上层注入）。
#[async_trait::async_trait]
pub trait SubagentSpecGenerator: Send + Sync {
    /// 生成并校验规格；失败返回原因。
    async fn generate_and_validate(
        &self,
        description: &str,
        name: Option<&str>,
        existing_agents: &[String],
        workspace_path: Option<&str>,
    ) -> Result<GeneratedSpec, String>;
}

/// `agents_generate` 工具：按任务描述生成子代理规格（对应 Java `AgentGenerateTool`）。
pub struct AgentGenerateTool {
    generator: Arc<dyn SubagentSpecGenerator>,
    manager: Arc<DefaultAgentManager>,
    /// 本工具已生成的名字（AgentSpawn 批次接线前先自记防重；对齐 Java
    /// `agentManager.hasAgent` 的重复名拒绝语义）。
    generated: Mutex<std::collections::HashSet<String>>,
}

impl AgentGenerateTool {
    /// 工具名。
    pub const NAME: &'static str = "agents_generate";

    /// 绑定生成器与代理管理器。
    pub fn new(generator: Arc<dyn SubagentSpecGenerator>, manager: Arc<DefaultAgentManager>) -> Self {
        Self {
            generator,
            manager,
            generated: Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// kebab-case 名校验（对齐 Java `isValidAgentName`：小写字母数字与连字符，
    /// 不以连字符开头/结尾，长度 1..=64）。
    pub fn is_valid_agent_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 64
            && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            && !name.starts_with('-')
            && !name.ends_with('-')
            && !name.contains("--")
    }
}

#[async_trait::async_trait]
impl Tool for AgentGenerateTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Generate a new subagent definition from a task description. The generated subagent \
becomes available for delegation. Provide a clear description of the responsibilities, tools, \
and constraints of the subagent."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "description": {
                    "type": "string",
                    "description": "What the subagent should do, its expertise and constraints"
                },
                "name": {
                    "type": "string",
                    "description": "Optional subagent name (kebab-case). Auto-derived from the description when omitted."
                },
                "workspace_path": {
                    "type": "string",
                    "description": "Optional workspace path the subagent operates in"
                }
            },
            "required": ["description"]
        })
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let Some(description) = optional_string(&input, "description") else {
            return Ok(ToolOutput::error("description is required"));
        };
        let name = optional_string(&input, "name");
        if let Some(name) = &name {
            if !Self::is_valid_agent_name(name) {
                return Ok(ToolOutput::error(format!(
                    "invalid agent name '{name}': use lowercase letters, digits and hyphens; \
no leading/trailing/double hyphens; at most 64 characters."
                )));
            }
            if self.manager.has_agent(name) || self.generated.lock().unwrap_or_else(|e| e.into_inner()).contains(name) {
                return Ok(ToolOutput::error(format!(
                    "an agent named '{name}' already exists. Pick a different name."
                )));
            }
        }
        let existing = self.manager.list_agent_names();
        let workspace_path = optional_string(&input, "workspace_path");
        match self
            .generator
            .generate_and_validate(&description, name.as_deref(), &existing, workspace_path.as_deref())
            .await
        {
            Ok(spec) => {
                if !Self::is_valid_agent_name(&spec.name) {
                    return Ok(ToolOutput::error(format!(
                        "generator produced an invalid agent name '{}'",
                        spec.name
                    )));
                }
                if self.manager.has_agent(&spec.name)
                    || self
                        .generated
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .contains(&spec.name)
                {
                    return Ok(ToolOutput::error(format!(
                        "an agent named '{}' already exists. Pick a different name.",
                        spec.name
                    )));
                }
                self.generated
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(spec.name.clone());
                Ok(ToolOutput::ok(format!(
                    "Generated subagent '{}'. It is now available for delegation.",
                    spec.name
                )))
            }
            Err(error) => Ok(ToolOutput::error(format!("failed to generate subagent: {error}"))),
        }
    }
}
