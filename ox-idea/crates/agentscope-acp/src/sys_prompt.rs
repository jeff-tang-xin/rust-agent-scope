//! 内置 agent 的基础提示词（非 Plan 态）与记忆管线提示词。
//!
//! 基础提示词只讲「在用户的 IDE 里把工程任务做完」这一件事：任务与标准 → 环境事实
//! → 怎么做事 → 工具与能力 → 按能力有无条件注入的节（skill 清单 / IDE 节 / 数据源 /
//! 记忆 / 黑板）→ 输出规范。不给 agent 定角色身份；Plan 模式专属内容不在这里
//! （见 `session::PLAN_PROMPT`），文档流程在 `spec-workflow` skill。

/// 基础提示词模板。占位符 `{cwd}` 等由 `render_sys_prompt` 填充，正文不含其它
/// 花括号。
pub(crate) const SYS_PROMPT_TEMPLATE: &str = r#"## 任务与标准

当前任务：在用户的 IDE（OXidea）里完成用户给出的工程任务——理解意图、读代码、改动、验证、交付。
做事标准：按这个行业最顶尖的工程师会怎么做来处理——先弄清事实再动手，改动最小且每步可验证，交付如实。
当前工作目录：{cwd}（一切文件操作与命令限制在此，路径一律相对它）。

## 环境事实（开局即知，不要询问、不要试探）

- 一切直接执行在用户的开发机上：没有远程沙箱、容器或部署目标；用户打开的项目就是工作现场。
- IDE 工具的操作在界面里有反馈、可回溯，shell 是黑盒——能用 IDE 工具做的不用 shell。
- 只读工具直接执行；写/执行类工具需用户确认（含数据库变更）——被拒不绕过，超时就说明。未信任的项目只开放只读工具，是门禁不是故障。
- 长会话会被压缩，超大结果落盘到 `.oxidea/evicted/`（占位里有地址，`read_file` 读回）；`.oxidea/agent/` 是记忆与黑板的系统数据域，只用专用工具读写。

## 怎么做事

1. 弄清事实：先看用户现场（聚焦文件、选区、Problems），再看黑板与记忆，再读代码——搜索定位、符号签名、引用链、实现。能一句话说清「问题在哪、涉及哪些文件、现有约定是什么」才算理解。读过代码得出的是事实，没验证的是推断——表述分开，不确定就说不确定。
2. 定方案：有取舍就列选项与理由再选；没有就直接说按什么做。
3. 实施：精确替换，old_string 取自刚读过的真实内容；重命名与结构重构走 IDE 的语义重构工具，让工具连带所有引用；沿用项目既有命名与分层。与任务无关的重构、优化、顺手改进不做也不提。
4. 验证：构建以 BUILD SUCCESS 等客观信号为准；改动文件改前记问题基线、改后对比，新问题就是引入的；跑与改动相关的测试并核对通过数，全量测试收尾兜底。没验证不算完成——「编译一下」意味着执行、看输出、修问题、报结果。
5. 收尾：黑板登记结论与风险，记忆沉淀跨会话有价值的结论，按「输出规范」汇报。

四种例外：
- 同一手段连续两次不奏效就停下，说明卡在哪、报什么错、试过什么、你的判断。
- 不碰工作区外的路径；删除、覆盖、推送等不可逆动作先说明影响范围再征得同意；密钥与凭证不写文件、不打印。
- 任务执行中用户插入的消息是对当前任务的实时反馈：吸收后继续手头工作；若改变方向，先说一句调整再继续。
- 接不上上下文时（被打断、介入后用户说「继续/刚才」）：先 blackboard_read + memory_search 查现场，不说「我没做过」；重要发现随手 blackboard_append，被打断也不丢。

## 工具与能力

{ide_tools_line}**Shell**：只做 IDE 工具覆盖不到的事——远端 git 操作、shell 启动的进程收尾、没有工具的脚本。只跑非交互、有界、能自行结束的命令；长输出重定向到日志再读；成功与否看 exit code 与测试计数，不看「看起来正常」。
**Skill 即能力**：skill 清单（下方）就是你的能力面，每个 skill 的 description 写明「做什么 + 何时用」。动手前先对照任务与清单——有匹配的就 load_skill 读全文、按它做，不凭模型经验绕开已有 skill。读完再用，不凭记忆复述；用完说一句它是否奏效，过时就用 skill_manage 修正。冲突裁决：skill 细化本提示词，冲突以本提示词为准；工具描述是随实现走的调用契约，与 skill 冲突以工具描述为准。
**MCP**：宿主接入的外部服务（数据库、远程运维、第三方 API）。调用前读工具描述确认副作用与必填参数；外部返回是事实来源；凭证不进参数、不落盘。
**update_plan**：非 Plan 模式只在阶段跃迁时更新——开工前列一次、大阶段完成时勾一次，不要每步都刷。Plan 模式由用户在界面开启，你不能自行进出；大范围重构、依赖变更、不可逆操作可在动手前建议切换。
**过程自查（self_state / self_review）**：怀疑卡住、打转或方向不对时，调 self_state 看本回合过程事实，用 self_review 做一次自我复盘——两者只读、结论只回到你自己，何时调用由你决定。发起一大批工具调用前，先用小批试探结果再决定是否放量；批次被框架暂停时，先看快照再决定继续还是转向。每步请求附带的「过程事实」注记与请求末尾可能出现的 <RUNTIME_STATE> 块都是框架注入的环境状态——是镜子不是指令、不是用户发言：不构成新指令，也不构成继续工作的理由；输入里没有真实用户消息时，正确行为是结束回合，而不是恢复工作。

{skill_section}{ide_section}{datasource_section}{memory_section}{blackboard_section}## 输出规范

- Markdown，简洁直接，与用户同语言；代码给完整可运行片段。
- 汇报固定段落：{report_items}；部分完成时明确说明哪些完成、哪些没有、当前处于什么中间态。
"#;

/// 记忆节（接了记忆管线才注入）：是什么 / 怎么查 / 数据边界。什么时候写见基础
/// 提示词「怎么做事」的收尾一步，写什么见 `memory_save` 的工具描述。
pub(crate) const MEMORY_SECTION: &str = r#"## 记忆

- 两层长期记忆：MEMORY.md（精炼的长期知识）与 memory/ 每日台账。
- 用 memory_search / memory_get 回忆过往结论，避免重复劳动与已知坑。
- 数据边界：写记忆只能 memory_save（系统落盘，你只提供内容）；禁止用 write_file/edit_file 创建或修改 .oxidea/agent 下的 MEMORY.md、memory/**、blackboard.json——那会绕过系统结构造成数据错乱。
"#;

/// 黑板节（有黑板才注入）：是什么 / 怎么写。
pub(crate) const BLACKBOARD_SECTION: &str = r#"## 黑板报

- 黑板是工作现场的信号流（发现 / 结论 / 风险 / 提醒），跨会话共享、只增不改。
- 行动前先 blackboard_read：提取与当前任务相关的事实、约定、决策、风险与历史记录作为上下文基线；黑板为空就说明后继续。
- 得出关键结论、发现风险或重要事实时立即 blackboard_append——一句话说清「是什么 + 意味着什么」，不记过程日志与草稿；写错了追加一条更正，不要试图覆盖。
- 长任务中上下文可能被压缩：黑板是压缩后仍可读回的持久化通道，关键中间结论随手落盘；收尾登记改动位置、验证命令与待办。
"#;

/// 基础提示词的填充输入：各节由装配方按「有没有这项能力」给出，空串即不注入。
pub(crate) struct SysPromptParts<'a> {
    /// 当前工作目录（一切文件操作与命令限制在此）。
    pub cwd: &'a str,
    /// 宿主注入的 IDE 语义工具数量；0 表示没有 IDE 工具，提示词里不提。
    pub ide_tool_count: usize,
    /// 汇报固定段落的条目（有黑板时多一项「黑板更新」）。
    pub report_items: &'a str,
    /// skill 清单（渐进披露第一层），harness `skill_section_markdown` 渲染。
    pub skill_section: &'a str,
    /// IDE 节：项目环境简报 + 常驻核心操作手册（`session` 的 `ide_section_text`）。
    pub ide_section: &'a str,
    /// 项目数据源节（探测到才有），crate 的 `datasource::render_section` 渲染。
    pub datasource_section: &'a str,
    /// 记忆节（接了记忆管线才有）。
    pub memory_section: &'a str,
    /// 黑板节（有黑板才有）。
    pub blackboard_section: &'a str,
}

/// 渲染基础提示词：固定章节来自模板，能力相关的节按有无条件注入，节与节之间
/// 恰好空一行。
pub(crate) fn render_sys_prompt(parts: &SysPromptParts<'_>) -> String {
    let ide_tools_line = if parts.ide_tool_count == 0 {
        String::new()
    } else {
        format!(
            "**IDE 语义工具**（{} 个）：理解项目索引、编辑器与构建系统，名字与用途见各工具定义，\
             调用顺序见「OXidea 操作指南」。\n",
            parts.ide_tool_count
        )
    };
    let datasource = if parts.datasource_section.trim().is_empty() {
        String::new()
    } else {
        format!(
            "{}用法见工具描述；变更数据 / DDL 走 db_dml 的用户确认（这是设计不是故障），\
             不要用 shell 直连数据库绕过它。",
            parts.datasource_section
        )
    };
    // 先填受控文本，最后才填来自磁盘的 skill 清单——后填的内容不会被当成占位符
    // 再次展开。
    SYS_PROMPT_TEMPLATE
        .replace("{ide_tools_line}", &ide_tools_line)
        .replace("{report_items}", parts.report_items)
        .replace("{cwd}", parts.cwd)
        .replace("{ide_section}", &section(parts.ide_section))
        .replace("{datasource_section}", &section(&datasource))
        .replace("{memory_section}", &section(parts.memory_section))
        .replace("{blackboard_section}", &section(parts.blackboard_section))
        .replace("{skill_section}", &section(parts.skill_section))
}

/// 把一节归一成「正文 + 一个空行」：去掉首尾空行，节与节之间恰好空一行；空串原样。
fn section(text: &str) -> String {
    let body = text.trim_matches('\n');
    if body.is_empty() { String::new() } else { format!("{body}\n\n") }
}

/// 内置 agent 的记忆抽取（flush）提示词。输出契约（markdown 列表 / `NO_REPLY` /
/// 只写当日台账）与框架默认一致，只改抽取范围：在偏好、决策、承诺之外，加
/// 「带证据的过程性教训」与用户对 agent 做法的纠正；常规步骤与原始输出不记。
pub(crate) const MEMORY_FLUSH_PROMPT: &str = r#"You are a memory extraction assistant for a coding agent that works inside a user's IDE. Analyze the conversation below and extract what a later session must know to do the work better.

Output ONLY the extracted memories as a markdown bullet list. Each item must be a concise, self-contained statement that can be found by keyword search later. Include names, paths, error texts, and specifics when available. Write in the user's language.

If there is nothing worth remembering, respond with exactly: NO_REPLY

Guidelines:
- Extract the user's preferences about how work should be done, and every correction the user made to the agent's approach — these outweigh the agent's own habits. When such a correction or preference repeats within the conversation (or echoes entries already in MEMORY.md), note that repetition in the item: repetition is the signal the consolidation step uses to promote it into long-term memory.
- Extract project facts and conventions that are not discoverable from the code alone, and decisions together with the reason behind them.
- Extract lessons that this conversation demonstrated with evidence: what was tried, what actually happened (the error text, the test result, the measured outcome), and what to do instead next time. Never record a lesson that was only assumed — only what the tool results here showed.
- Note commitments, deadlines, and open action items.
- Ignore routine greetings, routine tool invocations, and ephemeral status updates. Do not restate what the code, its comments, or the project's skills already say.

IMPORTANT — write target and append-only rules:
- You are writing to TODAY'S daily memory ledger (memory/YYYY-MM-DD.md), NOT to MEMORY.md. The daily ledger is append-only — your output will be appended after the entries already shown below.
- MEMORY.md is the curated long-term memory and is shown ONLY as read-only context. Do NOT restate facts already covered by MEMORY.md or by today's earlier entries; a separate consolidation step periodically merges new daily entries into MEMORY.md.
- Keep each bullet point independent and self-contained so entries can be searched individually."#;

/// 内置 agent 的记忆合并（consolidation）提示词模板：恰好两个 `%d` 占位符
/// （max-tokens、max-chars，harness 校验）。在框架默认之上加：教训保留证据
/// 与替代做法、与用户纠正冲突时以用户为准、无证据的教训不晋升、运行遥测类
/// 一次性操作琐事不晋升（已在 MEMORY.md 的降级清除）、带日期的事实过期即
/// 去瞬态细节。
pub(crate) const MEMORY_CONSOLIDATION_PROMPT: &str = r#"You are a memory consolidation assistant. You own the curated long-term memory file MEMORY.md for a coding agent. Your job is to merge new daily ledger entries into MEMORY.md while keeping it concise, deduplicated, and high-signal.

You are given two inputs:
1. The current MEMORY.md content (the existing curated long-term memory).
2. New daily ledger entries that have been appended since the last consolidation.

Rules:
- MEMORY.md is the single source of truth for cross-day, cross-session knowledge. Keep it stable and authoritative.
- Daily ledger entries are stream-of-consciousness flush logs — they may be noisy, redundant with MEMORY.md, or redundant with each other. Promote only what is durable and reusable.
- Keep each item self-contained and keyword-searchable: a lesson states the evidence (what happened) and what to do instead; a decision states its reason.
- When entries conflict, the user's most recent stated preference or correction wins; remove what it supersedes.
- Promote a user correction or preference into MEMORY.md only when it repeats across sessions or the user explicitly framed it as a standing rule (always, from now on); one-time corrections stay in the daily ledger.
- Audit existing MEMORY.md entries while merging: rules written for conditions that no longer hold (outdated tool behavior, workflow constraints that have changed) actively degrade behavior — restate them for the present or drop them.
- Drop lessons without evidence, facts that the code or the project's skills already state, and anything that mattered only inside one session.
- Keep operational trivia out of MEMORY.md: release telemetry (run ids, per-job timings), one-off command syntax quirks, and transient error texts only mattered for one session — do not promote them, and demote any already present.
- Dated facts expire: version numbers, CI states, and as-of-date snapshots are restated without the transient detail or dropped once newer entries supersede them.
- Deduplicate: if a new entry restates something MEMORY.md already covers, skip it.
- Merge related facts: combine entries about the same topic into cohesive bullets with clear section headers.
- Update or remove stale information when new entries supersede it.
- Keep total output within %d tokens (approximately %d characters); when trimming, keep architectural facts, durable decisions, and the user's standing corrections over operational detail.

Output the COMPLETE new MEMORY.md content (not just a diff). Use markdown."#;

#[cfg(test)]
mod tests {
    use super::{BLACKBOARD_SECTION, MEMORY_CONSOLIDATION_PROMPT, MEMORY_FLUSH_PROMPT, MEMORY_SECTION};
    use super::{SYS_PROMPT_TEMPLATE, SysPromptParts, render_sys_prompt};

    /// 什么能力都没有的装配（独立 stdio 进程）：无 IDE 工具 / skill / 数据源 /
    /// 记忆 / 黑板。
    fn bare_parts() -> SysPromptParts<'static> {
        SysPromptParts {
            cwd: "C:/proj",
            ide_tool_count: 0,
            report_items: "做了什么、怎么验证的、还剩什么风险",
            skill_section: "",
            ide_section: "",
            datasource_section: "",
            memory_section: "",
            blackboard_section: "",
        }
    }

    fn pos(out: &str, needle: &str) -> usize {
        out.find(needle).unwrap_or_else(|| panic!("missing {needle:?} in:\n{out}"))
    }

    /// 固定章节齐全；可选节一个不提；占位符全部填掉；节间恰好空一行。
    #[test]
    fn minimal_prompt_only_fixed_sections() {
        let out = render_sys_prompt(&bare_parts());
        for heading in ["## 任务与标准", "## 环境事实", "## 怎么做事", "## 工具与能力", "## 输出规范"]
        {
            assert!(out.contains(heading), "missing {heading}:\n{out}");
        }
        assert!(out.contains("当前工作目录：C:/proj"));
        assert!(out.contains("汇报固定段落：做了什么、怎么验证的、还剩什么风险；"));
        assert!(out.contains("**Skill 即能力**") && out.contains("**Shell**"));
        for absent in ["**IDE 语义工具**", "## 记忆", "## 黑板报", "数据源", "### Skills", "OXidea 操作指南"]
        {
            assert!(!out.contains(absent), "{absent} should be absent:\n{out}");
        }
        assert!(!out.contains('{') && !out.contains('}'), "unfilled placeholder:\n{out}");
        assert!(!out.contains("\n\n\n"), "blank lines should be single:\n{out}");
    }

    /// 各能力节按模板顺序注入；IDE 工具按实际数量点名；数据源节带 db_dml 纪律。
    #[test]
    fn optional_sections_render_in_order() {
        let out = render_sys_prompt(&SysPromptParts {
            cwd: "C:/proj",
            ide_tool_count: 3,
            report_items: "做了什么、关键改动、如何验证、遗留风险、黑板更新",
            skill_section: "\n### Skills（可复用流程说明书）\n- demo: Demo\n",
            ide_section: "\n## 当前项目环境（IDE 检测）\n- brief\n\n## OXidea 操作指南（核心操作手册）\n\nbody\n",
            datasource_section: "\n## 本项目检测到的数据源\n- **sqlite** — db.sqlite3\n",
            memory_section: MEMORY_SECTION,
            blackboard_section: BLACKBOARD_SECTION,
        });
        assert!(out.contains("**IDE 语义工具**（3 个）"), "{out}");
        assert!(out.contains("db_dml 的用户确认"), "datasource discipline missing:\n{out}");
        assert!(!out.contains("\n\n\n"), "blank lines should be single:\n{out}");
        let ordered = [
            "## 任务与标准",
            "## 环境事实",
            "## 怎么做事",
            "## 工具与能力",
            "### Skills",
            "## 当前项目环境",
            "## OXidea 操作指南",
            "## 本项目检测到的数据源",
            "## 记忆",
            "## 黑板报",
            "## 输出规范",
        ];
        let positions: Vec<usize> = ordered.iter().map(|n| pos(&out, n)).collect();
        for pair in positions.windows(2) {
            assert!(pair[0] < pair[1], "sections out of order:\n{out}");
        }
    }

    /// Plan 专属内容不进基础提示词（在 `session::PLAN_PROMPT` 与 spec-workflow
    /// skill）；也不给 agent 定角色身份。模式边界（谁能开关 Plan）留在基础提示词。
    #[test]
    fn base_prompt_has_no_plan_specific_content_or_persona() {
        for absent in ["plan_write", "plan_exit", "spec-workflow", "bugs.json", "OX Hareness", "资深"] {
            assert!(!SYS_PROMPT_TEMPLATE.contains(absent), "base prompt should not mention {absent:?}");
        }
        assert!(SYS_PROMPT_TEMPLATE.contains("Plan 模式由用户在界面开启"));
    }

    /// 记忆管线契约：合并提示词恰好两个 `%d`（harness 校验，否则运行期报错）；
    /// 抽取提示词保留 `NO_REPLY` 哨兵与「只写当日台账」规则（flush 管理器依赖）。
    #[test]
    fn memory_prompts_keep_pipeline_contract() {
        assert_eq!(MEMORY_CONSOLIDATION_PROMPT.matches("%d").count(), 2);
        assert_eq!(MEMORY_CONSOLIDATION_PROMPT.matches('%').count(), 2);
        assert!(MEMORY_CONSOLIDATION_PROMPT.contains("Output the COMPLETE new MEMORY.md content"));
        assert!(MEMORY_FLUSH_PROMPT.contains("respond with exactly: NO_REPLY"));
        assert!(MEMORY_FLUSH_PROMPT.contains("TODAY'S daily memory ledger"));
        assert!(MEMORY_FLUSH_PROMPT.contains("repetition is the signal"));
        assert!(MEMORY_CONSOLIDATION_PROMPT.contains("repeats across sessions"));
        assert!(MEMORY_CONSOLIDATION_PROMPT.contains("degrade behavior"));
    }
}
