# 工具注册规范(Tool Registration Standard)

> 适用:agentscope-core / agentscope-harness 通用工具与 ide-host IDE 语义工具的新增与修改。新工具 PR 按此自检;违反处已有契约测试兜底的标注「[CI]」。基线:2026-12-23 审计(docs/AGENT-SURFACE-REVIEW.md)。

## 1. 工具面两层与同名遮蔽

- **harness 层**(`crates/agentscope-harness/src/tools*.rs`):通用文件/shell/web/记忆/skill 等基础工具,框架通用、宿主无关。
- **IDE 层**(`ox-idea/crates/ide-host/src/mcp/`):IDE 语义工具(索引、编辑器、构建、调试、VCS),进程内直调,能力随 IDE 实现。
- **同名/同职责遮蔽是装配层决策**(`ox-idea/crates/agentscope-acp/src/session.rs` `assemble_agent`,L760-787):注册 harness 工具前先收集 IDE 工具名,同名(read_file/edit_file)显式跳过;功能重复的非同名工具(write_file→create_new_file、grep_files→search_text/search_regex、glob_files→search_file、list_files→list_directory_tree)也显式收敛,「fs 层全部工具不进内置 agent 工具面」;harness 新增而 IDE 未覆盖的工具照常注册,不因清单丢失。
- 规则:新 IDE 工具若与 harness 工具同名或同职责,**必须同步更新装配跳过清单**;禁止依赖 `Toolkit::register` 的同名后者胜(行为不得依赖注册次序)。

## 2. 权限声明(三层,缺一不可)

1. `is_read_only()`:只读工具标 `true` → 权限白名单自动放行 + plan 模式白名单。误标只读是安全漏洞;拿不准就 `false`(fail-closed)。
2. 规则引擎裁决链(`crates/agentscope-core/src/permission.rs`,七级):deny 规则 → 工具自检硬 Deny → ask 规则 → 工具自检其余结论 → allow 规则 → **BYPASS 兜底** → 默认(RequireApproval)。
3. `check_permissions()` 自检(tool.rs L320-330):返回 `Some` 即终审,**bypass-immune**(排在 BYPASS 兜底之前)。**必须标注自检的语义**——数据变更(db_dml)、远程执行(ssh_exec)、不可逆动作,凡「提示本身就是功能」的工具,自检返回 `Some(PermissionDecision::RequireApproval)`,bypass 模式下同样要求用户确认。默认 `None`(Passthrough)只适用于普通写工具。
- 无审批通道的执行者(子代理/后台任务)会把 RequireApproval 降级为带说明的 Deny(`without_prompt`)——工具描述里写清该步骤应交回主 agent/用户。

## 3. 描述规范

- 英文、结构化,四要素:**能力边界**(能读什么/不能读什么,如 jar/zip 支持与不反编译)、**默认值与硬上限**(read_file 2000/5000 行、行截断 2000 字符带标记)、**参数约束**(「must be one of the enum values; never guess」)、**确认语义**(「Every call requires the user's confirmation」)。
- 参数校验错误信息必须可操作(`missing required string parameter: path`、`limit must be <= 5000`)——模型据此自纠。
- 输出截断必须带标记与续读指引(bounded_listing:条数上限 + 16K 字符 + 续读指引);禁止静默截断。

## 4. 暴露边界

- `BUILTIN_ONLY`(ide-host mcp/mod.rs):内置 agent 专属工具对外部 MCP client 不可见不可调。
- 项目级 `tool-scope.json`(`.oxidea/agent/tool-scope.json`):`builtinOnly` 追加标记、`allowExternal` 豁免。
- MCP 接入侧(`crates/agentscope-mcp`):命名 `mcp__<server>__<tool>`;信任分级——`trusted: true` 且 server 自述 `readOnlyHint` 才免确认,server 自述仅是提示不是保证;MCP 层失败以 error 结果回传,不中断对话循环。

## 5. 防漂移契约([CI] 新增工具必过)

- ide-host mcp/mod.rs 测试①:所有副作用工具(`!read_only`)必须被手册(`agentscope-acp/src/oxidea_skill.rs`)覆盖——新工具要写进手册。
- 测试②:手册反引号内 snake_case 标识必须真实存在(非 IDE 标识进 `KNOWN_NON_IDE_TOOLS` 白名单)。
- sys_prompt 测试(session.rs / sys_prompt.rs):段落关键词、条件节顺序、无未填占位符。
- harness skill.rs:L1 渲染契约(`l1_descriptions_are_clipped_to_budget`)。

## 6. skill L1 描述规范

- 每条 `name: description`;description 上限 `SKILL_DESC_MAX_CHARS=512` 字符(harness skill.rs `clip_description` 截断,追加 `…`,按字符截断多字节安全)。
- description 首句写「何时用」,关键用例放最前(检索按开头匹配);正文渐进披露,附属文件经 load_skill 的 path 参数读。
