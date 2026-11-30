//! 产物交付：`ArtifactDeliveryTarget` 抽象、内存实现与 `ArtifactDeliveryTool`。

use super::*;
// ===========================================================================
// 产物交付（对应 Java ArtifactDeliveryTool + ArtifactDeliveryTarget）
// ===========================================================================

/// 交付请求（对应 Java `ArtifactDeliveryRequest`）。
#[derive(Debug, Clone)]
pub struct ArtifactDeliveryRequest {
    /// 产物内容。
    pub content: Vec<u8>,
    /// 目标文件名。
    pub file_name: String,
    /// 给用户的说明。
    pub description: Option<String>,
    /// 同名冲突时是否覆盖。
    pub force: bool,
}

/// 交付结果（对应 Java `ArtifactDeliveryResult`）。
#[derive(Debug, Clone)]
pub struct ArtifactDeliveryResult {
    /// 是否成功。
    pub successful: bool,
    /// 是否因同名冲突被拒。
    pub conflict: bool,
    /// 面向用户的消息。
    pub message: Option<String>,
    /// 错误信息。
    pub error: Option<String>,
}

/// 交付目标（对应 Java `ArtifactDeliveryTarget`；Rust 侧窄接口，无 rc 注入）。
#[async_trait::async_trait]
pub trait ArtifactDeliveryTarget: Send + Sync {
    /// 交付产物；返回 `None` 表示无可用目标（工具据此报错）。
    async fn deliver(&self, request: ArtifactDeliveryRequest) -> Option<ArtifactDeliveryResult>;
}

/// 内存交付目标（测试与嵌入用；进程内保存已交付产物）。
#[derive(Default)]
pub struct InMemoryArtifactDeliveryTarget {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
}

impl InMemoryArtifactDeliveryTarget {
    /// 空目标。
    pub fn new() -> Self {
        Self::default()
    }

    /// 已交付产物（文件名 → 内容）。
    pub fn files(&self) -> BTreeMap<String, Vec<u8>> {
        self.files.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[async_trait::async_trait]
impl ArtifactDeliveryTarget for InMemoryArtifactDeliveryTarget {
    async fn deliver(&self, request: ArtifactDeliveryRequest) -> Option<ArtifactDeliveryResult> {
        let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        if files.contains_key(&request.file_name) && !request.force {
            return Some(ArtifactDeliveryResult {
                successful: false,
                conflict: true,
                message: None,
                error: Some(format!(
                    "a file named '{}' already exists; set force=true to overwrite",
                    request.file_name
                )),
            });
        }
        files.insert(request.file_name.clone(), request.content);
        Some(ArtifactDeliveryResult {
            successful: true,
            conflict: false,
            message: Some(format!("delivered {}", request.file_name)),
            error: None,
        })
    }
}

/// `artifact_delivery` 工具：把产物交付给用户（下载/导出通道）。
pub struct ArtifactDeliveryTool {
    target: Arc<dyn ArtifactDeliveryTarget>,
}

impl ArtifactDeliveryTool {
    /// 工具名。
    pub const NAME: &'static str = "artifact_delivery";

    /// 绑定交付目标。
    pub fn new(target: Arc<dyn ArtifactDeliveryTarget>) -> Self {
        Self { target }
    }
}

#[async_trait::async_trait]
impl Tool for ArtifactDeliveryTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Deliver a generated artifact (file) to the user. Use when the user asks to export, \
download, or save a generated file outside the workspace."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "content": {
                    "type": "string",
                    "description": "Artifact content (UTF-8 text)"
                },
                "file_name": {
                    "type": "string",
                    "description": "Target file name"
                },
                "description": {
                    "type": "string",
                    "description": "Short description shown to the user"
                },
                "force": {
                    "type": "boolean",
                    "description": "Overwrite an existing file with the same name (default: false)"
                }
            },
            "required": ["content", "file_name"]
        })
    }

    async fn call(&self, input: Value) -> agentscope_core::Result<ToolOutput> {
        let Some(content) = optional_string(&input, "content") else {
            return Ok(ToolOutput::error("content is required"));
        };
        let Some(file_name) = optional_string(&input, "file_name") else {
            return Ok(ToolOutput::error("file_name is required"));
        };
        if file_name.contains('/') || file_name.contains('\\') || file_name.contains("..") {
            return Ok(ToolOutput::error(
                "file_name must be a plain file name (no path separators).",
            ));
        }
        let request = ArtifactDeliveryRequest {
            content: content.into_bytes(),
            file_name,
            description: optional_string(&input, "description"),
            force: optional_bool(&input, "force").unwrap_or(false),
        };
        match self.target.deliver(request).await {
            Some(result) if result.successful => Ok(ToolOutput::ok(
                result.message.unwrap_or_else(|| "delivered".into()),
            )),
            Some(result) => Ok(ToolOutput::error(
                result.error.unwrap_or_else(|| "delivery failed".into()),
            )),
            None => Ok(ToolOutput::error(
                "no artifact delivery target is configured for this session",
            )),
        }
    }
}
