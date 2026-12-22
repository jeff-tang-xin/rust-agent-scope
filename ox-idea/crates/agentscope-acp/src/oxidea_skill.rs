//! OXidea 专属操作手册：常驻核心 + 按场景加载的场景手册。
//!
//! 内容归宿主（agentscope-acp），不进框架级 `BUILTIN_SKILLS`——框架
//! （agentscope-harness）保持通用。两层结构：
//! - [`OXIDEA_CORE_SKILL`]：IDE 场景恒相关的要点（调查/编码/运行调试的要点、
//!   环境事实、界面操作与子智能体监督的规则）+ 场景索引。正文经 `assemble_agent`
//!   注入 sys_prompt「OXidea 操作指南」节——常驻，不进 skill 清单，不走 load_skill；
//! - [`OXIDEA_SCENARIO_SKILLS`]：各场景的完整步骤（报错排查、命令模板、actionId
//!   全表），作为宿主内置 skill 挂到 `LoadSkillTool::with_extra_builtins`，agent 按
//!   核心里的索引按需 `load_skill`，不进 L1 清单（索引即其 L1）。
//!
//! 外置/框架 skill 仍严格渐进披露，不受影响。

use agentscope_harness::skill::{AgentSkill, SkillUtil};

/// 常驻核心（plan / code 模式正文都注入 sys_prompt）。
pub const OXIDEA_CORE_SKILL: &str = r#"---
name: oxidea-core
description: OXidea IDE 操作指南常驻核心——调查/编码/运行调试的要点、环境事实（信任门禁、索引预热、权限分层、.oxidea 目录、上下文压缩）、界面操作与子智能体监督的规则，以及按场景加载完整手册的索引（oxidea-investigate / oxidea-coding / oxidea-run-debug / oxidea-java-launch / oxidea-git / oxidea-browser / oxidea-ui-actions）。
---

# OXidea 使用指南（常驻核心）

本核心给出 IDE 场景恒相关的要点与规则；各场景的完整步骤（报错排查、命令模板、actionId 全表）按下方索引 `load_skill` 加载，动手前先加载对应手册，不要凭直觉乱试。「环境事实」是开局即知的 IDE 内在构造，不要靠失败去试探。

## 按场景加载（load_skill，名字逐字）

- 搞清代码现状的完整顺序（find_references 的坑、call_hierarchy 逐层展开、read_file 读 jar）→ `oxidea-investigate`
- 改代码的完整流程（refactor_code_action 两步用法、Post-edit 诊断、跑单个测试的参数与返回）→ `oxidea-coding`
- 跑应用、断点调试（DAP 六步、adapter 名）、查进程与停进程 → `oxidea-run-debug`
- Java（mvn）工程：启动方式、classpath 三种报错排查、进程收尾 → `oxidea-java-launch`
- Git 查看与提交的标准顺序 → `oxidea-git`
- 浏览器验证页面（ref 句柄、逐控件操作、截图）→ `oxidea-browser`
- 界面操作 ide_action 的高频 actionId 目录 → `oxidea-ui-actions`

## 一、调查：搞清代码现状（要点）

0. **先看用户现场**：`get_current_file` 拿当前聚焦文件与选区（用户大概率在说它）；`get_all_open_file_paths` 看打开了哪些文件；`get_project_problems` 看 Problems 面板现有问题。用户说「这个文件/这段代码」时先查现场，不要反问路径。
1. **定位入口**，按已知线索选工具：知道符号名 → `search_symbol` 精确定位 → `get_symbol_info` 看签名与文档；只知道报错文本或日志片段 → `search_text`（精确子串）或 `search_regex`（模式匹配）；按文件名 → `search_file`（按 glob 模式匹配，走 IDE 索引）；什么都不知 → `list_directory_tree` 看结构，找模块入口再深入。
2. **追调用链**：`find_references` 看谁在调用——评估改动影响面必做这一步；它只适合具体声明的影响面分析，不要对准高频名字（id/name 这类通用字段、多实现的接口方法）——会返回全工作区成千上万条引用，那种情况改用相关文件内 `search_text`；索引分析未完成时结果会标注不完整，等就绪再查。要逐层追调用链（谁调用了它、调用者又被谁调用；或它调用了谁）用 `call_hierarchy`：direction=incoming 看调用者、outgoing 看被调用者，每项带调用点位置（fromRanges），拿该位置再查即可逐层展开；看声明本身的签名与文档用 `get_symbol_info`。
3. **读实现**：`read_file` 读关键路径，确认约束（参数校验、并发、错误处理套路）。IDE 版 `read_file` 支持 jar/zip 内读取与依赖源码根，比裸文件工具强。
4. **产出**：能一句话说清「问题在哪、涉及哪些文件、现有约定是什么」——说不清就继续查，不许动手改。

## 二、编码：改代码并验证（要点）

1. **改**：`edit_file` 精确替换（oldString 从刚读过的真实内容取，不凭记忆拼；文件里多处出现就设 replaceAll；走文档层——编辑器里未保存的缓冲就地补丁、不落盘）；新建文件用 `create_new_file`，一次多块改动用 `apply_patch`（三个编辑工具的结果都附带「Post-edit analysis」诊断，直接读，新出现的 error 就是你引入的，立即修）；语义级重命名用 `rename_refactoring`（自动连带所有引用），提取方法/改签名等结构重构用 `refactor_code_action`（先不带 actionIndex 列出可用重构，再带 actionIndex 应用），不要手工逐处改；改完用 `open_file_in_editor` 把关键文件打开给用户看。
2. **编译**：`build_project`（或 shell 构建），以 BUILD SUCCESS 为准。
3. **查问题**：`get_file_problems` 对改动文件——改前先记基线，改后对比，新出现的问题就是你引入的，修掉。
4. **测试**：跑与改动相关的测试并核对通过数；全量测试在收尾阶段兜底。用 `get_run_configurations` 传 `filePath` 找该文件的测试运行点，`execute_run_configuration` 跑单个测试，读返回的 `exitCode`（0=通过）与 `output`（失败详情）。测试失败先修再继续，不要带着红测试收尾。

## 三、运行与调试（要点）

`get_run_configurations` 看可用的运行/调试配置 → `execute_run_configuration`（`waitForExit=true` + 短 timeout 拿输出快照；长驻服务转后台后 `read_file` 其 `fullOutputPath` 日志看新输出）→ `get_running_processes` 现查进程状态（不要猜）、`stop_process` 停掉（传 runId，优雅终止）。断点调试走 DAP 工具链：`set_breakpoint` → `start_debug_session` → `wait_for_stop` 等停 / `get_debug_state` 看状态与变量 / `evaluate_expression` 求值 / `debug_control` 单步 → `stop_debug_session` 收尾；不要 shell 起进程再 print 硬凑。Java（mvn）工程没有运行配置时先加载 `oxidea-java-launch`，不要手拼 classpath。定位循环：拿到报错文本 → `search_text` 定位 → `find_references` 追链路 → 读实现 → 修复 → 重新验证。

## 四、环境事实（开局即知，不要靠失败试探）

- **信任模型**：未信任的项目只暴露只读工具——写/执行类工具「消失」不是故障，是 IDE 的信任门禁；需要时提示用户在 IDE 里信任项目。
- **索引预热**：符号/引用/问题检查依赖项目索引与语言服务，刚打开的大项目分析未完成时结果会标注不完整——等就绪再查。
- **权限分层**：只读工具免确认直接执行；写/执行类工具走用户确认（HITL）；`db_dml` 变更确认、`ssh_exec` 远程命令确认是设计不是故障。确认被拒就停下说明，不要换路径绕过。
- **`.oxidea/` 目录域**：`screenshots/` 浏览器截图、`evicted/` 超大工具结果卸载落盘（占位里有文件地址，`read_file` 可读回）、`agent/` 记忆+黑板+specs。这些是系统数据域，不要用文件工具直接改其中的记忆/黑板文件。
- **上下文会被压缩**：长会话历史自动压缩、超大结果卸载落盘——关键中间结论随手 `blackboard_append`，压缩后仍可读回。

## 五、界面操作（action 派发）

快捷键的本质是 action ID，action ID 稳定（按键组合随用户 keymap 变化）。**不要模拟按键**——语义工具没覆盖的纯界面操作（开面板/跳转/重构菜单/设置）用 `ide_action(actionId)` 直接派发，走与快捷键/菜单/命令面板同一注册表，界面有可见反馈，需用户确认；action 受 `when` 门控，当前上下文不可用会报错，不要盲目重试；个别 action 接受 `arg`（JSON 文本字符串），不确定就不传；未知 ID 的报错会带近似候选，据此自纠。高频 actionId 目录（运行/构建/跳转/面板/VCS/断点）先加载 `oxidea-ui-actions`；完整目录让用户开 `navigate.findAction` 面板自查。

## 六、子智能体监督：读时间线与溢出输出

你 spawn 的每个子智能体（`agent_spawn` 带 task / `agent_send`）都会以 `subagent_update` 出现在用户看到的 IDE 时间线上（Started → 完成 / 失败 / 取消）。宿主另给内置 agent 三把只读工具直达 IDE 的任务表——**只看不控**（不发 prompt、不 steer、不 cancel；操控等 HITL 规则另定）：`agent_list_tasks`（列本项目全部 agent 任务，最新在前，取 `id`）→ `agent_read_timeline`（读某任务的消息 / 工具调用（input、output、diffs）/ 计划卡 / 子智能体卡；传 `subagent`=子智能体卡的 `id` 读它的独立时间线与错误）→ 工具输出只剩 `[output truncated: …]` 通知时 `agent_read_outputs`（`id` + `toolCallId`=Tool 条目的 `id`，`offset` / `limit` 分页）拿全文。判断子智能体失败原因时**读子时间线的 `error` 与失败工具条目**，不要只看父代理拿到的回复文本。

"#;

/// 场景手册：调查（搞清代码现状）。
pub const OXIDEA_INVESTIGATE_SKILL: &str = r#"---
name: oxidea-investigate
description: OXidea IDE 调查手册——搞清代码现状的标准顺序。先看用户现场，按线索选 search_symbol/search_text/search_file/list_directory_tree，find_references 与 call_hierarchy 的用法与坑（高频名字、索引未就绪、逐层展开），读实现。开始非平凡的代码调查或评估改动影响面前加载。
---

# OXidea 调查手册：搞清代码现状

标准顺序：

0. **先看用户现场**：`get_current_file` 拿当前聚焦文件与选区（用户大概率在说它）；`get_all_open_file_paths` 看打开了哪些文件；`get_project_problems` 看 Problems 面板现有问题。用户说「这个文件/这段代码」时先查现场，不要反问路径。
1. **定位入口**，按已知线索选工具：
   - 知道符号名（类/函数/字段）→ `search_symbol` 精确定位 → `get_symbol_info` 看签名与文档。
   - 只知道报错文本或日志片段 → `search_text`（精确子串）或 `search_regex`（模式匹配）。
   - 按文件名找文件 → `search_file`（按 glob 模式匹配，走 IDE 索引）。
   - 什么都不知 → `list_directory_tree` 看结构，找模块入口再深入。
2. **追调用链**：`find_references` 看谁在调用——评估改动影响面必做这一步。它只适合具体声明的影响面分析，不要对准高频名字（id/name 这类通用字段、多实现的接口方法）——会返回全工作区成千上万条引用；那种情况改用相关文件内 `search_text`。索引分析未完成时结果会标注不完整，等就绪再查，不要把不完整结果当全貌。要逐层追调用链（谁调用了它、调用者又被谁调用；或它调用了谁）用 `call_hierarchy`：direction=incoming 看调用者、outgoing 看被调用者，每项带调用点位置（fromRanges），拿该位置再查即可逐层展开，评估改动的传递影响面靠它。只要直接引用的平面清单用 `find_references`，看声明本身的签名与文档用 `get_symbol_info`。
3. **读实现**：`read_file` 读关键路径，确认约束（参数校验、并发、错误处理套路）。IDE 版 `read_file` 支持 jar/zip 内读取与依赖源码根，比裸文件工具强。
4. **产出**：能一句话说清「问题在哪、涉及哪些文件、现有约定是什么」——说不清就继续查，不许动手改。
"#;

/// 场景手册：编码（改代码并验证）。
pub const OXIDEA_CODING_SKILL: &str = r#"---
name: oxidea-coding
description: OXidea IDE 编码手册——改代码并验证的标准步骤。edit_file/create_new_file/apply_patch 的取材与 Post-edit 诊断，rename_refactoring 与 refactor_code_action 两步用法，build_project 以 BUILD SUCCESS 为准，get_file_problems 基线对比，跑单个测试的参数与返回值。动手改代码前加载。
---

# OXidea 编码手册：改代码并验证

标准顺序：

1. **改**：`edit_file` 精确替换（oldString 从刚读过的真实内容取，不凭记忆拼；文件里多处出现就设 replaceAll）；新建文件用 `create_new_file`；一次多块改动用 `apply_patch`；语义级重命名用 `rename_refactoring`（自动连带所有引用，不要手工逐处改）；提取方法/变量、内联、改签名等结构重构用 `refactor_code_action`（先不带 actionIndex 列出该位置可用的重构，再带 actionIndex 应用，服务器连带所有引用，比手工改安全）；格式化用 `reformat_file`。三个编辑工具都走文档层（编辑器里未保存的缓冲就地补丁、不落盘），`edit_file`/`create_new_file`/`apply_patch` 的结果都会附带改动文件的「Post-edit analysis」诊断——直接读它，新出现的 error 就是你引入的，立即修。改完用 `open_file_in_editor` 把关键文件打开给用户看——改动在编辑器里可见，不是黑盒。
2. **编译**：`build_project`（或 shell 构建），以 BUILD SUCCESS 为准。大型项目首次构建常见 5-10 分钟，编译期持续输出属正常，耐心等待，不要中途判定卡死而取消。
3. **查问题**：`get_file_problems` 对改动文件——改前先记基线，改后对比，新出现的问题就是你引入的，修掉。
4. **测试**：跑与改动相关的测试并核对通过数；全量测试在收尾阶段兜底。用 `get_run_configurations` 找测试（`isTest=true` 的配置即测试配置；传 `filePath` 发现该文件的测试运行点 runPoints），`execute_run_configuration`（`configurationName` 或 `filePath`+`line`，`waitForExit=true`）跑单个测试/测试类，读返回的 `exitCode`（0=通过）与 `output`（失败详情，超长看 `fullOutputPath`）。测试失败先修再继续，不要带着红测试收尾。
"#;

/// 场景手册：运行与调试（跑起来并定位问题）。
pub const OXIDEA_RUN_DEBUG_SKILL: &str = r#"---
name: oxidea-run-debug
description: OXidea IDE 运行与调试手册——找运行配置、启动拿输出快照、查进程与停进程，断点调试的 DAP 工具链七步（set_breakpoint/start_debug_session/wait_for_stop/get_debug_state/evaluate_expression/debug_control/stop_debug_session，含 adapter 名与 extraJson 示例），定位循环。跑应用或断点调试前加载。
---

# OXidea 运行与调试手册：跑起来并定位问题

标准顺序：

1. **找配置**：`get_run_configurations` 看可用的运行/调试配置（IDE 自动检测 + 用户自定义）。
2. **启动**：`execute_run_configuration`（`waitForExit=true` + 短 timeout 拿输出快照）；长驻服务转后台后 `read_file` 其 `fullOutputPath` 日志文件看新输出。Java/agent 类项目优先走运行配置——没有配置时加载 `oxidea-java-launch` 用 mvn 启动，不要手拼 classpath。
3. **确认在跑**：`get_running_processes` 现查进程状态（只列运行配置启动的进程），不要猜；停掉用 `stop_process`（传 runId，优雅终止，UI 可见）。
4. **断点调试**（DAP 工具链）：
   1. `set_breakpoint` 在目标文件行设断点（line 1-based，可带 condition；会话启动前后都能设，断点与编辑器 UI 共享）。
   2. `start_debug_session` 启动调试会话：传 adapter（Java=java-debug、Rust/C++=codelldb、Node=js-debug、Python=debugpy、Go=delve、.NET=netcoredbg）+ program/args；适配器选项走 extraJson（如 Rust `{"cargo":{"args":["build"]}}` 构建并启动产物、Java 远程 attach 用 request=attach + `{"debugServer":"host:port"}`）。
   3. `wait_for_stop` 等待命中断点（阻塞式：等到任一线程 stopped 才返回并报告停点；已停则立即返回；程序退出/detach 时报 ended；超时默认 30s，可传 timeoutSeconds 1-300，超时返回 stopped=false 不是错误）。首次命中与每次 continue/单步后都用它等停，不要自己轮询。
   4. `get_debug_state` 看停在哪：线程 stopped=true，返回栈顶帧（文件+行）、作用域与顶层变量；传 variablesReference 逐层展开变量（一次一层）。
   5. `evaluate_expression` 在停帧上下文求值验证假设（watch/repl 语义；会话必须处于 stopped，wait_for_stop 返回即停）。
   6. `debug_control` 继续/单步（continue / step_over / step_into / step_out / pause），每次动作后接 `wait_for_stop` 等下次停点。
   7. 定位后 `stop_debug_session` 收尾（终止会话并杀调试进程树）；删断点用 `remove_breakpoint`。
5. **定位循环**：拿到报错文本 → `search_text` 定位 → `find_references` 追链路 → 读实现 → 修复 → 回到第 2 步重新验证。
"#;

/// 场景手册：Java（Maven）工程启动与进程管理。
pub const OXIDEA_JAVA_LAUNCH_SKILL: &str = r#"---
name: oxidea-java-launch
description: OXidea Java（Maven）工程启动与进程管理手册——用 mvn exec:java / spring-boot:run / copy-dependencies 启动（禁止手拼 classpath），ClassNotFoundException / NoClassDefFoundError / NoSuchMethodError 三种报错的根因与排查，多模块与 JDK 版本坑，进程收尾不留孤儿。启动 Java 工程或排查其启动失败时加载。
---

# OXidea Java 启动与进程管理手册

Java 类 agent（mvn 工程）启动失败，绝大多数是 **classpath 问题，不是代码问题**。`ClassNotFoundException` 几乎总是「手拼 classpath 漏了依赖」，不是「类不存在」。

## 启动：用构建工具，禁止手拼 classpath

**错误**（经典错误——漏掉所有依赖 jar，必报 ClassNotFoundException）：

```bash
java -cp target/classes com.example.AgentMain     # ❌ ClassNotFoundException
```

**正确**，按优先级：

1. **`mvn exec:java`**——Maven 自动构建完整运行时 classpath：

   ```bash
   mvn -q compile exec:java -Dexec.mainClass=com.example.AgentMain
   # 传参：-Dexec.args="--port 8080"
   ```

2. **Spring Boot 项目**：`mvn -q spring-boot:run`。

3. **长驻/生产式启动**——先打包再带依赖 classpath 运行：

   ```bash
   mvn -q package dependency:copy-dependencies -DoutputDirectory=target/dependency
   java -cp "target/classes;target/dependency/*" com.example.AgentMain   # Windows（分隔符 ; ，通配符必须加引号）
   java -cp "target/classes:target/dependency/*" com.example.AgentMain   # macOS/Linux（分隔符 : ）
   ```

纪律：

- 多模块工程先在聚合根 `mvn -q install -DskipTests` 一次——单模块的 `target/classes` 缺兄弟模块产物。
- 不要 `cd` 进 `target/` 里运行——相对资源路径会断。
- 首次启动失败先看 `mvn -v` 的 `Java version:` 行——JDK 版本不符（如默认 JDK 8 编译 Java 17 工程）会报出与真实原因无关的错。

## 排查：三种报错，三种根因

- `ClassNotFoundException: com.example.X`（启动即报）→ 运行时 classpath 缺类。用上面的 exec:java 或 copy-dependencies 修，不要拷 jar 补丁。
- `NoClassDefFoundError: com/example/X`（斜杠形式，运行期报）→ 编译期有、运行期缺，或静态初始化失败。先 `mvn -q compile` 确认改过代码后重新编译了；再查依赖是否 `scope=provided`。
- `NoSuchMethodError` / `AbstractMethodError` → **同一依赖的两个版本同时在场**。用 `mvn dependency:tree -Dincludes=groupId:artifactId` 定位冲突并 exclude 旧版本——不要靠调整 `-cp` 顺序碰运气。
- 想确认运行时 classpath 到底有什么：`mvn dependency:build-classpath -Dmdep.outputFile=cp.txt`，然后读 `cp.txt`。

## 停止：干净收尾，不留孤儿

先分清进程归谁管：**运行配置启动的进程在 IDE 簿记里，用 `stop_process` 停**（优雅终止，UI 可见）；**你经 shell 启动的进程（mvn/node）不在 IDE 簿记里，`stop_process` 管不到，由你负责用 shell 停**。

- `mvn exec:java` 启动的 JVM 跑在 Maven 进程里，杀 mvn 即杀 agent。优先温和终止让 shutdown hook 跑完（释放端口、落盘文件）。
- `taskkill /PID <pid> /F`（Windows）/ `kill -9`（macOS/Linux）跳过 shutdown hook——只在进程卡死时用；强杀后确认端口已释放：`netstat -ano | findstr :<port>`（Windows）/ `lsof -i :<port>`（macOS/Linux）。
- **任务收尾时停止你启动的长驻进程**（JVM/node）——不要留后台进程占着端口和锁，下一个任务或下一次启动会被它卡住（残留进程还会占住应用的单实例锁，导致应用「点了图标打不开」）。
"#;

/// 场景手册：Git（查看与提交走 IDE 工具）。
pub const OXIDEA_GIT_SKILL: &str = r#"---
name: oxidea-git
description: OXidea IDE Git 手册——查看与提交的标准顺序。get_repositories 看仓库根与进行中的操作，git_status / git_diff 看状态与差异，git_commit / git_branch 走用户确认，push / pull 等远端操作才用 shell。用 IDE 工具查看或提交变更前加载。
---

# OXidea Git 手册：查看与提交走 IDE 工具

标准顺序：

1. `get_repositories` 看项目有几个仓库根（多仓库项目必做）、当前分支、HEAD 与进行中的 merge/rebase/cherry-pick。
2. `git_status` 看工作区状态（porcelain 码 + 计数）；`git_diff` 看具体差异（staged=true 比 index 与 HEAD，否则比磁盘与 index；未保存的编辑器文本不在 diff 里）。
3. `git_commit` 提交：传 files 会先暂存再提交；不传 files 提交已暂存内容——先 `git_status` 确认那是什么。提交走用户确认；**此工具不支持 push**。
4. `git_branch` 切分支/建分支（create=true），走用户确认。
5. push/pull 等远端操作没有语义工具，才用 shell。
"#;

/// 场景手册：浏览器验证（页面操作与截图）。
pub const OXIDEA_BROWSER_SKILL: &str = r#"---
name: oxidea-browser
description: OXidea 浏览器验证手册——browser_navigate / browser_snapshot / browser_click / browser_type / browser_hover / browser_screenshot / browser_evaluate 等工具族的标准顺序。ref 句柄寻址、短命 ref 重新快照、表单逐控件操作、截图与断言、与用户直播面板共享会话。验证页面或做浏览器自动化前加载。
---

# OXidea 浏览器验证手册：页面操作与截图

工具族：`browser_navigate` / `browser_snapshot` / `browser_click` / `browser_type` / `browser_hover` / `browser_scroll_at` / `browser_drag` / `browser_evaluate` / `browser_screenshot` / `browser_close`。

标准顺序：

1. `browser_navigate` 打开页面 → `browser_snapshot` 拿可交互元素的无障碍树快照（每行 `[ref=eN] role "name"`）。
2. **快照是主感知通道**：click/type/hover 一律用 ref 句柄寻址（ref="eN"），不要像素坐标；CSS selector 与比例坐标只作兜底。
3. ref 是短命句柄，每次快照重新分配：导航后、动作返回 stale_ref 时、页面变化后都要重新 snapshot。
4. **表单逐控件操作**：联动表单（选省份才加载城市这类）每步操作后重新 snapshot 再动下一个控件——批量设值基于过期页面状态，越快错得越一致。
5. 验证结果用 `browser_screenshot`（存 `.oxidea/screenshots/`）或 snapshot 文本断言；`browser_evaluate` 用于读页面状态/断言，不用它绕过正常交互。
6. **会话与用户的浏览器直播面板共享**：你操作的页面就是用户面板里看到的页面。不要随意 `browser_close`——会断掉用户正在看的现场；任务结束保留页面。
"#;

/// 场景手册：界面操作（action 派发）。
pub const OXIDEA_UI_ACTIONS_SKILL: &str = r#"---
name: oxidea-ui-actions
description: OXidea 界面操作手册——用 ide_action(actionId) 派发 IDE 动作的规则与高频 actionId 目录（运行/停止、构建、导航、重构、面板、VCS、断点、编辑器标签）。需要开面板、跳转、触发重构菜单等纯界面操作时加载。
---

# OXidea 界面操作手册：action 派发

快捷键的本质是 action ID（Shift+F9 = `run.debug`）：按键组合随用户 keymap 变化，action ID 稳定。**不要模拟按键**——语义工具没覆盖的界面操作用 `ide_action(actionId)` 直接派发，走与快捷键/菜单/命令面板同一注册表，界面有可见反馈，需用户确认。

- 分工：代码搜索/编辑/构建/运行/调试/git 优先用语义工具（结构化输出 + 进程簿记）；开面板、跳转、重构菜单、设置等纯界面操作才用 `ide_action`。
- `when` 门控：action 在当前上下文不可用会报错（如编辑器没焦点时的编辑动作），不要盲目重试。
- 个别 action 接受 `arg`（JSON 文本字符串），不确定就不传；未知 ID 的报错会带近似候选，据此自纠。
- 高频目录（完整目录让用户开 `navigate.findAction` 面板自查）：

| 意图 | actionId |
|---|---|
| 运行/调试当前配置 | `run.run` / `run.debug`（agent 自己起进程仍优先 execute_run_configuration / start_debug_session） |
| 停止运行 | `run.stop` |
| 构建项目/模块 | `build.buildProject` / `build.buildModule` |
| 全局搜索/查找动作 | `navigate.searchEverywhere` / `navigate.findAction` |
| 跳转文件/符号/行 | `navigate.gotoFile` / `navigate.gotoSymbol` / `navigate.gotoLine` |
| 最近文件/后退/前进 | `navigate.recentFiles` / `navigate.back` / `navigate.forward` |
| 声明/实现/文件结构 | `navigate.declaration` / `navigate.implementation` / `navigate.fileStructure` |
| 下一个错误 | `navigate.nextError` |
| 格式化/优化导入/意图动作 | `code.reformat` / `code.optimizeImports` / `code.showIntentions` |
| 重命名/提取方法/重构菜单 | `refactor.rename` / `refactor.extractMethod` / `refactor.thisMenu` |
| 设置/项目结构 | `file.settings` / `file.projectStructure` |
| 项目/终端/Git/提交/服务面板 | `toolwindow.project` / `toolwindow.terminal` / `toolwindow.git` / `toolwindow.commit` / `toolwindow.services` |
| 隐藏全部面板 | `toolwindow.hideAll` |
| 提交/推送/分支/差异/回滚 UI | `vcs.commit` / `vcs.push` / `vcs.branches` / `vcs.showDiff` / `vcs.rollback`（agent 自己提交仍用 git_commit） |
| 断点开关/断点列表/求值 | `debug.toggleBreakpoint` / `debug.viewBreakpoints` / `debug.evaluate` |
| 保存/关闭标签/向右拆分 | `file.save` / `editor.closeTab` / `editor.splitRight` |
"#;

/// 全部场景手册，顺序即 [`OXIDEA_CORE_SKILL`] 索引的顺序。
pub const OXIDEA_SCENARIO_SKILLS: &[&str] = &[
    OXIDEA_INVESTIGATE_SKILL,
    OXIDEA_CODING_SKILL,
    OXIDEA_RUN_DEBUG_SKILL,
    OXIDEA_JAVA_LAUNCH_SKILL,
    OXIDEA_GIT_SKILL,
    OXIDEA_BROWSER_SKILL,
    OXIDEA_UI_ACTIONS_SKILL,
];

/// 构造常驻核心（source 标记 builtin，与框架内置同语义）；正文由 `assemble_agent` 注入。
pub fn oxidea_core_skill() -> Option<AgentSkill> {
    SkillUtil::create_from(OXIDEA_CORE_SKILL, None, "builtin").ok()
}

/// 场景手册全部解析为内置 skill（挂到 `LoadSkillTool::with_extra_builtins`）。
///
/// 常量是编译期文本，解析失败只可能是常量本身写坏了——跳过不 panic；
/// `scenario_skills_parse_and_are_indexed` 测试断言数量守恒，写坏即红。
pub fn oxidea_scenario_skills() -> Vec<AgentSkill> {
    OXIDEA_SCENARIO_SKILLS
        .iter()
        .filter_map(|md| SkillUtil::create_from(md, None, "builtin").ok())
        .collect()
}

/// 全部手册原文（核心 + 场景），供「覆盖全部 IDE 工具名」的防漂移契约测试遍历。
pub fn all_guide_texts() -> Vec<&'static str> {
    let mut all = vec![OXIDEA_CORE_SKILL];
    all.extend(OXIDEA_SCENARIO_SKILLS.iter().copied());
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 场景手册全部可解析、名字互不重复，且每个名字都以 `name` 形式出现在常驻核心的
    /// 索引里——frontmatter 写坏或索引漏项即红。
    #[test]
    fn scenario_skills_parse_and_are_indexed() {
        let skills = oxidea_scenario_skills();
        assert_eq!(skills.len(), OXIDEA_SCENARIO_SKILLS.len(), "场景手册应全部可解析");
        let mut names = std::collections::BTreeSet::new();
        for skill in &skills {
            let name = skill.name().expect("内置 skill 必有 name");
            assert!(names.insert(name.to_string()), "场景手册名字重复: {name}");
            assert!(
                OXIDEA_CORE_SKILL.contains(&format!("`{name}`")),
                "常驻核心索引缺项: {name}"
            );
        }
        assert!(oxidea_core_skill().is_some(), "常驻核心应可解析");
        assert_eq!(all_guide_texts().len(), OXIDEA_SCENARIO_SKILLS.len() + 1);
    }
}
