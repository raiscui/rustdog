# rdog forward — 远端 loopback 服务映射到本地 loopback

## 目标

让 agent 用一条命令把**被控端 loopback 上的服务**搬到**本机 loopback**, 之后在本机直接
`curl http://127.0.0.1:<port>/...`、连 CDP、连远端 MCP 即可, 不必 ssh、不必改服务监听地址。

```sh
rdog forward lab 127.0.0.1:9222 127.0.0.1:9222   # 远端 Chrome 的 CDP
rdog forward lab 3000:3000                        # 简写: 两端同号, 默认 127.0.0.1
rdog forward lab 127.0.0.1:9222                   # 省略后一段 = 本地同号
rdog forward lab --map 9222=127.0.0.1:9222 --map 3000=127.0.0.1:3000
rdog forward --list                               # 活着的转发 + 字节数 + 连接数
rdog forward --close <id>                         # 结束一条转发或整组映射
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
2. 每个映射与被控端 daemon 分别建立**一条**流式控制会话 (TCP / WebSocket / Zenoh session bridge);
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
    D-->>F: @forward-ready {"forward_id":"...","dial_policy":"loopback_only|daemon_any|daemon_allow_hosts"}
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
@forward:{remote:"10.0.0.5:80",listen:"127.0.0.1:8080",ttl_ms:1800000,allow_non_loopback_dial:false}
```

字段:

- `remote`: 被控端要拨的目标 (`host:port`; 省略 host 时按 `127.0.0.1`)。
- `listen`: 本端监听地址, **只用于回执与 `--list` 显示**, daemon 不 bind 它。
- `ttl_ms`: 会话寿命上限, 到期 daemon 主动 `@forward-closed {reason:"ttl_expired"}`。
- `allow_non_loopback_dial`: 客户端的**意图声明** (`--allow-remote-host`)。它不再能单独
  放行任何东西: 非 loopback 目标能不能拨, 只由 daemon 的 `[forward].dial_policy` 决定
  (见「准入策略」)。保留这个字段是为了让拒绝原因码分得开。
- `require_daemon_instance: true`: 组客户端请求在 `@forward-ready` 中附带 `daemon_instance_id`。
  它是 daemon 进程内生成的、不跨重启复用的 UUID，用于比较组成员是否由同一进程接纳，
  不是主机身份、认证凭据或新的权限。普通单条转发不发送该请求字段，其回执也不包含 UUID。

`listen` 缺省为 `127.0.0.1:<remote port>`; `remote` 缺省 host 为 `127.0.0.1`。

### 回执: 建 / 拒

```text
@forward-ready {"forward_id":"...","listen":"127.0.0.1:9222","remote":"10.0.0.5:80","ttl_ms":1800000,"dial_policy":"daemon_allow_hosts","exposed":false,"expires_at":"2026-12-09T13:01:48Z"}
```

`@forward-ready` 是**唯一的建立成功信号**。客户端在收到它之前不许把「已就绪」写进 `--list`。

`dial_policy` 报的是**这次放行的依据**, 不是配置里的字面值:

| `dial_policy` | 含义 |
| --- | --- |
| `loopback_only` | 目标是 loopback (解析后仍全部是 loopback) |
| `daemon_any` | daemon 配置 `dial_policy = "any"` 放行了非 loopback 目标 |
| `daemon_allow_hosts` | daemon 配置 `dial_policy = "allow_hosts"` 且解析出的每个地址都在白名单内 |

客户端回执 (`rdog forward --json`) 另带 `client_declared: bool` = 客户端是否带了
`--allow-remote-host`。它只是声明, 不是放行依据。

拒绝走普通 `@response` 错误对象, 带稳定 `error_code`:

| error_code | 含义 | 客户端处置 |
| --- | --- | --- |
| `forward_remote_policy_denied` | 目标不是 loopback, daemon 是 `loopback_only`, 且客户端没带 `--allow-remote-host` | 报策略拒绝 + 原因码, 不重试; 提示指向 daemon 的 `[forward].dial_policy` |
| `forward_non_loopback_dial_disabled` | 同上, 但客户端带了 `--allow-remote-host` (声明了意图) | 报 daemon 策略 + 原因码: 开关在 daemon 侧, 不在客户端 |
| `forward_remote_host_not_allowed` | daemon 是 `allow_hosts`, 解析出的**某个**地址不在白名单内 | 报原因码 + 点名白名单与被拒地址; 改 daemon 配置才能放行 |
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

### 信用窗口协商

客户端收到 `@forward-ready` 后，在首条 `@forward-connect` 前发
`@forward-credit {"forward_id":"...","chunks":64}`。daemon 回同形帧，取提议上限与本端
上限的较小值。这个值是每条流每个方向的初始信用。提议及答复省略 `stream_id`，块数上限
见 `src/control_forward/stream.rs::MAX_WINDOW_CHUNKS`。

支持转发的旧 daemon 会回 code 64 并指明 `forward-credit` 是未知指令，客户端据此走 v1。
旧客户端直接发 `@forward-connect`，daemon 用 v1。旧帧的字段形状及 CLI 回执保持原样。

### 流生命周期

| 帧 | 方向 | 语义 |
| --- | --- | --- |
| `@forward-connect {"forward_id","stream_id"}` | 客户端 → daemon | 请求为这条本地连接拨一条远端连接 |
| `@forward-connected {"forward_id","stream_id","remote_addr"}` | daemon → 客户端 | 远端拨号成功, 可以传数据 |
| `@forward-connect-failed {"forward_id","stream_id","code","message"}` | daemon → 客户端 | 远端拨号失败 (目标没开/被拒), 这条本地连接立即关 |
| `@forward-data {"forward_id","stream_id","encoding":"base64","data":"..."}` | 双向 | 字节块 |
| `@forward-credit {"forward_id","stream_id","chunks":1}` | 双向 | 接收方把一个数据块完整写入目标 socket 后归还信用 |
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

三条独立规则, 都 fail closed:

1. **本端监听默认只绑 `127.0.0.1`**。`LOCAL` 位置参数只允许解析到 loopback；非 loopback 必须
   通过 `--listen` 显式指定。`src/forward_cli.rs` 检查并将同一个 `SocketAddr` 交给客户端绑定。
   对外监听时回执为 `exposed:true`，人读文案和 `--list` 同样标出来。
2. **远端拨号默认只允许 loopback**。放开到哪一步由**被控机自己的配置**决定 (`[forward].dial_policy`),
   客户端不能单独放行任何东西。
3. **目标地址只解析一次**: 会话建立时解析, 用这一份结果判策略, 并把地址钉进会话; 每条流的拨号
   只用钉住的那几个地址。

### `[forward].dial_policy`

| 取值 | 允许拨到 |
| --- | --- |
| `"loopback_only"` (默认) | `127.0.0.0/8`、`::1`、`localhost` —— 与放开前等价 |
| `"any"` | 任意目标地址、任意端口, 由这台机器的配置明确写下 |
| `"allow_hosts"` | 只拨 `[forward].allow_hosts` 里的网段/主机; **不按端口配** |

`allow_hosts` 接受单个 IP (`192.168.5.7`) 或 CIDR (`10.0.0.0/8`), IPv4 / IPv6 均可。
判定对象是**解析后的地址**, 不是字面主机名。

**旧开关兼容**: `allow_non_loopback_dial = true` 等价 `dial_policy = "any"`; `false` 等价
`"loopback_only"`。两个键**同时显式写且语义矛盾**时是配置错误 (拒绝启动, 不静默取其一);
语义一致 (`true` + `"any"` 或 `false` + `"loopback_only"`) 照常可用。`allow_hosts` 非空但
`dial_policy` 不是 `"allow_hosts"` 也是配置错误 —— 那是会被静默忽略的安全配置。
`dial_policy = "allow_hosts"` 配空名单同样是配置错误 (等于全部拒绝, 不如直接写 `loopback_only`)。

### 判定顺序与 TOCTOU

```text
0. `loopback_only` 且目标非 loopback → 立刻拒 (不解析: 必然被拒的目标不该变成一次 DNS 查询,
                                       也不该让解析失败盖掉策略拒绝)
1. 解析 remote 一次 → [addr...]        (失败: forward_remote_host_invalid)
2. 目标是 loopback?
     yes → 每个 addr 都必须是 loopback, 否则拒 (forward_remote_policy_denied)
     no  → 按 dial_policy:
        loopback_only → 拒 (client 没声明: forward_remote_policy_denied
                            client 声明了: forward_non_loopback_dial_disabled)
        any           → 放行, dial_policy=daemon_any
        allow_hosts   → 每个 addr 都要匹配白名单; 任一不匹配整条拒
                        (forward_remote_host_not_allowed), 全中才放行
3. 每条流的拨号只连第 1 步那份 [addr...], 逐地址尝试 (服务只听 v4 时不会被 ::1 挡住)。
```

第 0 步的顺序也是有意的: 放开前 `loopback_only` 下的非 loopback 目标从不解析, 现在也不解析 ——
否则客户端拿一个不存在的域名就能让 daemon 去查 DNS, 并且拿到的是 `forward_remote_host_invalid`
而不是 `forward_remote_policy_denied` (回归用例 `forward_should_reject_policy_before_resolving_the_target`,
用 RFC 2606 的 `.invalid` 域名钉住)。`any` / `allow_hosts` 必须解析, 解析失败此时如实报
`forward_remote_host_invalid` (没有解析结果就没法判白名单)。

为什么必须"只解析一次": 判定与拨号之间再解析一次, 就是 `hosts`/DNS 改一下即绕过 ——
判定时是 `10.0.0.5`(白名单内), 拨号时变成 `192.168.1.9`(白名单外)。所以第 3 步**没有任何解析**,
拿不到新地址。回归防线: `dial_must_use_the_addresses_judged_at_admission`
(注入一个"第二次解析返回另一个地址"的 resolver, 断言解析只调 1 次且流落在第一次判定的地址上;
回退成拨号时再解析 → 该用例必红)。

`localhost` 是唯一「按名字放行」的端点, 所以 loopback 分支要求**解析结果仍是 loopback**
(hosts 把它指到别处时就地拒绝, 而不是连到解析器指的地方) —— 这条是 #234 立的规矩, 行为不变。

`allow_hosts` 判的是解析后的每个地址: 一个主机名解析出 `[10.0.0.5, 172.16.0.9]` 而白名单只有
`10.0.0.0/8` 时整条拒, 不许"先连中的那个"。IPv4-mapped IPv6 (`::ffff:10.0.0.5`) 先归一化再判。

### 留痕

- 每一次非 loopback 拨号的**放行与拒绝**都各写一行 daemon 日志 (info / warn):
  `forward non-loopback dial admitted|denied: forward_id=..., target=..., dial_policy=...,
  config_dial_policy=..., resolved=..., client_declared=...` (拒绝时是 `code=...`)。
- `rdog forward --list` 给非 loopback 拨号的目标后面标 `*remote*`, JSON 里带 `dial_policy`。
- 不新增独立审计库: 用既有日志面 + `--list`。

daemon 配置 (三份平台模板同步):

```toml
[forward]
# "loopback_only" (默认) / "any" / "allow_hosts"
dial_policy = "loopback_only"
# 只在 dial_policy = "allow_hosts" 时生效: IP 或 CIDR, 不按端口
# allow_hosts = ["10.0.0.0/8", "192.168.5.7"]
# 旧开关: true 等价 "any"; 与 dial_policy 同时写且矛盾 → 配置错误
# allow_non_loopback_dial = true
max_sessions = 8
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
- **同一条 forward 会话上的 `@ping`** 由会话读循环就地回答。某条流的目标 socket 慢读时，
  只有这条流对应方向的源 socket 读线程等待信用。控制连接自身的传输仍需两端持续读取。

流控与会话读循环：

- 每个非空数据块消耗一份信用，原始块大小由 `src/control_forward.rs::FORWARD_CHUNK_BYTES` 限定。
  信用为零时暂停读源 socket，TCP 将压力传回发送应用。接收方的独立写线程写完该块后发带
  `stream_id` 的 `@forward-credit`，唤醒相应的读线程。每流每方向的未确认数据量受窗口限定。
- 会话读循环用 `try_send` 投递数据与终态。信用队列为 EOF 和收尾保留位置。v1 保留有界队列和
  满队列时的 `stream_overloaded` 行为。
- 强制结束流或会话时，关闭 socket 并唤醒等待信用的读线程。正常半关闭仍按队列顺序交付 EOF。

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
- **Zenoh 收尾**: 空闲订阅的轮询超时不等于断链。只有已观察到的 bridge 消失、路由连接断开或本地主动
  收尾才让读线程退出；主动收尾仍发送已有的 bridge 关闭通知。实现见
  `src/zenoh_control/client_pty.rs::run_client_forward_over_session_bridge`。

## `--list` / `--close` 的状态面

转发归**客户端进程**所有, 所以状态面放在本机用户目录, 不放在 daemon:

```
~/.rdog/forward/<forward_id>.json   # 属主每 500ms 重写的状态快照
~/.rdog/forward/<forward_id>.stop   # --close 写入的结束标记
~/.rdog/forward/<group_id>.group    # 协调器原子发布、刷新整组快照
~/.rdog/forward/<group_id>.stop     # 组 ID 或任一成员 ID 都写此标记
```

快照字段: `id`、`pid`、`target`、`listen`、`remote`、`status`、`exposed`、`dial_policy`、`bytes_up`、
`bytes_down`、`streams_open`、`streams_total`、`created_at`、`sampled_at`、`error`。
`bytes_up` 计成功写入控制会话的应用数据，`bytes_down` 计成功写回本机应用 socket 的数据。
两者分别在 `src/control_forward/client.rs` 的 `drain_frames` 与 `stream_writer` 计数，
不计 base64、帧头或尚未写出的排队字节。

`--list` 读目录, 丢弃 `pid` 已不在的快照 (顺手删除陈旧文件), 输出一表 (含 `REJ` = 因并发流
上限被拒的连接数)。读数是**采样**值, 最旧不超过 500ms —— 表里写 `sampled_at`, 不假装是实时值。

## CLI

```text
rdog forward <TARGET> <REMOTE>            # 例: lab 127.0.0.1:9222
rdog forward <TARGET> <LOCAL>:<REMOTE>    # 例: lab 3000:3000
rdog forward <TARGET> <LOCAL> <REMOTE>    # 例: lab 127.0.0.1:9222 127.0.0.1:9222
rdog forward <TARGET> --map <LOCAL_PORT>=<REMOTE_HOST>:<PORT> [--map ...]
  --listen <ADDR>           覆盖本端监听 (默认 127.0.0.1:<remote port>)
  --ttl <DURATION>          会话寿命, 如 30m / 2h / 90s (默认 30m)
  --allow-remote-host       可选: 提前声明意图 (真正放行的是 daemon 的 [forward].dial_policy)
  --json                    回执与 --list 用 JSON 输出
  --list                    列出本机活着的转发
  --close <ID>              结束一条转发; 组 ID 或任一成员 ID 结束整组
```

`<TARGET>` 沿用 `rdog control` 的目标解析 (`lab`、`namespace/target`、`127.0.0.1:port`、
`self`), 传输沿用既有推断 (`--transport`、`--url`、`--namespace` / `--target-name` /
`--entry-point`)。

回执 (一次一行, stderr 走人读文案):

```json
{"ok":true,"forward_id":"...","listen":"127.0.0.1:9222","remote":"127.0.0.1:9222","ttl_ms":1800000,"exposed":false,"dial_policy":"loopback_only","client_declared":false}
{"ok":false,"error_code":"forward_remote_policy_denied","error":"...","hint":"目标不是 loopback, 而那台 daemon 的 [forward].dial_policy 是 loopback_only (默认): 在被控端配置里改成 \"any\" 或 \"allow_hosts\""}
```

### 将多个显式服务作为一组运行

- 每组最多 8 条 (`src/forward_cli.rs::MAX_GROUP_MAPPINGS`)。`LOCAL_PORT=PORT` 把远端主机
  省为 `127.0.0.1`；本端只允许端口号，始终绑定 `127.0.0.1`。不能混用 `--listen`、
  位置 `LOCAL` / `REMOTE`、`--list` 或 `--close`。不是端口段、代理或系统路由。
- 同一个前台客户端进程管理整组。先验证所有映射并绑定本地端口，再为每个映射独立走
  现有控制链路的认证、`@forward` 准入和信用窗口协商；每条照常计入 daemon 的
  `[forward].max_sessions`。`--allow-remote-host` 仍仅是意图声明，不放宽策略。
  所有成员的 `daemon_instance_id` 必须有效且相同；缺失或老 daemon 不认识请求字段时
  提示升级，混合实例时不要用负载均衡地址，应指向一个 daemon。不会降级为无证明的组。
  若握手前连接已关闭 (`forward_open_aborted`)，先检查连接；旧 daemon 也可能直接断开。
  不能升级时仍可用原单端口命令。
- 所有会话就绪前不转发应用连接、不发布 `--list` 快照、不输出成功回执。协调器在
  发布时一起采样所有成员，`--list` / `--close` 只解析已原子发布的组记录。本地 socket
  已预绑定，TCP 握手可能先成功，但不会向远端拨号。就绪表示 daemon 接受所有映射，
  **不**保证服务已监听：仍在每条应用连接到来时才拨远端。
- `--json` 就绪只输出一条 `{ "ok": true, "group_id": "...", "target": "...", "forwards": [...] }`。
  `forwards` 按命令行顺序列出 `forward_id`、`listen`、`remote`、`ttl_ms`、`exposed`、
  `dial_policy`、`client_declared`。`--list` 仍按成员显示，组成员多一个 `group_id`
  (文本的 `GROUP` 列)，保留每个映射自己的流量和连接统计。
- 重复、无效映射、本地 bind 失败或任一成员被拒使整组非零退出，错误写 stderr，不报就绪。
  运行后 Ctrl-C (Unix)、任一成员 TTL 到期、或用组 ID / 任一成员 ID 执行 `--close`
  都正常结束整组；任一控制会话丢失或异常结束使整组非零退出。任一关闭请求直接通知
  协调器，不依赖个别会话线程。关闭会收回所有本地监听、组快照及结束标记，不影响
  其它命令启动的转发。Windows 未验证优雅 Ctrl-C。

## 能力协商

`@capabilities` 增加一项:

```json
"port_forward": {
  "status": "available",
  "backend": "session-bridge",
  "notes": ["@forward-* frames on a streaming session", "loopback_only_dial_default"],
  "dial_policy": "allow_hosts",
  "allow_hosts": ["10.0.0.0/8"]
}
```

`dial_policy` / `allow_hosts` 与真正放行的那份策略同源 (daemon 启动时装入的 `[forward]` 配置),
所以 agent 先读一次就能决定"能不能拨", 不必靠被拒试错。老 daemon 没有这两项, 客户端读到
`port_forward` 缺字段时应退回"先试一次"的行为。

老 daemon 的 `@capabilities` 里没有这一项, 客户端据此**先问再做**时可以给出清晰提示;
`@forward` 本身被老 daemon 拒时按 `unsupported by target` 报错。

## 验证矩阵

e2e 走真实二进制 + 真实 socket。既有用例在 `tests/control_forward.rs` (Unix)，信用协议回归在 `tests/control_forward_credit.rs` (Unix / Windows)。

| # | 场景 | 判据 |
| --- | --- | --- |
| 1 | HTTP: 隔离环境起真 HTTP 服务, 经 forward `GET` | 状态行/响应头/正文逐字节一致; 大响应 (>1 块) 也一致 |
| 2 | 正对照: 同一份断言**不经** forward | 连接被拒 (端口没人 listen) |
| 3 | CDP 形态: websocket 握手 + 双向文本帧回显 | 握手 101、帧内容双向一致、关闭帧正常收尾 |
| 4 | 半关闭: 客户端 `SHUT_WR` 后仍收完响应 | 收到完整正文 + EOF |
| 5 | 饱和对照: 慢读者压满转发 + 另一连接 `@ping` | pong 在 3s 预算内返回 |
| 5a | 会话内耗尽某流信用 | 同会话 `@ping`、另一条流及 `@forward-close` 继续，补信用后按序继续发送 |
| 6 | 会话断: 杀掉 daemon | 本端监听在 5s 内不可连, 客户端进程退出且不留 socket |
| 7 | 策略对照 (loopback_only): 非 loopback 目标, 不带开关 / 带开关 | `forward_remote_policy_denied` / `forward_non_loopback_dial_disabled` + 原因码 |
| 7b | `dial_policy="any"`: 打非 loopback 真服务, 客户端**不带** `--allow-remote-host` | 正文逐字节一致; 回执 `dial_policy=daemon_any` |
| 7c | 旧配置 `allow_non_loopback_dial=true` 同上 | 等价 `any`: 通过, 回执 `daemon_any` |
| 7d | `allow_hosts` 命中 / 不命中 | 命中通过 (`daemon_allow_hosts`); 不命中 `forward_remote_host_not_allowed`, 消息点名白名单与被拒地址 |
| 7e | 判定后改解析指向 (注入 resolver: 第二次返回白名单外地址) | 解析只调 1 次, 流落在第一次判定的地址上 (回退 → 红) |
| 7f | `@capabilities.port_forward` 在三种策略下 | `dial_policy` 与 `allow_hosts` 各给对读数 |
| 8 | 老 daemon: 桩服务回 `@response {"code":64,...}` | 客户端报 `unsupported by target` 并退出, 不挂住 |
| 9 | 本地端口占用 | 客户端在拨号前报 `local_port_in_use`, 不建立会话 |
| 10 | `--list` / `--close` | 不等长的请求和响应在列表中分别对上字节数; close 后进程退出、监听关闭、文件清理 |
| 10a | Zenoh HTTP 往返后分别测 `--close`、TTL、daemon 断开 | 客户端自行退出、监听关闭；关闭或到期不影响同 daemon 上的另一条转发 |
| 11 | `--map` 组: 两个独立 HTTP 服务、等待所有成员就绪、启动失败回滚、运行时关闭 | 两条不同正文、单条聚合回执，部分就绪不可见，延迟就绪后一并采样；实例证明缺失或不同、策略拒绝或端口占用均不报就绪；任一成员断链时整组退出 |

## 未覆盖面 (写进 PR 描述)

- 既有 Unix 专用用例的 Windows 运行路径需要单独验收。
- Zenoh 链路的吞吐未做基准 (功能路径在 e2e 里覆盖与否见 PR 描述)。
- iOS/Android 客户端、以及 `rdog` 之外的第二实现不在本版范围。
