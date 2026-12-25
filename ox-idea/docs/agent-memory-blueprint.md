# Agent 记忆与知识治理蓝本（agent-memory-blueprint）

状态：设计定稿（2026-12），四家对标（Claude Code / Manus / Copilot / Hermes Agent）后的实现基线。
范围：`agentscope-harness`（memory/blackboard/compaction/tools_memory）+ `agentscope-acp`（session 装配/注入）+ `ide-host`（宿主注入）。

## 1. 目标与原则

- agent 自我成长的机制化：单次教训 → 方法论沉淀 → 跨项目生效。
- 四家对标的综合结论：**纪律比管线值钱**（Hermes 用显式+报错+冻结做到主打卖点），自动管线的收益必须靠审核门对冲噪声风险。
- 全部常驻注入内容遵守 **KV-cache 纪律**：会话中不重写，只在压缩恢复点刷新（Manus/Hermes 双重验证）。

## 2. 四层记忆模型

| 层 | 位置 | 生命周期 | 注入方式 | 职责 |
|---|---|---|---|---|
| 任务锚 | 会话上下文 + 黑板锚条目 | 单任务 | compaction 逐字保留 + 压缩后恢复包 | 目标/验收标准/不做清单 |
| 台账 | `<项目根>/.oxidea/agent/memory/YYYY-MM-DD.md` | 90 天归档 | 不注入，仅策展原料 + memory_search | flush 抽取原料，允许噪声 |
| 项目档案 | `<项目根>/.oxidea/agent/MEMORY.md` + `knowledge/` | 长期、可策展 | MEMORY.md 常驻 + `_index.md` 常驻 + 按需读 | 本仓库知识 |
| 全局档案 | `~/.oxidea/agent/MEMORY.md` + `USER.md` | 长期、硬上限 | 双文件常驻 | 跨项目知识 + 用户档案 |

全局拆分（采纳 Hermes 双文件校准）：

- `USER.md`：用户偏好、工作习惯、情绪模式（跟人走）。情绪记**模式**不记状态（「过度设计引发不耐烦」，不写「用户性格急躁」）。
- `MEMORY.md`：方法论、环境事实（带验证时间）。
- 两文件各自硬上限（USER.md ~500 tok，MEMORY.md ~800 tok，对齐 Hermes），超限报错驱动腾挪，不静默截断。

## 3. 写入路径

1. **flush**（轻量模型，每轮对话后）：抽取用户偏好/纠正、项目决策、承诺行动项、协作上下文、方法论教训、情绪信号 → 台账。
2. **memory_save**（显式）：加 `scope` 参数（project 缺省 / global）；超上限返回错误，agent 当回合腾挪后重试（错误驱动策展）。
3. **黑板纳入候选**：consolidation 时黑板 conclusion/finding 条目一并进入审核（结论统一流进档案柜，黑板保持项目级现场信号定位）。
4. **session_search**（新工具）：关键词/时间范围搜历史会话 JSON——学习循环「遗忘→回忆→搜历史」的最后一道恢复线。

## 4. 审核门（主力模型把关）

输入：台账候选 + 黑板 conclusion/finding + 两层档案现状。输出：每条 `keep / rewrite / drop` + `scope: project|global` + 类型 + 可选 🔒。

职责：

1. 滤噪（临时上下文不进档案）、改写（自包含、可检索）、去重合并；
2. **判作用域**：「换个项目还成立吗」；
3. **跨层消解**：新事实推翻全局旧条 → 修全局档案；scoped override → 项目条目照写、全局不动；
4. **🔒 硬约束分级**：只有用户明确表达过的底线够格（密钥不落盘、删除/推送先确认），项目记忆无权覆盖；
5. **合并语义二分**：环境/业务条目**覆盖式**（后到推翻先到，带时间/依据锚点）；方法论/偏好条目**累积式**（去重提炼）；
6. 审核失败回落原始条目（宁多勿丢）；否决条目留台账。

## 5. 冲突治理（注入声明三规则 + 策展消解）

| 规则 | 内容 |
|---|---|
| 级联 | 项目 > 全局（默认值 vs 覆写语义）；🔒 除外 |
| 时效 | 用户指示 > 黑板 > 会话历史 > 档案 |
| 现实赢 | 一切档案是先验假设；与代码/编译/运行结果冲突时现实赢并触发档案修正 |

跨项目冲突靠策展纪律（scope 误判是唯一来源）+ 物理隔离（只注当前项目 + 全局）。

## 6. 项目知识库（三级存储）

```
MEMORY.md（常驻精华）> knowledge/（主题库，按需读）> memory/ 台账（原料）
knowledge/_index.md：每文件一行「主题 + 一句话」，常驻注入
```

- 语义检索 = **策展时预付**：审核门归档时做主题归类（LLM 在有完整上下文时分类），查询时只做指针跳转（复用 skill 渐进披露模式）；
- 检索三档：`_index.md` 常驻 → `read_file` 按需 → `memory_search` 扩范围到 knowledge/（关键词兜底）；
- 不上 embedding：知识量级（几十~几百条）不需要；量级到几千条再换向量存储，检索接口不变。

## 7. 防漂移四机制（长任务）

1. **任务锚逐字保留**：compaction prompt 要求任务声明/验收标准/硬约束逐字复制进摘要头部，不参与摘要；
2. **压缩恢复包**：压缩完成后注入「锚 + update_plan 现状 + 黑板最近结论」，刷新到上下文头部（缓存代价已摊销）;
3. **强制自查节点**：每完成一个阶段、每次压缩后，对照目标锚自查（self_review）；
4. **客观验收**：任务锚里的验收标准必须可执行（命令 + 预期信号），不许写「代码正确」类不可仲裁措辞。

理解显式化：开工时把「任务理解 + 验收标准 + 不做清单」落黑板锚条目，用户随时可见可纠。

## 8. 四家对标基线

| 系统 | 哲学 | 关键机制 | 我们取/舍 |
|---|---|---|---|
| Claude Code | 显式记忆 + 人工维护 + 上下文卫生 | CLAUDE.md 常驻、memory tool 显式、subagent 隔离 | 取上下文卫生纪律；舍「仅显式」（加自动管线+审核门） |
| Manus | KV-cache 纪律 + 尾部复述 | append-only、保留错误、文件即上下文 | 取 KV-cache 纪律（锚头部 + 压缩点刷新）；舍尾部重写（破坏缓存） |
| Copilot | 无状态 + git 即记忆 + 外部验证 | instructions 条件注入、issue→PR、CI 仲裁 | 取「验收标准必须可执行」；舍无状态（我们做沉淀） |
| Hermes Agent | 双文件硬上限 + frozen snapshot + 错误驱动策展 | USER.md/MEMORY.md、会话边界学习循环、垃圾写入门槛、session_search、可观测 | 取双文件拆分/错误驱动/session_search/会话边界纪律；舍「仅显式」 |

## 9. 落地文件与阶段

| 阶段 | 内容 | 主要文件 | 验收 |
|---|---|---|---|
| A | 全局记忆存储：`user_memory_root`（`~/.oxidea/agent`，未命中项目也注入）+ 双层注入 + memory_save scope | `ox_tools.rs`、`agentscope-acp/src/lib.rs`、`session.rs` | 全局/项目双 store 装配；sys_prompt 含两层段 |
| B | 审核门扩展：类型×作用域分流、跨层消解、🔒、USER.md 拆分、黑板纳入候选 | `memory.rs`、`blackboard.rs`、`middleware_memory.rs` | 专项测试：NO_REPLY 否决 / 失败回落 / 分流正确 |
| C | 知识库：knowledge/ + _index 策展与注入 + memory_search 扩范围 + session_search 工具 | `memory.rs`、`tools_memory.rs` | 检索命中 knowledge/；session_search 命中历史会话 |
| D | 防漂移：compaction 锚逐字保留 + 恢复包 + 强制自查规则 | `compaction.rs`、`session.rs` | 压缩后摘要含逐字锚段；恢复包注入有测试 |
| E | 收尾：专项测试补齐 + 全量 `cargo test -p agentscope-harness` + 相关 crate 测试 | — | 全量绿 |

约束（对齐仓库既有事实）：

- `ox-idea` 全部 crate 不在本机 rust-analyzer 范围，改动靠 harness 测试 + 人工复核；
- harness 无 tempfile dev-dep，测试用 `std::env::temp_dir`；
- 时间预算类测试在 Windows 并行负载下会假红，定性用 `--test-threads=1` 隔离复跑；
- 文档受 `pnpm format:check` 管辖，提交前 cwd=ox-idea 跑 oxfmt。
