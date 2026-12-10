---
title: 断言「刚释放的资源此刻空闲」是竞态断言 — 端口/路径/PID 都不再受你控制
date: 2026-12-10
last_updated: 2026-12-10
module: tests
component: test_ports / control_forward e2e
problem_type: test_failure
severity: medium
status: active
tags:
  - testing
  - race
  - port-allocation
  - flake
  - assertion
  - resource-ownership
verified_by:
  - "RAI-1530: main 8b20c35 / 9633540 / a9b7f95 上 `forward_should_carry_http_both_ways` 偶发红, 基线约 1/30 轮; 失败断言是 `assert!(!is_listening(listen_port))`"
  - "修法落地后 main 同款夹具: 整套连跑 40 轮 0 失败 + 冷启 (每轮 cargo clean -p rustdog) 5 轮 0 失败"
related_solutions:
  - docs/solutions/best-practices/parallel-test-global-state-single-lock.md
  - docs/solutions/test-failures/tty-term-dumb-environment-deterministic-failure.md
root_cause: "allocate_tcp_port 用 bind 探针拿号后立刻 drop socket, 号已回到内核可分配池; 之后任何进程/线程都可能占它, 此时断言「这个号空闲」等于赌两次事件之间的时序"
resolution_type: "断言可观测的事实而不是资源状态: 只断「此刻没人应答」, 且被占时换号重试 (有界); 需要独占就由测试自己全程持有该资源, 不要把「释放后回来抢」当成断言对象"
---

# 断言「刚释放的资源此刻空闲」是竞态断言

## Problem

`tests/control_forward.rs` 的反向对照要证明「转发建立之前, 这个本地端口不可达」, 写成了:

```rust
let listen_port = allocate_tcp_port();
assert!(!is_listening(listen_port), "listen port {listen_port} should be free before the forward starts");
```

`allocate_tcp_port` 的实现是**bind 探针**: 绑定 `127.0.0.1:port` 成功后立刻 drop 监听 socket, 再把号返回。
所以 `is_listening` 执行时, 这个号**早已回到内核的可分配池**——本进程的其它线程、别的测试二进制、
机器上任何进程都可能在这两步之间把它拿走。红的时候失败信息是这句"端口应该空闲", 而产品根本没有错。

指纹: 整套跑时偶发 (实测约 1/30 轮), 单跑该用例几乎不红, 重跑即过; 报错内容是**前置条件**不是行为结论。
RAI-1530 前两轮把它误判成「冷启首轮就绪超 5s」, 冷启 5 轮全绿也没能证实 —— 因为断言错的不是时延。

## 为什么这是竞态断言, 不是产品缺陷

- 分配器返回的是**号码**, 不是**所有权**。从 drop 的那一刻起, 断言的对象就不再受测试控制。
- 同一个形态的其它载体还有: 临时目录路径 ("这个路径此刻不存在")、PID ("这个 pid 已经不被占用")、
  文件句柄/socket 的 fd 号、以及任何"用完就关"的东西。
- 它与「共享状态要加锁」不是同一类问题: 锁能串行化**你的**访问, 但拦不住**别人**在你释放之后来抢。

## 正确修法

1. **只断言可观测的事实**。反向对照真正要的是「此刻连上去没人应答」, 不是「号空闲」:
   探测一次 connect, 失败即成立。
2. **被占就换号重试, 有界**。有人应答说明这个号被别人抢走了 —— 那是环境噪音, 不是被测行为。
   换一个新的号再试 (本仓实现: 5 次), 五次都被人抢走才 panic, panic 里带端口号与每次 connect 的实际结果。
3. **需要独占就自己全程持有**。若断言的对象必须由一个资源代表 (例如"这个路径在启动前不存在"),
   就由测试先创建/持有它, 断言改成对**自己的**那个实例下结论, 不要"create 再 remove 再断言不存在"。

`forward_should_carry_http_both_ways` 走的是第 1+2 条: 这个号稍后要由 forward 客户端 bind,
测试没法全程持有它, 所以把"空闲"换成"没人应答 + 被占换号", 判定收敛到 helper 的最后一次探测里
(不要再补一次 connect 断言, 那只是又开一个新窗口)。

```rust
fn allocate_quiet_listen_port() -> u16 {
    const ATTEMPTS: usize = 5;
    for attempt in 1..=ATTEMPTS {
        let port = allocate_tcp_port();
        match probe_connect(port) {
            Err(_) => return port,          // 没人应答: 反向对照成立
            Ok(()) => { /* 有人抢到这个号: 换一个 */ }
        }
    }
    panic!("连续 {ATTEMPTS} 次分配到的端口在转发建立前就有人应答");
}
```

### 探测过了还不够: 真正的 bind 发生在子进程里

把"空闲断言"换成"探测没人应答"只关掉了**第一段**窗口。号要由被测的那个子进程 (本仓是
`rdog forward`) 在**进程启动之后**才 bind —— 从探测到子进程 bind 之间又是一个窗口, 抢占的表现
从"前置断言红"变成"客户端报 `local_port_in_use`"。夹具要把**分配 + 启动**当成一对来重试:

```rust
for attempt in 1..=ATTEMPTS {
    let port = allocate_quiet_listen_port();
    let (forward, receipt) = spawn_forward(.., port, ..);
    if !forward.id.is_empty() { return (forward, receipt, port); }
    if !diagnostics.contains("local_port_in_use") { return (forward, receipt, port); } // 真失败照报
    // 被抢: 等子进程退出后换号重来
}
```

判据: **只重试探测不重试使用, 窗口只是挪了个位置。**重试的边界要落在"资源被谁占用"这件事的
整个区间上, 并且只在占用类错误上重试 —— 别的失败必须原样交回。

## 可复用判据

1. 断言里出现「空闲 / 不存在 / 没被占用」这类**否定式状态**时, 先问: 我此刻还拥有这个资源吗?
   不拥有 → 这条断言在赌时序, 改成断言可观测结果, 或自己持有资源。
2. 这种红的信息永远是"前置条件不满足", 而产品的行为断言不会这么说 —— 看到失败信息描述前置条件,
   先怀疑夹具而不是被测对象。
3. 重试必须**有界**且把每次尝试的原因写进 panic; 无界重试会把真缺陷转成偶发。
4. 别用「把预算加大」来治它: 竞态断言的失败概率与预算无关 (RAI-1530 第一轮就是这么误判的)。

## Verification

- 修前: `main` `8b20c35` / `9633540` / `a9b7f95` 上该用例偶发红, 基线约 1/30 轮。
- 修后 (同款夹具, RAI-1530): 整套连跑 **40 轮 0 失败**, 冷启 (每轮 `cargo clean -p rustdog` 后立刻整套跑)
  **5 轮 0 失败**; 每轮 16 passed / 0 failed。
- 全仓检索同一形态: 只有这一处是"断言端口空闲"; 其它 `free_tcp_port()` helper 是 bind 后立刻**自己使用**
  该号 (窗口更窄, 但仍属同一类赌时序, 未在本票改动)。

## 同类问题: 并行用例里 spawn 真进程要限并发

同一套用例的第二次红了另一个形态: `forward_should_carry_websocket_frames` 红在
「forward 监听在 15s 预算内没起来」(`main` `5fc127c` 上 30 轮 1 红)。`tests/control_forward.rs`
的 16 个用例每个都 spawn 一个真 daemon + 一个真 forward 客户端, 默认并行 (`--test-threads`
= CPU 数) 时十几个 daemon 同时启动 —— 小机器上就是资源争抢, 表现成"预算内没就绪"。

判据与做法:

- **夹具预算 (15s) 不是这类问题的解**: 争抢严重时预算再大也只是把红往后推, 而且掩盖真实的
  资源不足。先限**同时启动**的数量, 再看预算够不够。
- 用**读数**定上限: 先量 `--test-threads=1/2/4/8` 各自 20 轮的失败率与单轮耗时; 本仓实测该机器上
  各档 0 失败、耗时 5.0s / 2.75s / 1.91s / 1.49s —— 读数只能定"代价", 定不出"失败阈值"时, 就取
  一个**保守上限**并写明它保守 (本仓取 4: 峰值 8 个 spawned 进程, 只比不限并发慢 0.5s)。
- 实现形态是**模块级信号量** (Mutex + Condvar, 每个用例开场占一个名额、drop 归还), 只限并发,
  不串行化断言 —— 与 `parallel-test-global-state-single-lock` 的"共享状态要加锁"是两件事。
- 诚实边界: 该机器上复现不了的 flake, 只能靠"原理上把并发压到机器吃得下的水平"来治; 是否真治住
  得在出事的机器上看。

## 与相邻纪律的关系

- [`parallel-test-global-state-single-lock`](../best-practices/parallel-test-global-state-single-lock.md):
  那条讲**进程内共享状态** (env / tracing subscriber / singleton store) 要串行化; 本条讲**释放后不再归你**
  的资源 —— 加锁解决不了, 只能改成观测式断言或自己持有。两条都要遵守, 不要相互替代。
- [`tty-term-dumb-environment-deterministic-failure`](./tty-term-dumb-environment-deterministic-failure.md):
  那条讲"环境决定性的确定性失败"; 本条是"真竞态", 指纹相反 (重跑会翻)。
