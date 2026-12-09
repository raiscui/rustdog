# rdog forward — 远端 loopback 服务映射到本地 loopback

## 目标

让 agent 用一条命令把**被控端 loopback 上的服务**搬到**本机 loopback**, 之后在本机直接
`curl http://127.0.0.1:<port>/...`、连 CDP、连远端 MCP 即可, 不必 ssh、不必改服务监听地址。

```sh
rdog forward lab 127.0.0.1:9222 127.0.0.1:9222   # 远端 Chrome 的 CDP
rdog forward lab 3000:3000                        # 简写: 两端同号, 默认 127.0.0.1
rdog forward lab 127.0.0.1:9222                   # 省略后一段 = 本地同号
rdog forward --list                               # 活着的转发 + 字节数 + 连接数
rdog forward --close <id>                         # 结束一条转发
```

价值只在真机路径上: 判据是**本机 `curl` 真的把远端 HTTP 服务的内容搬回来、CDP 的
websocket 双向帧真的通**, 不是"协议帧能解析"。

## 非目标 (v1 明确不做)

- UDP (DNS/QUIC 之类不在这一版)。
- SOCKS / HTTP 代理语义 (不做 `CONNECT` 解析, 不做按域名分流)。
- 反向方向 (远端监听 → 本地拨号)。
- 第三方中继 / 打洞 / 公网端口映射 (与 #227 的 NAT 映射无关, 不复用那套租约机制)。
- TLS 终结 (字节级透传, 由两端应用自己谈 TLS)。
- 端口段批量转发 (`9000-9010`)。

## 架构: 监听在本端进程, 拨号在被控端 daemon

`rdog forward` 是**本机上的一个长驻进程**。它:

1. 在**本机**绑定监听地址 (默认 `127.0.0.1:PORT`);
2. 与被控端 daemon 建立**一条**流式控制会话 (TCP / WebSocket / Zenoh session bridge);
3. 把会话上的多条并发 TCP 连接按 `stream_id` 分帧复用。

被控端 daemon 收到 `@forward` 后, 只在**它自己的回环**上拨 `remote`, 把每条 stream 的字节
搬回去。

为什么监听必须在客户端: 被控端 daemon 无法在客户端主机上 bind; 反过来把监听放在 daemon
就成了"反向方向", 明确不做。这也让「会话断 → 本地监听立即关」成为**进程语义**而不是清理
约定: 进程没了, socket 就没了。

```mermaid
sequenceDiagram
    participant App as 本机 agent 进程
    participant F as rdog forward (本机进程)
    participant D as rdog daemon (被控端)
    participant S as 远端 loopback 服务

    F->>F: bind 127.0.0.1:9222
    F->>D: @forward:{remote:"127.0.0.1:9222",...}
    D-->>F: @forward-ready {"forward_id":"...","dial_policy":"loopback_only"}
    App->>F: TCP connect 127.0.0.1:9222
    F->>D: @forward-connect {"stream_id":1}
    D->>S: TCP connect 127.0.0.1:9222
    D-->>F: @forward-connected {"stream_id":1}
    App->>F: 请求字节
    F->>D: @forward-data {"stream_id":1,"data":"..."}
    D->>S: write
    S-->>D: 响应字节
    D-->>F: @forward-data {"stream_id":1,"data":"..."}
    F->>App: write
    S-->>D: EOF (FIN)
    D-->>F: @forward-eof {"stream_id":1}
    F->>App: shutdown(SHUT_WR)
    App-->>F: EOF
    F->>D: @forward-eof {"stream_id":1}
    D->>S: shutdown(SHUT_WR)
    D-->>F: @forward-stream-closed {"stream_id":1,"reason":"peer_closed"}
```

## 协议帧

沿用 `@pty` 的形态: 一条会话上开一条双向流, 文本帧 + base64 承载字节, 不新造传输。
与 `specs/pty-control-plan.md` 的差异只有一点: PTY 是**单流**, forward 是**多流**, 所以每
个数据帧带 `stream_id`。

### 打开转发

```text
@forward:{remote:"127.0.0.1:9222",listen:"127.0.0.1:9222",ttl_ms:1800000}
@forward:{remote:"127.0.0.1:9222",listen:"0.0.0.0:9222",ttl_ms:1800000,allow_non_loopback_dial:false}
```

字段:

- `remote`: 被控端要拨的目标 (`host:port`; 省略 host 时按 `127.0.0.1`)。
- `listen`: 本端监听地址, **只用于回执与 `--list` 显示**, daemon 不 bind 它。
- `ttl_ms`: 会话寿命上限, 到期 daemon 主动 `@forward-closed {reason:"ttl_expired"}`。
- `allow_non_loopback_dial`: 客户端开关; 为 true 时请求 daemon 允许拨非 loopback 目标,
  最终仍由 daemon 侧策略判定 (见「准入策略」)。

`listen` 缺省为 `127.0.0.1:<remote port>`; `remote` 缺省 host 为 `127.0.0.1`。

### 回执: 建 / 拒

```text
@forward-ready {"forward_id":"...","listen":"127.0.0.1:9222","remote":"127.0.0.1:9222","ttl_ms":1800000,"dial_policy":"loopback_only","exposed":false,"expires_at":"2026-12-09T13:01:48Z"}
```

`@forward-ready` 是**唯一的建立成功信号**。客户端在收到它之前不许把「已就绪」写进 `--list`。

拒绝走普通 `@response` 错误对象, 带稳定 `error_code`:

| error_code | 含义 | 客户端处置 |
| --- | --- | --- |
| `forward_remote_policy_denied` | 目标不是 loopback, 且客户端没带 `--allow-remote-host` | 报策略拒绝 + 原因码, 不重试 |
| `forward_non_loopback_dial_disabled` | 客户端允许了, 但 daemon `[forward].allow_non_loopback_dial` 仍是 false | 报 daemon 策略 + 原因码 |
| `forward_remote_host_invalid` | 目标地址无法解析 / 端口为 0 | 报地址非法 |
| `forward_session_limit_reached` | 同一 daemon 上并发的 forward 会话太多 | 报资源上限 |
| `forward_requires_streaming_session` | 请求走的是 one-shot query, 不是流式会话 | 客户端改走会话入口 |
| `forward_ttl_out_of_range` | `ttl_ms` 超出 `[10s, 24h]` | 报参数错误 |
| `local_port_in_use` | 客户端 bind 时端口已被占用 | 换端口 |
| `local_listen_failed` | 客户端 bind 失败但不是占用 (权限 / 地址不存在) | 检查地址与特权端口 |
| `unsupported_by_target` | 老 daemon 不认识 `@forward` | 升级被控端 |

`@forward` 是**长会话**入口: 在 TCP / WebSocket 上它就是连接上的第一条帧, 在 Zenoh 上走
`__rdog_session_open__` 建好的 session bridge。**老 daemon 不认识 `@forward`**, 会把它当未知
控制指令回 `@response {"code":64,"error":"不支持的控制指令类型: forward"}`; 客户端读到"期待
`@forward-ready` 却收到 `@response`"必须报 `unsupported by target` 并立刻退出 (不挂住、不重试)。

### 流生命周期

| 帧 | 方向 | 语义 |
| --- | --- | --- |
| `@forward-connect {"forward_id","stream_id"}` | 客户端 → daemon | 请求为这条本地连接拨一条远端连接 |
| `@forward-connected {"forward_id","stream_id","remote_addr"}` | daemon → 客户端 | 远端拨号成功, 可以传数据 |
| `@forward-connect-failed {"forward_id","stream_id","code","message"}` | daemon → 客户端 | 远端拨号失败 (目标没开/被拒), 这条本地连接立即关 |
| `@forward-data {"forward_id","stream_id","encoding":"base64","data":"..."}` | 双向 | 字节块 |
| `@forward-eof {"forward_id","stream_id"}` | 双向 | 半关闭: 我这边不再发字节, 请对端 `shutdown(SHUT_WR)` |
| `@forward-stream-closed {"forward_id","stream_id","reason"}` | 双向 | 这条 stream 彻底结束, 双向都可以回收 |
| `@forward-close:{forward_id}` | 客户端 → daemon | 结束整条转发 |
| `@forward-closed {"forward_id","reason","ended_at"}` | daemon → 客户端 | 转发会话终态 (含 ttl / 策略 / 客户端请求) |

`reason` 取值:

- stream 级: `peer_closed`、`local_closed`、`remote_reset`、`local_reset`、`dial_timeout`
- forward 级 (`@forward-closed`): `client_close`、`ttl_expired`、`control_disconnect`、`daemon_shutdown`

**半关闭要真的传, 而且是两段**: HTTP/1.0 客户端 `shutdown(SHUT_WR)` 后仍要能读到完整响应,
反向也一样 —— 远端先 FIN 时客户端可能还在上传。规则:

- 读到一端 EOF → 只关自己 socket 的写半, 发 `@forward-eof`。**两个方向对称**: 远端先 FIN 时
  客户端可能还在上传, 那条流不许被拆掉 (`forward_should_not_tear_down_when_the_remote_half_closes_first`)。
- `@forward-stream-closed` 只在这条流的**两个方向都 EOF** (或任一侧显式 close / 出错) 之后才发。
- 收尾时 `Close` 排在写队列**尾部**, 由写线程排空后再 `shutdown(Both)`; 就地 shutdown 会丢掉
  队列里已收到的字节 (半关闭时正好是响应尾段)。
- 回归用例: `forward_should_not_tear_down_when_the_remote_half_closes_first`
  (回退该逻辑会红)。

### 拨号失败的错误码

`@forward-connect-failed.code`:

| code | 含义 |
| --- | --- |
| `remote_connect_refused` | 目标端口没人 listen (ECONNREFUSED) |
| `remote_connect_timeout` | 拨号超时 (默认 5s) |
| `remote_host_unreachable` | 路由/主机不可达 |
| `remote_policy_denied` | daemon 侧准入策略拒绝 (非 loopback 且未授权) |

## 准入策略 (daemon 侧)

两条独立规则, 都 fail closed:

1. **本端监听默认只绑 `127.0.0.1`**。只有显式 `--listen 0.0.0.0:PORT` 才对外, 且回执里
   `exposed: true` + 人读文案写明"本机对外暴露", `--list` 同样标出来。
2. **远端拨号默认只允许 loopback** (`127.0.0.1` / `::1` / `localhost`)。指向别处时:
   - 客户端未带 `--allow-remote-host` → daemon 直接拒, `forward_remote_policy_denied`;
   - 客户端带了, 但 daemon 配置 `[forward].allow_non_loopback_dial = false` (默认) →
     `forward_remote_policy_denied` (同样码, `message` 点明是 daemon 策略);
   - 两边都允许 → 放行, 回执里 `dial_policy:"explicit_allow"`。

解析目标地址时按**字面 IP / 主机名**判: `127.0.0.0/8`、`::1`、`localhost` 视为 loopback;
其余一律非 loopback。不解析 DNS 后再判 loopback (域名解析结果可随环境变化, 判据不稳定)。

`localhost` 是唯一「按名字放行」的端点, 所以拨号时补一道:**解析出来的地址必须仍是 loopback**
才允许连 (hosts/DNS 把 `localhost` 指到别处时就地拒绝, 而不是连到解析器指的地方)。拨号按解析
结果逐个尝试, 不只看第一个 (服务只听 v4 而 `::1` 排在前时不该连不上)。

daemon 配置 (三份平台模板文件同步):

```toml
[forward]
# 允许 forward 会话拨非 loopback 目标。默认关: 打开等于允许把被控端当跳板。
allow_non_loopback_dial = false
# 同一 daemon 上并发的 forward 会话上限。
max_sessions = 8
# 默认 TTL (客户端未指定时使用) 与硬上限。
default_ttl_ms = 1800000
max_ttl_ms = 86400000
```

## 不饿死控制面: 数据与控制分道

`@forward` 占住的是**它自己那条会话线程**, 不占 daemon 的 query worker:

- **TCP / WebSocket**: 每个入站连接一条线程 (既有 `inbound.mode = control` 语义), forward
  这条线程阻塞不挡别的连接。`rdog control <target> '@ping'` 是**另一条连接**, 不受影响。
- **Zenoh**: `@ping` 与 session-open 走 `control_query_handler` 的 **probe 直通 lane**
  (既有 `diagnostic_ping_should_bypass_busy_query_worker_and_preserve_queue` 守的就是这件事),
  forward 走它自己的 session bridge 线程。forward 数据帧**不进** query FIFO。
- **同一条 forward 会话上的 `@ping`**: 读循环逐行处理, 遇到 `@ping` 就地回 pong, 不排队。
  唯一例外是 daemon→socket 写侧积压到流控阈值时 (见下), 读循环被 TCP 背压顶住, 同一条会话
  上的 ping 会一起等 —— 这是**有意的**: 宁可让慢读者把这条流顶住, 也不让字节堆进内存。
  跨连接的 ping 不受影响, 验收按跨连接测。

流控与「读循环永不阻塞」(2026-12-09 过载复现实测后收紧):

- 每条 stream 一个**有界**发送队列 (64 块 × 32 KiB = 2 MiB) + 独立写线程。
- 会话读循环上的任何投递都用 `try_send`。**任何阻塞 `send` 都是缺陷**: 读循环一旦卡在满队列上,
  TTL / `@forward-close` / 客户端断开全都处理不到, 会话永久泄漏 (8 条过载转发即可让 daemon
  线程 4 → 36 且不回、下一条转发直接 `forward_session_limit_reached`)。
- 队列满 = 该流已经落后 2 MiB: **关掉这条流**并给 `reason:"stream_overloaded"`,
  对端看到显式 `@forward-stream-closed`。不静默丢字节, 也不让控制帧排在它后面。
- 每条流终态收口时 (含被上面这种原因结束的) 必须同时 `shutdown` 该 socket:
  只排队 `Close` 叫不醒一个阻塞在 `write_all` 上的写线程。
- 同一纪律在客户端一侧 (下行帧投递) 一样成立。

单会话并发流上限: **128** (`MAX_STREAMS_PER_SESSION`, 双方各自执行)。超限时 daemon 直接回
`@forward-connect-failed{code:"forward_stream_limit_reached"}` 而不 spawn; 客户端同步拒并计数,
`--list` 的 `REJ` 列显示被拒连接数。设上限的理由是资源线性增长: 每条流两边各占 2 线程 + 2 fd,
不设限时 300 条本地连接会让 daemon 涨到 600+ 线程 / 900+ fd, 直接撞 macOS 默认 `ulimit -n 256`。

## 客户端进程模型

`rdog forward` 进程内的线程:

| 线程 | 职责 |
| --- | --- |
| accept | `accept()` 本地连接, 分配 `stream_id`, 发 `@forward-connect` |
| session reader | 读会话帧, 分发到各 stream 的写队列; 处理 `@forward-*` 状态帧 |
| session writer | 独占会话写侧, 单队列串行化 (保证帧不交错) |
| 每 stream × 2 | 本地 socket 读 → `@forward-data`; 帧 → 本地 socket 写 |
| ttl / 状态 | 到期关会话; 每 500ms 把状态快照写进 `~/.rdog/forward/<id>.json` |

生命周期:

- **TTL**: 到期客户端发 `@forward-close`, 收 `@forward-closed` 后退出。daemon 侧同样守在期限上:
  TCP 会话的读循环以 250ms 为轮询粒度检查期限 (WebSocket 帧读取没有半帧状态, 不加读超时 —
  该链路靠客户端自己的 TTL 收尾, 已登记为已知缺口)。
- **会话断** (daemon 退出 / 网络断): session reader 读 EOF → 关闭本地监听 + 所有 stream →
  进程以非零退出码退出并写明原因。
- **SIGINT**: 关闭监听、发 `@forward-close`、等 `@forward-closed` (最多 2s)、退出。
- **`--close <id>`**: 写 `<id>.stop` 标记文件; 属主进程 200ms 轮询发现后走与 SIGINT 相同的路径。

## `--list` / `--close` 的状态面

转发归**客户端进程**所有, 所以状态面放在本机用户目录, 不放在 daemon:

```
~/.rdog/forward/<forward_id>.json   # 属主每 500ms 重写的状态快照
~/.rdog/forward/<forward_id>.stop   # --close 写入的结束标记
```

快照字段: `id`、`pid`、`target`、`listen`、`remote`、`status`、`exposed`、`bytes_up`、
`bytes_down`、`streams_open`、`streams_total`、`created_at`、`sampled_at`、`error`。

`--list` 读目录, 丢弃 `pid` 已不在的快照 (顺手删除陈旧文件), 输出一表 (含 `REJ` = 因并发流
上限被拒的连接数)。读数是**采样**值, 最旧不超过 500ms —— 表里写 `sampled_at`, 不假装是实时值。

## CLI

```text
rdog forward <TARGET> <REMOTE>            # 例: lab 127.0.0.1:9222
rdog forward <TARGET> <LOCAL>:<REMOTE>    # 例: lab 3000:3000
rdog forward <TARGET> <LOCAL> <REMOTE>    # 例: lab 127.0.0.1:9222 127.0.0.1:9222
  --listen <ADDR>           覆盖本端监听 (默认 127.0.0.1:<remote port>)
  --ttl <DURATION>          会话寿命, 如 30m / 2h / 90s (默认 30m)
  --allow-remote-host       允许拨非 loopback 目标 (仍需 daemon 策略放行)
  --json                    回执与 --list 用 JSON 输出
  --list                    列出本机活着的转发
  --close <ID>              结束一条转发
```

`<TARGET>` 沿用 `rdog control` 的目标解析 (`lab`、`namespace/target`、`127.0.0.1:port`、
`self`), 传输沿用既有推断 (`--transport`、`--url`、`--namespace` / `--target-name` /
`--entry-point`)。

回执 (一次一行, stderr 走人读文案):

```json
{"ok":true,"forward_id":"...","listen":"127.0.0.1:9222","remote":"127.0.0.1:9222","ttl_ms":1800000,"exposed":false,"dial_policy":"loopback_only"}
{"ok":false,"error_code":"forward_remote_policy_denied","error":"...","hint":"加 --allow-remote-host 并在 daemon 打开 [forward].allow_non_loopback_dial"}
```

## 能力协商

`@capabilities` 增加一项:

```json
"port_forward": {"status":"available","backend":"session-bridge","notes":["loopback_only_dial_default"]}
```

老 daemon 的 `@capabilities` 里没有这一项, 客户端据此**先问再做**时可以给出清晰提示;
`@forward` 本身被老 daemon 拒时按 `unsupported by target` 报错。

## 验证矩阵

e2e 全部走真实二进制 + 真实 socket (`tests/control_forward.rs`, unix):

| # | 场景 | 判据 |
| --- | --- | --- |
| 1 | HTTP: 隔离环境起真 HTTP 服务, 经 forward `GET` | 状态行/响应头/正文逐字节一致; 大响应 (>1 块) 也一致 |
| 2 | 正对照: 同一份断言**不经** forward | 连接被拒 (端口没人 listen) |
| 3 | CDP 形态: websocket 握手 + 双向文本帧回显 | 握手 101、帧内容双向一致、关闭帧正常收尾 |
| 4 | 半关闭: 客户端 `SHUT_WR` 后仍收完响应 | 收到完整正文 + EOF |
| 5 | 饱和对照: 慢读者压满转发 + 另一连接 `@ping` | pong 在 3s 预算内返回 |
| 6 | 会话断: 杀掉 daemon | 本端监听在 5s 内不可连, 客户端进程退出且不留 socket |
| 7 | 策略对照: 非 loopback 目标, 不带开关 / 带开关但 daemon 拒 | `forward_remote_policy_denied` + 原因码 |
| 8 | 老 daemon: 桩服务回 `@response {"code":64,...}` | 客户端报 `unsupported by target` 并退出, 不挂住 |
| 9 | 本地端口占用 | 客户端在拨号前报 `local_port_in_use`, 不建立会话 |
| 10 | `--list` / `--close` | 列表含 addr/字节/连接数; close 后进程退出、监听关闭、文件清理 |

## 未覆盖面 (写进 PR 描述)

- Windows 运行期未验 (CI 只编译; e2e 按 `unix` 归类)。
- Zenoh 链路的吞吐未做基准 (功能路径在 e2e 里覆盖与否见 PR 描述)。
- 单条会话上的 `@ping` 在写侧背压时会被一并顶住 (见「不饿死控制面」)。
- iOS/Android 客户端、以及 `rdog` 之外的第二实现不在本版范围。
