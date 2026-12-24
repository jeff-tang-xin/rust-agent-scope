# Claude Code 的 Prompt 引导设计研究

> 2026-12-23 核实。来源:Anthropic 官方文章 *Effective context engineering for AI agents*、官方文档 *Best practices for Claude Code*(code.claude.com/docs/en/best-practices)、docs 索引(llms.txt)、GitHub releases。CC 系统提示词全文官方未公开,本文不引用社区导出版,只引官方一手材料。

## TL;DR

CC 的 prompt 引导好,不是因为系统提示词写得漂亮(全文甚至不公开),而是因为 **prompt 被放在一个明确的分工体系里**:能保证的规则交给 harness(hook/deny/权限),prompt 只承载「模型读着有用」的判断性信息;文档再把「怎么写 prompt、什么该写什么不该写」教给用户,并且随模型进步主动退役过时建议。引导的载体是机制,不是话术。

## 一、三层引导架构

| 层 | 内容 | 谁维护 |
|---|---|---|
| 系统提示词(对模型) | 官方不公开;设计哲学公开在 context engineering 文章里 | Anthropic,随版本迭代 |
| 用户持久层(CLAUDE.md/MEMORY.md) | 分层加载、`/init` 生成、200 行/25KB 上限告警(v2.1.354)、`/context` 可验证加载 | 用户+agent |
| 教用户的层 | best-practices(方法论)、prompt-library(按任务/角色的模板库)、context-window(交互式模拟)、prompt-caching(为什么切模型会慢) | Anthropic |

## 二、机制分解(为什么好)

### 1. 「正确高度」(right altitude)理论——系统提示词的设计哲学

Anthropic 明确给出两个失败模式:①在 prompt 里硬编码复杂脆弱的逻辑(脆弱、维护成本随时间上升);②过于模糊或错误假设共享上下文(没有具体信号)。最优高度:**具体到能有效指导行为,又灵活到留给模型启发式空间**。配套原则:

- prompt 分节(XML 标签/Markdown 标题),但「格式正变得没那么重要」;
- 追求「完整勾勒预期行为的最小信息集」——minimal ≠ short;
- 方法论:先拿最小 prompt 测最好模型,按**失败模式**增量加指令和例子,不预塞。

### 2. 确定性 vs 非确定性的二分——整个引导体系的地基

best-practices 开篇就立规矩:你给 CC 的每条指令要么是**非确定性**的(prompt/CLAUDE.md/skill——模型读,「通常照做但无保证」),要么是**确定性**的(hook/deny 规则/managed settings——harness 每次强制执行)。同一件事常有两种形态:「何时算完成」= 非确定性的 `/goal`、`/code-review` vs 确定性的测试、Stop hook、CI;「能花多少钱」= effort 档位 vs `--max-budget-usd`。**不能有例外的规则不让 prompt 背**——prompt 的失败被机制兜住,机制的灵活被 prompt 补足。

### 3. 失败模式分类学——诊断式文档

「session 不如预期」被归为四类,每类指向一章解法:缺它看不到的信息 → Tell Claude what it can't see;说做完了其实没完 → Give Claude a check to run;做了绝不能做的事/漏了必须做的步骤 → Enforce with hooks;对上了但代价过高 → Change a default。文档不是功能清单,是排障手册。

### 4. CLAUDE.md 的注意力经济学

「每一行都会在每次任务上分走一点注意力,不管相不相关」。所以只放四类:**怎么确认工作**(精确的测试/类型检查/lint 命令)、**代码里误导性的地方**(到处都是但不能抄的旧模式)、**仓库里不存在的决策**(错误处理 helper 选型、部署流程)、**你已经纠正过两次的事**。`/init` 生成起点后,「工作主要是删行」;建议 200 行以内;`/context all` 可验证加载。示例文件只有三节:Commands / Conventions / Gotchas。

### 5. 教用户说范围,不说强度

「Claude 读不懂你有多期待」——想要完整版就说 `be ambitious: empty and error states, the save flow wired up...`(告诉它只有你知道的 scope),而不是 `think harder`。后者已进退役表:effort 档位才是思考强度的控制项,prompt 里的强度词只是普通文本;唯一保留的 `ultrathink` 也只影响单轮。

### 6. 过时建议的退役机制(What you can stop doing)

一张表列出「曾经正确、现在该扔」的建议,每条配失效原因:IMPORTANT/大写强调(模型进步了,强调反而导致过度应用;不能弯的规则转 hook/deny)、用 subagent 保护上下文(1M 窗口+自动压缩后不再是问题)、在 CLAUDE.md 里描述架构(**Claude 自己读仓库,只写仓库里没有的**)。结尾自我声明:「本页其他建议若开始像 busywork,多半也该进这张表」——文档会自我修正,不和旧建议一起腐化。

### 7. Interview 式需求引导

不知道自己要什么时,不用先想清楚:「Interview me until you could write the spec, then write it to SPEC.md」——Claude 用多选题追问没定的部分,直到答案能拼成 spec;然后**开新会话**从 SPEC.md 开工(干净上下文+成文的完成定义),spec 同时是之后 reviewer 的依据。把「用户需求不清」做成了产品流程。

### 8. 运行时引导(compaction 与记忆的 prompt 工程)

Compaction 提示词的调法:**先最大化 recall,再迭代 precision**;最安全的轻量压缩是清除历史深处的工具原始结果。混合检索:CLAUDE.md upfront + glob/grep just-in-time。长期任务的三个杠杆按场景选:compaction(保对话流)、结构化笔记(里程碑式迭代)、子代理(并行探索,只回 1-2k token 蒸馏摘要)。v2.1.354 还给 MEMORY.md 加了 200 行/25KB 超限告警;`/doctor prompt-audit` 会检查记忆里「让 Claude 写作变差」的规则(如 sacrifice grammar)——**prompt 质量本身被工具审计**。

## 三、对 OXidea 的借鉴(按成本排序)

1. **零成本立抄**:MEMORY.md/记忆抽取的准入标准改成「纠正过两次才记」(现在 flush 每轮跑、门槛低);给记忆合并提示词加 prompt-audit 视角(审查会让模型行为变差的旧规则)。
2. **提示词自查**:对照「确定性/非确定性二分」,排查我们的 sys_prompt 是否在用 prompt 承载本该 harness 兜底的「必须」级规则(权限、配对、终态);对照「正确高度」,删掉过度具体或过度模糊的段落(v0.0.9 已删到 52%,方向一致,可再按这两个失败模式过一遍)。
3. **文档层**:失败模式分类学 + 退役表是可直接套用的文档结构;引导要教「说 scope 不说强度」这类随模型演进的判断。
4. **远期**:prompt-library(按任务/角色标签的模板库)、`/context` 式的加载可视化(我们现在只有 token 估算,没有「哪块内容占了多少」的展示)。

## 四、边界与未读

- CC 系统提示词全文未公开,本文不引用社区导出版(非一手);prompt 引导的「模型侧」结论均来自官方公开的设计哲学文章。
- `memory.md`(CLAUDE.md 分层细则)、`prompt-library.md`、`context-window.md` 三个文档页只读了索引摘要,未逐行核全文;需要时可抓 `code.claude.com/docs/en/memory.md` 等补。

## 来源

- https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents(Applied AI 团队,2025)
- https://code.claude.com/docs/en/best-practices(现行版本,含 What you can stop doing)
- https://code.claude.com/docs/llms.txt(文档索引)
- https://api.github.com/repos/anthropics/claude-code/releases(v2.1.346-357)
- 本仓库快照:`.oxidea/tmp/cc-eng-context.txt`、`cc-eng-bp.txt`、`cc-llms-index.txt`、`cc-releases.txt`
