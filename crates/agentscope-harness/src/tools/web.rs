//! Web 工具：`WebFetchTool`（HTTP 抓取与文本预览）与 `WebSearchTool`。

use super::*;
// ===========================================================================
// Web 工具（对应 Java WebTools.WebFetchTool / WebSearchTool）
// ===========================================================================

/// `web_fetch` 工具：抓取 HTTP(S) URL 并返回截断文本预览。
pub struct WebFetchTool {
    client: reqwest::Client,
}

impl WebFetchTool {
    /// 工具名。
    pub const NAME: &'static str = "web_fetch";
    /// 默认返回字符上限。
    pub const DEFAULT_MAX_CHARS: usize = 20_000;
    /// 返回字符硬上限。
    pub const MAX_CHARS_CEILING: usize = 100_000;

    /// 默认客户端（20s 连接超时）。
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(20))
                .build()
                .unwrap_or_default(),
        }
    }

    /// 注入自定义客户端（代理 / SSL / HTTP 版本定制）。
    pub fn with_client(client: reqwest::Client) -> Self {
        Self { client }
    }
}

impl Default for WebFetchTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Fetch content from an HTTP(S) URL and return a truncated text preview."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "HTTP or HTTPS URL to fetch"
                },
                "max_chars": {
                    "type": "integer",
                    "description": "Max characters to return (default 20000)"
                }
            },
            "required": ["url"]
        })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let Some(url) = optional_string(&input, "url") else {
            return Ok(ToolOutput::error("url is required"));
        };
        let trimmed = url.trim().to_string();
        if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
            return Ok(ToolOutput::error("only http/https URLs are allowed"));
        }
        let limit = optional_i64(&input, "max_chars")
            .filter(|v| *v > 0)
            .map_or(Self::DEFAULT_MAX_CHARS, |v| {
                (v as usize).min(Self::MAX_CHARS_CEILING)
            });

        let response = match self
            .client
            .get(&trimmed)
            .timeout(Duration::from_secs(30))
            .header("User-Agent", "AgentScope-Harness-WebFetch/1.0")
            .send()
            .await
        {
            Ok(response) => response,
            Err(e) => return Ok(ToolOutput::error(format!("web_fetch failed: {e}"))),
        };
        let status = response.status().as_u16();
        let mut body = response.text().await.unwrap_or_default();
        if body.chars().count() > limit {
            body = body.chars().take(limit).collect();
            body.push_str("\n...[truncated]");
        }
        let payload = format!("status={status}\n\n{body}");
        if !(200..300).contains(&status) {
            return Ok(ToolOutput {
                content: payload,
                state: ToolResultState::Error,
                execution_details: None,
                images: Vec::new(),
            });
        }
        Ok(ToolOutput::ok(payload))
    }
}

/// `web_search` 工具：Tavily API 检索（需 `TAVILY_API_KEY`）。
pub struct WebSearchTool {
    client: reqwest::Client,
}

impl WebSearchTool {
    /// 工具名。
    pub const NAME: &'static str = "web_search";
    /// Tavily 检索端点。
    pub const TAVILY_API: &'static str = "https://api.tavily.com/search";
    /// 默认结果数。
    pub const DEFAULT_MAX_RESULTS: i64 = 5;
    /// 结果数硬上限。
    pub const MAX_RESULTS_CEILING: i64 = 10;

    /// 默认客户端。
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(20))
                .build()
                .unwrap_or_default(),
        }
    }

    /// 注入自定义客户端。
    pub fn with_client(client: reqwest::Client) -> Self {
        Self { client }
    }
}

impl Default for WebSearchTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Search the web for information. Requires TAVILY_API_KEY. Returns titles, URLs and snippets."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query"
                },
                "max_results": {
                    "type": "integer",
                    "description": "Maximum results (default 5)"
                }
            },
            "required": ["query"]
        })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let Some(query) = optional_string(&input, "query") else {
            return Ok(ToolOutput::error("query is required"));
        };
        let Some(api_key) = std::env::var("TAVILY_API_KEY")
            .ok()
            .filter(|k| !k.trim().is_empty())
        else {
            return Ok(ToolOutput::error(
                "TAVILY_API_KEY is not set. Configure the key via Environment vault \
credentials or process env to enable web_search.",
            ));
        };
        let limit = optional_i64(&input, "max_results")
            .filter(|v| *v > 0)
            .map_or(Self::DEFAULT_MAX_RESULTS, |v| {
                v.min(Self::MAX_RESULTS_CEILING)
            });

        let response = match self
            .client
            .post(Self::TAVILY_API)
            .timeout(Duration::from_secs(30))
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {api_key}"))
            .json(&json!({
                "query": query,
                "max_results": limit,
                "search_depth": "basic"
            }))
            .send()
            .await
        {
            Ok(response) => response,
            Err(e) => return Ok(ToolOutput::error(format!("web_search failed: {e}"))),
        };
        let status = response.status().as_u16();
        if status != 200 {
            return Ok(ToolOutput::error(format!("Tavily API returned {status}")));
        }
        let root: Value = match response.json().await {
            Ok(root) => root,
            Err(e) => return Ok(ToolOutput::error(format!("web_search failed: {e}"))),
        };
        let Some(results) = root.get("results").and_then(Value::as_array) else {
            return Ok(ToolOutput::ok("No results."));
        };
        if results.is_empty() {
            return Ok(ToolOutput::ok("No results."));
        }
        let mut sb = String::new();
        for (i, r) in results.iter().enumerate() {
            sb.push_str(&format!(
                "{}. {}\n   {}\n   {}\n\n",
                i + 1,
                r.get("title").and_then(Value::as_str).unwrap_or(""),
                r.get("url").and_then(Value::as_str).unwrap_or(""),
                r.get("content").and_then(Value::as_str).unwrap_or(""),
            ));
        }
        Ok(ToolOutput::ok(sb.trim().to_string()))
    }
}
