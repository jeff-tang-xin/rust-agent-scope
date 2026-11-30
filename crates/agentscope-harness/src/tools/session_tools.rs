//! 会话检索工具：`session_search` / `session_list` / `session_history`。

use super::*;
// ===========================================================================
// 会话检索工具（对应 Java SessionSearchTool：session_search / session_list /
// session_history）
// ===========================================================================

/// `session_search` 工具：在知识库里按关键词全文搜索会话条目。
pub struct SessionSearchTool {
    store: Arc<dyn SessionLogStore>,
    /// 当前 agent 身份（SessionKey 的 agent 维度）。
    agent_id: String,
}

impl SessionSearchTool {
    /// 工具名。
    pub const NAME: &'static str = "session_search";
    /// 默认返回条数。
    pub const DEFAULT_LIMIT: usize = 10;

    /// 绑定日志存储与 agent 身份。
    pub fn new(store: Arc<dyn SessionLogStore>, agent_id: impl Into<String>) -> Self {
        Self {
            store,
            agent_id: agent_id.into(),
        }
    }

    fn open_log(&self, ctx: &ToolContext) -> Result<Arc<dyn agentscope_core::session::SessionLog>, ToolOutput> {
        let key = SessionKey::new(ctx.user_id.as_deref(), &self.agent_id, &ctx.session_id)
            .map_err(|e| ToolOutput::error(format!("invalid session key: {e}")))?;
        self.store
            .open(&key, None)
            .map_err(|e| ToolOutput::error(format!("failed to open session log: {e}")))
    }
}

#[async_trait::async_trait]
impl Tool for SessionSearchTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Search through past session transcripts for a keyword or phrase. Returns matching \
entries with session context."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query (keyword or phrase)"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of results to return (default: 10)"
                }
            },
            "required": ["query"]
        })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn call_with_context(&self, input: Value, ctx: &ToolContext) -> agentscope_core::Result<ToolOutput> {
        let Some(query) = optional_string(&input, "query") else {
            return Ok(ToolOutput::error("query is required"));
        };
        let limit = optional_i64(&input, "limit")
            .filter(|v| *v > 0)
            .map_or(Self::DEFAULT_LIMIT, |v| v as usize);
        let needle = query.to_lowercase();

        let log = match self.open_log(ctx) {
            Ok(log) => log,
            Err(output) => return Ok(output),
        };
        let view = match transcript(log.as_ref()) {
            Ok(view) => view,
            Err(e) => return Ok(ToolOutput::error(format!("failed to replay transcript: {e}"))),
        };

        let mut matches = Vec::new();
        for msg in &view.messages {
            // 对齐 Java：按消息内容的 JSON 序列化做大小写不敏感包含匹配。
            let content_json = serde_json::to_string(&msg.content).unwrap_or_default();
            if content_json.to_lowercase().contains(&needle) {
                matches.push(json!({
                    "messageId": msg.id,
                    "role": msg.role,
                    "asOfSeq": view.as_of_seq,
                    "message": msg,
                }));
                if matches.len() >= limit {
                    break;
                }
            }
        }
        if matches.is_empty() {
            return Ok(ToolOutput::ok(format!("No matches for '{query}'.")));
        }
        let payload = json!({
            "sessionId": ctx.session_id,
            "asOfSeq": view.as_of_seq,
            "matches": matches,
        });
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&payload).unwrap_or_default(),
        ))
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let ctx = ToolContext::new(Self::NAME, Self::NAME);
        self.call_with_context(input, &ctx).await
    }
}

/// `session_list` 工具：列出当前身份可见的会话。
pub struct SessionListTool {
    store: Arc<dyn SessionLogStore>,
}

impl SessionListTool {
    /// 工具名。
    pub const NAME: &'static str = "session_list";

    /// 绑定日志存储。
    pub fn new(store: Arc<dyn SessionLogStore>) -> Self {
        Self { store }
    }
}

#[async_trait::async_trait]
impl Tool for SessionListTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "List available sessions for an agent, showing session IDs and metadata."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "agent_id": {
                    "type": "string",
                    "description": "Agent ID to list sessions for"
                }
            },
            "required": []
        })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn call_with_context(&self, input: Value, ctx: &ToolContext) -> agentscope_core::Result<ToolOutput> {
        let agent_id = optional_string(&input, "agent_id").unwrap_or_else(|| ctx.session_id.clone());
        let rc = RuntimeContext::new();
        match self.store.list(Some(&rc)) {
            Ok(keys) => {
                let filtered: Vec<&SessionKey> = keys
                    .iter()
                    .filter(|key| key.agent_id == agent_id || agent_id.is_empty())
                    .collect();
                if filtered.is_empty() {
                    return Ok(ToolOutput::ok("No sessions found."));
                }
                let mut sb = String::new();
                for key in filtered {
                    sb.push_str(&format!(
                        "- agent: {} session: {} user: {}\n",
                        key.agent_id,
                        key.session_id,
                        key.user_id.as_deref().unwrap_or("")
                    ));
                }
                Ok(ToolOutput::ok(sb.trim_end().to_string()))
            }
            Err(e) => Ok(ToolOutput::error(format!(
                "session discovery not supported by this store: {e}"
            ))),
        }
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let ctx = ToolContext::new(Self::NAME, Self::NAME);
        self.call_with_context(input, &ctx).await
    }
}

/// `session_history` 工具：读取指定会话的最近消息。
pub struct SessionHistoryTool {
    store: Arc<dyn SessionLogStore>,
    agent_id: String,
}

impl SessionHistoryTool {
    /// 工具名。
    pub const NAME: &'static str = "session_history";
    /// 默认返回条数。
    pub const DEFAULT_LAST_N: usize = 20;

    /// 绑定日志存储与 agent 身份。
    pub fn new(store: Arc<dyn SessionLogStore>, agent_id: impl Into<String>) -> Self {
        Self {
            store,
            agent_id: agent_id.into(),
        }
    }
}

#[async_trait::async_trait]
impl Tool for SessionHistoryTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Get the conversation history for a specific session. Returns the messages in the session."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "session_id": {
                    "type": "string",
                    "description": "Session ID to read"
                },
                "last_n": {
                    "type": "integer",
                    "description": "Number of recent messages to return (default: 20)"
                }
            },
            "required": []
        })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn call_with_context(&self, input: Value, ctx: &ToolContext) -> agentscope_core::Result<ToolOutput> {
        let session_id = optional_string(&input, "session_id").unwrap_or_else(|| ctx.session_id.clone());
        let last_n = optional_i64(&input, "last_n")
            .filter(|v| *v > 0)
            .map_or(Self::DEFAULT_LAST_N, |v| v as usize);
        let key = match SessionKey::new(ctx.user_id.as_deref(), &self.agent_id, &session_id) {
            Ok(key) => key,
            Err(e) => return Ok(ToolOutput::error(format!("invalid session key: {e}"))),
        };
        let log = match self.store.open(&key, None) {
            Ok(log) => log,
            Err(e) => return Ok(ToolOutput::error(format!("failed to open session log: {e}"))),
        };
        let view = match transcript(log.as_ref()) {
            Ok(view) => view,
            Err(e) => return Ok(ToolOutput::error(format!("failed to replay transcript: {e}"))),
        };
        let start = view.messages.len().saturating_sub(last_n);
        let payload = json!({
            "sessionId": session_id,
            "asOfSeq": view.as_of_seq,
            "totalMessages": view.messages.len(),
            "messages": &view.messages[start..],
        });
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&payload).unwrap_or_default(),
        ))
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let ctx = ToolContext::new(Self::NAME, Self::NAME);
        self.call_with_context(input, &ctx).await
    }
}
