# rustdog 仓库知识索引

rustdog 首先被LLM agent 智能体使用，其次被人类使用。要以agent使用（AI原生）为根本。

这个文件只负责给仓库里的长期知识载体建索引。
更具体的执行规范,以外层注入的 AGENTS 指令和会话中的高优先级消息为准。

## Agent skills

### Issue tracker

Issues 和 Wayfinder maps 使用 GitHub Issues。详见 `docs/agents/issue-tracker.md`。

### Triage labels

使用默认 triage 标签词汇。详见 `docs/agents/triage-labels.md`。

### Domain docs

使用 single-context 布局。canonical glossary 是根级 `CONTEXT.md` (录制回放与 GUI mutation 域); `@computer-act` surface 的 CUA/verify/observability 术语在 `docs/glossary.md` (ADR 配套, 与 CONTEXT.md 分工不重叠)。消费规则见 `docs/agents/domain.md`。

### Knowledge carriers

载体 (skill / README / specs / docs / 六文件) 的三条维护约定, 各自配一个可执行守卫。详见 `docs/agents/knowledge-carriers.md`。

1. **载体断言必须指向真相源**: 公式 / 坐标换算 / 协议常量 / 状态机语义 / 超时默认值必须能指回 `src/` 的唯一定义; 优先写指针 (如 manifest 的 `transforms.image_to_os`) 而不是手抄公式。守卫: `python3 scripts/check-carrier-assertions.py` (CI 上是硬门禁)
2. **进度表必须带「最后复核」列**: 逐行填状态最后一次对代码/真机核实过的日期 (没核过写 `未核`)。表级日期不够 —— 每行会各自过期。
3. **提交即记账**: 每个工作 commit 都要在六文件里有条目并写 `- 提交: <sha>`; 纯账本提交豁免。守卫: `python3 scripts/check-bookkeeping.py` (本地 strict; **CI 上只报告不阻断** —— 账本滞后是流程债, 不该卡别人推送, 漏账条目用 `::warning::` 注解显示在提交/PR 视图)

改动上述载体后, 跑这两个守卫; 违反约定 ① 的实测代价: 同一份过时的换算公式曾同时住在 6 处载体, Windows 4K@200% 下差 2 倍 (2026-10-22 修复, 见 `docs/solutions/best-practices/remote-control-blocked-command-pitfalls.md`)。

## 何时优先阅读

- 修改 `src/control_protocol.rs`、`src/shell.rs`、`tests/control_lanes.rs`、`tests/control_mode.rs` 前,先看 line-control 协议规格。
- 修改 `src/pty_control.rs`、`src/control_transport.rs`、`src/zenoh_control.rs` 或 `rdog control --pty` 行为前,先看 PTY control 规划。
- 需要理解当前协议为什么会同时保留显式协议请求和裸 shell 行时,先看项目经验沉淀。
- 修改 UI script runner、GUI 自动化 JSON DSL、control-flow 脚本编译或后续 `@ui-flow` 前,先看 UI script 控制计划。
- 设计或实现 macOS Recorder capture backend、权限 lane、Secure Input 脱敏或自身注入过滤前,先看 macOS operation capture 调研。
- 修改 `.github/workflows/ci.yml`、`.github/actions/`、合并门必需检查或 onnxruntime 获取路径前,先看 CI 合并门契约 (`docs/agents/ci-merge-gate.md`)。

## 长期文件索引

- `specs/yino-rdog-usage-improvement-plan.md`
  - 主题: yino 上下文与 archive 中的 rdog 使用反馈、缺陷对账与分阶段优化方案
  - 用途: 关联现场来源、当前实现、shell 输出调整和未验证边界
  - 何时阅读: 调整 shell 初始化、Windows 生命周期回执、能力预检或复核 yino 使用反馈前

- `specs/control-line-protocol.md`
  - 主题: 当前 line-control 协议正式规格
  - 用途: 定义 `@response`、可选 request id、`@cmd#id` 与裸 shell 行共存边界
  - 何时阅读: 修改控制协议、响应格式、request id 或 shell/控制分流逻辑前

- `specs/pty-control-plan.md`
  - 主题: `@pty` / `@pty-close` 远程 PTY 会话规格
  - 用途: 固定 `rdog control TARGET --pty -- COMMAND ...`、PTY frame、透明输入、out-of-band close、Zenoh session channel 映射与验证边界
  - 何时阅读: 修改远程 PTY、control transport streaming、Zenoh session channel、`--pty-close` 或 TTY 交互行为前

- `docs/agents/ci-merge-gate.md`
  - 主题: CI 合并门契约 —— 必需检查表、触发面, 以及「测试未运行」与「测试失败」的判读口径
  - 用途: 固定 build (os) / test (os) 拆分语义、`ready_for_review` 触发面、零执行断言, 以及 ort-sys / onnxruntime dist 的预取与 `copy-dylibs` 目录前提
  - 何时阅读: 改 `.github/workflows/ci.yml`、`.github/actions/cargo-prep/`、改 job 名、新增或退役检查项、提 Merge-Ready 报告、或排查 main 上的 Windows 红点前

- `docs/solutions/`
  - 主题: 正式、分类化、可验证的长期知识库 (Bug track + Knowledge track, 按 problem_type 分类)
  - 用途: 处理 Bug、性能、权限、数据库、外部集成、非琐碎实现、架构或工作流任务时先定向检索; 新成熟经验写入前先查重叠; 每份文档经 frontmatter + claims 校验
  - 何时阅读: 任务开始前按模块/错误文本检索; 沉淀成熟经验、出现与既有结论冲突的新证据、或要复用历史验证方法时

- `docs/solutions/logic-errors/macos-ops-multi-window-runtime-baseline.md`
  - 主题: 多窗口 GUI 评测的运行时窗口基线、精确增量验收与 cleanup 契约
  - 用途: 避免 TextEdit 等会恢复窗口的 app 因 setup/prompt/verifier 状态不一致,被误判为模型能力失败
  - 何时阅读: 修改 macOS ops 多窗口 case、窗口计数 verifier、TextEdit setup/retry/cleanup,或分析多窗口模型失败前

- `docs/solutions/logic-errors/gui-resource-epoch-read-write-race.md`
  - 主题: GUI observation capture 与同 PID mutation 的 stale-write/read-write 并发契约
  - 用途: 固定 daemon-owned PID lane、capture-start token、dispatch 前后双递增和 stale response 的已验证原因
  - 何时阅读: 修改 `src/control_resource_lane.rs`、PID-backed observation producer、`@computer-act` ref mutation 或 resource epoch 语义前

- `docs/solutions/logic-errors/durable-observation-root-growth.md`
  - 主题: durable observation 根目录增长、延迟物化、日期轮转和测试隔离
  - 用途: 固定默认 store 的生命周期、活动 owner 保护、未知目录 fail-closed 和 quarantine-first 治理证据
  - 何时阅读: 修改 `src/control_observation/durable.rs`、默认 observation 路径、retention 清理或 daemon 集成测试隔离前

- `docs/solutions/logic-errors/gnu-coreutils-kill-neg-pid-argument-ambiguity.md`
  - 主题: GNU coreutils kill 负 pid 参数歧义 — 外部 kill 命令发进程组信号在 linux 上静默失效 (strace 实证 kill(-2, TERM) ESRCH), 孤儿子孙持管道写端拖满超时
  - 用途: 固定 `terminate_process_tree` 改用 `libc::kill(2)` 直发进程组信号的决策与验证链, 以及"超时标记对但总时长超标"症状的孤儿管道诊断法
  - 何时阅读: 向进程组/会话发信号、做 PTY/后台任务/shell lane 超时清理, 或考虑用外部命令 (kill/ps/pgrep) 做进程管理前

- `docs/solutions/logic-errors/local-loopback-control-lane-mismatch.md`
  - 主题: 本机自连的两种坏路径 — 把 listen 的 `0.0.0.0` 当 connect 目标 (Windows os error 10049), 以及 "端口通了但会话提前关闭" 实为该端口只跑 zenoh 协议
  - 用途: 固定未指定地址 -> 回环的映射出口 (`connect_host`)、本机 daemon 控制 lane 登记表 (`src/local_daemon_registry.rs`) 与回环端口按登记认领协议的语义; unix 仍独占 unixpipe FIFO
  - 何时阅读: 改 `rdog control` 目标解析/端口简写、`rdog control self` 本机 fast path、`run_zenoh_router` 的 inbound 关闭语义、或排查 "TCP 连上但一帧没回就断开" 前

- `docs/solutions/logic-errors/fragmented-control-line-dropped-on-read-timeout.md`
  - 主题: 分片到达的控制行被读超时清空缓冲而静默丢弃 (`read_line_limited` 入口 `buf.clear()` + `write_message` 两次 `write_all`)
  - 用途: 固定「读行状态必须跨调用存活」的三条契约 (半行保留 / 丢弃状态与计数跨调用 / 内容长度排除 CRLF 的 `\r`), 以及双侧 `strace` 对拍把「消息丢了」与「消息没发」分开的诊断法
  - 何时阅读: 修改 `src/control_line_read.rs`、`src/control_transport.rs` 的读写路径、给 line-control 加新的可中断读, 或排查「指令发了没效果但日志无异常」前

- `docs/solutions/tooling-decisions/upstream-pi-macos-ops-cli-contract.md`
  - 主题: upstream Pi v0.84.1 macOS ops 的 CLI 工具 allowlist、skill preload、agent 隔离和 models.json 边界
  - 用途: 固定 `--tools bash,read`、绝对 `--append-system-prompt`、`PI_CODING_AGENT_DIR` 与旧 Rust Pi profile 字段的迁移口径
  - 何时阅读: 修改 upstream Pi 评测命令、provider/model 配置、skill 注入或切换 `/Users/cuiluming/Library/pnpm/pi` 入口前

- `docs/solutions/conventions/pi-jsonl-v3-semantic-aggregation.md`
  - 主题: legacy Rust Pi 与 upstream Pi v3 JSONL 的 provider route、多轮和工具事件聚合
  - 用途: 固定 `message_end`、`turn_end`、session/assistant route 和缺失 `turnIndex` 的 fail-closed 语义
  - 何时阅读: 修改 `vendor/pi_events.py`、`multiTurnVerified`、provider route 判定、对话轮数统计或 Pi artifact 回放前

- `docs/solutions/architecture-patterns/ax-observation-cached-progressive-queries.md`
  - 主题: `@ax-tree` / `@ax-get` 复用 observation 缓存的六条架构不变量
  - 用途: 固定写入路径独占、epoch 真相源分层 (resource lane 为准)、tree/get 失效粒度、双重 epoch 比较、fail-closed 稳定 reason code 和受限只读视图
  - 何时阅读: 修改 `src/control_ax.rs` 的 `AxObservationCache` / `resolve_cached_*` / `bounded_for_query`, 或为其他读路径 (window/web/screenshot manifest) 设计 capture 复用缓存前

- `docs/solutions/best-practices/gui-target-owner-evidence-gate.md`
  - 主题: GUI 坐标 hit-test 的 foreign-tree 归属风险与 owner 证据门禁; WeChat 临时 no-AX 政策的本体载体
  - 用途: 固定 "请求目标与实际 hit owner 是两份状态" 的五类证据 checklist、find/get/stale 链不能替代归属验证、WeChat 允许路径与重新启用条件
  - 何时阅读: 重新引入坐标 hit-test / AX root discovery、处理重叠窗口目标归属、对 WeChat 内容定位, 或做 skill 瘦身评审前

- `docs/solutions/best-practices/zenoh-hello-locator-priority.md`
  - 主题: Zenoh autodiscovery 必须排序 Hello locator 后显式连接
  - 用途: 固定 manual scout -> locator 排序 (loopback > LAN > link-local) -> 显式 open 的多网卡连接模式, 延长 timeout 不是修复
  - 何时阅读: 修改 `src/zenoh_runtime/session.rs` 的 scout/open 路径、排查 "看见了 router 却连不上" 的多网卡现场前

- `docs/solutions/conventions/daemon-log-sentinel-e2e-contract.md`
  - 主题: daemon log 输出行是 e2e 测试的隐性启动 sentinel; "ready" 的定义是「订阅已建立、可以投递」而非「router 起来了」
  - 用途: 固定改 logger 路径/文案/level 前先 grep `wait_until_output_contains` 双侧、`start_zenoh_daemon_with_combined_output` 合流 helper 模板, ready 必须在 mailbox 通配 sub 声明之后 (RAI-576 守卫 `daemon_ready_should_be_logged_after_mailbox_subscriptions`), 以及 marker 命中后必须等到换行才算整行 (RAI-582 守卫 `sentinel_wait_must_wait_for_the_whole_line`)
  - 何时阅读: 修改 `init_logger`/fern 配置、daemon "ready" 日志或启动步骤顺序, 或新写等待 daemon 就绪的 e2e 前

- `docs/solutions/test-failures/silent-replace-anchor-assertion.md`
  - 主题: 脚本 replace 修改源码必须 assert anchor — 两次静默未命中事故
  - 用途: 固定 replace 前 assert anchor + 原子写盘 + 行级标识插入的纪律, 与对拍/探测排障法
  - 何时阅读: 写脚本批量改源码前; "改过但行为不对"的排障起点

- `docs/solutions/test-failures/asserting-a-just-released-resource-is-idle.md`
  - 主题: 断言「刚释放的资源 (端口/路径/PID) 此刻空闲」是竞态断言 — 释放后它已不受你控制
  - 用途: 固定「否定式资源状态断言 → 改成可观测事实 + 有界换号重试, 或自己全程持有该资源」的纪律, 以及「失败信息描述前置条件时先怀疑夹具」的判据; 与 parallel-test-global-state-single-lock 互链 (那条讲共享状态加锁, 这条讲释放后所有权失效)
  - 何时阅读: 写「端口空闲 / 路径不存在 / pid 未被占用」类断言前; 整套偶发红而单跑不红的排障起点

- `docs/solutions/conventions/zenoh-pub-sub-declaration-propagation.md`
  - 主题: zenoh 声明异步传播 — 无匹配订阅者的 pub 即丢
  - 用途: 固定"先 sub、留传播窗口、再触发对端 pub"的 e2e/集成时序契约与 daemon 侧投递日志纪律
  - 何时阅读: 写 zenoh pub/sub 集成或 e2e 前; "消息偶发不到达"类问题诊断

- `docs/solutions/conventions/zenoh-serial-listener-lazy-locator.md`
  - 主题: zenoh serial listener 惰性通告 — 不开设备也会进可达 locator 集合
  - 用途: 固定「可达 = 登记过, 与设备是否存在无关」的源码断言 (new_listener / get_locators / print_locators)、tcp 与 serial 失败语义的分叉, 以及 rdog 的通告前分类与四要素 warn 口径
  - 何时阅读: 改 `[zenoh].listen_endpoints`、daemon 启动策略、locator 通告或 ready 日志前; 排查「日志说有地址但对端连不上」且该 transport 是 serial 时; 给 rdog 增加新的可选 listen transport 时

- `docs/solutions/conventions/e2e-isolated-home-credentials.md`
  - 主题: e2e 子进程 HOME 隔离与三方同源凭证 (认证后的 hard gate)
  - 用途: 固定 test_isolated_home + ensure_test_home_credentials + spawn 点穷举纪律
  - 何时阅读: 新增 spawn rdog 二进制的 e2e 前; 认证开启后"连接被拒/消息未达"类失败诊断

- `docs/solutions/conventions/env-deterministic-ci-red-vs-local-green.md`
  - 主题: 读直到安静类 helper 必须区分响应前/后安静 (本地绿 CI 稳定红家族)
  - 用途: 固定 quiet-window 二分语义与 helper 注释-实现同义要求
  - 何时阅读: 写多帧响应读取 helper 前; "本地绿 CI 稳定红重跑不翻"的判别

- `docs/solutions/design-patterns/mailbox-delivery-loss-precedence.md`
  - 主题: mailbox 防丢优先于防重 — 投递语义分级的纪律
  - 用途: 固定 at-least-once 契约服从与"资源门槛在哪个 user story 反噬"的设计评审问句
  - 何时阅读: 设计消息缓存/队列语义时; 为资源保护加投递/注册门槛前

- `docs/solutions/platform-quirks/bsd-accept-inherits-nonblocking.md`
  - 主题: BSD/macOS 的 `accept()` 会把监听 socket 的 `O_NONBLOCK` 继承给新连接 (Linux 不继承) —— 产品路径与测试夹具各咬一次: 本地连接立即判 `local_reset` / 1 MiB 响应在 327 KB 处 `EAGAIN (os error 35)`
  - 用途: 固定「accept 后显式 `set_nonblocking(false)`」的修法与三处仓内先例 (`src/daemon.rs`、`src/listener/mod.rs`、`tests/connect_modes.rs`), 以及「同一行为在产品与夹具各出现一次 → 先问是不是平台语义」的判据
  - 何时阅读: 在「监听 socket 为可轮询保持 nonblocking」的路径上 accept 连接、写 e2e 夹具、或遇到「Linux 绿 / macOS 确定性红」「阻塞语义的连接上冒出 WouldBlock/EAGAIN」前

- `docs/solutions/test-failures/tty-term-dumb-environment-deterministic-failure.md`
  - 主题: "交互终端绿 + CI/agent 红" 是环境决定性失败的指纹, 不是 flake
  - 用途: 固定 TERM=dumb 等 harness 环境差异导致的确定性相反失败的诊断入口 (显式固定假设环境, 而非调时序)
  - 何时阅读: TTY/TERM/环境依赖测试在 agent shell 或 CI 稳定失败而本地交互终端通过, 或要给测试加环境固定前

- `docs/solutions/best-practices/guard-must-see-its-objects.md`
  - 主题: CI 守卫必须看见它要判的对象; 任何「读不出来」的分支默认要倒向红
  - 用途: 固定一天内三次假绿的三条形态 (看不见对象 / 位置数当「多久算忘」/ 读不出日期当「还很新」)、七条判据与负对照纪律
  - 何时阅读: 新写或修改 CI 守卫、合并门脚本、账本时序规则、任何「按时间/数量判超期」的检查前
- `docs/solutions/best-practices/parallel-test-global-state-single-lock.md`
  - 主题: 同进程并行测试共享全局状态 (env / cwd / tracing subscriber / singleton store) 必须用模块顶层唯一共享锁
  - 用途: 固定四例踩坑收敛的锁纪律 (env_test_guard / TIMEOUT_TRACE_TEST_LOCK / cwd_test_guard / observation singleton 反例边界)
  - 何时阅读: 新写或修改触碰进程级 env、cwd、全局 tracing subscriber 或进程内 singleton 的测试, 或排查 "单跑通过 / 全量并行失败" 的串台断言前

- `docs/solutions/best-practices/eval-carrier-drift-vs-model-regression.md`
  - 主题: 评测载体差异 (runner/case/prompt/binary) 会被误判成 "模型退步"
  - 用途: 固定 bisect 同款载体对照方法与载体四要素核查清单
  - 何时阅读: 评测分数跨轮下降要归因, 或更换 runner/case 集/skill 版本前后对比结论前

- `docs/solutions/best-practices/macos-tcc-stable-codesign-identity.md`
  - 主题: macOS 本地开发二进制的 TCC 授权身份稳定方案 (固定 identifier + DR 重签)
  - 用途: 与 `specs/rdog-stable-signing-identity.md` 及 `self-learning.macos-codesign-stable-dr-check` skill 互链的 solution 载体
  - 何时阅读: 排查 `cargo install` 重编后 TCC 授权失效, 或修改本地安装/发布流程前

- `docs/solutions/best-practices/macos-live-gui-testing-environment-gates.md`
  - 主题: macOS live GUI 自动化测试的环境门禁 (显示器休眠/权限归属链/焦点吞没/遮挡)
  - 用途: 固化 live e2e 三阶段门禁 (前置休眠与授权检查 / 截图前 activate 与同帧断言 / 系统工具真值对照) 与单帧识别抖动的防御 (重拍 + conf 过滤 + 候选回退)
  - 何时阅读: 编写或排查依赖屏幕捕获、合成输入、窗口枚举的 live e2e / 真机冒烟, 或遇到"间歇失败、重跑即过"类症状前

- `docs/solutions/runtime-errors/cross-compile-windows-rust-electron-tool.md`
  - 主题: Windows 交叉编译必须走 `cargo xwin` (宿主 cc 缺 MSVC CRT/SDK 头, ring 编不过) + 隐藏 child 活不过 ssh 会话 (常驻交给 schtasks)
  - 用途: 固定"macOS 上交叉编译 Windows 产物"的正确工具链与"daemon 静默秒死"的成因判据, 附 cfg 门控与 windows-sys feature 的踩坑
  - 何时阅读: 需要出 Windows 版 rdog 二进制 (或验远端 Windows 部署), 或排查 Windows 侧 daemon 进程秒退前

- `docs/solutions/best-practices/remote-control-blocked-command-pitfalls.md`
  - 主题: rdog 被当作长时远程运维通道时的实测反馈 — 阻塞死锁、截图↔click 坐标空间、`@cmd` 解释器语义、Windows 功能缺口与组合原语 (`@run`), 附逐条落地进度表
  - 用途: 固定 Windows 真机 8 小时连续作业暴露的契约缺口与它们的当前落地状态; 带空格路径远程拉起 (首选 `@run` 结构化 args)、换算公式权威来源 (`src/control_mouse/screenshot_frame.rs`)
  - 何时阅读: 用 rdog 远程控 Windows/跨机做真实作业前, 改 `@cmd`/`@run`/截图坐标/窗口 lane 前, 或需要知道哪些能力已落地哪些还欠账时

- `docs/solutions/best-practices/electron-main-process-forensics.md`
  - 主题: Electron 主进程取证 — 渲染层 CDP 看不见主进程时的 `--inspect` 取证面与双通道定位法
  - 用途: 固定"主进程挂载清单在 `ipcMain._events` 与 `_invokeHandlers` 两处"、取 target 不能按 `type` 过滤, 以及用"渲染层发 + 主进程手动调 handler"一次分开发送链与 handler 逻辑
  - 何时阅读: 远程调试 Electron 应用 (主进程状态 / IPC / busy 疑云) 前, 或改 skill 的 CDP Lane 配方前

- `docs/solutions/design-patterns/appkit-helper-subprocess-isolation.md`
  - 主题: AppKit helper UI 的子进程隔离 (daemon 非主线程建 NSPanel 触发 ObjC 异常 abort 整个进程)
  - 用途: 固化"同二进制子命令 + stdin JSON 事件"的子进程架构、手动 runloop 冲刷 (否则窗口 0x0 不可见) 与生命周期 (stdin EOF 自动退出)
  - 何时阅读: 长驻 Rust 服务需要任何 AppKit UI (overlay/通知/托盘), 或排查 `Rust cannot catch foreign exceptions, aborting` 类崩溃前

- `docs/glossary.md`
  - 主题: `@computer-act` surface 术语表 (CUA、verify policy、outcome 三态、retry strategy、density metrics、GuiTransaction)
  - 用途: ADR-0001 到 0006 的配套 glossary; `verify_failed` 已标注被 outcome 三态取代的历史语义
  - 何时阅读: 修改 `@computer-act` 请求/响应 schema、error_code、retry strategy 或 density metrics 字段前, 以及实现 ADR 时

- `EXPERIENCE.md`
  - 主题: 本项目已经验证过的协议、运行时与GUI安全经验边界,以及 rdog parser 兼容 LLM 多样化写法的机制与踩坑
  - 用途: 待整理经验收件箱, 同时保留已承接协议/运行时经验的索引性描述; 满足成熟度门禁的经验分流到 `docs/solutions/`; 帮助后续改协议时避免把 `@exit`、显式协议请求和裸 shell 行再次混淆;沉淀跨平台修复、Zenoh、log路径、AX hit-test窗口归属、app-menu capture selector 与 screenshot backend gate 等隐性契约教训;改 parser 时先读 compact 前缀路由/空格参数/引号剥离/响应自包含机制,避免破坏 LLM 兼容
  - 何时阅读: 做协议演进、回顾历史判断口径、沉淀经验时;改daemon日志/e2e polling、坐标AX root discovery、backend locator、app-menu、screenshot backend、GUI目标归属门禁、或任何 compact/对象语法解析前

- `.codex/skills/rdog-control/SKILL.md`
  - 主题: rdog-control skill,覆盖 Zenoh target-name、line-control、PTY、daemon-side `@flow`、AX/window/web/鼠标、硬件桥接,以及 `rdog ax-diff` 结构化 AX JSON diff (含 WeChat Temporary No-AX 安全政策, 2026-08-22 恢复于 v2.28; 原理与门禁见 `docs/solutions/best-practices/gui-target-owner-evidence-gate.md`)
  - 用途: agent-agnostic 且 token-lean 的执行入口,同时服务 Codex / Claude / GPT / openai-compatible / MCP / 人类。让 `rdog control` 高频路径、硬边界和验证规则与协议文档一起版本化
  - 何时阅读: 改 rdog control 相关协议、示例、README、PTY、GUI 控制、`@flow`、ax-diff子命令、WeChat内容定位策略,或调整agent适用范围/skill文案组织前

- `.codex/skills/rdog-control/references/cookbook-web-content.md`
  - 主题: 浏览器当前激活页面内的 Web 内容 AX 操作 cookbook,evidence 模式从"截图前后 diff"切到"AX JSON 结构化 diff"
  - 用途: 固定 `AXWebArea` 优先的网页内容搜索、按钮/链接匹配、`AXPress` 优先、浏览器 chrome 隔离策略,以及用 `rdog ax-diff` 做 action 前/后比对的标准化流程
  - 何时阅读: 用户要检查、列举或点击浏览器当前网页内控件,或要在 AX JSON 层做 action 前/后 evidence 对比时
- `.codex/skills/rdog-control/examples/`
  - 主题: rdog ax-diff 的小红书首页 before/after AX snapshot fixture
  - 用途: 给 cookbook 的 AX JSON diff 章节和 CI smoke 脚本一个可直接复用的最小例子
  - 何时阅读: 需要给 agent / 测试脚本演示 `rdog ax-diff` 输入/输出格式时

- `.codex/skills/rdog-control/references/cookbook-wechat-ocr.md`
  - 主题: WeChat / no-AX app 的 OCR 内容层 cookbook (`rdog.ocr.v1` 定位与 guarded coordinate 动作)
  - 用途: 固定 `@screenshot include_ocr:true` 读 OCR 行级框、文本匹配规则 (子串/续行拼接/conf 软参考)、fresh 窗口 rect 内 guarded coordinate 点击、动作后 fresh 验证与失败路径 (`OCR_ENGINE_UNAVAILABLE`/`OCR_TIMEOUT`/stale frame)
  - 何时阅读: 用户要按可见文本定位/点击 WeChat 等 no-AX app 内容, 或需要 OCR 内容层的标准操作序列与红线 (OCR 文本永不当 AX ref) 时

- `archive/manifests/ARCHIVE_MANIFEST__2026-04-06_continuous-learning.md`
  - 主题: 2026-04-06 持续学习批次的支线上下文归档说明
  - 用途: 说明哪些旧支线六文件已完成检索总结并迁入 `archive/branch_contexts/`
  - 何时阅读: 需要追溯旧支线文件为什么被归档、或想快速定位归档后的支线目录时

- `specs/rdog-port-forward-plan.md`
  - 主题: `rdog forward` —— 远端 loopback 服务映射到本机 loopback (CDP / HTTP API / MCP 调试)
  - 用途: 固定监听在客户端进程、`@forward-*` 帧族 (多流 + 半关闭)、loopback-only 拨号准入、`--ttl`/`--list`/`--close` 生命周期与「数据不饿死控制面」的分道契约
  - 何时阅读: 修改 `src/control_forward.rs` / `src/control_forward/` / `src/forward_cli.rs` / `@forward-*` 帧 / `[forward]` 配置, 或排查「本地端口没起来 / 半关闭丢尾段 / 转发时 ping 变慢 / 非 loopback 目标被拒」前
- `specs/rdog-task-spawn-control-plan.md`
  - 主题: daemon 任务执行模型从"在线阻塞"演进为"提交即返回 + 可查询后台任务"的四阶段方案
  - 用途: 固定 `@spawn` / `@task-status` / `@task-output` / `@task-cancel` 四原语、Task registry 确定性状态机、进度帧走 session channel、伴生 agent(`rdog agent`)托管与 A2A 语义层衔接边界
  - 何时阅读: 实现或评审后台任务/任务生命周期/`@flow` async 升级/伴生 agent 托管,或分析"长命令阻塞同 session"问题前

- `specs/rdog-tls-plan.md`
  - 主题: 认证层 Phase B - TLS 机密性 (tcp transport, 镜像 issue #85)
  - 用途: 固定证书布局 (~/.rdog/tls/)、rdog auth tls-init 生成策略、endpoint tcp->tls 切换、mTLS 叠加语义
  - 何时阅读: 实施或评审 TLS 加密、证书分发、mTLS, 或排查 tls/ 连接问题前

- `specs/rdog-authentication-plan.md`
  - 主题: 认证层 (usrpwd session 认证先行 + TLS 机密性后置, 镜像 issue #79)
  - 用途: 固定零配置本机安全的凭证生成策略 (~/.rdog/auth.toml)、env 覆盖、过渡开关、e2e 凭证注入契约
  - 何时阅读: 实施或评审 daemon/client/agent 认证、凭证管理、TLS 引入, 或排查"连接被拒"类问题前

- `specs/rdog-agent-messaging-plan.md`

  - 主题: 伴生 agent 与 agent 消息通道 (task-spawn Phase 3 正式 spec, 镜像 issue #71)
  - 用途: 固定 agent inbox/card/alive keyexpr 布局、rdog.agentmsg.v1 消息 envelope、daemon 侧 mailbox 有界缓存、`rdog agent` CLI 契约与 provider 无关决策回调
  - 何时阅读: 实施或评审伴生 agent 托管、agent 间消息投递/补拉/ack、能力卡片托管,或设计跨主机 agent 协作传输层前

- `archive/manifests/ARCHIVE_MANIFEST__2026-05-05_zenoh_bare_shell.md`
  - 主题: 2026-05-05 Zenoh 裸 shell 实现前的默认六文件续档与支线归档说明
  - 用途: 说明旧默认 `task_plan.md` / `notes.md` / `WORKLOG.md` 续档位置,以及 `control_zenoh_default` 支线上下文归档位置
  - 何时阅读: 需要追溯 `rdog control mac.lab` 短入口、Zenoh 裸 shell 能力统一前置上下文,或查找 2026-05-05 前默认工作记录时

- `archive/manifests/ARCHIVE_MANIFEST__2026-05-07_continuous-learning.md`
  - 主题: 2026-05-07 持续学习批次的默认六文件续档说明
  - 用途: 说明 `task_plan.md` / `ERRORFIX.md` 超过 1000 行后的续档位置,以及本轮 Zenoh PTY 生命周期经验沉淀范围
  - 何时阅读: 需要追溯 2026-05-07 前的长任务计划、错误修复记录,或确认为何当前默认 `task_plan.md` / `ERRORFIX.md` 变短时

- `archive/manifests/ARCHIVE_MANIFEST__2026-05-11_rdog_rename_continuation.md`
  - 主题: 2026-05-11 rdog 更名任务的默认 `task_plan.md` 续档说明
  - 用途: 说明 `task_plan.md` 超过 1000 行后的归档位置,以及本轮 `rcat/rustcat` -> `rdog/rustdog` 更名、legacy 兼容和权限主体经验沉淀范围
  - 何时阅读: 需要追溯 rdog 更名任务的长计划、验证证据、legacy 兼容决策,或确认为何当前默认 `task_plan.md` 变短时

- `archive/manifests/ARCHIVE_MANIFEST__2026-05-12_rdog_control_skill_worklog.md`
  - 主题: 2026-05-12 创建 `rdog-control` 全局 skill 后的 `WORKLOG.md` 续档说明
  - 用途: 说明旧 `WORKLOG.md` 超过 1000 行后的归档位置,以及本轮 skill 创建、验证和硬件/单片机表述边界沉淀范围
  - 何时阅读: 需要追溯 `rdog-control` skill 为什么创建、旧 WORKLOG 为什么被续档,或查找 2026-05-12 前默认工作记录时

- `archive/manifests/ARCHIVE_MANIFEST__2026-05-25_rdog_control_notes.md`
  - 主题: 2026-05-25 `$rdog-control` live GUI 点击任务触发默认 `notes.md` 超过 1000 行后的续档说明
  - 用途: 说明旧 `notes.md` 归档位置,以及 Chrome 小红书“首页”按钮坐标 fallback live smoke 的经验沉淀范围
  - 何时阅读: 需要追溯本轮 `rdog control mac.lab` GUI live smoke、`notes.md` 为什么变短,或排查 `@window-activate` session bridge 提前关闭线索时

- `archive/manifests/ARCHIVE_MANIFEST__2026-06-01_computer_use_density_task_plan.md`
  - 主题: 2026-06-01 computer-use density 支线 `task_plan__computer_use_density.md` 续档说明
  - 用途: 说明旧支线 task plan 超过 1000 行后的归档位置,以及 `@web-find target.window_id` / `target.window_ref` 产品化经验沉淀范围
  - 何时阅读: 需要追溯 computer-use density Phase 3F 之后的长计划、window-scoped Web target 验证证据,或确认为何当前支线 task plan 变短时

- `archive/manifests/ARCHIVE_MANIFEST__2026-06-20_worklog_rollover.md`
  - 主题: 2026-06-20 默认 `WORKLOG.md` 超过 1000 行后的续档说明
  - 用途: 说明 2026-05-12 到 2026-06-20 默认 WORKLOG 归档位置,以及 one-shot / Zenoh / GUI control 相关工作记录摘要
  - 何时阅读: 需要追溯 2026-06-20 前默认 WORKLOG 记录,或确认为何当前默认 `WORKLOG.md` 变短时

- `archive/manifests/ARCHIVE_MANIFEST__2026-06-20_branch_context_cleanup.md`
  - 主题: 2026-06-20 根目录旧支线六文件完整整理说明
  - 用途: 说明 23 个旧支线组、90 个支线六文件归档到 `archive/branch_contexts/<suffix>/` 的映射和摘要
  - 何时阅读: 需要追溯 `agent_desktop_review`、`observation_refmap_*`、`computer_use_density`、`xhs_*`、`rdog_*` 等旧支线上下文,或确认根目录为什么只保留默认六文件入口时

- `archive/manifests/ARCHIVE_MANIFEST__2026-06-25_task_plan_rollover_local_default_unixpipe.md`
  - 主题: 2026-06-25 默认 `task_plan.md` 超过 1000 行后的续档说明
  - 用途: 说明 `$oh-my-codex:plan` local-default unixpipe daemon 方案前旧 `task_plan.md` 的归档位置和续档原因
  - 何时阅读: 需要追溯 2026-06-25 local-default unixpipe 规划前的默认任务计划,或确认为何当前默认 `task_plan.md` 重新变短时

- `archive/manifests/ARCHIVE_MANIFEST__2026-06-28_task_plan_rollover_daemon_flow.md`
  - 主题: 2026-06-28 默认 `task_plan.md` 达到 1000 行后的续档说明
  - 用途: 说明 daemon-side full script `@flow` 计划前旧 `task_plan.md` 的归档位置和续档原因
  - 何时阅读: 需要追溯 `@flow` 规划前的默认任务计划,或确认为何当前默认 `task_plan.md` 重新变短时

- `archive/manifests/ARCHIVE_MANIFEST__2026-06-29_rdog_control_skill_compaction.md`
  - 主题: 2026-06-29 `rdog-control` skill 文案瘦身触发默认 `WORKLOG.md` 续档说明
  - 用途: 说明旧 `WORKLOG.md` 归档位置,以及本轮 skill token 压缩、agent-facing 叙述边界和 continuous-learning 沉淀范围
  - 何时阅读: 需要追溯 `.codex/skills/rdog-control/SKILL.md` 1.5 为什么改成执行路径组织,或确认为何当前默认 `WORKLOG.md` 重新变短时

- `archive/manifests/ARCHIVE_MANIFEST__2026-08-05_notes_rollover_native_capture_tracing.md`
  - 主题: 2026-08-05 native screenshot capture tracing 前默认 `notes.md` 续档说明
  - 用途: 说明旧 notes 的归档路径,以及 SCK timeout、xcap fallback、Screen Recording 权限事件的调研边界
  - 何时阅读: 需要回溯 native capture tracing 设计,或确认当前默认 `notes.md` 为什么重新变短时

- `archive/manifests/ARCHIVE_MANIFEST__2026-08-08_macos_ops_interaction_ledger.md`
  - 主题: macOS ops current-binary 三轮 interaction ledger 前的旧支线上下文归档
  - 用途: 记录 24 个旧支线主题、81 个文件的整组归档映射,以及 current-binary 请求数、provenance 和 parser 兼容边界摘要
  - 何时阅读: 需要追溯本轮 macOS ops 交互效率分析前的旧支线,或确认后缀上下文为何从根目录移入 `archive/branch_contexts/` 时

- `workflows/macos-ops-interaction-efficiency.md`
  - 主题: macOS ops interaction ledger、请求计量、baseline 和批准 gate 工作流
  - 用途: 固定 `agentDecisionCount`、`requestCount`、supporting shell、recovery、provenance、5 x 8 live matrix 和 fail-closed 认证口径
  - 何时阅读: 修改 macOS ops case、runner、interaction ledger、共享 parser、协议、通用 primitive 或 canonical skill 前

- `specs/zenoh-unixpipe-fast-path-plan.md`
  - 主题: rdog control macOS / Linux 本机 fast path(Zenoh `transport_unixpipe`)规划
  - 用途: 固定"同机 daemon + control 自动走 Zenoh unixpipe FIFO,失败透明 fallback 到 UDP/TCP"的契约,以及 FIFO base 路径推导、local-default registry、daemon/client 行为边界、错误处理、验收标准;包含 2026-06-21 加的 `self` / 空 target 入口设计和 2026-06-25 加的 local-default 默认 daemon 规则
  - 何时阅读: 修改 `src/zenoh_runtime.rs`、`src/zenoh_runtime/` 子模块、`src/zenoh_control.rs`、`src/config.rs` 或 `src/main.rs` 的 unixpipe 相关逻辑、`Cargo.toml` 的 `transport_unixpipe` feature、`rdog_macos.toml` / `rdog_linux.toml` 模板,或排查"同机 ping 慢" / "FIFO 创建失败" / "远端 fallback 是否生效" / "`rdog control self` 找不到 daemon"前

- `specs/rdog-user-config-dir-plan.md`
  - 主题: rdog 用户级默认配置目录 (`~/.rdog/`) 与配置查找分层规划
  - 用途: 固定配置查找顺序 (内置默认 → `~/.rdog/<platform>.toml` → cwd 平台文件 → `RDOG_`/`RCAT_` env)、`rdog config init` 默认落用户目录、与 local-default registry 的配合、12 项验收矩阵
  - 何时阅读: 修改 `src/config.rs` 的配置加载/生成 (`build_figment` / `write_example_configs`)、`rdog config init` 行为、`~/.rdog/` 目录语义,或排查"daemon 配置与 cwd 绑定" / "本机默认 daemon 身份漂移"前

- `specs/zenoh-control-plane-plan.md`
  - 主题: `rustdog` 的 canonical Zenoh router/serial control-plane 规划
  - 用途: 固定 daemon 内嵌 router、control client、native `transport_serial`、autodiscovery 默认接入 + `--entry-point` fallback、identity/keyexpr、CLI/config、runtime 边界与验证矩阵
  - 何时阅读: 规划或实现 Zenoh router/serial transport、daemon/control 互联,或准备把 control plane 从 TCP 扩到 Zenoh 之前

- `specs/zenoh-peer-peer-lan-profile.md`
  - 主题: 历史性的同 LAN `daemon = peer`、`control = peer` 规格草案
  - 用途: 保留旧 peer/peer 语义、peer discovery 行为、entry point fallback、唯一性约束与 CLI/config 的历史记录; 新实现不以此为主路径
  - 何时阅读: 仅在回顾旧 peer/peer 设计、做迁移对照或排查历史行为时

- `specs/zenoh-sdk-integration-playbook.md`
  - 主题: 其他 app 使用 Zenoh SDK 对接 `rdog` daemon 的操作手册
  - 用途: 固定当前 service/member keyexpr、query payload / reply contract、discovery / resolve / retry 策略,辅导编程智能体实现对接
  - 何时阅读: 需要让第三方 app 或编程智能体直接通过 Zenoh SDK 对接 `rdog` daemon 之前

- `specs/code-agent-rdog-control-usage.md`
  - 主题: code agent 使用 `rdog daemon` / `rdog control` 在局域网或可达远程网络上操控和协调主机的操作指南
  - 用途: 固定真实 CLI 入口、target-name 寻址、line-control/PTY/截图/按键能力矩阵、Zenoh session channel 模型、安全权限边界和 smoke 命令
  - 何时阅读: 需要让 code agent 通过 `rdog control <target-name>` 控制不同主机、编排多主机任务、或解释 `rdog control` 相比 SSH 的独特性之前

- `specs/rdog-computer-use-density-plan.md`
  - 主题: computer-use 类 GUI/Web 任务的高密度 primitive 与 bench suite 规划
  - 用途: 固定 `@gui-probe`、`@web-find`、`@web-act`、`@gui-act`、`@gui-bench` 的演进方向,以及用 `backend_request_count` / `agent_decision_points` 等指标衡量任务密度
  - 何时阅读: 准备减少 agent 手动串联 `@ping` / `@capabilities` / `@window-find` / `@ax-get` 等低级请求,实现 Web/GUI 高密度任务 primitive 或 bench baseline 前

- `docs/pi-computer-use-comparison.md`
  - 主题: `pi-computer-use` v0.5.0 与 rustdog 当前 computer-use 架构的源码级对比
  - 用途: 固定 resource-keyed epoch、successor observation、checked transaction、可信 diff 和输出预算的可借鉴边界,并记录不应复制的 Pi tool/session 模型
  - 何时阅读: 设计 GUI mutation 并发控制、动作后 fresh evidence、单资源 transaction、observation cached query 或统一响应预算前

- `specs/rdog-ui-script-control-plan.md`
  - 主题: UI script / control-flow JSON DSL 规划
  - 用途: 定义 iced_emg-compatible JSON DSL 如何适配 rdog control frames,包括 CLI-side runner、step 映射、trace/artifacts、安全策略和后续 daemon-side `@ui-flow` 边界
  - 何时阅读: 修改 UI script runner、control script、GUI 自动化 DSL、`@ui-flow`、脚本验证、坐标回放或语义动作编排前

- `specs/rdog-flow-control-plan.md`
  - 主题: daemon-side full script `@flow` 控制规格
  - 用途: 固定 `@flow` 与 GUI-only `@ui-flow` 的边界,以及 `Cmd` / `Script` / `ControlLine` / `Expect` / `SaveArtifact` / trace 的 daemon-local 执行语义
  - 何时阅读: 修改 `src/control_flow.rs`、`ControlCommand::Flow`、daemon-side script runtime、`@flow` parser/runtime、flow trace/artifact 或 shell/control 混合脚本能力前

- `specs/zenoh-sdk-agent-prompts.md`
  - 主题: 给编程智能体直接使用的 Rust / Unity Zenoh 对接实现提示模板
  - 用途: 提供可复制 prompt,指导智能体用 Zenoh Rust SDK 或 `mhama/zenoh-unity-plugin` 对接 `rdog` daemon
  - 何时阅读: 需要把对接手册进一步变成“智能体可直接执行的实现提示”之前

- `specs/zenoh-unity-querier-wrapper-design.md`
  - 主题: Unity 使用 `mhama/zenoh-unity-plugin` 对接 `rdog` daemon 的最小 query/reply wrapper 设计草图
  - 用途: 说明当前插件已有 wrapper 能力、缺失的 query/reply 封装层,以及给智能体的最小封装建议
  - 何时阅读: 需要让 Unity 侧真正开始实现 `rdog` control query/reply 对接前

- `specs/zenoh-screenshot-control-plan.md`
  - 主题: `@screenshot` 远程截图能力的控制面规划
  - 用途: 固定“截图请求继续走显式 control plane,默认 all-display composite JPEG + manifest JSON 通过 `@savefile` 返回,再以 `@response ...screenshot-bundle...` 收口; macOS 用 `sck-rs` 主路径 + `xcap` fallback,其他平台走 `xcap`”这一轮方案
  - 何时阅读: 准备实现或评审 `@screenshot`、截图结果响应格式、截图后端选择或 screenshot control 测试方案前

- `specs/rdog-multi-display-screenshot-coordinate-plan.md`
  - 主题: 多显示器 `@screenshot` bundle 和截图坐标/OS 鼠标坐标契约
  - 用途: 固定 `display:"all"`、`layout:"composite"`、`coordinate_space:"os-logical"`、virtual desktop JPEG、manifest JSON、`display:"primary"` 兼容入口、gap/rotation 和 Screen Recording 权限边界
  - 何时阅读: 准备实现或评审多显示器截图、manifest schema、后续 `@click` / `@drag` 坐标换算、或排查 screenshot 坐标偏移前

- `specs/rdog-display-scope-control-plan.md`
  - 主题: 多显示器 display scope resolver 与 action guard 控制方案
  - 用途: 固定请求侧唯一使用 `scope:{display:{...}}` / `guard:{display:{...}}`,支持 `id`、`name_contains`、`contains_point`、`window_id`、`window_ref + observation_id` resolver,并明确 `display_id` 只作为 resolved identity 返回
  - 何时阅读: 修改 `src/control_display_scope.rs`、`@observe`、`@window-find`、`@ax-find`、`@web-find`、mouse display guard、`@bootstrap` nested observe scope,或排查多显示器目标过滤和误点保护前

- `specs/rdog-display-aware-control-chain-plan.md`
  - 主题: display scope、window identity、focus verification、targeted AX/scoped visual与post-action evidence的完整控制链
  - 用途: 固定 `@window-activate guard/verify`、`@ax-find.window`、single-display observe artifact和fresh reobserve验收口径
  - 何时阅读: 实现或评审多显示器GUI动作链、目标窗口定向采集、动作后验证,或排查双屏误控/错误成功报告前

- `specs/rdog-mouse-control-coordinate-plan.md`
  - 主题: `@mouse-move` / `@mouse-button` / `@click` / `@drag` / `@wheel` 鼠标控制方案
  - 用途: 固定鼠标控制必须复用 screenshot manifest 的 `os-logical` 坐标语义,以及 press/release、click、drag、wheel 的协议字段、错误边界和验证矩阵
  - 何时阅读: 准备实现或评审鼠标移动、点击、拖拽、滚轮、button press/release,或排查多显示器鼠标坐标偏移前

- `specs/rdog-ax-screenshot-manifest-control-plan.md`
  - 主题: `@screenshot` manifest 集成 macOS AX 窗口/UI 元素结构,以及 `@ax-tree` / `@ax-press` AX control 方案
  - 用途: 固定 `include_ax`、`ax_required`、`rdog.ax.v1` manifest schema、Accessibility 权限降级语义、AXPress target locator 和错误映射
  - 何时阅读: 准备实现或评审 AX screenshot manifest、`@ax-tree`、`@ax-press`、Accessibility 权限提示,或排查 AX 元素坐标/定位歧义前

- `specs/rdog-observation-scoped-refmap-plan.md`
  - 主题: observation-scoped refmap、durable selector、semantic re-find、`@observe` 与 mouse ref 化的长期路线图
  - 用途: 固定 GUI observation 的短期 ref / 长期 selector / 重启恢复 / 语义重找 / 统一观察入口 / mouse fallback 当前契约和完整演进线,避免只做最小可用版后丢失后续目标
  - 何时阅读: 修改 `src/control_observation*`、`src/control_mouse*`、`@observe`、selector 恢复、mouse ref target,或更新 `rdog-control` skill / README / control protocol 文档前

- `specs/rdog-non-mouse-semantic-control-plan.md`
  - 主题: `@ax-action` / `@ax-set-value` / `@type-text` / `@key delivery` / `@ax-focus` / `@ax-scroll` 的非鼠标语义控制协议
  - 用途: 固定“非鼠标优先”协议能力,明确 `@ax-press` 兼容映射、AXValue 写入边界、`targeted-keyboard` / clipboard opt-in、`@key` 定向投递,以及 `@ax-focus activate:true` 复用 `@window-activate` 的边界
  - 何时阅读: 准备实现或评审非鼠标 GUI 控制、更新 `rdog-control` skill,或判断某个交互是否该先走 AX/value 而不是鼠标前

- `specs/rdog-window-control-plan.md`
  - 主题: `@window-find` / `@window-activate` / `@window-close` / `@window-resize` 的窗口状态、生命周期和窗口尺寸控制方案
  - 用途: 固定截图不可见窗口的 agent 工作流、window state schema、graceful/terminate/kill 关闭边界、hidden/minimized/occluded/cross-space 的诚实状态语义,以及 `WindowSize` 应如何通过默认恢复/激活目标窗口的 `@window-resize` 进入 control plane
  - 何时阅读: 准备实现或评审窗口发现、窗口激活、窗口关闭、窗口 resize、被遮挡窗口交互,或更新 `rdog-control` skill / UI script 的窗口控制指引前

- `specs/bidirectional-control-plane-plan.md`
  - 主题: 控制面从单向 request/reply 升级为真正双向 control peer 的规划
  - 用途: 固定“daemon 和 control 双方都能主动发送 `@key` / `@script` / `@savefile` 等显式控制指令,Zenoh 不再停留在单向 query/reply”这一轮新的架构方向
  - 何时阅读: 准备继续实现 `@savefile`、`@screenshot`、daemon 主动下发控制指令,或评审 TCP/WebSocket/Zenoh 控制模型是否仍然单向时

- `specs/control-frame-refactor-plan.md`
  - 主题: control core / outbound frame / session 抽象的分阶段重构计划
  - 用途: 固定从 `String @response` 返回模型演进到 `ControlExecutionOutcome + ControlFrame + ControlPeerSession` 的实施顺序,以及 TCP/WebSocket 先行、Zenoh 后续迁移的验证路径
  - 何时阅读: 准备开始写双向控制代码、评估先改哪层抽象、或 review `@savefile`/双向 frame 改造顺序时

- `specs/file-transfer-control-spec.md`
  - 主题: 双向分块文件传输 lane 的需求与决策记录 (2026-10-06 决策已定)
  - 用途: 固定“为什么不复用 `SaveFileFrame`”的四条硬约束、chunk 编码/大小/路径策略/目录打包四项决策,以及双向/有界/续传/摘要+穿越四条 SHALL
  - 何时阅读: 修改 `src/control_file_transfer.rs`、`@put-file`/`@get-file`/`@file-chunk`/`@file-read` 语义,或评估任何“用已有帧搬大文件”的提案前

- `specs/rdog-bulk-direct-only-spec.md`
  - 主题: bulk 传输原语的直连强制语义与请求级 relay 字节观测口径 (RAI-367, 父票 RAI-302 P7 第 3 项)
  - 用途: 固定“bulk 复用 `control_file_transfer` + 扩展网关”的现状判定, 路径判定的穷举表 (`direct`/`relay`/`unknown`/`not_applicable`), `iroh_direct_path_unavailable` / `iroh_direct_path_lost` / `iroh_path_unknown` 三个原因码, `rdog.bulk-path.v1` 快照格式与 `relay_bytes_zero` 判定式, 以及四类验收矩阵与正对照要求
  - 何时阅读: 实现 bulk 传输入口、给传输适配器加 `path_class` / relay 字节计数、写跨网 bulk 验收, 或在任何票上被提议“直连不可得时先用 relay 顶上”时

- `specs/rdog-macos-operation-capture-research.md`
  - 主题: macOS Recorder 的全局键鼠捕获、AX/Workspace 语义富化、权限生命周期、Secure Input 与 App Sandbox 边界
  - 用途: 固定 session listen-only event tap、独立权限 lane、gap/status、self-event marker、窗口几何通知和 prototype 未知项
  - 何时阅读: 设计或实现 Recorder capture runtime、扩展 `@capabilities` 的录制权限状态、处理 TCC/AX 权限恢复或验证输入自回录前

- `specs/rdog-recording-session-lifecycle.md`
  - 主题: Recording Session lifecycle control protocol
  - 用途: 固定 `@record-start` / `@record-status` / `@record-mark` / `@record-stop` / `@record-cancel`、connection ownership、required lane failure、原子 Bundle commit、远程 delivery retry、crash cleanup 和 `rdog record` wrapper
  - 何时阅读: 设计或实现 Recorder lifecycle、录制 CLI、Recording Bundle export、录制权限提示、Session 状态机或失败恢复前

- `specs/rdog-recording-journal-model.md`
  - 主题: `rdog.recording.v1` append-only Recording Journal 模型
  - 用途: 固定 JSONL envelope、journal/capture ordering、physical 与 semantic candidate、window/display snapshot、lane/redaction/gap/mark/terminal、durability、crash 和 schema compatibility
  - 何时阅读: 设计或实现 Recorder journal writer/reader、录制事件 schema、Journal validator、Replay compiler 输入或 crash orphan cleanup 前

- `specs/rdog-recording-redaction-parameter-model.md`
  - 主题: Recorder 输入脱敏与 Replay Parameter 正式规格
  - 用途: 固定 ordinary/sensitive/unknown 分类、redaction segment、canonical descriptor、typed `TypeText`、runtime-only bindings、capability/transport gate、审计与 no-retry 边界
  - 何时阅读: 设计或实现 Recorder 输入分类、Secure Input/paste 脱敏、Replay 参数、`flow_parameters` capability、参数 transport gate 或参数化 `TypeText` 前

- `specs/rdog-recording-semantic-promotion-policy.md`
  - 主题: Recording Journal到Replay Script的Semantic Promotion与Guarded Coordinate Fallback正式规则
  - 用途: 固定semantic优先、ambiguous/stale fail closed、coordinate独立门禁、Window Geometry Precondition边界和fresh verification要求
  - 何时阅读: 设计或实现Replay compiler、Recording semantic candidate选择、Participating Window geometry编译、坐标fallback或replay verification前

- `specs/rdog-recording-window-geometry-policy.md`
  - 主题: Recorder Participating Window与Window Geometry Precondition正式规则
  - 用途: 固定事件驱动participation、pre-action initial snapshot、intentional move/resize、durable window/display解析、normal windowed边界、精确topology、`@window-resize`编译顺序与fail-closed verification
  - 何时阅读: 设计或实现Participating Window识别、geometry journal enrichment、Replay preflight、窗口位置大小恢复、多显示器geometry guard或Recording Journal到`rdog.flow.v1`的window step编译前

- `specs/rdog-recording-bundle-schema.md`
  - 主题: Recording Bundle schema 与原子导出正式规格
  - 用途: 固定单一确定性 `.rdogrec.tar` 归档、manifest schema、per-file 与 whole-archive SHA-256、USTAR determinism、canonical JSON、evidence allowlist、Bundle size 边界、单帧 `@savefile` 远程交付、completed retry 幂等、connection ownership 与 `delivery_failed` 语义
  - 何时阅读: 设计或实现 Recording Bundle writer、manifest 序列化、TAR 字节确定性、Bundle 完整性校验、远程交付 sequence、`@savefile` 路径或 completion retry 前

- `specs/rdog-replay-preflight-guard-verification.md`
  - 主题: Replay preflight、guard 与 verification policy 正式规格
  - 用途: 固定 Bundle provenance gate、8 个顺序 preflight gate、reject reason code 命名空间、state-mutating action 必须 post-action verification、best-effort 与 strict 的差异、5 类 safety rollback trigger 与统一收口动作
  - 何时阅读: 设计或实现 replay preflight 检查链、quarantine 隔离机制、verification 报告 contract、最小 safety rollback 路径或 best-effort profile 前

- `specs/rdog-recording-replay-compiler-prototype.md`
  - 主题: Recording Replay Compiler prototype 设计说明(ticket #8 交付物)
  - 用途: 固化 prototype binary 的 11 项 pass 责任、determinism contract、fixture 覆盖、stub 与 emit-time 实现区分,以及留给 production compiler 的延后工作
  - 何时阅读: 改造 prototype 为 production compiler、补全 stub pass(scroll_coalesce / shortcut_hotkey)、设计 `@flow` 集成或 `manifest.compiler.version` 校验前

- `specs/rdog-acceptance-matrix.md`
  - 主题: 首版验收矩阵、fixtures 与性能预算正式规格(ticket #7 交付物)
  - 用途: 固化 7 大类验收测试维度、fixtures 目录、性能预算数值、crash recovery 3 场景、E2E record→compile→replay 验收条件、长录制 soak 场景、acceptance pass/fail 硬条件与 report 格式
  - 何时阅读: 准备实施 acceptance matrix、扩展 fixtures 集、调整性能预算、跑 E2E / soak CI 检查、或评审 macOS 首版 release readiness 前

- `specs/rdog-wayfinder-overdesign-simplification.md`
  - 主题: Wayfinder resolution spec overdesign 简化方案(ticket #13 交付物)
  - 用途: 固化 4 个 closed spec (#4 / #9 / #8 / #7) 累积抽象的删减/合并方案,每个简化标注 ceiling 与 upgrade trigger
  - 何时阅读: 准备重写已 close Wayfinder spec、引入 v2 协议、需要 warning/reporting/多 soak 等当前被删除的抽象、或评审 macOS 首版 release readiness 之前确认简化已落地前
- `specs/rdog-stable-signing-identity.md`
  - 主题: 稳定的 codesign 身份方案 (GitHub issue #40), 解决 `cargo install` 重编后 macOS TCC 授权失效
  - 用途: 固定"install 后用固定 identifier + 自定义 DR (`designated => identifier \"rdog\"`) 重签, DR 跨构建字节级稳定, TCC 授权保留"的决策, 以及一次性迁移成本与验收方法
  - 何时阅读: 修改本地安装/发布流程、封装 `install-signed` 脚本、排查 daemon 权限反复失效, 或评审 macOS 授权生命周期方案前

- `specs/rdog-ocr-content-layer-plan.md`
  - 主题: OCR 内容层正式规格 (Wayfinder map #95 终点交付, no-AX app 通用内容识别, WeChat 首验收场景; v1.1 引擎修订)
  - 用途: 固定 oar-ocr (PP-OCRv6 tiny) 第一引擎 (~0.35s / 召回 89-93%, Vision 因慢 2.6x + fast 档中文不可用已移除)、`@screenshot include_ocr` 与 `rdog.ocr.v1` manifest 层 schema、请求级失败 reason code、OCR 坐标 guarded coordinate 动作链路 (政策 v2)、模型 auto-download/OAR_HOME 分发与 e2e 注入纪律、三件套+识别错误负例验收矩阵
  - 何时阅读: 实现/评审 daemon OCR 能力、修改 `@screenshot include_ocr` 协议或 `ocr_*` reason code、WeChat 等无 AX app 的内容定位, 或回顾 OCR 引擎/分发/阈值决策前


## [2026-08-30 11:00:00] [Session ID: current] 积压核验处置 (Phase 1-3 + 认证 A/B + 测试隔离全链复盘)

### 已 Capture (新增指针, 双校验全过)
- [2026-08-21]+[2026-08-29] replace 静默未命中两次 ->
  `docs/solutions/test-failures/silent-replace-anchor-assertion.md`;
  同步产出用户级 skill `self-learning.script-replace-must-assert-anchor`
  (两次独立事故满足升级门槛)。
- [2026-08-29] zenoh 声明异步传播/无匹配订阅者即丢 ->
  `docs/solutions/conventions/zenoh-pub-sub-declaration-propagation.md`。
- [2026-08-29] e2e HOME 隔离与三方同源凭证 ->
  `docs/solutions/conventions/e2e-isolated-home-credentials.md`
  (吸收并升级 2026-08-19 14:30 配置隔离条目的认证层续篇)。
- [2026-08-28] 读直到安静 helper (recording CI 稳定红) ->
  `docs/solutions/conventions/env-deterministic-ci-red-vs-local-green.md`
  (与 TERM=dumb 同族, 三例环境决定性家族成形)。
- [2026-08-29] mailbox 防丢优先于防重 ->
  `docs/solutions/design-patterns/mailbox-delivery-loss-precedence.md`。

### 核验后保留为 inbox (缺口注明)
- [2026-08-19 23:30] 并发工作树 commit 主题拆分: 第三次实践已发生
  (PR #92 前的错分支事故已按纪律修复), 但仍以消极证据为主; 维持 inbox。
- [2026-08-19 14:30] 配置目录集成测试隔离: 认证层续篇已由
  e2e-isolated-home-credentials 承接大半, 原条目的 Windows/Linux 缺口仍在,
  保留待补证。

### 无 Capture 必要 (代码/spec 即载体)
- task-spawn 四阶段/agent messaging/认证/TLS 的设计契约: 四份 specs + 5 张
  design ticket 承接, AGENTS.md 已索引。
- CI 事件异常 (PR #90/#91): 平台瞬时问题, workaround 已验证
  (workflow_dispatch --ref), task_plan 有完整记录, 不构成长期知识。
- mailbox 通配 sub 单点归属/材料 fail-fast 等: 代码注释 + ticket 承接。

## [2026-11-26] RAI-383 serial listener 惰性通告

### 已 Capture (新增指针)
- [2026-11-26] zenoh serial listener 不开设备也进可达 locator 集合 ->
  `docs/solutions/conventions/zenoh-serial-listener-lazy-locator.md`
  (Windows 真机反证「打不开就 exit(1)」的推论 + 通告前分类实现 + share_mode 0 探测修复)。
