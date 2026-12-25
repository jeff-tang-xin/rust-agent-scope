//! 上下文压缩（对应 Java `memory.compaction` 包 + `middleware.CompactionMiddleware`）。
//!
//! 与 Java 一致的核心语义：
//! - 触发：消息数 ≥ `trigger_messages` 或估算 token ≥ 有效触发阈值（动态模式下
//!   阈值 = 模型窗口 − `reserved`，窗口未知时回落 [`FALLBACK_TRIGGER_TOKENS`]）；
//! - 切分：prefix（system + 合成消息）与 conversation 分离，只压缩 conversation；
//!   cutoff 按 `keep_tokens`（二分）或 `keep_messages` 确定，并回退到安全点——
//!   绝不把 ASSISTANT 工具调用与其 TOOL 结果拆到两侧；
//! - 摘要：一次辅助 LLM 调用把 prefix 蒸馏成结构化摘要（保留旧摘要一起输入，
//!   链式压缩逐次累积）；摘要消息 name 为 [`COMPACTION_SUMMARY_MSG_NAME`]，
//!   id 由内容稳定派生（重复摘要可识别）；
//! - flush：`flush_before_compact` 开启时先对新压缩的原始消息做记忆抽取
//!   （best-effort，失败不阻断压缩；旧摘要消息排除，避免重复抽取）；
//! - 提交：压缩结果写回走 [`ReActAgent::save_agent_state_for`] 的 CAS——
//!   并发变更时保存失败即放弃本次压缩（对齐 Java `canCommit` 语义）。
//!
//! 与 Java 一致的核心语义（续）：
//! - 粒度：经 [`agentscope_core::agent::IterationHook`] 挂在每轮 ReAct 迭代边界
//!   （reasoning 之前），与 Java 每轮 `onReasoning` 检查对齐；模型报上下文溢出时
//!   以 forced 配置（trigger=1/keep=1/keepTokens=0）强制压缩并同轮重试一次
//!   （对齐 Java `overflowRecovery`，溢出判定见
//!   [`agentscope_core::agent::is_context_overflow_error`]）；
//! - 轻量裁剪：摘要前先做非 LLM 的 `truncate_args`（旧消息超大工具参数截断）、
//!   `evict_large_results`（超大 tool-result 完整落盘为文件引用，可 read_file
//!   读回——对齐 Java `ToolResultEvictionMiddleware`，Rust 版经 IterationHook
//!   直接读写活状态实现）、`prune_tool_results`（旧 tool-result 首尾预览替换）
//!   与 `unload_images`（历史 Image 块换占位文本，只留最近一张——多模态视觉
//!   token 不随截图次数线性膨胀），裁剪后未触发摘要也会提交裁剪结果（对齐
//!   Java `compactStandard` 的 Step 1a/1b 与 lightweight result）。
//!
//! 与 Java 的有意差异（lib.rs 差异声明同步维护）：
//! - 自定义 `ConversationCompactionStrategy` 未复刻（Java 侧也是可选扩展）。
//! - 自定义 `ConversationCompactionStrategy` 未复刻（Java 侧也是可选扩展）。

use std::sync::Arc;

use agentscope_core::context::RuntimeContext;
use agentscope_core::message::metadata_keys::SYNTHETIC;
use agentscope_core::message::{ContentBlock, Msg, Role};
use agentscope_core::model::{ChatRequest, GenerateOptions, Model};
use serde_json::json;

use crate::memory::{MemoryFlushManager, COMPACTION_SUMMARY_MSG_NAME};

/// 模型窗口未知时的触发预算回落值（对齐 Java `FALLBACK_TRIGGER_TOKENS`）。
pub const FALLBACK_TRIGGER_TOKENS: usize = 160_000;

/// 压缩恢复包消息的固定 name：与摘要消息同款识别机制。每次压缩**替换**旧的
/// 恢复包（不累积——旧包随压缩移除，新包携带最新黑板结论与自查引导）。
pub const RECOVERY_MSG_NAME: &str = "compaction-recovery";

// ---------------------------------------------------------------------------
// token 估算（对齐 Java `TokenCounterUtil`）
// ---------------------------------------------------------------------------

const CHARS_PER_TOKEN: f64 = 2.5;
const MESSAGE_OVERHEAD: usize = 5;
const TOOL_CALL_OVERHEAD: usize = 10;
const TOOL_RESULT_OVERHEAD: usize = 8;
const OTHER_BLOCK_OVERHEAD: usize = 5;

/// 消息列表的估算 token 数（字符数 / 2.5 + 结构开销；对齐 Java `calculateToken`）。
pub fn estimate_tokens(messages: &[Msg]) -> usize {
    messages.iter().map(estimate_message_tokens as fn(&Msg) -> usize).sum()
}

fn estimate_message_tokens(msg: &Msg) -> usize {
    let mut tokens = MESSAGE_OVERHEAD;
    if !msg.name.is_empty() {
        tokens += estimate_text(&msg.name);
    }
    for block in &msg.content {
        tokens += estimate_block_tokens(block);
    }
    tokens
}

fn estimate_block_tokens(block: &ContentBlock) -> usize {
    match block {
        ContentBlock::Text { text } => estimate_text(text),
        ContentBlock::Thinking { thinking } => estimate_text(thinking),
        ContentBlock::ToolUse { name, input, .. } => {
            TOOL_CALL_OVERHEAD + estimate_text(name) + estimate_text(&input.to_string())
        }
        ContentBlock::ToolResult { name, id, output, .. } => {
            let mut tokens = TOOL_RESULT_OVERHEAD;
            tokens += estimate_text(name);
            tokens += estimate_text(id);
            for block in output {
                tokens += estimate_block_tokens(block);
            }
            tokens
        }
        _ => OTHER_BLOCK_OVERHEAD,
    }
}

fn estimate_text(text: &str) -> usize {
    (text.chars().count() as f64 / CHARS_PER_TOKEN).ceil() as usize
}

// ---------------------------------------------------------------------------
// 配置（对齐 Java `CompactionConfig` 的默认值）
// ---------------------------------------------------------------------------

/// 默认摘要提示词（对齐 Java `DEFAULT_SUMMARY_PROMPT`，结构化抽取 + 逐字保留
/// 可复用字符串 + 链式合并 + 不提及压缩步骤本身 + 紧凑度预算与命令流水排除）。
pub const DEFAULT_SUMMARY_PROMPT: &str = r#"<role>
Context Extraction Assistant
</role>

<primary_objective>
Your sole objective in this task is to extract the highest quality/most relevant context from the conversation history below.
</primary_objective>

<objective_information>
You're nearing the total number of input tokens you can accept, so you must extract the highest quality/most relevant pieces of information from your conversation history.
This context will then overwrite the conversation history presented below. Because of this, ensure the context you extract is only the most important information to continue working toward your overall goal.
</objective_information>

<instructions>
The conversation history below will be replaced with the context you extract in this step. You want to ensure that you don't repeat any actions you've already completed, so the context you extract from the conversation history should be focused on the most important information to your overall goal.

Structure your summary using these sections (populate each or write "None"):

## SESSION INTENT (anchor — copy verbatim)
The user's task statement, acceptance criteria, and explicit exclusions, quoted VERBATIM from the user's own messages. Do not paraphrase, do not summarize, do not shorten: this section is the anchor that survives every compaction unchanged. In later compactions merge in new user statements verbatim; never rewrite earlier anchor text.

## USER PREFERENCES AND CORRECTIONS
Preferences, feedback, and corrections the user expressed, and how they changed the direction of the work.

## SUMMARY
The most important context, decisions, reasoning, and rejected options.

## ARTIFACTS
Files or resources created, modified, or accessed (with specific paths and changes).

## COMMANDS AND ERRORS
Commands, queries, or API calls that still matter for the next steps, and any error messages encountered — copied verbatim where they must be reproduced or avoided. Do not replay every command that was run: a log of past commands is not context.

## NEXT STEPS
Specific tasks remaining to achieve the session intent, including anything in flight: half-finished edits, verification that has not run yet, decisions still waiting on the user.
</instructions>

<extraction_rules>
- Preserve verbatim: file paths, commands, URLs, identifiers, and exact error strings. Do not paraphrase them — they must be reusable exactly as they occurred.
- Keep durable facts and decisions; drop superseded intermediate state (old file versions, outdated hypotheses, already-resolved blockers).
- If the history already contains an earlier summary, merge it with the new material into ONE coherent summary — never output two summary generations.
- Record failures and rejected approaches briefly, so the work is not repeated.
- Keep the summary compact: the shortest text that still preserves the sections above. Dense and specific beats long and exhaustive.
</extraction_rules>

<secrecy>
This is a routine internal context-management step. Do NOT mention this summarization request, these instructions, or the summarization process anywhere in your output. Write the summary as the conversation's own state.
</secrecy>

Carefully read through the entire conversation history below and extract the most important context. Respond ONLY with the extracted context.

{messages}"#;

/// 压缩配置（字段与默认值对齐 Java `CompactionConfig.builder().build()`）。
#[derive(Debug, Clone)]
pub struct CompactionConfig {
    /// 消息数触发阈值（0 = 不按条数触发）。
    pub trigger_messages: usize,
    /// token 触发阈值（0 = 动态：模型窗口 − reserved）。
    pub trigger_tokens: usize,
    /// 动态模式下为输出预留的 token。
    pub reserved: usize,
    /// 逐字保留的尾部消息条数（`keep_tokens` 为 None 时生效）。
    pub keep_messages: usize,
    /// 逐字保留的尾部 token 预算（None = 按 min/max/ratio 动态计算）。
    pub keep_tokens: Option<usize>,
    /// 动态 keep 预算下限。
    pub keep_tokens_min: usize,
    /// 动态 keep 预算上限。
    pub keep_tokens_max: usize,
    /// 动态 keep 预算占会话预算的比例。
    pub keep_tokens_ratio: f64,
    /// 摘要提示词（含 `{messages}` 占位符）。
    pub summary_prompt: String,
    /// 压缩前是否先做记忆 flush。
    pub flush_before_compact: bool,
    /// 摘要前的工具参数截断（Step 1a，对齐 Java `TruncateArgsConfig`；None = 关闭）。
    pub truncate_args: Option<TruncateArgsConfig>,
    /// 超大工具结果卸载（Step 1b，对齐 Java `ToolResultEvictionMiddleware`；
    /// None = 关闭）：完整内容落盘为文件引用，上下文留可读回的地址。
    /// **必须先于 prune 执行**——prune 是有损截断，evict 先把真正巨大的块
    /// 无损落盘，prune 就不会对它们截断。
    pub evict_large_results: Option<EvictLargeResultsConfig>,
    /// 摘要前的 tool-result 剪枝（Step 1c，对齐 Java `PruneConfig`；None = 关闭）。
    pub prune: Option<PruneConfig>,
    /// 历史图片卸载（Step 1d；None = 关闭）：历史 Image 块换成占位文本，
    /// 只留最近 keep_recent 张——截图当轮可见、下轮卸载，多模态视觉 token
    /// 不随截图次数线性膨胀。
    pub unload_images: Option<UnloadImagesConfig>,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            // 200 条（≈100 次工具调用）：50 条对 agent 工作流过激——每次
            // 工具调用产生 tool_use+tool_result 两条消息，一轮大任务就触发，
            // 表现为「压缩太频繁」。主防线是 token 阈值（窗口−reserved），
            // 条数只是窗口未知模型（fallback 160k）的兜底。
            trigger_messages: 200,
            trigger_tokens: 0,
            reserved: 20_000,
            keep_messages: 20,
            keep_tokens: None,
            keep_tokens_min: 2_000,
            keep_tokens_max: 8_000,
            keep_tokens_ratio: 0.25,
            summary_prompt: DEFAULT_SUMMARY_PROMPT.to_string(),
            flush_before_compact: true,
            truncate_args: Some(TruncateArgsConfig::default()),
            evict_large_results: Some(EvictLargeResultsConfig::default()),
            prune: Some(PruneConfig::default()),
            unload_images: Some(UnloadImagesConfig::default()),
        }
    }
}

// ---------------------------------------------------------------------------
// 合成消息判定（对齐 Java `CompactionMiddleware.isSynthetic`）
// ---------------------------------------------------------------------------

/// 是否为运行时注入的合成消息（`Msg::METADATA_SYNTHETIC`）——prefix 侧，不参与压缩。
pub fn is_synthetic(msg: &Msg) -> bool {
    msg.metadata
        .as_ref()
        .and_then(|m| m.get(SYNTHETIC))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// 轻量裁剪配置（对齐 Java `CompactionConfig.TruncateArgsConfig` / `PruneConfig`）
// ---------------------------------------------------------------------------

/// 工具参数截断配置（Step 1a；字段与默认值对齐 Java `TruncateArgsConfig`）。
///
/// 独立于摘要触发的更低阈值：达到触发条件后，keep 窗口之前的 ASSISTANT 消息里
/// 超长的工具参数值被替换为「前 20 字符 + 截断标记」。
#[derive(Debug, Clone)]
pub struct TruncateArgsConfig {
    /// 消息数触发阈值（0 = 不按条数触发）。
    pub trigger_messages: usize,
    /// token 触发阈值（0 = 不按 token 触发）。
    pub trigger_tokens: usize,
    /// 逐字保留的尾部消息条数（`keep_tokens` 为 0 时生效）。
    pub keep_messages: usize,
    /// 逐字保留的尾部 token 预算（> 0 时优先于条数）。
    pub keep_tokens: usize,
    /// 单个工具参数值的最大字符数。
    pub max_arg_length: usize,
    /// 截断后追加的标记文本。
    pub truncation_text: String,
}

impl Default for TruncateArgsConfig {
    fn default() -> Self {
        Self {
            trigger_messages: 25,
            trigger_tokens: 40_000,
            keep_messages: 20,
            keep_tokens: 0,
            max_arg_length: 2_000,
            truncation_text: "...(argument truncated)".to_string(),
        }
    }
}

/// tool-result 剪枝配置（Step 1b；字段与默认值对齐 Java `PruneConfig`）。
///
/// 从尾部向前保护最近 `protect_tokens` 的工具输出；更早的超长结果替换为
/// 首尾预览，可剪总量达到 `minimum_tokens` 才实际执行。
#[derive(Debug, Clone)]
pub struct PruneConfig {
    /// 最近工具输出的保护 token 预算（永不剪枝）。
    pub protect_tokens: usize,
    /// 可剪 token 总量达到该值才执行剪枝。
    pub minimum_tokens: usize,
    /// 剪枝后保留的首尾预览字符数。
    pub max_output_chars: usize,
    /// 永不剪枝的工具名（如 read_file——剪掉会导致重读循环）。
    pub excluded_tools: Vec<String>,
}

impl Default for PruneConfig {
    fn default() -> Self {
        Self {
            protect_tokens: 40_000,
            minimum_tokens: 20_000,
            max_output_chars: 2_000,
            excluded_tools: vec![
                "read_file".to_string(),
                "memory_search".to_string(),
                "memory_get".to_string(),
                "session_search".to_string(),
            ],
        }
    }
}

/// 超大工具结果卸载（Step 1b，对齐 Java `ToolResultEvictionMiddleware` 的
/// 「落盘为文件引用」思想——Rust 版：完整内容落盘，上下文留可读回的地址）。
///
/// 与 prune（Step 1c）的分工：evict 处理**真正巨大的块**（无损，可 read_file
/// 读回），prune 处理中等长度的块（有损截断，中间内容丢弃）。evict 必须先于
/// prune 执行，否则 prune 先截断、evict 就拿不到完整内容了。
#[derive(Debug, Clone)]
pub struct EvictLargeResultsConfig {
    /// 单个 Text 块超过该字符数才卸载（低于此值交给 prune 截断即可）。
    pub max_chars: usize,
    /// 从尾保留的工具结果条数：当轮刚产生的结果不卸载（模型正在用它决策）。
    pub keep_recent: usize,
    /// 落盘目录（绝对路径）。`None` 时由 builder 用主工作区根解析为
    /// `<workspace>/.ox/evicted/`；仍为 None（无工作区）则关闭卸载。
    pub dir: Option<std::path::PathBuf>,
}

impl Default for EvictLargeResultsConfig {
    fn default() -> Self {
        // 20k 字符 ≈ 8k token：prune 的 maxOutputChars=2000 之上的一个量级，
        // 只有真正巨大的输出（大文件读取、长命令输出）才值得落盘。
        Self {
            max_chars: 20_000,
            keep_recent: 1,
            dir: None,
        }
    }
}

/// 历史图片卸载（Step 1d）配置：历史截图不再随上下文发送。
#[derive(Debug, Clone)]
pub struct UnloadImagesConfig {
    /// 从尾保留的图片张数：当轮刚产生的可见，更早的卸载成占位文本。
    pub keep_recent: usize,
}

impl Default for UnloadImagesConfig {
    fn default() -> Self {
        // 只留最近 1 张：模型当轮看过画面做决策，历史画面无需每轮重发。
        Self { keep_recent: 1 }
    }
}

/// 工具参数截断（Step 1a，对齐 Java `ConversationCompactor.truncateArgs`）。
///
/// 达到触发条件后，keep 窗口之前的 ASSISTANT 消息里超长的字符串参数值被
/// 截断；无改动时原样返回。
pub fn truncate_args(messages: &[Msg], config: &TruncateArgsConfig) -> Vec<Msg> {
    let total_tokens = estimate_tokens(messages);
    let triggered = (config.trigger_messages > 0 && messages.len() >= config.trigger_messages)
        || (config.trigger_tokens > 0 && total_tokens >= config.trigger_tokens);
    if !triggered {
        return messages.to_vec();
    }
    let cutoff = if config.keep_tokens > 0 {
        // token 预算 keep 窗口：从尾扫描（对齐 Java `determineTruncateCutoff`）
        let mut kept = 0usize;
        let mut cut = 0usize;
        for i in (0..messages.len()).rev() {
            let t = estimate_tokens(&messages[i..i + 1]);
            if kept + t > config.keep_tokens {
                cut = i + 1;
                break;
            }
            kept += t;
        }
        cut
    } else {
        messages.len().saturating_sub(config.keep_messages)
    };
    let mut result = Vec::with_capacity(messages.len());
    let mut changed = false;
    for (i, msg) in messages.iter().enumerate() {
        if i < cutoff && msg.role == Role::Assistant {
            match truncate_tool_use_args(msg, config) {
                Some(truncated) => {
                    changed = true;
                    result.push(truncated);
                }
                None => result.push(msg.clone()),
            }
        } else {
            result.push(msg.clone());
        }
    }
    if changed {
        result
    } else {
        messages.to_vec()
    }
}

/// 截断一条 ASSISTANT 消息里的超长工具参数值；无改动返回 `None`（对齐 Java
/// `truncateToolUseArgs`：只处理字符串值，前 20 字符 + 截断标记）。
fn truncate_tool_use_args(msg: &Msg, config: &TruncateArgsConfig) -> Option<Msg> {
    let mut changed = false;
    let mut blocks = msg.content.clone();
    for block in blocks.iter_mut() {
        if let ContentBlock::ToolUse { input, .. } = block {
            if truncate_input_value(input, config) {
                changed = true;
            }
        }
    }
    if !changed {
        return None;
    }
    let mut next = msg.clone();
    next.content = blocks;
    Some(next)
}

/// 就地截断 input 对象里的超长字符串值（对齐 Java `truncateToolUseBlock`：
/// 只截顶层字符串值，非对象/嵌套结构不动）。
fn truncate_input_value(input: &mut serde_json::Value, config: &TruncateArgsConfig) -> bool {
    let serde_json::Value::Object(map) = input else {
        return false;
    };
    let mut changed = false;
    for value in map.values_mut() {
        if let serde_json::Value::String(text) = value {
            if text.chars().count() > config.max_arg_length {
                let head: String = text.chars().take(20).collect();
                *value = serde_json::Value::String(format!("{head}{}", config.truncation_text));
                changed = true;
            }
        }
    }
    changed
}

/// tool-result 剪枝（Step 1b，对齐 Java `ConversationCompactor.pruneToolResults`）。
///
/// 从尾部向前保护最近 `protect_tokens` 的工具输出；更早的超长结果替换为
/// 首尾预览。可剪总量达到 `minimum_tokens` 才实际执行，否则原样返回。
pub fn prune_tool_results(messages: &[Msg], config: &PruneConfig) -> Vec<Msg> {
    let mut protected = 0usize;
    let mut prunable = 0usize;
    let mut to_prune: Vec<(usize, usize)> = Vec::new();
    for mi in (0..messages.len()).rev() {
        let msg = &messages[mi];
        if msg.role != Role::Tool {
            continue;
        }
        for bi in (0..msg.content.len()).rev() {
            let ContentBlock::ToolResult { name, output, .. } = &msg.content[bi] else {
                continue;
            };
            if config.excluded_tools.iter().any(|tool| tool == name) {
                continue;
            }
            let text = extract_tool_result_text(output);
            if text.trim().is_empty() {
                continue;
            }
            // 只计这一块的 token（对齐 Java `msg.withContent(List.of(tr))` 的单块估算）
            let mut single = msg.clone();
            single.content = vec![msg.content[bi].clone()];
            let tokens = estimate_tokens(&[single]);
            if protected < config.protect_tokens {
                protected += tokens;
                continue;
            }
            if text.chars().count() > config.max_output_chars {
                prunable += tokens;
                to_prune.push((mi, bi));
            }
        }
    }
    if prunable < config.minimum_tokens || to_prune.is_empty() {
        return messages.to_vec();
    }
    let mut result = messages.to_vec();
    for (mi, bi) in to_prune {
        let msg = &mut result[mi];
        if let ContentBlock::ToolResult { output, .. } = &mut msg.content[bi] {
            let text = extract_tool_result_text(output);
            let preview = prune_preview_half(&text, config.max_output_chars);
            *output = vec![ContentBlock::Text { text: preview }];
        }
    }
    result
}

/// 历史图片卸载后的占位文本（截图文件已由工具落盘，同结果文本块含路径）。
const UNLOADED_IMAGE_PLACEHOLDER: &str = "[图片已卸载：历史截图不再随上下文发送——文件已存工作区 screenshots/ 目录（同结果的文本块含路径），需要看当前画面时重新调 browser_screenshot]";

/// Step 1d 图片卸载：把 conversation 里较老的 Image 块替换成文本占位。
///
/// 截图当轮随结果回传（模型看得到画面做决策），下一轮迭代边界起从上下文
/// 移除——多模态视觉 token 随截图次数线性膨胀，历史画面模型已看过，无需
/// 每轮重发。截图文件本身已由工具落盘（`.ox*/screenshots/`），同结果的
/// 文本块含路径；需要看画面时重新调 browser_screenshot。从尾保留
/// `keep_recent` 张（当轮刚产生的可见），更早的按序卸载。
fn unload_images(messages: &[Msg], config: &UnloadImagesConfig) -> Vec<Msg> {
    let total = messages
        .iter()
        .flat_map(|m| m.content.iter())
        .map(|b| match b {
            ContentBlock::ToolResult { output, .. } => output
                .iter()
                .filter(|b| matches!(b, ContentBlock::Image { .. }))
                .count(),
            _ => 0,
        })
        .sum::<usize>();
    if total <= config.keep_recent {
        return messages.to_vec();
    }
    let mut to_unload = total - config.keep_recent;
    let mut result = Vec::with_capacity(messages.len());
    for msg in messages {
        if to_unload == 0 {
            result.push(msg.clone());
            continue;
        }
        let mut changed = false;
        let mut content = Vec::with_capacity(msg.content.len());
        for block in &msg.content {
            match block {
                ContentBlock::ToolResult {
                    id,
                    name,
                    output,
                    state,
                    execution_details,
                } => {
                    let mut new_output = Vec::with_capacity(output.len());
                    let mut block_changed = false;
                    for b in output {
                        if matches!(b, ContentBlock::Image { .. }) && to_unload > 0 {
                            to_unload -= 1;
                            changed = true;
                            block_changed = true;
                            new_output.push(ContentBlock::Text {
                                text: UNLOADED_IMAGE_PLACEHOLDER.to_string(),
                            });
                        } else {
                            new_output.push(b.clone());
                        }
                    }
                    if block_changed {
                        content.push(ContentBlock::ToolResult {
                            id: id.clone(),
                            name: name.clone(),
                            output: new_output,
                            state: state.clone(),
                            execution_details: execution_details.clone(),
                        });
                    } else {
                        content.push(block.clone());
                    }
                }
                other => content.push(other.clone()),
            }
        }
        if changed {
            result.push(Msg {
                id: msg.id.clone(),
                name: msg.name.clone(),
                role: msg.role.clone(),
                content,
                metadata: msg.metadata.clone(),
                timestamp: msg.timestamp.clone(),
                usage: msg.usage.clone(),
                generate_reason: msg.generate_reason.clone(),
            });
        } else {
            result.push(msg.clone());
        }
    }
    result
}

/// Step 1b 超大工具结果卸载：把 conversation 里较老的、超过 `max_chars` 的
/// ToolResult Text 块**完整落盘**，上下文里替换成含文件地址的占位——模型
/// 需要完整内容时用 read_file 读回（无损，对齐 Java
/// `ToolResultEvictionMiddleware` 的「落盘为文件引用」）。
///
/// 从尾保留 `keep_recent` 条工具结果（当轮刚产生的不卸载）；`dir` 未解析
/// （无工作区）时整体关闭、原样返回。落盘失败（目录不可写等）降级为该块
/// 不卸载——卸载是优化，绝不因它丢内容或阻断压缩。
fn evict_large_results(messages: &[Msg], config: &EvictLargeResultsConfig) -> Vec<Msg> {
    let Some(dir) = &config.dir else {
        return messages.to_vec();
    };
    // keep_recent 按工具结果条数保护（一条消息一个 ToolResult，等价按消息数）。
    let total = messages
        .iter()
        .filter(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
        })
        .count();
    if total <= config.keep_recent {
        return messages.to_vec();
    }
    let mut to_evict = total - config.keep_recent;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let mut result = Vec::with_capacity(messages.len());
    for msg in messages {
        if to_evict == 0 {
            result.push(msg.clone());
            continue;
        }
        let mut changed = false;
        let mut content = Vec::with_capacity(msg.content.len());
        for block in &msg.content {
            match block {
                ContentBlock::ToolResult {
                    id,
                    name,
                    output,
                    state,
                    execution_details,
                } => {
                    let mut new_output = Vec::with_capacity(output.len());
                    let mut block_changed = false;
                    for b in output {
                        match b {
                            ContentBlock::Text { text }
                                if text.chars().count() > config.max_chars && to_evict > 0 =>
                            {
                                to_evict -= 1;
                                // 落盘：{stamp}-{序号}-{工具名}.txt；冲突递增序号。
                                let tool = name
                                    .chars()
                                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                                    .collect::<String>();
                                let mut seq = 1u32;
                                let mut path =
                                    dir.join(format!("{stamp}-{seq}-{tool}.txt"));
                                while path.exists() {
                                    seq += 1;
                                    path = dir.join(format!("{stamp}-{seq}-{tool}.txt"));
                                }
                                let evicted = match std::fs::create_dir_all(dir)
                                    .and_then(|_| std::fs::write(&path, text))
                                {
                                    Ok(()) => {
                                        changed = true;
                                        block_changed = true;
                                        Some(format!(
                                            "[工具结果已卸载：原约 {} 字符的输出已存 {}——需要完整内容时用 read_file 读取该文件]",
                                            text.chars().count(),
                                            path.display()
                                        ))
                                    }
                                    // 落盘失败：降级为不卸载（保留原块，绝不丢内容）。
                                    Err(_) => None,
                                };
                                match evicted {
                                    Some(placeholder) => {
                                        new_output.push(ContentBlock::Text { text: placeholder })
                                    }
                                    None => new_output.push(b.clone()),
                                }
                            }
                            other => new_output.push(other.clone()),
                        }
                    }
                    if block_changed {
                        content.push(ContentBlock::ToolResult {
                            id: id.clone(),
                            name: name.clone(),
                            output: new_output,
                            state: state.clone(),
                            execution_details: execution_details.clone(),
                        });
                    } else {
                        content.push(block.clone());
                    }
                }
                other => content.push(other.clone()),
            }
        }
        if changed {
            result.push(Msg {
                id: msg.id.clone(),
                name: msg.name.clone(),
                role: msg.role.clone(),
                content,
                metadata: msg.metadata.clone(),
                timestamp: msg.timestamp.clone(),
                usage: msg.usage.clone(),
                generate_reason: msg.generate_reason.clone(),
            });
        } else {
            result.push(msg.clone());
        }
    }
    result
}
fn prune_preview_half(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let half = max_chars / 2;
    let head: String = text.chars().take(half).collect();
    let tail: String = text.chars().skip(count - half).collect();
    // count > max_chars 保证 removed > 0（Java 侧是 int 才需要显式判断）
    let removed = count - head.chars().count() - tail.chars().count();
    format!("{head}\n\n...({removed} chars pruned)...\n\n{tail}")
}

// ---------------------------------------------------------------------------
// ConversationCompactor（对齐 Java 同名类）
// ---------------------------------------------------------------------------

/// 会话压缩器：触发判断、安全切分、辅助摘要与压缩结果构建。
pub struct ConversationCompactor {
    model: Arc<dyn Model>,
    flush: Arc<MemoryFlushManager>,
}

/// 一次压缩的有效参数（对齐 Java `withEffective` 的派生结果）。
struct EffectiveConfig<'a> {
    trigger_tokens: usize,
    keep_tokens: usize,
    /// keep 预算是否为动态派生（`keep_tokens: None` → min/max/ratio）。
    /// 用户显式配置 `Some(n)` 时为 false——条数触发也尊重其 token 预算。
    keep_tokens_dynamic: bool,
    base: &'a CompactionConfig,
}

impl ConversationCompactor {
    pub fn new(model: Arc<dyn Model>, flush: Arc<MemoryFlushManager>) -> Self {
        Self { model, flush }
    }

    /// 向事件流上报压缩事件（无事件流的调用静默跳过；发送失败仅关闭通道，
    /// 不影响压缩本身）。
    async fn notify(
        sink: Option<&agentscope_core::agent::EventSink>,
        kind: agentscope_core::event::AgentEventKind,
    ) {
        if let Some(sink) = sink {
            let _ = sink
                .send(agentscope_core::event::AgentEvent::new(kind))
                .await;
        }
    }

    /// 压缩入口：未触发或压缩失败返回 `None`（调用方保持原状）。
    ///
    /// `conversation` 是已剥离 prefix 的对话消息；`budget` 是本次调用的会话
    /// token 预算（动态模式 = 模型窗口 − reserved，窗口未知 = FALLBACK）。
    pub async fn compact_if_needed(
        &self,
        rc: &RuntimeContext,
        conversation: &[Msg],
        config: &CompactionConfig,
        budget: usize,
        sink: Option<&agentscope_core::agent::EventSink>,
    ) -> Result<Option<Vec<Msg>>, agentscope_core::Error> {
        if conversation.is_empty() {
            return Ok(None);
        }
        let trigger = if config.trigger_tokens > 0 {
            config.trigger_tokens.min(budget).max(1)
        } else {
            budget.max(1)
        };
        let dynamic_keep = (budget as f64 * config.keep_tokens_ratio) as usize;
        let (keep, keep_dynamic) = match config.keep_tokens {
            Some(v) => (v.min(budget / 2), false),
            None => (
                config
                    .keep_tokens_max
                    .min(dynamic_keep.max(config.keep_tokens_min))
                    .min(budget / 2),
                true,
            ),
        };
        let effective = EffectiveConfig {
            trigger_tokens: trigger,
            keep_tokens: keep,
            keep_tokens_dynamic: keep_dynamic,
            base: config,
        };

        // Step 1a-1d：非 LLM 轻量裁剪（对齐 Java `compactStandard` 开头的
        // pruneToolResults(truncateArgs(...))，并扩展 Eviction 与图片卸载）；
        // 裁剪结果参与后续触发判断与切分。顺序敏感：evict（无损落盘）必须在
        // prune（有损截断）之前，否则 prune 先截断、evict 拿不到完整内容。
        let mut working: Vec<Msg> = conversation.to_vec();
        if let Some(cfg) = &config.truncate_args {
            working = truncate_args(&working, cfg);
        }
        if let Some(cfg) = &config.evict_large_results {
            working = evict_large_results(&working, cfg);
        }
        if let Some(cfg) = &config.prune {
            working = prune_tool_results(&working, cfg);
        }
        if let Some(cfg) = &config.unload_images {
            working = unload_images(&working, cfg);
        }
        let lightweight = working != conversation;

        let total_tokens = estimate_tokens(&working);
        let reason = trigger_reason(&working, total_tokens, &effective);
        if matches!(reason, TriggerReason::None) {
            // 未触发摘要：裁剪有改动则提交裁剪结果（对齐 Java lightweight result）
            return Ok(lightweight.then_some(working));
        }

        let cutoff = determine_cutoff_index(&working, total_tokens, &effective, reason);
        if cutoff == 0 {
            return Ok(lightweight.then_some(working));
        }

        // 旧摘要保留在摘要输入里（链式累积），但排除出 flush 输入避免重复抽取。
        let summary_input = &working[..cutoff];
        let tail = &working[cutoff..];

        // 压缩开始事件：摘要要调一次辅助 LLM，可能耗时数秒——前端据此显示
        // 「压缩中」，避免长时间无输出被误判为卡死。
        Self::notify(
            sink,
            agentscope_core::event::AgentEventKind::ContextCompactionStart {
                reply_id: rc.reply_id().to_string(),
            },
        )
        .await;

        if config.flush_before_compact {
            let flush_input = filter_summary_messages(summary_input);
            // best-effort：flush 失败不阻断压缩（对齐 Java onErrorResume → Mono.empty；
            // harness 无 tracing 依赖，静默降级，与 Java 一致不向调用方传播）。
            let _ = self.flush.flush_memories(rc, &flush_input).await;
        }

        let summary = self.summarize_prefix(summary_input, config).await?;
        let summary_msg = build_summary_message(&summary);
        let mut compacted = Vec::with_capacity(tail.len() + 1);
        compacted.push(summary_msg);
        compacted.extend_from_slice(tail);
        Self::notify(
            sink,
            agentscope_core::event::AgentEventKind::ContextCompactionEnd {
                reply_id: rc.reply_id().to_string(),
                detail: Some(format!(
                    "{} 条消息合并为 1 条摘要",
                    summary_input.len()
                )),
            },
        )
        .await;
        Ok(Some(compacted))
    }

    /// 一次辅助 LLM 调用把 prefix 蒸馏成摘要（对齐 Java `summarizePrefix`）。
    async fn summarize_prefix(
        &self,
        prefix: &[Msg],
        config: &CompactionConfig,
    ) -> Result<String, agentscope_core::Error> {
        if prefix.is_empty() {
            return Ok("No previous conversation history.".to_string());
        }
        let formatted = format_messages_for_summary(prefix);
        let prompt = config.summary_prompt.replace("{messages}", &formatted);
        let request = ChatRequest {
            messages: vec![Msg::user("user", prompt)],
            options: GenerateOptions::default(),
        };
        let response = self.model.call(request).await?;
        let text = response
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
            .trim()
            .to_string();
        if text.is_empty() {
            return Err(agentscope_core::Error::InvalidInput(
                "summary model returned no content".into(),
            ));
        }
        Ok(text)
    }
}

/// 压缩触发原因：决定切分方式。
enum TriggerReason {
    /// 未触发。
    None,
    /// 消息数 ≥ `trigger_messages`。
    Messages,
    /// 估算 token ≥ 阈值。
    Tokens,
}

/// 触发判断（对齐 Java `shouldCompact`），返回原因供切分选择。
fn trigger_reason(messages: &[Msg], total_tokens: usize, config: &EffectiveConfig) -> TriggerReason {
    if config.base.trigger_messages > 0 && messages.len() >= config.base.trigger_messages {
        return TriggerReason::Messages;
    }
    if config.trigger_tokens > 0 && total_tokens >= config.trigger_tokens {
        return TriggerReason::Tokens;
    }
    TriggerReason::None
}

/// 切分点：prefix（待摘要）与 tail（逐字保留）的边界（对齐 Java `determineCutoffIndex`）。
///
/// 切分方式随触发原因走：
/// - **条数触发 + 动态 keep 预算** → 按条数切（`keep_messages`），一次压到阈值
///   以内。动态 keep（8k 级）对短消息会话装得下大部分历史，token 切分每轮只
///   压掉一两条，条数永远降不到阈值以下——会话卡在震荡区，每轮都出压缩卡片。
/// - **条数触发 + 用户显式 `keep_tokens`** → 仍按 token 预算切：显式配置是
///   用户意图（如 `Some(15)` 强制小尾巴），不擅自改按条数。
/// - **token 触发** → 按 token 预算切（对齐 Java）。
/// - **forced（overflow 恢复）**：`keep_tokens = Some(0)` 非动态 → 落到
///   token 切分但 keep=0 会全压；保持原语义走条数切（`keep_messages=1`）。
fn determine_cutoff_index(
    messages: &[Msg],
    total_tokens: usize,
    config: &EffectiveConfig,
    reason: TriggerReason,
) -> usize {
    let raw = match reason {
        TriggerReason::Messages
            if config.keep_tokens_dynamic || config.keep_tokens == 0 =>
        {
            find_message_based_cutoff(messages, config.base.keep_messages)
        }
        _ => find_token_based_cutoff(messages, total_tokens, config.keep_tokens),
    };
    find_safe_cutoff_point(messages, raw)
}

/// 最早的 index 使 `messages[index:]` 的 token 数 ≤ keep（二分；对齐 Java）。
fn find_token_based_cutoff(messages: &[Msg], total_tokens: usize, keep_tokens: usize) -> usize {
    if total_tokens <= keep_tokens {
        return 0;
    }
    let mut left = 0usize;
    let mut right = messages.len();
    let mut candidate = messages.len();
    while left < right {
        let mid = (left + right) / 2;
        if estimate_tokens(&messages[mid..]) <= keep_tokens {
            candidate = mid;
            right = mid;
        } else {
            left = mid + 1;
        }
    }
    candidate.min(messages.len() - 1) // 至少保留 1 条
}

/// 逐字保留最后 `keep_messages` 条（对齐 Java `findMessageBasedCutoff`）。
fn find_message_based_cutoff(messages: &[Msg], keep_messages: usize) -> usize {
    if messages.len() <= keep_messages {
        return 0;
    }
    messages.len() - keep_messages
}

/// 回退到安全切分点：绝不把 ASSISTANT 工具调用与其 TOOL 结果拆到两侧
/// （对齐 Java `findSafeCutoffPoint`）。
fn find_safe_cutoff_point(messages: &[Msg], cutoff: usize) -> usize {
    if cutoff == 0 || cutoff >= messages.len() {
        return cutoff;
    }
    if messages[cutoff].role != Role::Tool {
        return cutoff;
    }
    // 收集 cutoff 起连续 TOOL 消息携带的工具结果 id。
    let mut tool_call_ids = Vec::new();
    let mut idx = cutoff;
    while idx < messages.len() && messages[idx].role == Role::Tool {
        for block in &messages[idx].content {
            if let ContentBlock::ToolResult { id, .. } = block {
                tool_call_ids.push(id.clone());
            }
        }
        idx += 1;
    }
    if tool_call_ids.is_empty() {
        return idx; // 无 id：跳过所有 TOOL 消息，避免孤儿结果
    }
    // 向前找发出这些调用的 ASSISTANT 消息，切在它之前。
    for i in (0..cutoff).rev() {
        if messages[i].role == Role::Assistant {
            let issues = messages[i].content.iter().any(|block| {
                matches!(block, ContentBlock::ToolUse { id, .. } if tool_call_ids.contains(id))
            });
            if issues {
                return i;
            }
        }
    }
    idx
}

// ---------------------------------------------------------------------------
// 摘要渲染与摘要消息（对齐 Java `formatMessagesForSummary` / `buildSummaryMessage`）
// ---------------------------------------------------------------------------

const SUMMARY_PREVIEW_CHARS: usize = 600;

/// 把消息渲染成人类可读文本供摘要 LLM 使用（工具调用保留名字与参数预览，
/// 工具结果保留名字、错误状态与首尾预览；对齐 Java 同名方法）。
pub fn format_messages_for_summary(messages: &[Msg]) -> String {
    messages
        .iter()
        .filter(|m| m.role != Role::System)
        .map(render_message_for_summary)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn render_message_for_summary(msg: &Msg) -> String {
    let role_label = match msg.role {
        Role::User => "Human",
        Role::Assistant => "AI",
        Role::Tool => "Tool",
        Role::System => return String::new(),
    };
    let mut parts: Vec<String> = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                parts.push(text.trim().to_string());
            }
            ContentBlock::ToolUse { name, input, .. } => {
                parts.push(format!(
                    "[tool_call: {} {}]",
                    name,
                    render_tool_args_for_summary(input)
                ));
            }
            ContentBlock::ToolResult { name, state, output, .. } => {
                let mut desc = format!("[tool_result: {name}");
                if *state == agentscope_core::message::ToolResultState::Error {
                    desc.push_str(" (error)");
                }
                desc.push(']');
                desc.push(' ');
                desc.push_str(&prune_preview(&extract_tool_result_text(output), SUMMARY_PREVIEW_CHARS));
                parts.push(desc);
            }
            _ => {}
        }
    }
    format!("{role_label}: {}", parts.join(" "))
        .trim()
        .to_string()
}

/// 参数预览：整体不超预算原样保留；超了则逐键截断（对齐 Java `renderToolArgsForSummary`）。
fn render_tool_args_for_summary(input: &serde_json::Value) -> String {
    let json = input.to_string();
    if json.chars().count() <= SUMMARY_PREVIEW_CHARS {
        return json;
    }
    match input.as_object() {
        Some(map) => {
            let inner = map
                .iter()
                .map(|(key, value)| format!("\"{key}\":{}", prune_preview(&value.to_string(), SUMMARY_PREVIEW_CHARS)))
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{inner}}}")
        }
        None => prune_preview(&json, SUMMARY_PREVIEW_CHARS),
    }
}

fn extract_tool_result_text(output: &[ContentBlock]) -> String {
    output
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 首尾保留的预览（对齐 Java `buildPrunePreview`）。
fn prune_preview(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let head = max_chars * 2 / 3;
    let tail = max_chars - head;
    let head_text: String = text.chars().take(head).collect();
    let tail_text: String = text.chars().skip(count - tail).collect();
    format!("{head_text}\n...[omitted {} chars]...\n{tail_text}", count - max_chars)
}

/// 摘要消息：USER 角色 + 固定 name + 内容稳定 id（对齐 Java `buildSummaryMessage`）。
fn build_summary_message(summary: &str) -> Msg {
    let content = format!(
        "You are continuing a conversation that has been summarized.\n\n\
A condensed summary of the conversation so far follows. Treat it as established \
background: continue the work directly — do not recap the summary, do not greet \
the user anew, and do not mention the summarization.\n\n<summary>\n{summary}\n</summary>"
    );
    let mut msg = Msg::user(COMPACTION_SUMMARY_MSG_NAME, content.clone());
    msg.id = format!(
        "{COMPACTION_SUMMARY_MSG_NAME}:{:016x}{:016x}",
        stable_hash(&content),
        content.chars().count()
    );
    msg.metadata = Some(json!({
        "context.summary_version": 1,
        "context.summary_model": "compaction",
    }));
    msg
}

/// 压缩恢复包：每次压缩提交后注入的 synthetic 消息（name = [`RECOVERY_MSG_NAME`]）。
///
/// 蓝本 §7 的「压缩恢复包 + 强制自查节点」：压缩是缓存断点，恢复包在这里
/// 刷新工作现场——黑板最近结论（conclusion/finding ≤5 条，跨会话信号，压缩
/// 摘要只覆盖本会话）+ 对照目标锚的自查引导。黑板未配置时只有引导文本。
fn build_recovery_message(blackboard: Option<&crate::blackboard::BlackboardStore>) -> Msg {
    let mut body = String::from(
        "<compaction-recovery>\n上下文刚被压缩。继续之前：\n\
         1. 对照摘要头部的任务锚（SESSION INTENT 逐字段）自查当前步骤仍在服务原目标（可调 self_review）；\n\
         2. 半途的编辑/未跑的验证先核对现场再重做，不要凭记忆重放；\n\
         3. 黑板（blackboard_read）里有跨会话的最新现场结论。\n",
    );
    if let Some(store) = blackboard {
        if let Some(board) = crate::memory::blackboard_candidates(store, 5) {
            body.push_str("\n黑板最近结论（最新在前）：\n");
            body.push_str(&board);
            body.push('\n');
        }
    }
    body.push_str("</compaction-recovery>");
    let mut msg = Msg::user(RECOVERY_MSG_NAME, body);
    msg.metadata = Some(json!({ "context.recovery_version": 1 }));
    msg
}

fn stable_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// 剔除旧摘要消息（flush 输入用；对齐 Java `filterSummaryMessages`）。
fn filter_summary_messages(messages: &[Msg]) -> Vec<Msg> {
    messages
        .iter()
        .filter(|m| m.name != COMPACTION_SUMMARY_MSG_NAME)
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// 迭代边界接线（对齐 Java CompactionMiddleware.onReasoning 每轮 prepare）
// ---------------------------------------------------------------------------

/// 迭代边界的压缩检查：直接读写本次调用的活状态（对话真相），不走管理性
/// 访问——EventLog 模式下也可用。任何失败都降级为「本次不压缩」，绝不阻断
/// 调用（对齐 Java `prepareCandidate` 的 onErrorResume → Optional.empty）。
///
/// `forced=true`（overflow 恢复，见
/// [`agentscope_core::agent::is_context_overflow_error`]）时用最激进配置
/// （trigger=1/keep=1/keepTokens=0，对齐 Java `overflowRecovery`）。
///
/// 返回压缩说明（如「57 条消息合并为 1 条摘要」）：`Ok(Some)` = 本次发生了
/// 摘要压缩（手动 `/compact` 入口据此给前端回执）；`Ok(None)` = 未触发 /
/// 无可压缩内容；`Err` = 压缩失败（如摘要模型调用出错）。
///
/// **失败必须向上传播**：此前错误被静默吞成 `None`，手动 `/compact` 把
/// `None` 渲染成绿色「完成」卡片——摘要模型失败时用户以为压缩成功，实际
/// 上下文原封未动，下一条消息立刻再次触发自动压缩（表现为「刚压缩完，
/// 输入几个字又压缩」）。迭代钩子路径自行降级（不阻断调用），手动入口
/// 据此把真实错误报给前端。
pub(crate) async fn compact_in_state(
    rc: &RuntimeContext,
    compactor: &ConversationCompactor,
    config: &CompactionConfig,
    state: &std::sync::Arc<std::sync::Mutex<agentscope_core::state::AgentState>>,
    window: usize,
    forced: bool,
    sink: Option<&agentscope_core::agent::EventSink>,
    blackboard: Option<&crate::blackboard::BlackboardStore>,
) -> Result<Option<String>, agentscope_core::Error> {
    let snapshot: Vec<Msg> = state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .context
        .clone();
    if snapshot.is_empty() {
        return Ok(None);
    }
    let (prefix, conversation): (Vec<Msg>, Vec<Msg>) = snapshot
        .iter()
        .cloned()
        .partition(|m| m.role == Role::System || is_synthetic(m));

    let budget = if window > 0 {
        window.saturating_sub(config.reserved).max(1)
    } else {
        FALLBACK_TRIGGER_TOKENS
    };
    let effective = if forced {
        CompactionConfig {
            trigger_messages: 1,
            keep_messages: 1,
            keep_tokens: Some(0),
            ..config.clone()
        }
    } else {
        config.clone()
    };

    match compactor
        .compact_if_needed(rc, &conversation, &effective, budget, sink)
        .await
    {
        Ok(Some(compacted)) => {
            // 摘要输入条数 = 对话条数 − 尾部保留条数（compacted = 摘要 1 条 + tail）。
            let merged = conversation.len().saturating_sub(compacted.len().saturating_sub(1));
            let mut guard = state.lock().unwrap_or_else(|error| error.into_inner());
            // canCommit：仅当 context 未被并发改动（对齐 Java prepare 的 equals 检查）
            if guard.context == snapshot {
                // 恢复包：压缩是缓存断点，此时刷新工作现场（黑板结论 + 自查
                // 引导）。旧恢复包（上次压缩注入的）随之移除——替换不累积。
                let recovery = build_recovery_message(blackboard);
                let mut next: Vec<Msg> = prefix
                    .into_iter()
                    .filter(|m| m.name != RECOVERY_MSG_NAME)
                    .collect();
                next.extend(
                    compacted
                        .into_iter()
                        .filter(|m| m.name != RECOVERY_MSG_NAME),
                );
                next.push(recovery);
                guard.context = next;
                Ok(Some(format!("{merged} 条消息合并为 1 条摘要")))
            } else {
                // 并发改动使压缩结果作废：如实报错，不伪装成功。此前静默丢弃
                // 却返回成功说明——手动 /compact 显示绿色完成卡片，上下文却原封
                // 未动，下一条消息立刻再次触发自动压缩。
                Err(agentscope_core::Error::InvalidInput(
                    "compaction discarded: context changed concurrently".into(),
                ))
            }
        }
        Ok(None) => Ok(None),
        // 摘要模型失败等：向上传播（手动入口报真实错误；钩子路径自行降级）。
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_msg(text: &str) -> Msg {
        Msg::user("user", text)
    }

    fn assistant_tool_call(id: &str) -> Msg {
        Msg {
            id: format!("a-{id}"),
            name: "assistant".into(),
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: id.into(),
                name: "read_file".into(),
                input: json!({}),
                state: None,
                content: None,
            }],
            metadata: None,
            timestamp: None,
            usage: None,
            generate_reason: None,
        }
    }

    fn tool_result(id: &str) -> Msg {
        Msg {
            id: format!("t-{id}"),
            name: "read_file".into(),
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                id: id.into(),
                name: "read_file".into(),
                output: vec![ContentBlock::Text { text: "ok".into() }],
                state: agentscope_core::message::ToolResultState::Success,
                execution_details: None,
            }],
            metadata: None,
            timestamp: None,
            usage: None,
            generate_reason: None,
        }
    }

    /// 带截图（文本路径 + Image 块）的工具结果消息。
    fn screenshot_msg(id: &str, tag: &str) -> Msg {
        Msg {
            id: format!("t-{id}"),
            name: "browser_screenshot".into(),
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                id: id.into(),
                name: "browser_screenshot".into(),
                output: vec![
                    ContentBlock::Text {
                        text: format!("视口截图已保存: .ox/screenshots/{tag}.png"),
                    },
                    ContentBlock::Image {
                        source: agentscope_core::message::Source::Base64 {
                            media_type: "image/png".into(),
                            data: format!("ZGF0YS17{tag}"),
                        },
                        min_pixels: None,
                        max_pixels: None,
                    },
                ],
                state: agentscope_core::message::ToolResultState::Success,
                execution_details: None,
            }],
            metadata: None,
            timestamp: None,
            usage: None,
            generate_reason: None,
        }
    }

    #[tokio::test]
    async fn unload_images_keeps_recent_and_placeholders_older() {
        // 3 张截图 + keep_recent=1：前 2 张卸载成占位，最后 1 张保留——
        // 当轮可见、历史卸载；纯轻量卸载不调摘要模型。
        let model = MockModel::new(vec![]);
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig {
            flush_before_compact: false,
            ..Default::default()
        };
        let conversation = vec![screenshot_msg("1", "a"), screenshot_msg("2", "b"), screenshot_msg("3", "c")];
        let rc = RuntimeContext::new();
        let out = compactor
            .compact_if_needed(&rc, &conversation, &config, 100_000, None)
            .await
            .unwrap()
            .expect("unload changes conversation, lightweight submit");
        assert_eq!(out.len(), 3, "卸载不删消息");
        for (i, msg) in out.iter().enumerate() {
            let blocks = match &msg.content[0] {
                ContentBlock::ToolResult { output, .. } => output,
                other => panic!("unexpected block {other:?}"),
            };
            let has_image = blocks
                .iter()
                .any(|b| matches!(b, ContentBlock::Image { .. }));
            let has_placeholder = blocks.iter().any(|b| {
                matches!(b, ContentBlock::Text { text } if text.contains("图片已卸载"))
            });
            if i < 2 {
                assert!(has_placeholder, "msg {i} 应被卸载");
                assert!(!has_image, "msg {i} 不应再带图");
            } else {
                assert!(has_image, "最后一张（当轮）应保留");
                assert!(!has_placeholder);
            }
        }
        assert!(model.requests().is_empty(), "纯轻量卸载不调摘要模型");
    }

    #[tokio::test]
    async fn evict_large_results_writes_file_and_replaces_with_reference() {
        // 3 条工具结果：第 1 条超大（落盘卸载）、第 2 条中等（不动，留给 prune）、
        // 第 3 条最近（keep_recent=1 保护）——卸载后上下文留可读回的文件地址。
        let dir = std::env::temp_dir().join(format!("evict-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let model = MockModel::new(vec![]);
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig {
            flush_before_compact: false,
            evict_large_results: Some(EvictLargeResultsConfig {
                max_chars: 100,
                keep_recent: 1,
                dir: Some(dir.clone()),
            }),
            prune: None,
            unload_images: None,
            ..Default::default()
        };
        let big = "x".repeat(500);
        let mut conversation = vec![
            user_msg("go"),
            tool_result("1"),
            tool_result("2"),
            tool_result("3"),
        ];
        // 把第 1 条的输出换成超大文本。
        if let ContentBlock::ToolResult { output, .. } = &mut conversation[1].content[0] {
            output[0] = ContentBlock::Text { text: big.clone() };
        }
        if let ContentBlock::ToolResult { output, .. } = &mut conversation[2].content[0] {
            output[0] = ContentBlock::Text { text: "y".repeat(50) };
        }
        let rc = RuntimeContext::new();
        let out = compactor
            .compact_if_needed(&rc, &conversation, &config, 100_000, None)
            .await
            .unwrap()
            .expect("evict changes conversation, lightweight submit");
        // 第 1 条（超大）→ 占位含文件地址；第 2 条（中等）不动；第 3 条（最近）不动。
        let first = match &out[1].content[0] {
            ContentBlock::ToolResult { output, .. } => match &output[0] {
                ContentBlock::Text { text } => text.clone(),
                other => panic!("unexpected {other:?}"),
            },
            other => panic!("unexpected {other:?}"),
        };
        assert!(first.contains("工具结果已卸载"), "占位文本: {first}");
        let file_path = first
            .split("已存 ")
            .nth(1)
            .and_then(|s| s.split("——").next())
            .expect("占位含路径");
        let written = std::fs::read_to_string(file_path).expect("落盘文件可读");
        assert_eq!(written, big, "落盘内容完整无损");
        let second = match &out[2].content[0] {
            ContentBlock::ToolResult { output, .. } => match &output[0] {
                ContentBlock::Text { text } => text.chars().count(),
                other => panic!("unexpected {other:?}"),
            },
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(second, 50, "低于 max_chars 的块不卸载（留给 prune）");
        let third = match &out[3].content[0] {
            ContentBlock::ToolResult { output, .. } => &output[0],
            other => panic!("unexpected {other:?}"),
        };
        assert!(
            matches!(third, ContentBlock::Text { text } if text == "ok"),
            "最近一条受 keep_recent 保护"
        );
        assert!(model.requests().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn evict_without_dir_is_noop() {
        // dir 未解析（无工作区）→ 整体关闭，超大块原样保留。
        let big = "x".repeat(500);
        let config = EvictLargeResultsConfig {
            max_chars: 100,
            keep_recent: 1,
            dir: None,
        };
        let mut conversation = vec![user_msg("go"), tool_result("1"), tool_result("2")];
        if let ContentBlock::ToolResult { output, .. } = &mut conversation[1].content[0] {
            output[0] = ContentBlock::Text { text: big.clone() };
        }
        let out = evict_large_results(&conversation, &config);
        assert_eq!(out.len(), 3);
        match &out[1].content[0] {
            ContentBlock::ToolResult { output, .. } => match &output[0] {
                ContentBlock::Text { text } => assert_eq!(*text, big),
                other => panic!("unexpected {other:?}"),
            },
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn token_estimation_matches_java_ratios() {
        // 25 字符 ≈ 10 token（2.5 字符/token）+ 消息开销 5 + name "user" 4 字符 ≈ 2。
        let msgs = vec![user_msg(&"x".repeat(25))];
        assert_eq!(estimate_tokens(&msgs), 17);
        assert_eq!(estimate_tokens(&[]), 0);
    }

    #[test]
    fn message_based_cutoff_keeps_tail() {
        let messages: Vec<Msg> = (0..10).map(|i| user_msg(&format!("m{i}"))).collect();
        assert_eq!(find_message_based_cutoff(&messages, 4), 6);
        assert_eq!(find_message_based_cutoff(&messages, 20), 0);
    }

    #[test]
    fn safe_cutoff_never_splits_tool_pairs() {
        // cutoff 落在 TOOL 结果上 → 回退到发出调用的 ASSISTANT 之前。
        let messages = vec![
            user_msg("q1"),
            assistant_tool_call("call-1"),
            tool_result("call-1"),
            user_msg("q2"),
        ];
        let raw = 2; // 落在 tool_result("call-1")
        assert_eq!(find_safe_cutoff_point(&messages, raw), 1);
        // cutoff 落在普通 USER 消息上 → 原样。
        assert_eq!(find_safe_cutoff_point(&messages, 3), 3);
        assert_eq!(find_safe_cutoff_point(&messages, 0), 0);
    }

    #[test]
    fn summary_message_is_stable_and_named() {
        let a = build_summary_message("hello");
        let b = build_summary_message("hello");
        assert_eq!(a.id, b.id, "同内容摘要 id 稳定");
        assert_eq!(a.name, COMPACTION_SUMMARY_MSG_NAME);
        assert_eq!(a.role, Role::User);
        assert!(a.text().contains("<summary>"));
    }

    #[test]
    fn filter_summary_messages_drops_only_summaries() {
        let msgs = vec![build_summary_message("s"), user_msg("q")];
        let filtered = filter_summary_messages(&msgs);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].text(), "q");
    }

    #[test]
    fn synthetic_detection() {
        let mut msg = user_msg("reminder");
        msg.metadata = Some(json!({ (SYNTHETIC): true }));
        assert!(is_synthetic(&msg));
        assert!(!is_synthetic(&user_msg("plain")));
    }

    // ---------- 端到端（compact_if_needed，MockModel 固定响应） ----------

    use agentscope_core::model::ChatResponse;
    use std::sync::Mutex;

    /// 固定响应序列的 Mock 模型（记录收到的请求供断言；pop 为 LIFO，响应倒序给）。
    struct MockModel {
        responses: Mutex<Vec<ChatResponse>>,
        requests: Mutex<Vec<ChatRequest>>,
    }

    impl MockModel {
        fn new(responses: Vec<ChatResponse>) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(responses),
                requests: Mutex::new(Vec::new()),
            })
        }

        fn requests(&self) -> Vec<ChatRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl Model for MockModel {
        async fn call(&self, request: ChatRequest) -> agentscope_core::Result<ChatResponse> {
            self.requests.lock().unwrap().push(request);
            self.responses
                .lock()
                .unwrap()
                .pop()
                .ok_or_else(|| agentscope_core::Error::Model("no more mock responses".into()))
        }
    }

    fn flush_manager(model: Arc<dyn Model>) -> Arc<MemoryFlushManager> {
        let fs: Arc<dyn crate::workspace::Filesystem> =
            Arc::new(crate::filesystem::InMemoryFilesystem::new());
        Arc::new(MemoryFlushManager::new(
            Arc::new(crate::workspace::WorkspaceManager::with_filesystem("test-ws", fs)),
            model,
        ))
    }

    #[tokio::test]
    async fn compacts_when_message_threshold_reached() {
        let model = MockModel::new(vec![ChatResponse::from_text(
            "## SESSION INTENT\nTest goal.",
        )]);
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig {
            trigger_messages: 4,
            keep_tokens: Some(15), // 每条 ~11 token：tail 只装得下 1 条
            flush_before_compact: false,
            ..Default::default()
        };
        let conversation: Vec<Msg> = (0..6).map(|i| user_msg(&format!("message {i}"))).collect();
        let rc = RuntimeContext::new();
        let compacted = compactor
            .compact_if_needed(&rc, &conversation, &config, 100_000, None)
            .await
            .unwrap()
            .expect("threshold reached, should compact");
        // summary + 1 条 tail（keep 预算 30 token 只够最后 1 条）
        assert_eq!(compacted.len(), 2);
        assert_eq!(compacted[0].name, COMPACTION_SUMMARY_MSG_NAME);
        assert!(compacted[0].text().contains("Test goal."));
        assert_eq!(compacted[1].text(), "message 5");
        // 摘要请求只含 prefix（前 4 条），不含 tail
        let reqs = model.requests();
        assert_eq!(reqs.len(), 1);
        let prompt = reqs[0].messages[0].text();
        assert!(prompt.contains("message 0"));
        assert!(prompt.contains("message 3"));
        assert!(!prompt.contains("message 5"));
    }

    #[tokio::test]
    async fn no_compaction_below_threshold() {
        let model = MockModel::new(vec![]);
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig {
            trigger_messages: 50,
            flush_before_compact: false,
            ..Default::default()
        };
        let conversation = vec![user_msg("a"), user_msg("b")];
        let rc = RuntimeContext::new();
        let result = compactor
            .compact_if_needed(&rc, &conversation, &config, 100_000, None)
            .await
            .unwrap();
        assert!(result.is_none());
        assert!(model.requests().is_empty(), "未触发不应调用摘要模型");
    }

    #[tokio::test]
    async fn empty_summary_response_is_error_not_panic() {
        let model = MockModel::new(vec![ChatResponse::from_text("   ")]);
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig {
            trigger_messages: 2,
            keep_tokens: Some(15),
            flush_before_compact: false,
            ..Default::default()
        };
        let conversation = vec![user_msg("a"), user_msg("b")];
        let rc = RuntimeContext::new();
        let result = compactor
            .compact_if_needed(&rc, &conversation, &config, 100_000, None)
            .await;
        assert!(result.is_err(), "空摘要响应应报错（调用方降级为不压缩）");
    }

    #[tokio::test]
    async fn message_trigger_with_roomy_token_budget_is_noop() {
        // 对齐 Java：cutoff<=0 时返回 lightweight result（不压缩）——
        // 消息数触发但 keep 预算装得下全部对话时，摘要反而会丢信息，不做。
        let model = MockModel::new(vec![]);
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig {
            trigger_messages: 4,
            flush_before_compact: false,
            ..Default::default()
        };
        let conversation: Vec<Msg> = (0..6).map(|i| user_msg(&format!("message {i}"))).collect();
        let rc = RuntimeContext::new();
        let result = compactor
            .compact_if_needed(&rc, &conversation, &config, 100_000, None)
            .await
            .unwrap();
        assert!(result.is_none());
        assert!(model.requests().is_empty());
    }

    #[tokio::test]
    async fn message_trigger_compacts_to_threshold_in_one_pass() {
        // 震荡场景回归：消息数触发（600 条短消息 ≥ 200）且 token 贴着动态
        // keep 预算（~9.6k > 8k）——修复前按 token 切分每轮只压掉一两条，
        // 条数永远降不到阈值以下，会话卡在震荡区、每轮都出压缩卡片；修复后
        // 条数触发按条数切，一次压到 keep_messages（20）以内。
        let model = MockModel::new(vec![ChatResponse::from_text(
            "## SESSION INTENT\nTest goal.",
        )]);
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig {
            flush_before_compact: false,
            ..Default::default()
        };
        let conversation: Vec<Msg> = (0..600).map(|i| user_msg(&format!("message {i}"))).collect();
        let rc = RuntimeContext::new();
        let compacted = compactor
            .compact_if_needed(&rc, &conversation, &config, 100_000, None)
            .await
            .unwrap()
            .expect("message threshold reached, should compact");
        // 一次压到位：摘要 1 条 + keep_messages(20) 条 tail，条数降到阈值以下。
        assert_eq!(compacted.len(), 21);
        assert_eq!(compacted[0].name, COMPACTION_SUMMARY_MSG_NAME);
        assert_eq!(compacted[1].text(), "message 580");
        assert_eq!(compacted[20].text(), "message 599");
        // 只调一次摘要模型。
        assert_eq!(model.requests().len(), 1);
    }

    #[tokio::test]
    async fn flush_runs_before_summary_when_enabled() {
        // flush 先调（pop 到第二个响应），摘要后调（pop 到第一个响应）。
        let model = MockModel::new(vec![
            ChatResponse::from_text("## SESSION INTENT\nGoal."),
            ChatResponse::from_text("- user asked things"),
        ]);
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig {
            trigger_messages: 2,
            keep_tokens: Some(15),
            flush_before_compact: true,
            ..Default::default()
        };
        let conversation = vec![user_msg("a"), user_msg("b")];
        let rc = RuntimeContext::new();
        let compacted = compactor
            .compact_if_needed(&rc, &conversation, &config, 100_000, None)
            .await
            .unwrap()
            .expect("should compact");
        assert_eq!(compacted[0].name, COMPACTION_SUMMARY_MSG_NAME);
        assert!(compacted[0].text().contains("Goal."));
        assert_eq!(model.requests().len(), 2, "flush + 摘要各一次模型调用");
    }

    // ---- Step 1a/1b：轻量裁剪（对齐 Java truncateArgs / pruneToolResults）----

    fn assistant_with_long_arg(id: &str, chars: usize) -> Msg {
        Msg {
            id: format!("a-{id}"),
            name: "assistant".into(),
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: format!("call_{id}"),
                name: "read_file".into(),
                input: json!({"path": "x".repeat(chars)}),
                state: None,
                content: None,
            }],
            metadata: None,
            timestamp: None,
            usage: None,
            generate_reason: None,
        }
    }

    fn tool_result_with_text(id: &str, name: &str, text: &str) -> Msg {
        Msg {
            id: format!("t-{id}"),
            name: name.into(),
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                id: format!("call_{id}"),
                name: name.into(),
                output: vec![ContentBlock::Text { text: text.into() }],
                state: agentscope_core::message::ToolResultState::Success,
                execution_details: None,
            }],
            metadata: None,
            timestamp: None,
            usage: None,
            generate_reason: None,
        }
    }

    #[test]
    fn truncate_args_truncates_long_values_before_keep_window() {
        // 5 条带超长参数的 ASSISTANT + 20 条 user = 25 条 → 触发（trigger_messages=25）
        // keep_messages=20 → cutoff=5 → 前 5 条 ASSISTANT 的参数被截断
        let mut messages: Vec<Msg> = (0..5)
            .map(|i| assistant_with_long_arg(&i.to_string(), 3_000))
            .collect();
        messages.extend((0..20).map(|i| user_msg(&format!("m{i}"))));
        let config = TruncateArgsConfig::default();
        let result = truncate_args(&messages, &config);
        assert_eq!(result.len(), 25);
        for msg in result.iter().take(5) {
            let ContentBlock::ToolUse { input, .. } = &msg.content[0] else {
                panic!("expect tool use");
            };
            let path = input["path"].as_str().unwrap();
            assert_eq!(path, format!("{}{}", "x".repeat(20), config.truncation_text));
        }
        // keep 窗口内的消息不动
        for i in 5..25 {
            assert_eq!(result[i], messages[i]);
        }
    }

    #[test]
    fn truncate_args_noop_below_trigger() {
        let messages = vec![assistant_with_long_arg("0", 3_000), user_msg("hi")];
        let config = TruncateArgsConfig::default();
        let result = truncate_args(&messages, &config);
        assert_eq!(result, messages);
    }

    #[test]
    fn prune_tool_results_protects_recent_and_prunes_old() {
        // 从尾向前保护最近 protect_tokens=100：尾两条（各 ~85 token）受保护，
        // 第 1 条可剪（85 ≥ minimum 20）→ 替换为首尾预览
        let big = "y".repeat(200);
        let messages = vec![
            tool_result_with_text("0", "search", &big),
            tool_result_with_text("1", "search", &big),
            tool_result_with_text("2", "search", &big),
        ];
        let config = PruneConfig {
            protect_tokens: 150, // 单块 ~102 token：尾两条累计 204 超预算，仅尾两条受保护
            minimum_tokens: 20,
            max_output_chars: 100,
            excluded_tools: vec![],
        };
        let result = prune_tool_results(&messages, &config);
        assert_eq!(result.len(), 3);
        let ContentBlock::ToolResult { output, .. } = &result[0].content[0] else {
            panic!("expect tool result");
        };
        let preview = match output.as_slice() {
            [ContentBlock::Text { text }] => text.clone(),
            other => panic!("expect single text, got {other:?}"),
        };
        assert!(preview.contains("chars pruned"));
        assert!(preview.starts_with('y') && preview.ends_with('y'));
        // 受保护的尾两条原样
        assert_eq!(result[1], messages[1]);
        assert_eq!(result[2], messages[2]);
    }

    #[test]
    fn prune_tool_results_skips_excluded_and_below_minimum() {
        let big = "y".repeat(200);
        // excluded 工具不剪
        let excluded = vec![tool_result_with_text("0", "read_file", &big)];
        let config = PruneConfig {
            protect_tokens: 0,
            minimum_tokens: 1,
            max_output_chars: 100,
            excluded_tools: vec!["read_file".into()],
        };
        assert_eq!(prune_tool_results(&excluded, &config), excluded);
        // 可剪总量低于 minimum_tokens 不剪
        let small = vec![tool_result_with_text("0", "search", &"y".repeat(30))];
        let config2 = PruneConfig {
            protect_tokens: 0,
            minimum_tokens: 10_000,
            max_output_chars: 10,
            excluded_tools: vec![],
        };
        assert_eq!(prune_tool_results(&small, &config2), small);
    }

    #[tokio::test]
    async fn compact_if_needed_submits_lightweight_prune_result() {
        // 摘要阈值（50）不触发，但参数截断阈值（5）触发 → 只提交裁剪结果，
        // 不调用摘要模型（对齐 Java lightweight result）
        let model = MockModel::new(vec![]);
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig {
            trigger_messages: 50,
            flush_before_compact: false,
            truncate_args: Some(TruncateArgsConfig {
                trigger_messages: 5,
                keep_messages: 2,
                ..Default::default()
            }),
            prune: None,
            ..Default::default()
        };
        let mut conversation: Vec<Msg> = (0..4)
            .map(|i| assistant_with_long_arg(&i.to_string(), 3_000))
            .collect();
        conversation.extend([user_msg("m4"), user_msg("m5")]);
        let rc = RuntimeContext::new();
        let result = compactor
            .compact_if_needed(&rc, &conversation, &config, 100_000, None)
            .await
            .unwrap()
            .expect("lightweight prune result should be submitted");
        assert_eq!(result.len(), 6);
        for msg in result.iter().take(4) {
            let ContentBlock::ToolUse { input, .. } = &msg.content[0] else {
                panic!("expect tool use");
            };
            assert!(input["path"].as_str().unwrap().contains("argument truncated"));
        }
        assert!(model.requests().is_empty(), "lightweight 路径不应调用摘要模型");
    }

    // ---- compact_in_state：迭代边界接线（对齐 Java 每轮 onReasoning prepare）----

    fn state_with(context: Vec<Msg>) -> std::sync::Arc<std::sync::Mutex<agentscope_core::state::AgentState>> {
        std::sync::Arc::new(std::sync::Mutex::new(agentscope_core::state::AgentState {
            context,
            ..Default::default()
        }))
    }

    #[tokio::test]
    async fn compact_in_state_writes_back_on_trigger() {
        let model = MockModel::new(vec![ChatResponse::from_text(
            "## SESSION INTENT\nTest goal.",
        )]);
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig {
            trigger_messages: 4,
            keep_tokens: Some(15),
            flush_before_compact: false,
            ..Default::default()
        };
        let state = state_with((0..6).map(|i| user_msg(&format!("message {i}"))).collect());
        let rc = RuntimeContext::new();
        let detail = compact_in_state(&rc, &compactor, &config, &state, 100_000, false, None, None)
            .await
            .unwrap();
        let guard = state.lock().unwrap();
        // 恢复包（蓝本 §7）：摘要 + tail + 恢复包。
        assert_eq!(guard.context.len(), 3);
        assert_eq!(guard.context[0].name, COMPACTION_SUMMARY_MSG_NAME);
        assert_eq!(guard.context[1].text(), "message 5");
        // 压缩说明回执：6 条对话，摘要 1 条 + 保留 1 条 → 5 条合并。
        assert_eq!(detail.as_deref(), Some("5 条消息合并为 1 条摘要"));
    }

    // ---- 压缩恢复包（蓝本 §7：任务锚逐字保留 + 恢复包 + 强制自查） ----

    #[test]
    fn summary_prompt_requires_verbatim_anchor() {
        // 任务锚逐字保留：SESSION INTENT 段必须 verbatim 引用用户原话，
        // 后续压缩只合并不改写——防漂移的根基。
        let prompt = DEFAULT_SUMMARY_PROMPT;
        assert!(prompt.contains("SESSION INTENT (anchor — copy verbatim)"));
        assert!(prompt.contains("quoted VERBATIM from the user's own messages"));
        assert!(prompt.contains("never rewrite earlier anchor text"));
    }

    #[test]
    fn recovery_message_includes_blackboard_conclusions_and_guide() {
        let dir = std::env::temp_dir().join(format!(
            "agentscope-recovery-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = crate::blackboard::BlackboardStore::new(dir.join("blackboard.json"));
        store.append("note", "a", "过程性 note").unwrap();
        store.append("conclusion", "a", "阶段 C 知识库完成").unwrap();
        let msg = build_recovery_message(Some(&store));
        assert_eq!(msg.name, RECOVERY_MSG_NAME);
        let text = msg.text();
        assert!(text.contains("<compaction-recovery>"));
        assert!(text.contains("自查"), "应有强制自查引导: {text}");
        assert!(text.contains("阶段 C 知识库完成"), "应含黑板结论: {text}");
        assert!(!text.contains("过程性 note"), "note 不进恢复包: {text}");
        // 无黑板：只有引导文本，不 panic。
        let bare = build_recovery_message(None);
        assert!(bare.text().contains("自查"));
        assert!(!bare.text().contains("黑板最近结论"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn compact_in_state_injects_and_replaces_recovery_package() {
        // 第一次压缩注入恢复包；第二次压缩旧包被替换（不累积），新包携带最新黑板。
        let model = MockModel::new(vec![
            ChatResponse::from_text("## SESSION INTENT\nFirst goal."),
            ChatResponse::from_text("## SESSION INTENT\nSecond goal."),
        ]);
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig {
            trigger_messages: 4,
            keep_tokens: Some(15),
            flush_before_compact: false,
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!(
            "agentscope-recovery-e2e-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = crate::blackboard::BlackboardStore::new(dir.join("blackboard.json"));
        store.append("conclusion", "a", "第一轮结论").unwrap();

        let state = state_with((0..6).map(|i| user_msg(&format!("message {i}"))).collect());
        let rc = RuntimeContext::new();
        compact_in_state(&rc, &compactor, &config, &state, 100_000, false, None, Some(&store))
            .await
            .unwrap()
            .expect("第一次应触发压缩");
        {
            let guard = state.lock().unwrap();
            assert_eq!(guard.context.len(), 3, "摘要 + tail + 恢复包");
            let last = guard.context.last().unwrap();
            assert_eq!(last.name, RECOVERY_MSG_NAME);
            assert!(last.text().contains("第一轮结论"));
        }

        // 第二次压缩：再塞 6 条对话（旧摘要 + 恢复包在 prefix 侧不参与压缩）。
        {
            let mut guard = state.lock().unwrap();
            for i in 0..6 {
                guard.context.push(user_msg(&format!("more {i}")));
            }
        }
        store.append("conclusion", "a", "第二轮结论").unwrap();
        compact_in_state(&rc, &compactor, &config, &state, 100_000, false, None, Some(&store))
            .await
            .unwrap()
            .expect("第二次应触发压缩");
        {
            let guard = state.lock().unwrap();
            let recoveries: Vec<&Msg> = guard
                .context
                .iter()
                .filter(|m| m.name == RECOVERY_MSG_NAME)
                .collect();
            assert_eq!(recoveries.len(), 1, "恢复包替换不累积");
            let text = recoveries[0].text();
            assert!(
                text.contains("第二轮结论") && text.contains("第一轮结论"),
                "5 条窗口内两轮结论都在: {text}"
            );
            // 最新在前：第二轮结论排在第一轮之前（list 语义）。
            let first_pos = text.find("第一轮结论").unwrap();
            let second_pos = text.find("第二轮结论").unwrap();
            assert!(second_pos < first_pos, "最新结论应排在最前: {text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn compact_in_state_forced_compacts_below_trigger() {
        // forced=true（overflow 恢复）：即使低于常规触发阈值也强制压缩到 summary+1
        let model = MockModel::new(vec![ChatResponse::from_text(
            "## SESSION INTENT\nForced goal.",
        )]);
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig {
            trigger_messages: 50, // 常规阈值远未达到
            flush_before_compact: false,
            ..Default::default()
        };
        let state = state_with((0..6).map(|i| user_msg(&format!("message {i}"))).collect());
        let rc = RuntimeContext::new();
        let detail = compact_in_state(&rc, &compactor, &config, &state, 100_000, true, None, None)
            .await
            .unwrap();
        let guard = state.lock().unwrap();
        // 恢复包：摘要 + tail + 恢复包。
        assert_eq!(guard.context.len(), 3);
        assert_eq!(guard.context[0].name, COMPACTION_SUMMARY_MSG_NAME);
        assert!(guard.context[0].text().contains("Forced goal."));
        assert_eq!(guard.context[1].text(), "message 5");
        assert!(detail.is_some());
    }

    #[tokio::test]
    async fn compact_in_state_noop_below_trigger_without_forced() {
        let model = MockModel::new(vec![]);
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig {
            trigger_messages: 50,
            flush_before_compact: false,
            ..Default::default()
        };
        let state = state_with(vec![user_msg("a"), user_msg("b")]);
        let rc = RuntimeContext::new();
        let detail = compact_in_state(&rc, &compactor, &config, &state, 100_000, false, None, None)
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().context.len(), 2);
        assert!(model.requests().is_empty());
        assert!(detail.is_none());
    }

    #[tokio::test]
    async fn chained_manual_compaction_feeds_old_summary_and_new_material() {
        // 用户路径：/compact → 介入消息（+回复）→ 再次 /compact。第二次摘要
        // 输入必须同时含旧摘要与新材料（链式累积）——否则第二次压缩蒸馏的
        // 是空上下文，模型只能吐出占位符（用户实测「就 3 个字符」的怀疑点）。
        let model = MockModel::new(vec![
            ChatResponse::from_text("## SESSION INTENT\nSecond generation."),
            ChatResponse::from_text("## SESSION INTENT\nFirst generation."),
        ]);
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig { flush_before_compact: false, ..Default::default() };
        let state = state_with((0..6).map(|i| user_msg(&format!("message {i}"))).collect());
        let rc = RuntimeContext::new();
        // 第一次手动压缩（forced）。
        let first = compact_in_state(&rc, &compactor, &config, &state, 100_000, true, None, None)
            .await
            .unwrap();
        assert!(first.is_some());
        // 介入消息 + 助手回复（压缩后的新回合）。
        {
            let mut guard = state.lock().unwrap();
            guard.context.push(user_msg("介入：改用方案B"));
            guard.context.push(Msg::new(
                Role::Assistant,
                "assistant",
                vec![ContentBlock::Text { text: "好的，改用方案B。".into() }],
            ));
        }
        // 第二次手动压缩。
        let second = compact_in_state(&rc, &compactor, &config, &state, 100_000, true, None, None)
            .await
            .unwrap();
        assert!(second.is_some());
        let requests = model.requests();
        assert_eq!(requests.len(), 2, "两次手动压缩应各调一次摘要模型: {requests:?}");
        let second_prompt = requests[1].messages[0].text();
        assert!(
            second_prompt.contains("First generation."),
            "第二次摘要输入必须含旧摘要（链式累积）: {second_prompt}"
        );
        assert!(
            second_prompt.contains("介入：改用方案B"),
            "第二次摘要输入必须含介入消息: {second_prompt}"
        );
        let guard = state.lock().unwrap();
        // 恢复包：摘要 + tail + 恢复包。
        assert_eq!(guard.context.len(), 3);
        assert!(guard.context[0].text().contains("Second generation."));
        assert_eq!(guard.context[1].text(), "好的，改用方案B。");
    }

    #[tokio::test]
    async fn compact_in_state_propagates_summary_model_error() {
        // 摘要模型失败必须报 Err，不能吞成 Ok(None)——否则手动 /compact 把
        // 失败渲染成绿色「完成」卡片，上下文原封未动，下一条消息立刻再次
        // 触发自动压缩（用户实测「刚压缩完，输入 3 个字又压缩」的根因）。
        let model = MockModel::new(vec![]); // 无响应 → call 报错
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig {
            trigger_messages: 4,
            keep_tokens: Some(15), // 尾部只装 1 条，cutoff > 0 才会调摘要模型
            flush_before_compact: false,
            ..Default::default()
        };
        let state = state_with((0..6).map(|i| user_msg(&format!("message {i}"))).collect());
        let rc = RuntimeContext::new();
        let result =
            compact_in_state(&rc, &compactor, &config, &state, 100_000, false, None, None).await;
        assert!(result.is_err(), "摘要模型失败必须向上传播: {result:?}");
        // 失败不改动上下文（保持原样，等待下次重试或手动处理）。
        assert_eq!(state.lock().unwrap().context.len(), 6);
    }

    #[tokio::test]
    async fn successful_manual_compaction_does_not_retrigger_on_small_prompt() {
        // 压缩成功后上下文只剩 摘要 + 尾部 1 条；随后一条极短用户消息
        // （3 个字符）绝不应再次触发自动压缩——触发阈值是 200 条消息或
        // ~160k token，压缩后的上下文离阈值差几个数量级。
        let model = MockModel::new(vec![ChatResponse::from_text(
            "## SESSION INTENT\nCompacted goal.",
        )]);
        let compactor = ConversationCompactor::new(model.clone(), flush_manager(model.clone()));
        let config = CompactionConfig { flush_before_compact: false, ..Default::default() };
        let state = state_with((0..60).map(|i| user_msg(&format!("message {i}"))).collect());
        let rc = RuntimeContext::new();
        let first = compact_in_state(&rc, &compactor, &config, &state, 100_000, true, None, None)
            .await
            .unwrap();
        assert!(first.is_some());
        // 恢复包：摘要 + tail + 恢复包。
        assert_eq!(state.lock().unwrap().context.len(), 3);
        // 用户输入 3 个字符的新消息。
        state.lock().unwrap().context.push(user_msg("继续吧"));
        let again = compact_in_state(&rc, &compactor, &config, &state, 100_000, false, None, None)
            .await
            .unwrap();
        assert!(again.is_none(), "压缩成功后短消息不应再触发压缩: {again:?}");
        assert_eq!(model.requests().len(), 1, "只应有一次摘要调用");
        assert_eq!(state.lock().unwrap().context.len(), 4);
    }
}
