# Agent 能力面规范审视:skill / MCP / system_prompt / tool / 流程

> 2026-12-23。方法:以前几轮沉淀的 CC(Claude Code)规范为基线——prompt 八条机制(正确高度、确定性/非确定性二分、最小信息集、注意力经济学、说 scope 不说强度、退役表、Interview 式需求、compaction recall→precision)+ skill/MCP 引导机制(渐进披露、声明化权限、可用性矩阵诚实、变更仪式、故障文档化)。逐维对照本仓库现状,结论基于当日读到的代码与测试,标注文件与行号。

## 一、总览矩阵

| 维度 | 现状结论 | 最大差距 | 优先级 |
|---|---|---|---|
| system_prompt | 基本合规(本轮已修三处) | PLAN_PROMPT 未按「失败模式」组织;无 compaction 提示词调优 | P2 |
| skill | 体系合规,安全扫描比 CC 更成体系 | L1 描述无长度上限、无「关键用例前置」指引;外置 skill 10 个 description 缺「何时用」 | P0 |
| tool | 描述结构化、边界清晰、有防漂移契约;同名工具遮蔽机制已存在(见 §四 审计更正) | ~~同名工具选择规则只在提示词层~~ 评审误报,审计中更正 | 已解决 |
| MCP | 客户端信任分级合理、失败语义正确 | 无检索层(tool search)、无声明化交互元数据(requiresUserInteraction) | P1 |
| 流程规范 | 权限分层贯穿、契约测试护栏两层 | L1 上限已落地、同名遮蔽机制已有、注册规范文档已补(见 §八 落地记录) | 已解决 |

## 二、system_prompt

**合规项**:
- 基础提示词(`sys_prompt.rs` SYS_PROMPT_TEMPLATE)结构 = CC「最小信息集」实践:任务与标准 → 环境事实(只放「看不见的」知识)→ 怎么做事(流程启发式,非脆逻辑)→ 工具与能力 → 条件节(能力有无决定注入)→ 输出规范;无角色身份(有测试 `base_prompt_has_no_plan_specific_content_or_persona` 锁定)。
- 本轮已按 CC 规范落地:过程自查段精简(删枚举性冗余,保行为规则)、记忆晋升门槛(repeated/standing rule)、prompt-audit(失效旧规则审计)。
- 条件注入(`render_sys_prompt` + `SysPromptParts`)即 CC 的渐进披露:无记忆管线就不注入记忆节,协议不引导模型调不存在的工具(`manage_available=false` 降级指引,skill.rs L388-396)。
- 防漂移契约测试锁定关键文本(`memory_prompts_keep_pipeline_contract`、手册↔工具名互锁),防止提示词腐烂——CC 没做到这个程度的机制化。

**差距**:
- PLAN_PROMPT(session.rs L712-721)本身精炼,但没有按 CC 的「失败模式分类学」组织——可加一句「计划被驳回时,常见原因是哪一步查得不够」式的诊断映射(低优先,现文案已够用)。
- compaction 提示词在 harness 框架层(compaction.rs),未按 CC「先 recall 后 precision」调法审视——属于框架通用行为,改动影响所有宿主,建议单独立项。

## 三、skill

**合规项**:
- L1 契约:`skill_section_markdown`(skill.rs L363)恒输出 `name: description`,内置分组带模式标注(spec-workflow [plan 模式]);`disable-model-invocation: true` 不进 L1;同名外置优先,与 load_skill「仓库优先、内置兜底」一致。
- **安全扫描比 CC 成体系**(skill.rs 后半):SkillSecurityScanner 按模式扫描危险命令(`dest-rm-rf-root`、`obf-curl-pipe-shell`)、提示词注入(`inj-ignore-prev`),带行号报告;TrustLevel(Builtin/Trusted/Community/AgentCreated)× Verdict(Safe/Caution/Dangerous)安装策略矩阵有测试锁定。CC 只对部分 connector skills 扫描且明说不覆盖其余——我们的矩阵是全量策略。
- 两层手册(常驻核心 + 7 个场景手册按需 load_skill)与 CC 的「元数据常驻、正文渐进披露」同构;`scenario_skills_parse_and_are_indexed` 保证索引守恒。

**差距(P0)**:
1. **L1 描述无长度上限**:CC 为 1,536 字符(skillListingMaxDescChars 可配),超限截断且「关键用例放最前」写入 Troubleshooting。我们超限行为未定义——长 description 会无声撑爆 L1。建议:`skill_section_markdown` 加硬上限 + 截断标记;`skill_manage` 引导文案与内置模板加「description 首句写何时用,关键用例前置」。
2. **外置 skill description 质量**:用户级 39 个中 10 个缺「何时用」(2026-12-09 盘点,改写文案已交付待用户拷回)。这是用户侧动作,机制侧可加:load_skill 命中多个 skill 时提示 description 缺「何时用」的 skill 补写(可选)。

## 四、tool

**合规项**:
- 描述结构化:IDE 侧(ide-host mcp/,JetBrains 移植注释规范)英文描述写清能力边界、默认值、上限(read_file:2000/5000 行、2000 字符行截断带标记);参数校验错误信息可操作(limit must be <= 5000、missing required string parameter)。
- 输出截断+续读指引(bounded_listing:条数上限+16K 字符+续读指引)——CC 的「截断必须告诉模型」实践已落地。
- 权限面机制化:read_only 标志进权限白名单;BUILTIN_ONLY 边界(内置专属工具对外部 MCP client 不可见);tool-scope.json 项目级覆盖(builtinOnly/allowExternal)。
- **防漂移契约测试是亮点**(mcp/mod.rs 测试):①副作用工具(!read_only)必须被手册覆盖,否则红;②手册反引号 snake_case 标识必须真实存在(含 KNOWN_NON_IDE_TOOLS 白名单)。提示词与工具面的同步从「靠自觉」变成「靠 CI」。

**差距(落地审计更正)**:
1. ~~两套同名工具(P0)~~ **评审误报,审计更正**:重新查证发现装配层机制**已存在**——session.rs `assemble_agent`(L760-787)注册 harness 文件工具前先收集 IDE 工具名清单,同名(read_file/edit_file)显式跳过,并把 write_file→create_new_file、grep_files→search_text/search_regex、glob_files→search_file、list_files→list_directory_tree 一并收敛,注释明确「fs 层全部工具不进内置 agent 工具面…harness 未来新增、IDE 未覆盖的工具仍会照常注册」。机制层决策已在,与提示词层表述互补。教训:**差距判定必须先查装配代码,不能只看提示词与手册**。
2. ~~交互元数据未声明化(P1)~~ **实现方式修正,已落地**:core Tool trait 已有 `check_permissions` 自检(tool.rs L320-330,返回 `Some` 即终审、bypass-immune,排在裁决链④,BYPASS 兜底⑥之前;测试 `tool_require_approval_beats_allow_rule` 证实)——无需新增元数据字段。直接给 db_dml(agentscope-db lib.rs)与 ssh_exec(ide-host ox_ssh_tools.rs)补自检返回 `RequireApproval`,即修复「bypass 模式跳过确认」的既有遗留(黑板 #85)。两者已补。

## 五、MCP

**合规项**:
- 客户端(agentscope-mcp,rmcp 3.13):命名 `mcp__<server>__<tool>` 与 CC 一致;信任分级正确——`trusted: true` 且 server 自述 readOnlyHint 才免确认,「server 自述仅是提示不是保证」(tool.rs L3-5 注释),默认走宿主 HITL;MCP 层失败以 error 结果回传不中断对话循环(tool.rs L70-78)——与 CC「失败是模型可调整的信号」同语义。
- 双层目录(用户级+项目级覆盖)、单 server 失败不阻断其它(session.rs connect_mcp)。
- 对外暴露侧(ide-host mcp/ 把 IDE 工具暴露成 server)与接入侧分离清晰,勿混淆。

**差距(与 2026-12-09 借鉴优先级一致,维持不变)**:
- 无检索层:外部 MCP 工具描述常驻 L1。CC 的 tool search(常驻 4,096/检索 16,384 双层限额)在工具膨胀前不必做——穷版(文本检索注入)已有设计共识,P2。
- 无 elicitation、无 resources deny 面、无 prompts 转命令、无 skills over MCP——均 P2,按 CC GA 后形态再对标。

## 六、流程规范

**合规项**:
- 权限分层贯穿:只读直执行、写/执行 HITL、未信任项目只读门禁——提示词(环境事实节)、机制(权限层)、手册(「权限分层」条)三处一致。
- 提示词↔工具↔手册三方的同步有 CI 护栏(防漂移契约测试两层),这是比 CC 更强的流程规范。
- 记忆管线闭环:flush(流水+重复性信号)→ consolidation(晋升门槛+audit)→ MEMORY.md(常驻)——本轮补齐了 CC「纠正过两次才入常驻」的标准。

**差距(P1)**:
- 上述规范散在代码注释与本报告,无一份「agent 能力面规范」文档沉淀约定(工具描述怎么写、描述上限、同名工具优先级、新工具注册 checklist)。建议把本报告 §三/§四 的 P0 规则落进 docs/ 作为注册规范,新工具 PR 按此自检。

## 七、建议排序

| 优先级 | 事项 | 改动面 |
|---|---|---|
| ✅ 已落地 | L1 描述硬上限(SKILL_DESC_MAX_CHARS=512)+截断+「何时用/关键用例前置」指引 | skill.rs、tools_skill.rs |
| ❌ 撤销 | ~~同名工具边界机制化~~ 审计更正:机制已存在(session.rs L760-787) | 无需改动 |
| ✅ 已落地 | db_dml/ssh_exec 补 check_permissions 自检(RequireApproval,bypass-immune) | agentscope-db、ide-host |
| ✅ 已落地 | 本报告 §三/§四 沉淀为「工具注册规范」文档 | docs/TOOL-REGISTRATION-STANDARD.md |
| P2 | compaction 提示词按 recall→precision 审视(框架层,单独立项) | compaction.rs |
| P2 | tool search 穷版、elicitation、skills over MCP | agentscope-mcp + toolkit |

## 附:证据索引

- sys_prompt.rs 全文(本轮改造后)、PLAN_PROMPT session.rs L712-721、oxidea_skill.rs 两层手册与守恒测试
- skill.rs L363 skill_section_markdown、SkillSecurityScanner 及安装矩阵测试(L1686-1726)
- ide-host mcp/mod.rs L60-83(工具聚合+边界)、L456-485(防漂移契约测试)
- ide-host mcp/files.rs(read_file 描述与校验)、harness tools_filesystem.rs(6 工具+bounded_listing)
- agentscope-mcp tool.rs L1-80(信任分级、失败语义)

## 八、落地记录(2026-12-23 第二轮)

- ✅ P0①:L1 描述上限 `SKILL_DESC_MAX_CHARS=512`(skill.rs)+ `clip_description` 截断(追加 `…`,按字符截断多字节安全)+ 内置/外置清单渲染两处;skill_manage create 文案与创建引导加「首句点明何时用、关键用例放最前」;契约测试 `l1_descriptions_are_clipped_to_budget`。
- ✅ P1③:db_dml(agentscope-db/src/lib.rs)与 ssh_exec(ide-host/src/ox_ssh_tools.rs)补 `check_permissions` → `Some(RequireApproval)`——工具自检终审 bypass-immune(裁决链④先于⑥),修复「bypass 模式跳过 db_dml/ssh_exec 确认」的既有遗留(黑板 #85)。
- ✅ P1④:`docs/TOOL-REGISTRATION-STANDARD.md` 注册规范(同名遮蔽、is_read_only、check_permissions、BUILTIN_ONLY、tool-scope、防漂移契约、描述规范)。
- ❌ P0② 撤销:同名工具遮蔽机制已存在(session.rs L760-787),评审误报,更正见 §四。
- 未动(P2,按报告约定单独立项):compaction 提示词调法、tool search 穷版、elicitation、skills over MCP。
