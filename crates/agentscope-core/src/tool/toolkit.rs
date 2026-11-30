//! `Toolkit`（工具注册中心）、会话侧的 `ToolActivation` 与内置的
//! `reset_equipped_tools` 工具。

use super::*;
/// 工具注册中心：注册、分组、schema 生成、按名分发（对应 Java `Toolkit`）。
#[derive(Default)]
pub struct Toolkit {
    tools: HashMap<String, Arc<dyn Tool>>,
    /// schema-only 外部工具：无本地实现，调用即挂起（对齐 Java `SchemaOnlyTool`）。
    external: HashMap<String, ToolSchema>,
    groups: HashMap<String, ToolGroup>,
    /// 调用拦截器链（注册时按 order 降序排列，保证外层在前）。
    interceptors: Vec<Arc<dyn ToolCallInterceptor>>,
}

impl Toolkit {
    pub fn new() -> Self {
        Self::default()
    }

    // ---------- 注册 ----------

    /// 注册一个工具；同名注册会覆盖旧工具（对齐 Java `registerAgentTool`）。
    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name().to_string(), tool);
    }

    /// 注册 schema-only 外部工具（对齐 Java `registerSchema`）：
    /// 出现在模型可见 schema 中，但本地无实现，调用方负责外部执行。
    pub fn register_schema(&mut self, schema: ToolSchema) {
        self.external.insert(schema.name.clone(), schema);
    }

    /// 注册工具调用拦截器（按 `order` 降序维护链）。
    pub fn add_interceptor(&mut self, interceptor: Arc<dyn ToolCallInterceptor>) {
        self.interceptors.push(interceptor);
        // 稳定排序：order 大在外层；同 order 保持注册顺序
        self.interceptors
            .sort_by_key(|b| std::cmp::Reverse(b.order()));
    }

    // ---------- 查询 ----------

    /// 按名取工具实例。
    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    /// 是否已注册指定名称的本地工具。
    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    /// 是否为 schema-only 外部工具。
    pub fn is_external(&self, name: &str) -> bool {
        self.external.contains_key(name)
    }

    /// 全部已注册工具（本地 + 外部）的名称。
    pub fn tool_names(&self) -> Vec<String> {
        self.tools
            .keys()
            .chain(self.external.keys())
            .cloned()
            .collect()
    }

    /// 生成模型可见的工具 schema 列表：只含 active 组的工具 + 未分组工具 + 外部工具。
    pub fn schemas(&self) -> Vec<ToolSchema> {
        let mut schemas: Vec<ToolSchema> = self
            .tools
            .values()
            .filter(|t| self.is_tool_visible(t.name()))
            .map(|t| ToolSchema {
                name: t.name().to_string(),
                description: t.description().to_string(),
                parameters: t.parameters(),
            })
            .collect();
        schemas.extend(self.external.values().cloned());
        schemas
    }

    /// 工具是否对模型可见：未分组工具始终可见；已分组工具需至少一个所属组 active。
    fn is_tool_visible(&self, tool_name: &str) -> bool {
        let groups: Vec<&ToolGroup> = self
            .groups
            .values()
            .filter(|g| g.contains_tool(tool_name))
            .collect();
        groups.is_empty() || groups.iter().any(|g| g.active)
    }

    // ---------- 分组 ----------

    /// 创建并注册工具组（对齐 Java `createToolGroup`）。
    pub fn create_group(
        &mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        active: bool,
        scope: ToolGroupScope,
    ) {
        let group = ToolGroup::new(name)
            .with_description(description)
            .with_active(active)
            .with_scope(scope);
        self.groups.insert(group.name.clone(), group);
    }

    /// 注册现成的工具组（覆盖同名组）。
    pub fn register_group(&mut self, group: ToolGroup) {
        self.groups.insert(group.name.clone(), group);
    }

    /// 把工具加入组；组不存在时报错（对齐 Java `addToolToGroup`）。
    pub fn add_tool_to_group(&mut self, group_name: &str, tool_name: impl Into<String>) -> Result<()> {
        let group = self
            .groups
            .get_mut(group_name)
            .ok_or_else(|| Error::Tool(format!("tool group not found: {group_name}")))?;
        group.add_tool(tool_name);
        Ok(())
    }

    /// 取工具组。
    pub fn get_group(&self, name: &str) -> Option<&ToolGroup> {
        self.groups.get(name)
    }

    /// 设置单个组的激活状态。
    pub fn set_group_active(&mut self, name: &str, active: bool) -> Result<()> {
        let group = self
            .groups
            .get_mut(name)
            .ok_or_else(|| Error::Tool(format!("tool group not found: {name}")))?;
        group.active = active;
        Ok(())
    }

    /// 当前激活的组名列表（对齐 Java `getActiveGroups`）。
    pub fn active_groups(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .groups
            .values()
            .filter(|g| g.active)
            .map(|g| g.name.clone())
            .collect();
        names.sort();
        names
    }

    /// 替换式设置激活组：只保留列出的组为 active，其余停用（对齐 Java `setActiveGroups`）。
    pub fn set_active_groups(&mut self, groups: &[&str]) -> Result<()> {
        for name in groups {
            if !self.groups.contains_key(*name) {
                return Err(Error::Tool(format!("tool group not found: {name}")));
            }
        }
        for (name, group) in self.groups.iter_mut() {
            group.active = groups.contains(&name.as_str());
        }
        Ok(())
    }

    /// 批量更新组的激活状态（对齐 Java `updateToolGroups`）。
    pub fn update_tool_groups(&mut self, groups: &[&str], active: bool) -> Result<()> {
        for name in groups {
            self.set_group_active(name, active)?;
        }
        Ok(())
    }

    /// 移除工具组（不会移除工具本身）。
    pub fn remove_group(&mut self, name: &str) -> Option<ToolGroup> {
        self.groups.remove(name)
    }

    // ---------- 移除 ----------

    /// 移除本地工具（对齐 Java `removeTool`）。
    pub fn remove_tool(&mut self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.remove(name)
    }

    // ---------- 执行 ----------

    /// 按名执行工具（无上下文的轻量路径）。
    pub async fn call(&self, name: &str, input: Value) -> Result<ToolOutput> {
        let ctx = ToolContext::new("", name);
        self.call_with_context(name, input, &ctx).await
    }

    /// 按名执行工具：外部工具挂起 → schema 校验 → 拦截器前置链 → 执行 → 后置链。
    ///
    /// 流程顺序对齐 Java：schema 校验先于拦截器；拦截器改写参数后不重新校验；
    /// 拦截器短路时，已进入链的外层仍能通过 `after` 观察到短路结果（审计语义）。
    pub async fn call_with_context(
        &self,
        name: &str,
        input: Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput> {
        // 1. 外部工具无本地实现 → 挂起，等待外部执行结果
        if self.is_external(name) {
            return Err(Error::ToolSuspended(format!(
                "tool `{name}` requires external execution"
            )));
        }
        let tool = self
            .tools
            .get(name)
            .ok_or_else(|| Error::Tool(format!("tool not registered: {name}")))?;

        let mut inv = ToolInvocation {
            tool_name: name.to_string(),
            input,
            context: ctx.clone(),
        };

        // 2. 参数校验（对齐 Java：先于拦截器；失败以 error 结果回传，不算 denied）
        if let Err(msg) = validate_input(&tool.parameters(), &inv.input) {
            return Ok(ToolOutput::error(msg));
        }

        // 3. 拦截器前置链（数组按 order 降序，外层在前）
        for i in 0..self.interceptors.len() {
            if let Some(mut out) = self.interceptors[i].before(&mut inv).await {
                // 短路：已进入链的外层可观察最终输出
                for j in (0..i).rev() {
                    out = self.interceptors[j].after(&inv, out).await;
                }
                return Ok(out);
            }
        }

        // 4. 真实执行
        let mut out = tool.call_with_context(inv.input.clone(), &inv.context).await?;

        // 5. 拦截器后置链（逆序：外层最后收到结果）
        for interceptor in self.interceptors.iter().rev() {
            out = interceptor.after(&inv, out).await;
        }
        Ok(out)
    }

    /// 深拷贝工具集（对齐 Java `Toolkit.copy`）：工具/拦截器按 Arc 共享，组状态独立克隆。
    pub fn copy(&self) -> Toolkit {
        Toolkit {
            tools: self.tools.clone(),
            external: self.external.clone(),
            groups: self.groups.clone(),
            interceptors: self.interceptors.clone(),
        }
    }

    // ---------- 会话级激活集 ----------

    /// 模型可见 schema：按会话激活集过滤（对齐 Java `getToolSchemas(activeGroups)`）。
    ///
    /// 未分组工具始终可见；已分组工具需所属组在 `active_groups` 中。
    pub fn schemas_with(&self, active_groups: &[String]) -> Vec<ToolSchema> {
        let mut schemas: Vec<ToolSchema> = self
            .tools
            .values()
            .filter(|t| self.is_tool_visible_with(t.name(), active_groups))
            .map(|t| ToolSchema {
                name: t.name().to_string(),
                description: t.description().to_string(),
                parameters: t.parameters(),
            })
            .collect();
        schemas.extend(self.external.values().cloned());
        schemas
    }

    /// 按会话激活集判断工具可见性（对齐 Java `isActiveTool(toolName, activeGroups)`）。
    fn is_tool_visible_with(&self, tool_name: &str, active_groups: &[String]) -> bool {
        let groups: Vec<&ToolGroup> = self
            .groups
            .values()
            .filter(|g| g.contains_tool(tool_name))
            .collect();
        groups.is_empty() || groups.iter().any(|g| active_groups.contains(&g.name))
    }

    /// META scope 的组名（对齐 Java `getMetaGroupNames`，供元工具参数枚举）。
    pub fn meta_group_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .groups
            .values()
            .filter(|g| g.scope == ToolGroupScope::Meta)
            .map(|g| g.name.clone())
            .collect();
        names.sort();
        names
    }

    /// META 组的激活状态说明（对齐 Java `getNotes`，拼进元工具描述让模型了解当前装备）。
    pub fn activated_notes(&self) -> String {
        let mut activated = String::from("Activated tool groups:\n");
        let mut inactive = String::from("Inactive tool groups:\n");
        let (mut has_activated, mut has_inactive) = (false, false);
        let mut groups: Vec<&ToolGroup> = self
            .groups
            .values()
            .filter(|g| g.scope == ToolGroupScope::Meta)
            .collect();
        groups.sort_by(|a, b| a.name.cmp(&b.name));
        for group in groups {
            if group.active {
                has_activated = true;
                activated.push_str(&format!("- {}: {}\n", group.name, group.description));
            } else {
                has_inactive = true;
                inactive.push_str(&format!("- {}: {}\n", group.name, group.description));
            }
        }
        if !has_activated {
            activated.push_str("No tool groups are currently activated.\n");
        }
        if !has_inactive {
            inactive.push_str("No tool groups are currently inactive.\n");
        }
        activated.push_str(&inactive);
        activated
    }

    /// 原地替换 META 组的激活状态（对齐 Java `ToolGroupManager.replaceMetaActiveGroups`）：
    /// 未列出的 META 组停用，列出的激活；EXTERNAL 组不受影响。
    ///
    /// 注意：会话场景应改用 [`ToolActivation::replace_meta`] 写会话激活集，
    /// 本方法用于无会话的共享配置（对齐 Java 中 group manager 与 per-session state 的分工）。
    pub fn replace_meta_active_groups(&mut self, to_activate: &[String]) -> Result<()> {
        for name in to_activate {
            let group = self
                .groups
                .get(name)
                .ok_or_else(|| Error::Tool(format!("tool group not found: {name}")))?;
            if group.scope != ToolGroupScope::Meta {
                return Err(Error::Tool(format!(
                    "group `{name}` is not manageable by this tool"
                )));
            }
        }
        for group in self.groups.values_mut() {
            if group.scope == ToolGroupScope::Meta {
                group.active = to_activate.contains(&group.name);
            }
        }
        Ok(())
    }

    /// 注册 `reset_equipped_tools` 元工具（对齐 Java `registerMetaTool`）。
    ///
    /// 模型可借它按当前任务重新装备工具组（替换语义）。激活状态写入 `activation`
    /// （会话级，对应 Java `ToolContextState.activatedGroups`），共享 Toolkit 不被修改。
    /// 注册 `reset_equipped_tools` 元工具（激活集写会话状态，见 [`ToolContext::state`]）。
    ///
    /// 注册时快照 META 组名与描述（Java 每次动态读 group manager；
    /// Rust 侧组定义在注册后基本稳定，动态建组场景待 skill 批次再解决）。
    pub fn register_meta_tool(&mut self) {
        let mut meta_groups: Vec<(String, String)> = self
            .groups
            .values()
            .filter(|g| g.scope == ToolGroupScope::Meta)
            .map(|g| (g.name.clone(), g.description.clone()))
            .collect();
        meta_groups.sort_by(|a, b| a.0.cmp(&b.0));
        self.register(Arc::new(ResetEquippedTools {
            meta_groups,
            notes: self.activated_notes(),
        }));
    }
}

/// 会话级工具激活状态（对应 Java `ToolContextState.activatedGroups`）。
///
/// 共享 [`Toolkit`] 只保存工具组定义与默认激活状态（无会话可变状态）；
/// 「当前装备哪些组」属于会话，多个 agent 会话可各自装备不同工具。
#[derive(Debug, Clone, Default)]
pub struct ToolActivation {
    groups: Arc<tokio::sync::RwLock<Vec<String>>>,
}

impl ToolActivation {
    /// 以给定激活组初始化（通常取 `Toolkit::active_groups()`）。
    pub fn new(groups: Vec<String>) -> Self {
        Self {
            groups: Arc::new(tokio::sync::RwLock::new(groups)),
        }
    }

    /// 当前激活组快照。
    pub async fn snapshot(&self) -> Vec<String> {
        self.groups.read().await.clone()
    }

    /// 替换 META 组激活集（对齐 Java `ToolContextState.replaceActivatedGroups`）：
    /// 保留不在 `meta_names` 中的组（EXTERNAL / skill 激活的组），
    /// 把 META 组整体替换为 `to_activate`。
    pub async fn replace_meta(&self, meta_names: &[String], to_activate: &[String]) {
        let mut groups = self.groups.write().await;
        groups.retain(|g| !meta_names.contains(g));
        for name in to_activate {
            if !groups.contains(name) {
                groups.push(name.clone());
            }
        }
    }
}

/// `reset_equipped_tools` 元工具（对应 Java `MetaToolFactory`）。
struct ResetEquippedTools {
    /// META 组快照：(组名, 描述)
    meta_groups: Vec<(String, String)>,
    /// 注册时的激活状态说明（拼进描述）
    notes: String,
}

#[async_trait::async_trait]
impl Tool for ResetEquippedTools {
    fn name(&self) -> &str {
        "reset_equipped_tools"
    }

    fn description(&self) -> &str {
        // 描述常量化后拼上 notes：Box::leak 会泄漏，故直接构造静态描述 + 动态 notes 分开。
        // Tool::description 返回 &str，动态拼接要在 parameters 阶段暴露不了，
        // 因此这里把说明放进 parameters 的 to_activate.description（见下）。
        "Reset your equipped tools based on your current task requirements. \
         These tools are organized into different groups, and you can activate/deactivate them \
         by specifying which groups to keep active.\n\n\
         **Important: The input list is the FINAL set of active tool groups, not incremental \
         changes.** Any group not included in the list will be deactivated, regardless of its \
         previous state.\n\n\
         **Best practice**: Activate only what you need for the current task, and promptly \
         deactivate groups as soon as they are no longer needed to conserve context space."
    }

    fn parameters(&self) -> Value {
        let names: Vec<&str> = self.meta_groups.iter().map(|(n, _)| n.as_str()).collect();
        let mut items = serde_json::json!({ "type": "string" });
        if !names.is_empty() {
            items["enum"] = serde_json::json!(names);
        }
        serde_json::json!({
            "type": "object",
            "properties": {
                "to_activate": {
                    "type": "array",
                    "items": items,
                    "description": format!(
                        "The FINAL list of tool group names to keep active. \
                         Groups NOT in this list will be deactivated. \
                         Pass an empty list to deactivate all groups.\n\n{}",
                        self.notes
                    )
                }
            },
            "required": ["to_activate"]
        })
    }

    /// 直接调用（无会话上下文）：无法改激活集，报错而不是静默无效。
    async fn call(&self, _input: Value) -> Result<ToolOutput> {
        Ok(ToolOutput::error(
            "No session state is attached to this tool call; tool groups cannot be reset.",
        ))
    }

    /// 带上下文执行：激活集写会话状态（`ToolContextState.activated_groups`）。
    async fn call_with_context(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let Some(to_activate) = input.get("to_activate") else {
            return Ok(ToolOutput::error("Missing required parameter: to_activate"));
        };
        let Some(to_activate) = to_activate.as_array() else {
            return Ok(ToolOutput::error("to_activate must be an array of strings"));
        };
        let to_activate: Vec<String> = to_activate
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();

        // 校验：必须是已存在的 META 组（EXTERNAL 组不可由元工具管理）
        for name in &to_activate {
            match self.meta_groups.iter().find(|(n, _)| n == name) {
                Some(_) => {}
                None => {
                    return Ok(ToolOutput::error(format!(
                        "Group '{name}' is not manageable by this tool."
                    )))
                }
            }
        }

        let meta_names: Vec<String> = self.meta_groups.iter().map(|(n, _)| n.clone()).collect();
        // 激活集写会话状态（对应 Java `ToolContextState.replaceActivatedGroups`）：
        // 保留不在 META 集合里的组（EXTERNAL / skill 激活的组），META 组整体替换。
        let Some(state) = &ctx.state else {
            return Ok(ToolOutput::error(
                "No session state is attached to this tool call; tool groups cannot be reset.",
            ));
        };
        {
            let mut guard = state.lock().unwrap_or_else(|error| error.into_inner());
            guard
                .tool_context
                .replace_activated_groups(Some(&meta_names), Some(&to_activate));
        }

        if to_activate.is_empty() {
            return Ok(ToolOutput::ok("All META tool groups are currently deactivated."));
        }

        let mut result = format!(
            "The currently activated tool group(s): {}.\n",
            to_activate.join(", ")
        );
        // 带描述的组附上工具使用说明（对齐 Java tool-instructions 块）
        let described: Vec<(&str, &str)> = to_activate
            .iter()
            .filter_map(|name| {
                self.meta_groups
                    .iter()
                    .find(|(n, _)| n == name)
                    .map(|(n, d)| (n.as_str(), d.as_str()))
            })
            .filter(|(_, d)| !d.is_empty())
            .collect();
        if !described.is_empty() {
            result.push_str("<tool-instructions>\n");
            for (name, desc) in described {
                result.push_str(&format!("<group name=\"{name}\">{desc}</group>\n"));
            }
            result.push_str("</tool-instructions>");
        }
        Ok(ToolOutput::ok(result))
    }
}
