---
title: BSD/macOS 的 accept() 会把监听 socket 的 O_NONBLOCK 继承给新连接 (Linux 不继承)
date: 2026-12-09
last_updated: 2026-12-09
module: control
component: control_forward client / e2e fixtures / inbound listener
problem_type: platform_quirk
severity: high
status: active
tags:
  - nonblocking
  - accept
  - macos
  - bsd
  - linux
  - would_block
  - eagain
  - port-forward
  - e2e-fixture
verified_by:
  - "产品侧 (RAI-1497, 2026-12-09 CI): head a0a166e 之前 test (macos-latest) 上 control_forward 三条 e2e 稳定红 (HTTP 往返 / websocket 帧 / zenoh), 同一 head test (ubuntu-latest) 全绿"
  - "夹具侧 (同票): 修完产品侧后 macOS 仍红, 真机 trace 原话 `server body write failed after 1048576 bytes: Resource temporarily unavailable (os error 35)` + `app read EOF after 327212 bytes`, 正文只到 327114 字节"
  - "修复后 MacBook Air2 / macOS 15.7.5: tests/control_forward.rs 11 passed 连跑 3 轮; CI 上 test (macos-latest) 转绿"
related_solutions:
  - docs/solutions/logic-errors/local-loopback-control-lane-mismatch.md
  - docs/solutions/test-failures/tty-term-dumb-environment-deterministic-failure.md
root_cause: "监听 socket 为可轮询退出被设成 nonblocking 后, BSD/macOS 的 accept() 把 O_NONBLOCK 继承给新 socket (Linux 不继承, rust-lang/rust#67027); 之后任何「此刻读不到/写不下」都被读成 WouldBlock/EAGAIN 硬错误"
resolution_type: "accept 之后立刻对已接入 socket 显式 set_nonblocking(false) —— 产品路径与测试夹具都要做; 判据是「同一行为在产品路径和测试夹具里各出现一次」时先问是不是平台语义"
---

# BSD/macOS 的 accept() 会把监听 socket 的 O_NONBLOCK 继承给新连接 (Linux 不继承)

## Problem

`rdog forward` (RAI-1497) 在 Linux 上全绿, 在 macOS CI 上稳定红, 且红了**两轮**, 两轮的红是同一句平台语义
在两个地方各咬了一次。

### 第一轮: 产品路径

`src/control_forward/client.rs` 的本地监听为了能轮询退出信号设成了 nonblocking
(`listener.set_nonblocking(true)`), `accept()` 出来的 socket 没有恢复阻塞模式。于是:

- macOS 上已接入的 socket 仍是 nonblocking;
- 本机应用连上来但还没发第一个字节时, 转发侧第一次 `read()` 立刻返回 `WouldBlock`;
- `stream_reader` 把「非 Interrupted 的读错误」当成真错误, 发
  `@forward-stream-closed{reason:"local_reset"}` 并收流;
- 本机应用看到的是「刚连上就被 EOF」。

指纹: **本地连接第一次读不到字节就被判 `local_reset`**, 于是 HTTP 往返 / websocket 握手回声 /
Zenoh 链路三条 e2e 一起红, 而 Linux 上同一 head 三条全绿。

### 第二轮: 测试夹具

修好产品侧后 macOS 仍然红, 症状换成「1 MiB 响应只到 327114 字节」。真机 (MacBook Air2) 上跑
targeted 用例并打出夹具 trace, 原话是:

```
server body write failed after 1048576 bytes: Resource temporarily unavailable (os error 35)
app read EOF after 327212 bytes
```

同一个原因: 测试里的 HTTP / websocket 服务也是「监听 nonblocking + `accept()` 后没恢复」,
于是 1 MiB 的 `write_all` 在 socket 缓冲写满后拿到 `EAGAIN` (`os error 35`), 服务侧 `return`
导致连接被关, 客户端读到的正文只有 327 KB 左右。

## 为什么 CI 上只有 macOS 红

`accept()` 对 `O_NONBLOCK` 的继承是平台语义差异: **BSD/macOS 把监听 socket 的 file status flags
继承给新 socket, Linux 不继承** (rust-lang/rust#67027)。Linux 读不到数据时阻塞等待, 同一段逻辑
完全看不出问题; 到了 macOS 才变成「立刻返回 `WouldBlock`/`EAGAIN`」。

这类差异的形状是**: 同一份代码在 Linux 上绿、在 macOS 上确定性红, 重跑不翻**, 与 flake 的区别在于
它从第一次运行就红, 且失败的断言形状稳定 (不是时序)。

## 正确修法

`accept()` 之后立刻把已接入的 socket 恢复成阻塞:

```rust
match listener.accept() {
    Ok((socket, peer)) => {
        // 监听 socket 为可轮询退出保持 nonblocking; 交给业务逻辑的会话 socket 必须回到阻塞,
        // 否则「暂时还没数据」会被误判成 WouldBlock 真错误。
        socket.set_nonblocking(false)?;
        handle(socket, peer);
    }
    Err(err) if err.kind() == io::ErrorKind::WouldBlock => { /* poll 一轮 */ }
    Err(err) => return Err(err),
}
```

仓里本来就有两处先例 (同样的注释, 同样的修法), RAI-1497 的新代码没有照抄:

- `src/daemon.rs:354` (inbound listener 交给 shell 的会话 socket)
- `src/listener/mod.rs:167` (accept 帮助函数)
- `tests/connect_modes.rs:75` (e2e 里的控制器连接)

修复落点 (RAI-1497): `src/control_forward/client.rs` 的 `accept_stream` 开头; 夹具三处 accept
(`tests/control_forward.rs` 的 HTTP 服务、websocket 服务、裸半关闭服务)。

**测试夹具同样是产品**: 夹具也 accept 真实连接, 也会踩同一个平台语义。修产品不修夹具, CI 只会
从「红在断流」变成「红在截断」, 判据却没变。

## 可复用的判据

1. **同一个行为在产品路径和测试夹具里各出现一次 → 先问是不是平台语义**, 不要当成两个独立 bug
   分别修。两次独立修补会各补一半, CI 仍然红。
2. 见到「Linux 绿 / macOS 确定性红、失败断言形状稳定」时, 优先怀疑 `accept()` 继承的
   `O_NONBLOCK`(本条)、`SO_NOSIGPIPE`、`SO_RCVTIMEO` 这类 per-socket 语义差异, 而不是时序。
3. `WouldBlock` / `EAGAIN` 出现在**阻塞语义**的连接上时, 先回头找「这个 fd 是谁 accept 出来的、
   继承了什么 flag」。
4. 端到端夹具的写失败要能被读到: 只 `if write_all(..).is_err() { return }` 会把平台错误变成
   「对方提前关了」; 把 `err` 与已写字节数记进 trace, 失败断言里带出来 (本节的两句 trace 就是
   这样拿到的)。

## Verification

- 产品侧: 修复前 macOS CI `test (macos-latest)` 上 `control_forward` 三条 e2e 红 / ubuntu 绿;
  修复后 MacBook Air2 (macOS 15.7.5) 上 `tests/control_forward.rs` **11 passed**, 连跑 3 轮全绿;
  CI 上 `test (macos-latest)` 转绿。
- 夹具侧: 修复前真机 trace 的 `EAGAIN (os error 35)` + 正文 327114 字节; 修复后同一用例 1 MiB
  正文逐字节一致。
