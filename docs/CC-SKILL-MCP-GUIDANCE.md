# Claude Code Skills/MCP 新规范与引导设计研究

日期:2026-12-23。一手来源:CC 官方 releases(api.github.com/repos/anthropics/claude-code/releases,取 v2.1.346–357)与官方文档(code.claude.com/docs/en/skills、/docs/en/mcp)。抓取快照在 `.oxidea/tmp/cc-releases.txt`、`cc-doc-skills.txt`、`cc-doc-mcp.txt`。

## TL;DR

- CC 12 月中旬密集发布 MCP/Skill 新能力:**MCP 事件订阅**(public beta)、**MCP 工具参数级 deny/ask 规则**、**Skills over MCP 转正式 GA**(v2.1.353,2026-12-18),并公告 2027-01-21 对 Team/Enterprise 默认开启。
- 「引导好」不是文档写得多,而是把上下文经济、权限声明化、可用性矩阵、变更节奏、故障文档化做成了**产品机制**,文档只是如实描述这些机制。

## 一、新发布时间线(2026-12-11 → 12-23)

| 版本 | 日期 | MCP/Skill 相关内容 |
|---|---|---|
| v2.1.349/350 | 12-16 | 订阅 MCP 服务器事件(opt-in beta,Pro/Max/Ultra);Claude Platform 内置插件(边用边搜 Claude API 文档) |
| v2.1.352 | 12-17 | settings 支持 MCP 工具**单参数级** deny/ask 规则 |
| v2.1.353 | 12-18 | **Skills from MCP servers GA**;app-only 工具(`_meta.ui.visibility:["app"]`,对模型隐藏);MCP 登录流程再简化 |
| v2.1.354 | 12-21 | Opus/Sonnet 5.6(1M 上下文);connector 文件收发;MEMORY.md 超 200 行/25KB 加载上限告警 |
| v2.1.355–357 | 12-22/23 | bug fixes |

文档侧对应的新章节(docs/en/mcp):Push messages with channels、Subscribe to events(要求协议 revision 2026-07-28)、MCP tasks(server 端长任务)、Use skills from MCP servers(230 行完整章节)、Scale with MCP tool search(可配置化)。

## 二、Skills over MCP(GA)的关键设计

- **命名空间**:`<server>:<skill>`;connector/plugin 服务器加前缀(claude_ai_ / plugin_),空格标点转 `_`。斜杠补全即发现入口。
- **审批模型按模式分层**:auto=分类器决定(不读 skill 正文);Manual/acceptEdits=弹提示;`Allow this version` 版本锁定(skill 文件变更才重新批);ask 规则=每次都批,**含 bypassPermissions**;用户手敲 `/server:skill` 命令=免批。
- **权限规则粒度**:`Skill(mcp__docs__*)`(整个服务器的 skills)、`Skill(docs:pdf)`(单个)、`mcp__docs`(skills+tools 一起);deny skills 不影响资源读取,要堵资源用 `ReadMcpResourceTool`——边界行为写明。
- **安全扫描诚实边界**:Anthropic 只扫描部分 connector skills(Directory 第三方/企业自建),扫描失败即阻止;明确声明"doesn't scan skills from other servers";风险直书:"Skills can direct Claude to run code. Servers can change skills at any time. Add only servers you trust."
- **可用性矩阵**:登录方式 × 计划 × 云厂商 × 模型版本,明确列出哪些配置"aren't supported"(含 Bedrock 管理员开关、云厂商默认关)。
- **默认开启提前公告**:GA(12-18)→ Team/Enterprise 默认开启(2027-01-21)留了 5 个月窗口,文档附"who the change affects and how to keep MCP skills off"。

## 三、CC 对 Skill/MCP 引导为什么好:机制分解

1. **上下文经济的工程化(渐进披露有硬数字)**
   - Skills:「body loads only when it's used, so long reference material costs almost nothing」;L1 描述 combined text 上限 1,536 字符,可配 `skillListingMaxDescChars`;明确教作者「把关键用例写在最前」——因为检索按开头匹配。
   - Tool search:「Only tool names and server instructions load at session start」;不加固定 per-server 上限,实际限制就是上下文预算;描述双层限额:常驻 4,096 / 检索加载 16,384,截断行为、配置变量(`CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH`)、历史版本变化(2,048→4,096)全部写明;连「server instructions 怎么写才能被检索到」都有作者指南。
2. **权限与安全的声明化**
   - `_meta["anthropic/requiresUserInteraction"]=true`:声明一个「提示本身就是功能」的工具(如授权同意),客户端保证**每次调用必达真人**——bypassPermissions/acceptEdits/auto 全拦、无"don't ask again"、allow 规则也不跳过;`--permission-prompt-tool` 下 allow 强制转 deny;SDK `canUseTool` 可以批(因为应用负责展示给人)。设计意图一句写透:"The prompt has to reach a person."
   - 幂等标注(`Mark tools that are safe to call twice`)、elicitation 声明 modes、app-only 工具对模型隐藏(UI 可见性≠模型可见性)。
   - 规则失效要让模型和用户都知道(changelog:"Claude not being told when a rule it saves... won't work" 是要修的 bug)。
3. **可用性矩阵的诚实**:每个 beta/GA 功能都给「账号 × 会话 × 连接 × 模型 × 服务器」五维要求表 + 不支持清单;Foundry 不支持 tool search 时自动降级为全量加载——降级行为也写进文档。
4. **变更管理节奏**:beta(明说 "public beta and may change" + 反馈渠道)→ GA → 默认开启(提前公告+退出路径);breaking change 在 changelog 里显式标注"(breaking)"并给回退命令/env。
5. **开放标准 + 扩展边界**:skills 遵循 Agent Skills 开放标准(agentskills.io),文档明确区分标准字段与 CC 扩展字段(invocation control、subagent execution、dynamic context injection);Skills over MCP 是「MCP 的一个 extension」,服务器作者有规范可依。commands→skills 合并保持向后兼容(`.claude/commands/` 继续工作)。
6. **故障模式文档化**:skills 文档 Troubleshooting 列了 7 个具体故障(不触发/路径不匹配/触发太频繁/不遵循/描述被截断/尖括号转义/个人 skills 消失)——连「描述被截断」都当故障条目教你怎么改;MCP skills 也有独立 Troubleshoot 节。
7. **changelog 写作纪律**:每条一句话说清「什么变了 + 怎么用 + 怎么回退」;错误信息改进是常态("they now say what to check, such as the API key");登录流程按用户反馈反复打磨(浏览器完成→二次确认→取消二次确认)。
8. **发现即引导**:`/` 补全、`/skills`、`claude mcp list/get`、`/permissions`、`/doctor`(Extension 检查含「unused skills、MCP servers、plugins 与其 context 成本对比」)——所有管理面都有对应的交互入口,而不是只靠读文档。

## 四、对 OXidea 的可借鉴点(按成本排序)

- **立即可做**:① skill 写作指引加两条——description 关键用例放最前、给 L1 描述设上限并把截断行为写进文档(我们现在 36 个生效 L1,超限截断行为未定义);② 报错文案照 CC 标准改写「说什么+查什么」。
- **中期**:① 工具声明化元数据——`requiresUserInteraction` 等价物(工具描述/元数据里声明「必须到人」,权限层保证 bypass 模式也拦;当前 db_dml/ssh_exec 是逐工具硬编码 HITL,声明化后接第三方工具可复用);② 参数级 deny/ask 规则。
- **远期**(与 12-09 结论一致):tool search 文本穷版(工具膨胀再做)、skills over MCP(等 MCP 管理面稳定)。
- 注:我们 `ox-idea/crates/ide-host/src/mcp/` 是把 IDE 工具暴露成 MCP server(方向相反),不冲突。

## 来源

- api.github.com/repos/anthropics/claude-code/releases v2.1.346–357(2026-12-11 → 12-23)
- code.claude.com/docs/en/skills(Bundled skills / Frontmatter reference / Control who invokes / Troubleshooting)
- code.claude.com/docs/en/mcp(Events beta / Skills over MCP / Tool search / requiresUserInteraction / Managed MCP)
