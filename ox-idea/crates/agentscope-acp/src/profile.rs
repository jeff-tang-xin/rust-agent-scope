//! 模型档案（profile）：一组「供应商 / 协议适配器 / 模型 / 凭证 / 端点 / 扩展参数 / 能力声明」
//! 的完整配置——Composer 模型下拉的一项。
//!
//! 解决四件事：
//! 1. **多供应商**：`AGENTSCOPE_MODEL_PROFILES` 以 JSON 数组声明 N 个 profile（字段形态对齐
//!    WorkBuddy 的 models.json：id / name / vendor / url / apiKey / supportsImages /
//!    supportsReasoning / reasoning / maxInputTokens …，camelCase，可原样粘贴），每个会话任选
//!    其一并可随时切换；旧的单组 `AGENTSCOPE_PROVIDER/API_KEY/MODEL/BASE_URL/EXTRA_BODY`
//!    自动折算为 id=`default` 的单个 profile，已有配置零改动继续可用。
//! 2. **供应商差异化扩展参数**：OpenAI 兼容生态的厂商参数碎片化（`enable_thinking` /
//!    `thinking` / `reasoning_effort` …），每个 profile 自带 `extraBody`（JSON object）与按思考
//!    档位下发的 `reasoning.supportedEfforts[].params`，经 [`ProfileModel`] 装饰器合并进每次
//!    请求体——框架 core 的 `GenerateOptions.extra_body` 是现成通道，这里只做「配置 → 通道」的
//!    接线，框架不硬编码任何厂商参数。
//! 3. **能力声明**：`supportsImages`（false 时客户端照常放行贴图，图片块在到达模型前由
//!    [`ProfileModel`] 处理：配了 `auxModel` 就用那个模型把图片转成文字描述，否则替换成说明
//!    文字——含图历史也不会炸请求）、`supportsToolCall`（false 时拒绝驱动 agent：ReAct 依赖
//!    工具调用）、`maxInputTokens`（压缩阈值）、`maxOutputTokens` / `temperature`（每次请求的
//!    默认值）。
//! 4. **辅助模型**：`auxModel` 指向另一个 profile（通常是小模型，如 `qwen-vl-plus`），承担图片
//!    描述这类不需要主力模型的辅助工作（意图识别等后续也走这里）；`auxiliary: true` 的
//!    profile 不进模型下拉，只做辅助。辅助严格非阻塞：构建失败、调用报错或超时
//!    （[`AUX_TIMEOUT`]）都只降级成「未配置辅助模型」的行为并记一条 warn，主力模型的请求
//!    绝不因辅助模型而失败或等待。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use agentscope_core::error::Result;
use agentscope_core::message::{Msg, Role, Source};
use agentscope_core::model::{ChatRequest, ChatResponse, GenerateOptions, Model, ModelEvent};
use agentscope_core::ContentBlock;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::mpsc;

/// 协议适配器清单（`provider` 的合法值）。
const PROVIDERS: &[&str] = &["dashscope", "openai", "anthropic", "gemini", "ollama"];

/// 辅助模型单次调用的最长等待。辅助只是辅助：超时即按「未配置辅助模型」降级，不能拖住
/// 主力模型的一轮请求。
const AUX_TIMEOUT: Duration = Duration::from_secs(30);

/// 辅助模型描述图片的输出上���（描述是短文本，封顶避免小模型失控输出）。
const AUX_MAX_TOKENS: u32 = 512;

/// 没配辅助模型时，不支持图片的模型收到的替代文字。
const IMAGE_OMITTED_NOTE: &str =
    "[图片已省略：当前模型不支持图片输入。需要看图时请提示用户切换到支持图片的模型，或请用户用文字描述图片内容]";

/// 辅助模型描述图片时的指令。
const DESCRIBE_PROMPT: &str = "你是图片描述助手。用中文简洁具体地描述这张图片：截图要说明是什么应用/界面，\
可见的文字、代码、数字与报错信息逐字转录，不要遗漏；只输出描述本身。";

/// 思考深度档位（Composer `thought_level` 下拉的一项）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReasoningEffort {
    /// 档位 id（`session/set_config_option` 的 value），如 low / high / off。
    pub effort: String,
    /// 下拉显示名；缺省为 effort。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// 该档位下发到请求体的厂商扩展参数（JSON object；优先级高于 profile 的 extraBody）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl ReasoningEffort {
    pub fn display_name(&self) -> &str {
        self.label
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .unwrap_or(&self.effort)
    }
}

/// `reasoning.supportedEfforts` 的条目：字符串（`"low"`，参数经 `reasoning.effortParam` 映射）
/// 或对象（显式 `params` / `label`）。字符串形态与 WorkBuddy 一致。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EffortSpec {
    Id(String),
    Full {
        effort: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<Value>,
    },
}

impl EffortSpec {
    fn to_effort(&self, effort_param: Option<&str>) -> ReasoningEffort {
        match self {
            EffortSpec::Id(id) => {
                let effort = id.trim().to_owned();
                let params = effort_param
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(|p| {
                        let mut object = serde_json::Map::new();
                        object.insert(p.to_owned(), Value::String(effort.clone()));
                        Value::Object(object)
                    });
                ReasoningEffort { effort, label: None, params }
            }
            EffortSpec::Full { effort, label, params } => ReasoningEffort {
                effort: effort.trim().to_owned(),
                label: label.clone(),
                params: params.clone(),
            },
        }
    }
}

/// 思考深度配置（`supportsReasoning: false` 时忽略）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReasoningConfig {
    /// 缺省档位；缺省为 supportedEfforts 的第一项。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    /// 字符串档位的参数名：`"low"` → `{ "<effortParam>": "low" }`
    /// （OpenAI 兼容生态通常是 `reasoning_effort`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_param: Option<String>,
    /// 档位清单（非空），顺序即下拉顺序。
    pub supported_efforts: Vec<EffortSpec>,
}

impl ReasoningConfig {
    /// 展开为档位列表（字符串档位按 `effortParam` 映射参数）。
    pub fn efforts(&self) -> Vec<ReasoningEffort> {
        self.supported_efforts
            .iter()
            .map(|spec| spec.to_effort(self.effort_param.as_deref()))
            .collect()
    }
}

/// 一个模型配置（Composer 模型下拉的一项；JSON 形态 camelCase，对齐 WorkBuddy 的 models.json）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProfile {
    /// 稳定标识（下拉的 value；`session/set_config_option` 的 value）。
    pub id: String,
    /// 下拉显示名；缺省为模型名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 供应商标签（仅展示）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// 协议适配器：dashscope / openai / anthropic / gemini / ollama；缺省 openai
    /// （OpenAI 兼容生态占多数；旧扁平配置折算时缺省 dashscope）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// 模型名；缺省 = id。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 端点（ollama 忽略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// 明文 key（与现有 env 配置同等信任级别）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// 从环境变量读 key（优先级低于 `apiKey`）；进程内模式先查注入的 env 表。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// 仅接受 JSON object；随每次请求体下发。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_body: Option<Value>,
    /// 缺省 true；false 时拒绝用它驱动 agent。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_tool_call: Option<bool>,
    /// 缺省 true；false 时图片块到模型前被替换（见模块文档）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_images: Option<bool>,
    /// 缺省视为 true；显式 false 时忽略 `reasoning`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningConfig>,
    /// 仅推理模型（说明用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only_reasoning: Option<bool>,
    /// 思考可否关闭（说明用；关闭本身靠带 params 的档位表达）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_disable_thinking: Option<bool>,
    /// 上下文窗口（tokens）：压缩阈值；缺省用适配器自己的值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<usize>,
    /// 每次请求缺省 max_tokens。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// 每次请求缺省 temperature。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// 辅助模型（另一个 profile 的 id）：图片描述等辅助工作；须 supportsImages 且不是自己。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aux_model: Option<String>,
    /// true = 辅助 profile：不进模型下拉，只被 `auxModel` 引用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auxiliary: Option<bool>,
}

impl ModelProfile {
    /// 协议适配器名；缺省 openai。
    pub fn provider_name(&self) -> &str {
        self.provider
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .unwrap_or("openai")
    }

    /// 实际发给适配器的模型名；缺省 = id。
    pub fn model_id(&self) -> &str {
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(&self.id)
    }

    /// 下拉显示名：`name` 优先，否则模型名。
    pub fn display_name(&self) -> String {
        self.name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| self.model_id().to_owned())
    }

    pub fn supports_images(&self) -> bool {
        self.supports_images.unwrap_or(true)
    }

    pub fn supports_tool_call(&self) -> bool {
        self.supports_tool_call.unwrap_or(true)
    }

    pub fn is_auxiliary(&self) -> bool {
        self.auxiliary == Some(true)
    }

    /// 思考档位（`supportsReasoning: false` 或未配置 reasoning 时为空 = 下拉不出现）。
    pub fn reasoning_efforts(&self) -> Vec<ReasoningEffort> {
        if self.supports_reasoning == Some(false) {
            return Vec::new();
        }
        self.reasoning
            .as_ref()
            .map(ReasoningConfig::efforts)
            .unwrap_or_default()
    }

    /// 缺省档位：`defaultEffort`（须存在）否则第一档。
    pub fn default_effort(&self) -> Option<ReasoningEffort> {
        let efforts = self.reasoning_efforts();
        let wanted = self
            .reasoning
            .as_ref()
            .and_then(|r| r.default_effort.as_deref())
            .map(str::trim)
            .filter(|d| !d.is_empty());
        efforts
            .iter()
            .find(|e| Some(e.effort.as_str()) == wanted)
            .or_else(|| efforts.first())
            .cloned()
    }

    /// 能力说明（下拉 description 的后半段），如「不支持图片 · 仅推理模型 · 上下文 1.0M」。
    pub fn capability_notes(&self) -> String {
        let mut notes = Vec::new();
        if !self.supports_images() {
            notes.push("不支持图片".to_owned());
        }
        if !self.supports_tool_call() {
            notes.push("不支持工具调用".to_owned());
        }
        if self.only_reasoning == Some(true) {
            notes.push("仅推理模型".to_owned());
        }
        if let Some(tokens) = self.max_input_tokens {
            notes.push(format!("上下文 {}", compact_tokens(tokens)));
        }
        notes.join(" · ")
    }

    /// 下拉项说明：供应商标签 · 协议/模型 · 能力说明。
    pub fn description(&self) -> String {
        let mut parts = Vec::new();
        if let Some(vendor) = self.vendor.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            parts.push(vendor.to_owned());
        }
        parts.push(format!("{}/{}", self.provider_name(), self.model_id()));
        let notes = self.capability_notes();
        if !notes.is_empty() {
            parts.push(notes);
        }
        parts.join(" · ")
    }

    /// 解析凭证：`api_key` > 注入 env 表里的 `api_key_env` > 进程环境。
    pub fn resolve_api_key(&self, env: &[(String, String)]) -> String {
        if let Some(key) = self.api_key.as_deref().filter(|k| !k.trim().is_empty()) {
            return key.to_owned();
        }
        if let Some(var) = self.api_key_env.as_deref().filter(|v| !v.trim().is_empty()) {
            if let Some((_, value)) = env.iter().find(|(k, _)| k.eq_ignore_ascii_case(var)) {
                return value.clone();
            }
            if let Ok(value) = std::env::var(var) {
                return value;
            }
        }
        String::new()
    }

    /// 旧的单组 env 配置折算为单个 profile；`AGENTSCOPE_MODEL` 为空时视为未配置。
    pub fn legacy_from_env(env: &[(String, String)]) -> Option<Self> {
        let model = var(env, "AGENTSCOPE_MODEL");
        if model.trim().is_empty() {
            return None;
        }
        let provider = {
            let p = var(env, "AGENTSCOPE_PROVIDER");
            if p.trim().is_empty() { "dashscope".to_owned() } else { p }
        };
        Some(Self {
            id: "default".to_owned(),
            provider: Some(provider),
            model: Some(model),
            api_key: non_empty(var(env, "AGENTSCOPE_API_KEY")),
            url: non_empty(var(env, "AGENTSCOPE_BASE_URL")),
            extra_body: parse_extra_body(&var(env, "AGENTSCOPE_EXTRA_BODY")),
            ..Default::default()
        })
    }
}

fn compact_tokens(n: usize) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1000 {
        format!("{}k", n / 1000)
    } else {
        n.to_string()
    }
}

fn var(env: &[(String, String)], name: &str) -> String {
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

fn non_empty(s: String) -> Option<String> {
    if s.trim().is_empty() { None } else { Some(s) }
}

/// 解析 `extra_body` 文本：仅接受 JSON object，其余（数组 / 标量 / 非法 JSON）
/// 一律 `None`——与 `ide-host` 内联 AI 的 `AGENTSCOPE_INLINE_EXTRA_BODY` 同语义。
pub fn parse_extra_body(text: &str) -> Option<Value> {
    if text.trim().is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(text).ok().filter(Value::is_object)
}

/// 从环境表读出全部 profile：有 `AGENTSCOPE_MODEL_PROFILES` 则解析并校验，
/// 否则回落到旧的单组配置（可能为空 vec = 尚未配置，由 session 创建时报错）。
pub fn profiles_from_env(env: &[(String, String)]) -> std::result::Result<Vec<ModelProfile>, String> {
    let raw = var(env, "AGENTSCOPE_MODEL_PROFILES");
    if raw.trim().is_empty() {
        return Ok(ModelProfile::legacy_from_env(env).into_iter().collect());
    }
    let profiles: Vec<ModelProfile> = serde_json::from_str(&raw).map_err(|e| {
        format!("AGENTSCOPE_MODEL_PROFILES 必须是 profile 的 JSON 数组（字段见 profile.rs 模块文档）: {e}")
    })?;
    if profiles.is_empty() {
        return Err("AGENTSCOPE_MODEL_PROFILES 不能为空数组".to_owned());
    }
    validate(&profiles)?;
    Ok(profiles)
}

/// 按 id 取 profile。
pub fn pick_profile<'a>(profiles: &'a [ModelProfile], id: &str) -> Option<&'a ModelProfile> {
    profiles.iter().find(|p| p.id == id)
}

/// 进模型下拉的主力 profile（`auxiliary: true` 的除外）。
pub fn primary_profiles(profiles: &[ModelProfile]) -> Vec<&ModelProfile> {
    profiles.iter().filter(|p| !p.is_auxiliary()).collect()
}

fn validate(profiles: &[ModelProfile]) -> std::result::Result<(), String> {
    let mut seen = HashSet::new();
    for p in profiles {
        let id = p.id.trim();
        if id.is_empty() {
            return Err("AGENTSCOPE_MODEL_PROFILES 存在 id 为空的 profile".to_owned());
        }
        if !seen.insert(id) {
            return Err(format!("AGENTSCOPE_MODEL_PROFILES 的 profile id 重复: {id}"));
        }
        if p.model_id().is_empty() {
            return Err(format!("profile `{id}` 缺少 model"));
        }
        if let Some(provider) = &p.provider {
            let provider = provider.trim();
            if !PROVIDERS.contains(&provider) {
                return Err(format!(
                    "profile `{id}` 的 provider 未知: {provider}（dashscope / openai / anthropic / gemini / ollama）"
                ));
            }
        }
        if p.extra_body.as_ref().is_some_and(|v| !v.is_object()) {
            return Err(format!("profile `{id}` 的 extraBody 必须是 JSON object"));
        }
        if p.supports_reasoning != Some(false)
            && let Some(reasoning) = &p.reasoning
        {
            if reasoning.supported_efforts.is_empty() {
                return Err(format!("profile `{id}` 的 reasoning.supportedEfforts 不能为空"));
            }
            let mut effort_ids: HashSet<String> = HashSet::new();
            for effort in reasoning.efforts() {
                if effort.effort.is_empty() {
                    return Err(format!("profile `{id}` 的 reasoning 存在 effort 为空的档位"));
                }
                if !effort_ids.insert(effort.effort.clone()) {
                    return Err(format!("profile `{id}` 的 reasoning 档位重复: {}", effort.effort));
                }
                if effort.params.as_ref().is_some_and(|v| !v.is_object()) {
                    return Err(format!(
                        "profile `{id}` 的档位 `{}` params 必须是 JSON object",
                        effort.effort
                    ));
                }
            }
            if let Some(default) = reasoning
                .default_effort
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty())
                && !effort_ids.contains(default)
            {
                return Err(format!(
                    "profile `{id}` 的 defaultEffort `{default}` 不在 supportedEfforts 里"
                ));
            }
        }
        if p.max_input_tokens == Some(0) {
            return Err(format!("profile `{id}` 的 maxInputTokens 必须是正整数"));
        }
        if p.max_output_tokens == Some(0) {
            return Err(format!("profile `{id}` 的 maxOutputTokens 必须是正整数"));
        }
        if p.temperature.is_some_and(|t| t.is_nan() || t < 0.0) {
            return Err(format!("profile `{id}` 的 temperature 必须 ≥ 0"));
        }
        if let Some(aux) = p.aux_model.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
            if aux == id {
                return Err(format!("profile `{id}` 的 auxModel 不能指向自己"));
            }
            match pick_profile(profiles, aux) {
                None => return Err(format!("profile `{id}` 的 auxModel `{aux}` 不存在")),
                Some(target) if !target.supports_images() => {
                    return Err(format!("profile `{id}` 的 auxModel `{aux}` 必须 supportsImages"))
                }
                Some(_) => {}
            }
        }
    }
    if primary_profiles(profiles).is_empty() {
        return Err("AGENTSCOPE_MODEL_PROFILES 至少需要一个非 auxiliary 的主力模型".to_owned());
    }
    Ok(())
}

/// Composer 模型下拉（category "model"）：value = profile id，辅助 profile 不进下拉。
pub fn model_config_option(profiles: &[ModelProfile], current: &str) -> Option<Value> {
    let primary = primary_profiles(profiles);
    if primary.is_empty() {
        return None;
    }
    let options: Vec<Value> = primary
        .iter()
        .map(|p| json!({ "value": p.id, "name": p.display_name(), "description": p.description() }))
        .collect();
    Some(json!({
        "id": "model",
        "name": "Model",
        "category": "model",
        "type": "select",
        "currentValue": current,
        "options": options,
    }))
}

/// Composer 思考深度下拉（category "thought_level"）：档位来自当前 profile 的 reasoning，
/// 无档位不出现。
pub fn thought_level_config_option(efforts: &[ReasoningEffort], current: Option<&str>) -> Option<Value> {
    let Some(first) = efforts.first() else {
        return None;
    };
    let options: Vec<Value> = efforts
        .iter()
        .map(|e| json!({ "value": e.effort, "name": e.display_name() }))
        .collect();
    Some(json!({
        "id": "thought_level",
        "name": "思考深度",
        "category": "thought_level",
        "type": "select",
        "currentValue": current.unwrap_or(first.effort.as_str()),
        "options": options,
    }))
}

/// 当前思考档位的共享句柄：会话侧切换档位只改这里，模型实例每次请求现读——不需要重建 agent。
pub type ReasoningHandle = Arc<RwLock<Option<ReasoningEffort>>>;

pub fn current_effort(handle: &ReasoningHandle) -> Option<ReasoningEffort> {
    handle.read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn set_effort(handle: &ReasoningHandle, effort: Option<ReasoningEffort>) {
    *handle.write().unwrap_or_else(|e| e.into_inner()) = effort;
}

/// 装配好的模型实例 + 它的思考档位句柄 + 辅助模型实例（图片描述与记忆管线共用；
/// 未配 `auxModel` 或构建失败时 `None`，调用方按「未配置辅助模型」回落主模型）。
pub struct BuiltModel {
    pub model: Arc<dyn Model>,
    pub reasoning: ReasoningHandle,
    pub aux: Option<Arc<dyn Model>>,
}

/// 按 profile 构建主力模型实例（对齐 studio factory 的分发模式）：能力与扩展参数经
/// [`ProfileModel`] 装饰器生效；`aux` 是辅助模型实例（图片描述），由装配方按 `auxModel`
/// 先行构建。`supportsToolCall=false` 的 profile 直接拒绝（ReAct 依赖工具调用）。
pub fn build_model_from_profile(
    profile: &ModelProfile,
    env: &[(String, String)],
    aux: Option<Arc<dyn Model>>,
) -> std::result::Result<BuiltModel, String> {
    if !profile.supports_tool_call() {
        return Err(format!(
            "profile `{}` 声明 supportsToolCall=false，无法驱动 agent（ReAct 依赖工具调用）",
            profile.id
        ));
    }
    build_inner(profile, env, aux)
}

/// 按 profile 构建辅助模型实例（图片描述等）：辅助模型不驱动 agent，`supportsToolCall=false`
/// 对它不是缺陷，不做主力模型那套拒绝检查；它自己就是辅助，不再嵌套辅助模型。
pub fn build_aux_model(
    profile: &ModelProfile,
    env: &[(String, String)],
) -> std::result::Result<Arc<dyn Model>, String> {
    build_inner(profile, env, None).map(|built| built.model)
}

fn build_inner(
    profile: &ModelProfile,
    env: &[(String, String)],
    aux: Option<Arc<dyn Model>>,
) -> std::result::Result<BuiltModel, String> {
    let api_key = profile.resolve_api_key(env);
    let model_id = profile.model_id();
    let url = profile.url.as_deref().map(str::trim).filter(|u| !u.is_empty());
    let inner: Arc<dyn Model> = match profile.provider_name() {
        "dashscope" => {
            let mut m = agentscope_model_dashscope::DashScopeChatModel::new(&api_key, model_id);
            if let Some(url) = url {
                m = m.with_base_url(url);
            }
            Arc::new(m)
        }
        "openai" => {
            let mut m = agentscope_model_openai::OpenAIChatModel::new(&api_key, model_id);
            if let Some(url) = url {
                m = m.with_base_url(url);
            }
            Arc::new(m)
        }
        "anthropic" => {
            let mut m = agentscope_model_anthropic::AnthropicChatModel::new(&api_key, model_id);
            if let Some(url) = url {
                m = m.with_base_url(url);
            }
            Arc::new(m)
        }
        "gemini" => {
            let mut m = agentscope_model_gemini::GeminiChatModel::new(&api_key, model_id);
            if let Some(url) = url {
                m = m.with_base_url(url);
            }
            Arc::new(m)
        }
        "ollama" => Arc::new(agentscope_model_ollama::OllamaChatModel::new(model_id)),
        other => {
            return Err(format!(
                "profile `{}` 的 provider 未知: {other}（dashscope / openai / anthropic / gemini / ollama）",
                profile.id
            ))
        }
    };
    Ok(wrap_built(inner, profile, aux))
}

/// 给已构造好的模型实例套上 profile 的缺省思考档位与 [`ProfileModel`] 装饰器。
/// `build_model_from_profile` 按用户配置经 provider 构造 `inner`；测试直接传入替身模型。
fn wrap_built(inner: Arc<dyn Model>, profile: &ModelProfile, aux: Option<Arc<dyn Model>>) -> BuiltModel {
    let reasoning: ReasoningHandle = Arc::new(RwLock::new(profile.default_effort()));
    let model = ProfileModel::wrap(inner, profile, Arc::clone(&reasoning), aux.clone());
    BuiltModel { model, reasoning, aux }
}

/// 浅合并扩展参数（后者覆盖前者同名顶层键）：profile 基础 extraBody < 当前思考档位 params
/// < 单次请求自带的 extra_body（如压缩中间件按次关思考）。全空时返回 None；请求自带的是
/// 非 object 时原样透传（尊重调用方）。
fn merge_extra_body(base: Option<&Value>, effort: Option<&Value>, request: Option<&Value>) -> Option<Value> {
    if let Some(request) = request.filter(|v| !v.is_object()) {
        return Some(request.clone());
    }
    let mut out = serde_json::Map::new();
    for layer in [base, effort, request].into_iter().flatten() {
        if let Some(object) = layer.as_object() {
            for (key, value) in object {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    (!out.is_empty()).then(|| Value::Object(out))
}

fn image_key(source: &Source) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match source {
        Source::Base64 { data, .. } => data.hash(&mut hasher),
        Source::Url { url, .. } => url.hash(&mut hasher),
    }
    hasher.finish()
}

/// 给模型实例的每次请求套上 profile 的能力与参数：
/// - 补默认 `temperature` / `max_tokens`（请求未显式给出时）；
/// - 合并 `extraBody` 与当前思考档位的 `params` 进 `GenerateOptions.extra_body`；
/// - `maxInputTokens` 覆盖 `context_window_size()`（压缩阈值）；
/// - `supportsImages=false` 时把图片块替换成文字：配了辅助模型就用它描述图片（按图片内容
///   哈希缓存，历史里的图只描述一次），否则替换成说明文字。辅助模型报错/超时不向上传播：
///   该图按「未配置辅助模型」替换成说明文字并记 warn（失败不进缓存，下一轮会重试）。
///
/// 用装饰器而非中间件：中间件只覆盖 ReAct 推理步，而记忆刷盘 / 上下文压缩直接拿同一个
/// 模型实例调用——装饰器对「经该实例的一切调用」生效。
pub struct ProfileModel {
    inner: Arc<dyn Model>,
    base_extra_body: Option<Value>,
    temperature: Option<f64>,
    max_output_tokens: Option<u32>,
    max_input_tokens: Option<usize>,
    supports_images: bool,
    reasoning: ReasoningHandle,
    aux: Option<Arc<dyn Model>>,
    aux_timeout: Duration,
    descriptions: Mutex<HashMap<u64, String>>,
}

impl ProfileModel {
    /// 没有任何需要装饰的配置时直接返回原实例。
    pub fn wrap(
        inner: Arc<dyn Model>,
        profile: &ModelProfile,
        reasoning: ReasoningHandle,
        aux: Option<Arc<dyn Model>>,
    ) -> Arc<dyn Model> {
        let base_extra_body = profile.extra_body.clone().filter(Value::is_object);
        let needs_wrap = base_extra_body.is_some()
            || profile.temperature.is_some()
            || profile.max_output_tokens.is_some()
            || profile.max_input_tokens.is_some()
            || !profile.supports_images();
        if !needs_wrap {
            return inner;
        }
        Arc::new(Self {
            inner,
            base_extra_body,
            temperature: profile.temperature,
            max_output_tokens: profile.max_output_tokens,
            max_input_tokens: profile.max_input_tokens,
            supports_images: profile.supports_images(),
            reasoning,
            aux,
            aux_timeout: AUX_TIMEOUT,
            descriptions: Mutex::new(HashMap::new()),
        })
    }

    fn apply_defaults(&self, request: &mut ChatRequest) {
        let options = &mut request.options;
        if options.temperature.is_none() {
            options.temperature = self.temperature;
        }
        if options.max_tokens.is_none() {
            options.max_tokens = self.max_output_tokens;
        }
        let effort = current_effort(&self.reasoning);
        options.extra_body = merge_extra_body(
            self.base_extra_body.as_ref(),
            effort.as_ref().and_then(|e| e.params.as_ref()),
            options.extra_body.as_ref(),
        );
    }

    async fn prepare(&self, request: &mut ChatRequest) -> Result<()> {
        self.apply_defaults(request);
        if self.supports_images {
            return Ok(());
        }
        for message in &mut request.messages {
            for block in &mut message.content {
                let source = match block {
                    ContentBlock::Image { source, .. } => source.clone(),
                    _ => continue,
                };
                let text = match &self.aux {
                    Some(aux) => self.describe(aux, source).await,
                    None => IMAGE_OMITTED_NOTE.to_owned(),
                };
                *block = ContentBlock::Text { text };
            }
        }
        Ok(())
    }

    /// 用辅助模型把图片转成文字描述（同一张图只描述一次）。永不失败：辅助模型报错、超时
    /// （[`AUX_TIMEOUT`]）都降级成与「未配置辅助���型」相同的说明文字，主力模型的请求照常
    /// 进行；失败不进缓存，下一轮再试。
    async fn describe(&self, aux: &Arc<dyn Model>, source: Source) -> String {
        let key = image_key(&source);
        if let Some(text) = self.descriptions.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return text.clone();
        }
        let message = Msg::new(
            Role::User,
            "image-describer",
            vec![
                ContentBlock::Image { source, min_pixels: None, max_pixels: None },
                ContentBlock::Text { text: DESCRIBE_PROMPT.to_owned() },
            ],
        );
        let options = GenerateOptions { max_tokens: Some(AUX_MAX_TOKENS), ..Default::default() };
        let response = match tokio::time::timeout(
            self.aux_timeout,
            aux.call(ChatRequest { messages: vec![message], options }),
        )
        .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                tracing::warn!(error = %error, "辅助模型描述图片失败，按说明文字降级");
                return IMAGE_OMITTED_NOTE.to_owned();
            }
            Err(_) => {
                tracing::warn!(
                    timeout_secs = self.aux_timeout.as_secs(),
                    "辅助模型描述图片超时，按说明文字降级"
                );
                return IMAGE_OMITTED_NOTE.to_owned();
            }
        };
        let text: String = response
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let text = if text.trim().is_empty() {
            "（辅助模型未返回描述）".to_owned()
        } else {
            text.trim().to_owned()
        };
        let text = format!("[图片内容：{text}]");
        self.descriptions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, text.clone());
        text
    }
}

#[async_trait::async_trait]
impl Model for ProfileModel {
    fn model_name(&self) -> &str {
        self.inner.model_name()
    }

    fn context_window_size(&self) -> usize {
        self.max_input_tokens
            .unwrap_or_else(|| self.inner.context_window_size())
    }

    async fn call(&self, mut request: ChatRequest) -> Result<ChatResponse> {
        self.prepare(&mut request).await?;
        self.inner.call(request).await
    }

    // 必须显式委托 call_stream：否则 trait 默认实现会退化成非流式的 call。
    async fn call_stream(&self, mut request: ChatRequest) -> Result<mpsc::Receiver<Result<ModelEvent>>> {
        self.prepare(&mut request).await?;
        self.inner.call_stream(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::model::GenerateOptions;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn profile(id: &str, provider: &str, model: &str) -> ModelProfile {
        ModelProfile {
            id: id.into(),
            provider: Some(provider.into()),
            model: Some(model.into()),
            ..Default::default()
        }
    }

    fn image_message() -> Msg {
        Msg::new(
            Role::User,
            "user",
            vec![
                ContentBlock::Image {
                    source: Source::Base64 { media_type: "image/png".into(), data: "AAA".into() },
                    min_pixels: None,
                    max_pixels: None,
                },
                ContentBlock::Text { text: "这里报错了".into() },
            ],
        )
    }

    /// 记录完整请求的模型桩（响应固定为一段文字，可当辅助模型用）。
    #[derive(Default)]
    struct CapturingModel {
        seen: Mutex<Vec<ChatRequest>>,
    }

    #[async_trait::async_trait]
    impl Model for CapturingModel {
        async fn call(&self, request: ChatRequest) -> Result<ChatResponse> {
            self.seen.lock().unwrap().push(request);
            Ok(ChatResponse::from_text("一张报错截图"))
        }
    }

    /// 调用即报错的模型桩（模拟辅助模型不可用）。
    struct FailingModel {
        calls: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl Model for FailingModel {
        async fn call(&self, _request: ChatRequest) -> Result<ChatResponse> {
            *self.calls.lock().unwrap() += 1;
            Err(agentscope_core::error::Error::Model("aux down".into()))
        }
    }

    /// 永远不返回的模型桩（模拟辅助模型挂起）。
    struct HangingModel;

    #[async_trait::async_trait]
    impl Model for HangingModel {
        async fn call(&self, _request: ChatRequest) -> Result<ChatResponse> {
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    #[test]
    fn extra_body_object_only() {
        assert_eq!(parse_extra_body(""), None);
        assert_eq!(parse_extra_body("nope"), None);
        assert_eq!(parse_extra_body("[1,2]"), None);
        assert_eq!(
            parse_extra_body(r#"{"enable_thinking":false}"#),
            Some(json!({ "enable_thinking": false }))
        );
    }

    #[test]
    fn legacy_env_folds_into_default_profile() {
        let e = env(&[
            ("AGENTSCOPE_PROVIDER", "openai"),
            ("AGENTSCOPE_MODEL", "gpt-4.1"),
            ("AGENTSCOPE_API_KEY", "sk-x"),
            ("AGENTSCOPE_BASE_URL", "https://api.example.com/v1"),
            ("AGENTSCOPE_EXTRA_BODY", r#"{"reasoning_effort":"low"}"#),
        ]);
        let profiles = profiles_from_env(&e).unwrap();
        assert_eq!(profiles.len(), 1);
        let p = &profiles[0];
        assert_eq!(p.id, "default");
        assert_eq!(p.provider_name(), "openai");
        assert_eq!(p.url.as_deref(), Some("https://api.example.com/v1"));
        assert_eq!(p.extra_body, Some(json!({ "reasoning_effort": "low" })));
        assert!(p.supports_images() && p.supports_tool_call() && p.reasoning_efforts().is_empty());
        // 缺省 provider 为 dashscope；未配置 model 则没有 profile。
        assert_eq!(profiles_from_env(&env(&[("AGENTSCOPE_MODEL", "qwen3-coder-plus")])).unwrap()[0]
            .provider_name(), "dashscope");
        assert!(profiles_from_env(&env(&[])).unwrap().is_empty());
    }

    /// WorkBuddy models.json 形态可原样解析：camelCase、字符串档位经 effortParam 映射、
    /// 对象档位带显式 params、未知字段容忍。
    #[test]
    fn workbuddy_shaped_profile_parses() {
        let raw = r#"[{
            "id": "glm-5.3", "name": "GLM-5.3", "vendor": "GLM Coding Plan",
            "url": "https://open.bigmodel.cn/api/coding/paas/v4", "apiKey": "k",
            "supportsToolCall": true, "supportsImages": false, "supportsReasoning": true,
            "maxInputTokens": 1000000, "maxOutputTokens": 131072, "onlyReasoning": true,
            "canDisableThinking": false, "someFutureField": 1,
            "reasoning": { "defaultEffort": "max", "effortParam": "reasoning_effort",
                "supportedEfforts": ["low", "high", "max",
                    {"effort": "off", "label": "关闭思考", "params": {"enable_thinking": false}}] }
        }]"#;
        let profiles = profiles_from_env(&env(&[("AGENTSCOPE_MODEL_PROFILES", raw)])).unwrap();
        let p = &profiles[0];
        assert_eq!(p.provider_name(), "openai", "JSON profile 缺省走 OpenAI 兼容协议");
        assert_eq!(p.model_id(), "glm-5.3", "model 缺省 = id");
        assert_eq!(p.display_name(), "GLM-5.3");
        assert!(!p.supports_images());
        let efforts = p.reasoning_efforts();
        let ids: Vec<&str> = efforts.iter().map(|e| e.effort.as_str()).collect();
        assert_eq!(ids, ["low", "high", "max", "off"]);
        assert_eq!(efforts[0].params, Some(json!({ "reasoning_effort": "low" })));
        assert_eq!(efforts[3].params, Some(json!({ "enable_thinking": false })));
        assert_eq!(efforts[3].display_name(), "关闭思考");
        assert_eq!(p.default_effort().map(|e| e.effort), Some("max".to_owned()));
        assert_eq!(
            p.description(),
            "GLM Coding Plan · openai/glm-5.3 · 不支持图片 · 仅推理模型 · 上下文 1.0M"
        );
        // supportsReasoning: false 忽略 reasoning。
        let mut q = p.clone();
        q.supports_reasoning = Some(false);
        assert!(q.reasoning_efforts().is_empty());
    }

    #[test]
    fn profiles_json_is_validated() {
        let base = r#"{"id":"a","provider":"dashscope","model":"qwen3-coder-plus"}"#;
        let bad = |text: &str| {
            profiles_from_env(&env(&[("AGENTSCOPE_MODEL_PROFILES", text)])).unwrap_err()
        };
        assert!(bad("[]").contains("不能为空"));
        assert!(bad("nope").contains("JSON 数组"));
        assert!(bad(&format!("[{base},{base}]")).contains("重复"));
        assert!(bad(r#"[{"id":"a","provider":"nope","model":"m"}]"#).contains("provider 未知"));
        assert!(bad(r#"[{"id":"a","extraBody":[1]}]"#).contains("extraBody 必须是 JSON object"));
        assert!(bad(r#"[{"id":"a","reasoning":{"supportedEfforts":[]}}]"#).contains("supportedEfforts 不能为空"));
        assert!(bad(r#"[{"id":"a","reasoning":{"supportedEfforts":["low","low"]}}]"#).contains("档位重复"));
        assert!(bad(r#"[{"id":"a","reasoning":{"supportedEfforts":[{"params":{}}]}}]"#).contains("JSON 数组"));
        assert!(bad(r#"[{"id":"a","reasoning":{"defaultEffort":"high","supportedEfforts":["low"]}}]"#)
            .contains("defaultEffort"));
        assert!(bad(r#"[{"id":"a","maxInputTokens":0}]"#).contains("maxInputTokens 必须是正整数"));
        assert!(bad(r#"[{"id":"a","temperature":-1}]"#).contains("temperature"));
        assert!(bad(r#"[{"id":"a","auxModel":"ghost"}]"#).contains("auxModel `ghost` 不存在"));
        assert!(bad(r#"[{"id":"a","auxModel":"a"}]"#).contains("不能指向自己"));
        assert!(bad(r#"[{"id":"a","supportsImages":false},{"id":"b","auxModel":"a"}]"#).contains("必须 supportsImages"));
        assert!(bad(r#"[{"id":"a","auxiliary":true}]"#).contains("主力模型"));
    }

    #[test]
    fn config_options_follow_profiles_and_efforts() {
        let raw = r#"[
            {"id":"glm","model":"glm-5.3","vendor":"GLM","supportsImages":false,"auxModel":"vl",
             "reasoning":{"effortParam":"reasoning_effort","supportedEfforts":["low","high"]}},
            {"id":"vl","provider":"dashscope","model":"qwen-vl-plus","auxiliary":true}
        ]"#;
        let profiles = profiles_from_env(&env(&[("AGENTSCOPE_MODEL_PROFILES", raw)])).unwrap();
        let model = model_config_option(&profiles, "glm").unwrap();
        assert_eq!(model["category"], "model");
        assert_eq!(model["currentValue"], "glm");
        let values: Vec<&str> = model["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["value"].as_str().unwrap())
            .collect();
        assert_eq!(values, ["glm"], "辅助 profile 不进下拉");
        assert!(model["options"][0]["description"].as_str().unwrap().contains("不支持图片"));

        let efforts = profiles[0].reasoning_efforts();
        let thought = thought_level_config_option(&efforts, Some("high")).unwrap();
        assert_eq!(thought["category"], "thought_level");
        assert_eq!(thought["currentValue"], "high");
        assert_eq!(thought["options"].as_array().unwrap().len(), 2);
        // 无档位不出现；缺省档位 = 第一档。
        assert!(thought_level_config_option(&profiles[1].reasoning_efforts(), None).is_none());
        assert_eq!(
            thought_level_config_option(&efforts, None).unwrap()["currentValue"],
            "low"
        );
        assert!(model_config_option(&[], "x").is_none());
    }

    #[tokio::test]
    async fn wrapper_merges_defaults_with_precedence() {
        let inner = Arc::new(CapturingModel::default());
        let mut p = profile("p", "openai", "m");
        p.extra_body = Some(json!({ "enable_thinking": true, "x": 1 }));
        p.temperature = Some(0.2);
        p.max_output_tokens = Some(4096);
        p.max_input_tokens = Some(12345);
        p.reasoning = Some(ReasoningConfig {
            default_effort: None,
            effort_param: None,
            supported_efforts: vec![EffortSpec::Full {
                effort: "high".into(),
                label: None,
                params: Some(json!({ "x": 2 })),
            }],
        });
        let built = wrap_built(inner.clone(), &p, None);
        assert_eq!(built.model.context_window_size(), 12345, "maxInputTokens 覆盖上下文窗口");
        let req = |extra_body: Option<Value>| ChatRequest {
            messages: vec![],
            options: GenerateOptions { extra_body, ..Default::default() },
        };
        built.model.call(req(None)).await.unwrap();
        built.model.call(req(Some(json!({ "x": 3 })))).await.unwrap();
        built.model.call(req(Some(json!("raw")))).await.unwrap();
        let seen = inner.seen.lock().unwrap().clone();
        assert_eq!(
            seen[0].options.extra_body,
            Some(json!({ "enable_thinking": true, "x": 2 })),
            "档位参数覆盖 profile 基础参数"
        );
        assert_eq!(
            seen[1].options.extra_body,
            Some(json!({ "enable_thinking": true, "x": 3 })),
            "单次请求自带参数优先级最高"
        );
        assert_eq!(seen[2].options.extra_body, Some(json!("raw")), "非 object 原样透传");
        assert_eq!((seen[0].options.temperature, seen[0].options.max_tokens), (Some(0.2), Some(4096)));
        // 切到无参数档位：只剩基础参数。
        set_effort(
            &built.reasoning,
            Some(ReasoningEffort { effort: "off".into(), label: None, params: None }),
        );
        built.model.call(req(None)).await.unwrap();
        assert_eq!(
            inner.seen.lock().unwrap()[3].options.extra_body,
            Some(json!({ "enable_thinking": true, "x": 1 }))
        );
        assert_eq!(current_effort(&built.reasoning).map(|e| e.effort), Some("off".into()));
    }

    #[tokio::test]
    async fn images_are_handled_when_unsupported() {
        let inner = Arc::new(CapturingModel::default());
        let mut p = profile("glm", "openai", "glm-5.3");
        p.supports_images = Some(false);
        let request = ChatRequest { messages: vec![image_message()], options: GenerateOptions::default() };

        // 没配辅助模型：替换成说明文字，其余块原样保留。
        let built = wrap_built(inner.clone(), &p, None);
        built.model.call(request.clone()).await.unwrap();
        let seen = inner.seen.lock().unwrap();
        match &seen[0].messages[0].content[0] {
            ContentBlock::Text { text } => assert!(text.contains("图片已省略"), "{text}"),
            other => panic!("expected note, got {other:?}"),
        }
        assert!(matches!(&seen[0].messages[0].content[1], ContentBlock::Text { text } if text == "这里报错了"));
        drop(seen);

        // 配了辅助模型：图片转成文字描述；同一张图走缓存，辅助模型只被调用一次。
        let aux = Arc::new(CapturingModel::default());
        let built = wrap_built(inner.clone(), &p, Some(aux.clone()));
        built.model.call(request.clone()).await.unwrap();
        built.model.call(request.clone()).await.unwrap();
        built.model.call_stream(request).await.unwrap();
        assert_eq!(aux.seen.lock().unwrap().len(), 1);
        assert_eq!(
            aux.seen.lock().unwrap()[0].options.max_tokens,
            Some(AUX_MAX_TOKENS),
            "辅助调用输出封顶"
        );
        let seen = inner.seen.lock().unwrap();
        assert!(matches!(&seen[1].messages[0].content[0], ContentBlock::Text { text } if text == "[图片内容：一张报错截图]"));
        assert!(matches!(&seen[2].messages[0].content[0], ContentBlock::Text { text } if text == "[图片内容：一张报错截图]"));
        drop(seen);

        // 支持图片且无其他配置：不包装，原实例直通。
        let inner = Arc::new(CapturingModel::default());
        let handle: ReasoningHandle = Arc::new(RwLock::new(None));
        let plain = ProfileModel::wrap(inner.clone(), &profile("vl", "openai", "gpt-4o"), handle, None);
        assert!(std::ptr::addr_eq(Arc::as_ptr(&plain), Arc::as_ptr(&inner) as *const dyn Model));
    }

    #[test]
    fn unusable_profiles_are_rejected() {
        let mut p = profile("x", "openai", "m");
        p.supports_tool_call = Some(false);
        let err = build_model_from_profile(&p, &[], None).err().expect("应失败");
        assert!(err.contains("supportsToolCall=false"), "{err}");
        let err = build_model_from_profile(&profile("x", "nope", "m"), &[], None).err().expect("应失败");
        assert!(err.contains("provider 未知"), "{err}");
        // 已知 provider 可构建（不发请求）。
        assert!(build_model_from_profile(&profile("x", "ollama", "llama3"), &[], None).is_ok());
        // 辅助模型不做工具调用：supportsToolCall=false 对它不是缺陷。
        let mut aux = profile("vl", "ollama", "llava");
        aux.supports_tool_call = Some(false);
        assert!(build_aux_model(&aux, &[]).is_ok());
    }

    /// 辅助只是辅助：辅助模型报错/挂起都不能让主力模型的请求失败，也不能无限等待——
    /// 降级成与「未配置辅助模型」相同的说明文字；失败不进缓存，下一轮会再试。
    #[tokio::test]
    async fn auxiliary_failures_never_fail_the_main_request() {
        let inner = Arc::new(CapturingModel::default());
        let mut p = profile("glm", "openai", "glm-5.3");
        p.supports_images = Some(false);
        let request = ChatRequest { messages: vec![image_message()], options: GenerateOptions::default() };
        let is_omitted_note = |request: &ChatRequest| {
            matches!(&request.messages[0].content[0], ContentBlock::Text { text } if text == IMAGE_OMITTED_NOTE)
        };

        // 辅助模型报错：主力请求照常成功；两轮都失败 → 辅助模型被调用两次（失败不缓存）。
        let aux = Arc::new(FailingModel { calls: Mutex::new(0) });
        let built = wrap_built(inner.clone(), &p, Some(aux.clone()));
        built.model.call(request.clone()).await.unwrap();
        built.model.call_stream(request.clone()).await.unwrap();
        assert_eq!(*aux.calls.lock().unwrap(), 2, "失败不进缓存，每轮重试");
        assert!(inner.seen.lock().unwrap().iter().all(is_omitted_note));

        // 辅助模型挂起：到 aux_timeout 就降级，主力请求不会被拖住。
        let inner = Arc::new(CapturingModel::default());
        let wrapped: Arc<dyn Model> = Arc::new(ProfileModel {
            inner: inner.clone(),
            base_extra_body: None,
            temperature: None,
            max_output_tokens: None,
            max_input_tokens: None,
            supports_images: false,
            reasoning: Arc::new(RwLock::new(None)),
            aux: Some(Arc::new(HangingModel)),
            aux_timeout: Duration::from_millis(20),
            descriptions: Mutex::new(HashMap::new()),
        });
        let started = std::time::Instant::now();
        wrapped.call(request).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(10), "超时后应立即降级而不是挂住");
        assert!(is_omitted_note(&inner.seen.lock().unwrap()[0]));
    }
}
