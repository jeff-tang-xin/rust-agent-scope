# OX agent 的 IDE 环境感知 —— 已完成盘点、超出方案的部分与下一阶段路线

> 状态：原方案（改动 1–7）**全部落地**，且实现过程中长出了不少方案之外的能力；
> 本文从「待评审方案」改写为「现状盘点 + 下一阶段路线」。
> 定位不变：**agent 是 IDEA 的大脑**——自己感知环境、操控 IDE 写代码、运行、调试；
> IDE 的一切能力是它的手脚。
> 原则不变：复用现成机制（ide-run / ide-dap / ide-host 已有能力），只做接线与包装。

## 一、原方案验收：改动 1–7 全部落地

| 改动                               | 原计划             | 落地位置（已核实）                                                                                                                                                                                                        | 状态 |
| ---------------------------------- | ------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---- |
| 1 环境简报                         | 开局知环境         | `ide-host/src/ox_tools.rs`：`OxHostContext.project_brief`（按任务 cwd 挑最深匹配项目）→ `agentscope-acp/src/session.rs` 组装进 sys_prompt                                                                                 | ✅   |
| 2 进程闭环                         | 停得掉、看得见日志 | `ide-host/src/mcp/run/processes.rs`：`get_running_processes` / `stop_process`（按 runId 优雅终止）；`execute_run_configuration` 的 `fullOutputPath` 日志轮询打法已写进提示词「构建与运行」                                | ✅   |
| 3 能力地图 / 编辑器状态 / Problems | 眼                 | `get_current_file`（含选区与光标）、`get_all_open_file_paths`、`get_file_problems` / `get_project_problems`；每轮 `IdeSnapshot` 注入（`AcpSession.ide_snapshot`，drive_turn 首轮用户消息首部）                            | ✅   |
| 4 plan 模式                        | 脑                 | `HarnessAgentBuilder::enable_plan_mode` + `PlanModeMiddleware` 确定性拦截写操作；`session/set_config_option`（configId=`mode`）切换，`config_option_update` 通知同步 Composer 下拉                                        | ✅   |
| 5 任务/进度 + Bug 统计             | 呈现               | `update_plan` 工具（session.rs）→ ACP `plan_update` 帧，ide-agent 渲染；bugs.json 约定在 sys_prompt（`.oxidea/agent/specs/<feature>/bugs.json`，open → fixing → fixed → closed）                                          | ✅   |
| 6 调试接入                         | 手                 | `ide-host/src/mcp/debug.rs`：`set_breakpoint` / `start_debug_session` / `get_debug_state` / `evaluate_expression` / `debug_control` / `stop_debug_session`（DAP 工具链，断点/变量/栈在 IDE 界面可见）；提示词给出标准链路 | ✅   |
| 7 VCS 写操作                       | 改 → 验证 → 提交   | `ide-host/src/mcp/vcs.rs`：`git_commit`、`git_branch`（走用户确认）；push 仍不做（不可逆外发）                                                                                                                            | ✅   |

## 二、超出原方案的部分（按主题）

- **感知入口收敛**：`OxHostContext { tools, memory_root, project_brief, ide_snapshot }` 单一注入点；
  数据库面板连接（`db_configs`）→ `db_query` / `db_dml` + sys_prompt `datasource_section`。
- **OXidea 操作指南（oxidea-usage）**：恒相关核心手册，正文注入 sys_prompt，不进 L1 skill 清单，
  不进 `/` 面板（避免与「按需加载」矛盾）。
- **能力总纲（工具 / skill / MCP）+ Skill 生命周期**（本期新增）：尊重 → 理解 → 提炼 → 自动安装，
  收尾自查是否值得沉淀为 skill。
- **Skill 体系**：`LoadSkillTool` / `ProposeSkillTool` / `SkillManageTool`
  （`crates/agentscope-harness/src/tools_skill.rs`）、`WorkspaceSkillRepository`（项目级 `.claude/skills/`
  优先、用户级补充）、内置 skill 分模式加载（spec-workflow 标注 `[plan 模式]`）、
  `/` 面板 Skills 分组（availableCommands `source=skill` → ide-agent `available_commands_update`）。
- **Spec 模式（文档即状态）**：`.oxidea/agent/specs/<NNN-短名>/spec.md + tasks.md`，完成整目录归档。
- **记忆与黑板**：`MemoryToolSet`、`MemoryFlushMiddleware` / `MemoryMaintenanceMiddleware`、
  `BlackboardAppendTool` / `BlackboardReadTool`；`memory_root` 注入 → `JsonFileAgentStateStore`
  （`<memory_root>/sessions/`）持久化，`session/load` 按 sessionId 重建 agent 自动重放历史。
- **长会话治理**：`CompactionConfig` + 超大工具结果卸载到 `.oxidea/evicted/`；`AGENTSCOPE_MAX_ITERS` 可配。
- **流式体验**：delta 微批（256 字节 / 50 ms）；`/oxidea/steer` 运行中插队；`session/cancel`。
- **工具面**：`FilesystemToolSet` + `PathPolicy`、`LocalShellBackend`（锚定会话 cwd）、
  浏览器直播面板（`src-tauri` 的 agentscope-browser）。
- **IDE 即 MCP server**（`ide-mcp`，127.0.0.1 Streamable HTTP）；`ide-host` 另提供 `oxidea-server`
  远程开发与 `oxidea-plugin` CLI。
- **多供应商模型配置**（本期，`agentscope-acp/src/profile.rs`）：
  - `AGENTSCOPE_MODEL_PROFILES`：JSON 数组，字段对齐 WorkBuddy 的 models.json
    （`id / name / vendor / url / apiKey / supportsToolCall / supportsImages / supportsReasoning /
    reasoning.{defaultEffort, effortParam, supportedEfforts} / maxInputTokens / maxOutputTokens /
    onlyReasoning / canDisableThinking`），扩展 `provider`（缺省 openai）/ `extraBody` /
    档位级 `params` / `apiKeyEnv` / `auxModel` / `auxiliary`。
  - 旧单组 `AGENTSCOPE_PROVIDER / API_KEY / MODEL / BASE_URL / EXTRA_BODY` 自动折算为 id=`default`
    的 profile，已有配置零改动。
  - `ProfileModel` 装饰器：profile `extraBody` ← 档位 `params` ← 单次请求 `extra_body` 三层合并
    （后者覆盖前者）注入框架 core 现成的 `GenerateOptions.extra_body`；`temperature` / `max_tokens` /
    上下文窗口的缺省值同处生效。框架 core 不硬编码任何厂商参数。
  - Composer：`category:"model"` 与 `category:"thought_level"` 两个 select
    （`model_config_option` / `thought_level_config_option`，ide-agent 按 category 原样转发）；
    切模型 = 重建 agent（历史由 state store 重放，plan 态带过去），切档位只改共享句柄、不重建。
  - 图片：initialize 级 `promptCapabilities.image` 保持 true（贴图永远放行）；`supportsImages:false`
    的 profile 由包装器在请求前处理图片块——配了 `auxModel`（辅助小模型，如 `qwen-vl-plus`）就转成
    `[图片内容：…]`（按图片内容哈希缓存，历史里的图只描述一次），否则替换为说明文字，请求永不炸。
  - 辅助模型是一等公民：`auxiliary:true` 的 profile 不进模型下拉，只被 `auxModel` 引用。
- **桥边界收敛**：ide-agent 删掉未使用的 `agentscope-db` 依赖；跨界 crate 只剩 agentscope-acp
  （编码智能体）与 src-tauri（浏览器直播面板），规则写入 `AGENTS.md`。
- **内置 agent 子智能体监督**（本期，harness `tools_agent_spawn.rs` / `agent.rs`、
  `agentscope-acp`、ide-agent、`ide-host/src/mcp/agents.rs`）：
  - harness `AgentSpawnCore` 新增 `SubagentEvent` 广播总线（`subscribe_events()`）：
    Started → Done / Failed / Cancelled；三条执行路径（同步等待 / 超时晋升后台 / 直接后台）
    全部埋点，`Lifecycle` Drop 守卫兜底（force-sync 中断、后台取消 → Cancelled；panic 与
    后台提交失败 → Failed）；`HarnessAgent::subagent_events()` 订阅。
  - `agentscope-acp` 在会话首个 prompt 派跨 turn 存活的转发任务，把事件映射为 ACP
    `session/update` 的 `subagent_update`（外层 `sessionId`=父会话、`update.sessionId`=子会话；
    `state.state` running / idle + `stopReason` end_turn / error / cancelled）。ide-agent 据此
    为每个子智能体建独立时间线——内置 agent 自己 spawn 的子智能体不再在 IDE 里隐形。
  - 内置专属只读工具 `agent_list_tasks` / `agent_read_timeline` / `agent_read_outputs`
    （进 `BUILTIN_ONLY`，走 `Project.agents` 只读 API：任务表、任务 / 子智能体时间线、溢出到
    磁盘的完整工具输出），用法写进 `oxidea_skill.rs` 第九节。
  - 操控类（send_prompt / steer / cancel）明确推迟：等 HITL 规则定了再加。

## 三、待构建验证项

- 本 checkout 的 agent 无 shell、从未构建（无 `target/`）。多供应商模型配置改动经 rust-analyzer
  诊断零错误；**子智能体监督改动所在 crate 疑似不在 rust-analyzer 分析范围**（`unlinked-file`
  警告；曾漏报 `broadcast::Receiver::recv` 匹配臂的类型错误，靠人工逐行复核发现并修复），
  零报错不等于通过。以下待在有构建能力的环境跑（根 workspace 与 `ox-idea/` 各一遍）：
  `cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo nextest run -p agentscope-harness`（根）、
  `cargo nextest run -p agentscope-acp -p ide-agent -p ide-host`（ox-idea）；
  前端 `pnpm typecheck && pnpm test`（含 `modelProfiles.test.ts` / `ModelProfileEditor.test.tsx`）。
- reqwest 0.12 / 0.13 双版本统一：先 `cargo tree -i reqwest` 定位来源，再决定提升旧方还是钉住新方。
- 合并 workspace（ox-idea ↔ 根仓库）明确推迟；README 已如实说明需在 monorepo checkout 内构建。

## 四、下一阶段路线

- **P1 意图识别 / 任务分类走辅助小模型**：`auxModel` 已是配置一等公民（当前只做图片描述），
  下一步在 drive_turn 前加一步分类（问答 / 改码 / 看图 / 需要 plan），用于预加载 skill、
  建议模式、决定是否先压缩——复用同一根管子，不新增配置概念。
- **P2 会话级模型记忆**：把当前 profile id 与档位写进 AgentState（或 ide-agent 会话元数据），
  `session/load` 恢复时沿用而不是回到缺省 profile；`session/new` 支持 `_meta.model`。
- **P3 内联 AI 也走 profile**：`ide-host/src/ops/ai_inline.rs` 是模型配置第二消费者，目前仍读扁平 env。
- **P4 凭证安全**：`apiKey` 明文与现有 env 同等信任级别，后续迁到系统钥匙串 / 加密存储；
  过渡期用 `apiKeyEnv`。
- **P5 结构化测试报告面板、`write_stdin` 交互式进程应答**：原「明确不做」，按需启动。

验收口径不变：每步 `cargo test -p agentscope-acp -p ide-host -p ide-agent` 全绿 + 真实会话实测
（Composer 切模型 / 档位、贴图走辅助模型、plan 模式拦截、断点调试链路）。
