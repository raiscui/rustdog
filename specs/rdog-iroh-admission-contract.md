# rdog Iroh 会话准入契约

状态：RAI-179 定案的契约，RAI-305 完成生产接线。生产 iroh 入口的 PTY 只在 daemon profile 显式给出 `policy_file` 时开启；未给出时仍是 P1 的 `@ping` + 回环门禁（bulk 被拒）。跨网地址放开由 `routable` 控制，缺省不启用。正式 P3、公网与 NAT、真实远端设备与跨网 bulk 仍未验收（bulk 只有回环证据，见 `specs/rdog-bulk-direct-only-spec.md` §3.5）。

## 默认入口与生产入口

默认入口的服务面只有 `@ping`，其余控制行一律拒 —— 七个 bulk 动词只在准入 lane 上（见下）。门禁有两个入口、各管一件事：lane 侧（服务端）的定义是 [`readonly_request`](../src/control_iroh.rs)，调用方为 [`serve_ping`](../src/control_iroh.rs) 与 `serve_admitted` 的未握手首行；客户端一次性入口 [`run_control`](../src/control_iroh.rs) 只发一行、只认 pong，因此仍只收 `@ping`，定义在同文件的 `ping_request`。

准入 PTY 通道的开关是 [`DaemonConfig::policy_file`](../src/control_iroh.rs)：给出策略文件时 daemon 走 [`serve_admitted`](../src/control_iroh.rs)，否则走 [`serve_ping`](../src/control_iroh.rs)。两条路径都不改变旧 TCP、WebSocket 或 Zenoh 准入。

准入通道的服务面是 ping、PTY 与 bulk：

- `@ping` 与 `@pty` / `@pty-attach` / `@pty-close` / `@pty-detach`，以及桥接内的 `@pty-stdin` / `@pty-resize`。
- bulk 七个动词（`@put-file` / `@get-file` / `@file-chunk` / `@file-end` / `@file-read` / `@file-cancel` / `@file-list`）：每条 chunk 是一条独立请求行，同一连接按顺序服务；执行走与其它传输同一份 [`execute_file_transfer_request`](../src/control_core.rs)。**bulk 只在这条准入 lane 上**：未给 `policy_file` 的默认入口仍以 `iroh_bulk_path_pin_unavailable` 拒绝（没有租约与主体判定的入口不放字节）。
- bulk 在准入通道上先过租约。下载和未经上传协商的会话使用 [`bulk_path::decide`](../src/bulk_path.rs) 检查每个 chunk 边界。协商后的上传使用 [`decide_upload`](../src/bulk_path.rs)。`@file-list` / `@file-cancel` 仍需租约。
- 这条 lane 的声明是 `path_aware=true` / `bulk_path_pin=false` / `bulk_path_checked_per_chunk=true`：**逐 chunk 检查不是传输层钉住**（边界之间的排队、重传与 QUIC 路径迁移未覆盖），所以它不主张"连接被钉在直连上"，也不构成 `iroh_bulk_path_pin_unavailable` 被解除的依据。
- 上传可在 client profile 显式开 `bulk_prewarm:true`（缺省关，要求 `routable:true`、`path:"direct"`）。`--get` 忽略这个上传选项。daemon 使用既有 `probe_direct_via_relay` 和准入策略；客户端通过 ping 观察已认证路径的 UDP 元组，释放探针 endpoint 后用同一元组另开禁用 relay 的数据 endpoint。详见 [`with_bulk_lane_at_locked` 与 `dial_prewarmed_bulk`](../src/control_iroh.rs)。门禁、签名租约和既有重拨规则不变。
- 反向已认证直连可以为上传**提供地址**（RAI-1205，详见 [bulk 规格 §0.2](rdog-bulk-direct-only-spec.md#02-反向已认证直连提供的地址-rai-1205)）：前向直连拿不到地址时，请求方以 `rdog/iroh-direct-ping/1` 拨一次接收端触发回拨，接收端在回拨连接上只回答一行 `@ping`（[`serve_probe_return`](../src/control_iroh.rs)，沿用同一份 allow/准入判定），文件字节永远走另一条同准入的数据连接。这条路径要求接收端显式开 `probe_direct_via_relay`；没开时该 ALPN 不注册，探针在握手被拒（`error 120: peer doesn't support any known protocol`），请求方按"反向不可用"如实回退，不改任何授权。
- 同一 rdog 用户目录下、相同身份与规范化 relay URL 的客户端用 [`relay_client_lock`](../src/control_iroh.rs) 协调接收路由。上传预热从 lookup 持独占锁到 probe 关闭。协商 `auto` 的 relay 数据 endpoint 在存续期持独占锁。目录 lookup 和旧 relay lane 持共享锁。冲突报 `iroh_relay_identity_busy`，已建立的直连数据传输不受锁序列化。复用同身份但使用不同用户目录、不同版本或其他程序，不在此互斥范围内。
- `iroh_bulk_prewarm_*unavailable` / `iroh_bulk_prewarm_rebind_failed` 说明**报错的那次尝试**没有发出 bulk open，不说明先前已尝试的 open、已确认进度或 partial 被清理。重拨后的报错保留已知的先前 open 状态和 transfer ID，见 [`run_iroh_bulk_attempts`](../src/transfer_cli.rs)。
- **lane 的存活只按事件判, 不按沉默判**。对端进程被杀之后, daemon 那条已准入的连接还在 (准入之后是无超时读), 而 iroh 按 endpoint id 管路径状态 —— 同一身份的第二条连接的路径会停在 `selected=false`, 门禁读到的就是 `iroh_path_unknown`: 修复前重跑十几次都一样, 只能等传输层自己关闭那条连接 (实测约 40 s) 或重启 daemon (RAI-591 三真进程复现: 中止后 0/2/5/15 s 的重试全部 `iroh_path_unknown`, 约 40 s 自己恢复)。
  daemon 侧**不为这条 lane 保留任何按身份的状态**: 连接真关了的时刻由 [`log_lane_closed`](../src/control_iroh.rs) 记一行 (`iroh_lane_closed session=… reason=…`), 那是唯一的"这条 lane 没了"的事实来源。不做"静默多久算死"的推断 —— 那会把活着但慢的传输当成死的 (40 kB/s 时一个 256 KiB 块就要 6.4 s, 静默窗口一定会误杀)。
  恢复靠客户端一侧: `--put` / `--get` 撞到 `iroh_path_unknown` (该码在 §2.2 里可重试) 按 2 s 间隔重拨 (重拨本身是修路径的手段: 实测 8.16 s 拿到可用路径, 不重试时那条死连接要 30.0 s 才被传输层放掉), 总预算 18 s, 所以使用者看到的第一条重跑命令就能续上; 重拨不碰任何活着的 lane (没有顶替逻辑), 同身份并发 `--put` 与"传输中打只读 `@ping`"都不受影响。lane 写失败的错误文本带上对端连接状态 (`对端已关: …` / `对端连接仍开着`)。
  [`IrohBulkLane::request`](../src/control_iroh.rs) 区分活连接上回执超时与连接已关闭。严格传输保留原失败处理。协商 `auto` 的上传按阶段决定是否恢复, 见 [bulk 规格 §0.1](rdog-bulk-direct-only-spec.md#01-准入上传的请求级选路)。
- 其余 control 行一律拒绝，错误码与文案取自 [`LANE_REFUSED`](../src/control_iroh.rs)。

跨网地址放开用 profile 的 `routable` 字段（缺省 `false`）。地址的策略是 [`network`](../src/control_iroh.rs) 与 [`relay_allowed`](../src/control_iroh.rs)：目录、endpoint、relay/relay-QAD 的**绑定**地址与注册校验都走它们。缺省时仍是 P1 的 IPv4 回环门禁与原错误文案；`routable` 下拒绝未指定、组播和广播地址。relay 的 URL 门禁按 profile 分档：**回环 profile 要求 https + 显式端口 + `qad_port != 0`**；**`routable` profile 只要求 https、主机名与 `qad_port != 0`**，端口可缺省 —— 标准公共 relay 只监听 443，而 `RelayUrl` 会把默认端口规范化掉，要求显式端口等于拒绝公共 relay 唯一合法的写法。显式端口这条规则服务的是自建 relay 的随机端口，不是安全属性；`http://` 在两个 profile 下一律拒绝。

relay 侧另有一个 `advertise` 字段（缺省空），只改写给对端的 relay URL，不改绑定位：1:1 NAT 机型的公网地址（EIP）只存在于 NAT 设备上，本机网卡根本绑不住（`EADDRNOTAVAIL`），而 registry 原本用绑定地址拼 relay URL，于是对端拿到一个它到不了的地址、注册被 `iroh_registration_denied` 拒。所以 `bind`/`relay_*`/`qad` 绑网卡上的私有地址，`advertise` 填公网地址。**`advertise` 有意不过 [`network`](../src/control_iroh.rs)**：它不是本机地址，按绑定地址的规则校验它只会把唯一可用的配置方式判死；它进 URL 后仍要过 `RelayUrl` 解析与对端的 `relay_allowed`（https + 主机名 + 非 0 QAD 端口；端口按 profile 分档，见下）。

## 移动漫游（daemon `bind:"auto"`）

- `routable:true` 的 daemon 可显式用 `bind:"auto"`。按配置的 data relay 目的地址向 OS 取 IPv4 源地址，QUIC 只绑这个源地址，不绑网卡名、不展开为通配监听。显式 IP、缺省 bind、reader 与 rendezvous 语义不变。`bind:"auto"` 不与 `gateway_port_mapping` 共用。
- [`roaming::run`](../src/control_iroh/roaming.rs) 用 netwatch 地址/路由通知重选源，静稳时低频复核到 relay 的实际路由，因为接口快照不一定反映目标专用路由变化。同源时保留 endpoint，使用 iroh 原生探活、重连和存量路径修复。旧地址已消失时不等待旧会话；两地址并存则只验证新的首选源能否连到配置 relay，使用原 TLS 信任锚，仅握手、不建立第二条 relay 身份会话。
- 两地址并存时，[`LongLanes`](../src/control_iroh/roaming.rs) 让实际附着的 PTY 或仍有效的传输先结束，或等 iroh 报这条连接已关闭，不看静默时长或绝对宽限。独立目录查询、续租和普通 ping 不持有该门闩。旧 TCP relay 可以先换出口而不换 UDP 端点；若旧会话因此仍可用，它可以自然结束，期间目录仍可能公布旧 UDP 候选，新的直连拨号可能失败。换绑用原进程与原私钥重新绑定和认证。新地址只在可信目录接受注册之后可用；旧端点退出后，最后一次接受的旧租约会被新注册替换，若没替换就自然到期。
- 通过 relay 的目录继续与数据端共用 endpoint。直连目录由 [`directory_for_route`](../src/control_iroh/roaming.rs) 按自己的目的地址与地址族选源；可以用 IPv6 直连目录并保留 IPv4 只绑一址的数据端点。只有目录源改变时，替换目录的出站 endpoint，不用关闭数据会话。
- 离线启动等待可用路径，不降级 TLS、不换 relay，也不把明确的 relay 鉴权拒绝或目录注册拒绝当作临时断网。`Registered` 才更新本地租期；新旧绑定间沿用现有 `generation` 字段，防止迟到的旧注册覆盖新候选。无需更换已支持该字段的目录。
- IP 换绑会关闭旧 endpoint 的连接；同地址短断可能保住已建会话，也可能因超时结束。新操作需重新查询与拨号，不自动重放结果未知的操作。`path:"direct"` 和 `direct_only` 的约束不变。Linux 隔离矩阵使用 [tests/manual/iroh_roaming.py](../tests/manual/iroh_roaming.py)，不代表真实 Wi-Fi 或蜂窝网络上的恢复耗时。

## 接收端临时映射（`gateway_port_mapping`）

跨网发送端原本只能拿到接收端的网卡地址和 QAD 观测值，部分网络上门宽接收端因此没有可拨地址。接收 daemon 可以显式申请网关映射：`DaemonConfig::gateway_port_mapping`（**缺省 `false`**，非 `routable` profile 写它就是 `iroh gateway_port_mapping requires routable mode`）。

- **只作用于接收端**：`ReceiverMapping::new` 取 [`Endpoint::bound_sockets`](../src/control_iroh.rs) 里实际在听的非回环 UDP 口。client、目录、探测、预热与临时 endpoint 一律仍走 `PortmapperConfig::Disabled`；`deny_unknown_fields` 让 client 与 rendezvous profile 写这个字段直接解析失败。开关打开时的启动日志区分两种"没有映射"的情形：按配置关闭，与"开关是开的但没有可用的非回环 UDP 口/网关"（`iroh receiver mapping off: …`），这样运维不必靠"没有 candidate 行"猜。
- **请求由本实例自己发**：[`mapping`](../src/control_iroh/mapping.rs) 直接讲 NAT-PMP，不再交给会自行选路的库。申请、续租、归还三个请求都只用 `Link{source, gateway, local_port}` 这一条链路: 控制 socket 绑在 `link.source` 上并 `connect` 到网关, 因此包只能从这条 link 的地址发出、只能发给这台网关; 这条地址已经不在本机时 `bind` 失败, 请求根本发不出去。UPnP 那边没有 `connect` 这层, 所以**发现结果要核对 `gateway.addr` 就是 `link.gateway`**, 对不上就丢掉重找 —— 多网卡时另一张网卡上的 IGD 会给一个它转发不到 `link.source` 的外端口。
- **一问一答按 RFC 6886 §3.1 重传**：250 ms 起、每次翻倍、三次封顶（合计约 1.75 s）。**没有回话与网关拒绝是两件事**：`Renewal::Unreachable` 不发零时长、不换端口, 把下一次尝试排到**下个心跳（`RENEW` = 5 s）**, 候选继续公布；只有连续 `UNANSWERED_LIMIT`（3）轮都无回话才撤下候选 —— 而**租约本身一直留到到期**, 期间每 5 s 继续重试。`Renewal::Refused`（网关明确回了非零结果码）才归还。丢一个包不代表网关删了条目, 按"证不出还持有"去发零时长请求会白白丢掉一条健康的映射并换一个新外端口；把重试排到半个寿命之后则等于让一次突发把候选撤掉整整半个租约。
- **续租建议持有时用的那个外端口**（RFC 6886 §3.3 的建议外端口）。网关保留它就是同一份租约（`Renewal::Held`），**并且这次回的寿命会换掉旧的到期时间**；网关回了别的端口说明它已经把这条映射换掉了（`Renewal::Moved`），此时**不发任何零时长请求**：旧外端口在网关侧已经不存在（没有可归还的对象），而零时长请求按内网口发，网关此刻把这个内网口映射到的正是**刚到手的新租约**，发出去删掉的就是它。两种都采纳网关这次给的外网地址与寿命 —— 只认端口不认地址, 会让 PPPoE/CGNAT 重租后留下一个 `旧IP:端口` 的死候选直到进程退出。
- **外网地址有自己的刷新钟**：每 `ADDRESS_REFRESH`（60 s）单独问一次外网地址, 与续租解耦。地址可能在端口不变的情况下变化（PPPoE / CGNAT 重租）, 而续租本身半个寿命才发生一次 —— 只靠续租顺带发现, 目录里的死地址会挂到一小时；解耦后暴露窗口是分钟级, 变化时记一行 `iroh receiver mapping address=<新> (was <旧>)`。
- **续租节奏跟着 grant 走**：`due_at = now + lifetime/2`（夹在 5 s–1 h），而不是跟着目录的 5 s tick。两小时的租约按时钟去问是每小时 720 次, 那是网关限流的来源；寿命短到连 5 s 都撑不住的 grant 直接拒绝（它会在下一次问之前失效）。
- **租约到期自己失效**：`Lease::expires_at` 由网关给的租约秒数算出，到期就不再返回地址，与网关是否回过话无关。链路读不出网关时**要连续两次**才算链路变化：一次瞬时读失败就拆掉健康租约、换新外端口，代价比多等一个 tick 大得多。
- **归还只说得出的事实**：零时长请求按**内网口**发（RFC 6886 的映射以内网 ip:port 为键），因此只能删掉本实例自己的映射。包发出去了记 `release=sent`；源地址已经不在本机、包发不出去记 `release=expiry_bound`；**协议本身没有带归属条件的删除**时记 `release=unowned`，不发请求。不声称已释放。
- **协议面是 NAT-PMP + UPnP**：先试 NAT-PMP（能按归属归还、能看出"被换端口"），网关不讲 NAT-PMP 时退回 UPnP（`igd-next`，SSDP 绑 `link.source`）。**UPnP 只用于申请与续租，从不发删除**：IGD 的 `DeletePortMapping` 只带协议与外端口，没有归属条件，删掉的可能正是别人的映射。所以一条 UPnP 租约的归还方式是**到期**：`UPNP_LIFETIME = 600`（秒），续租在 300 s 后。这个时长比 NAT-PMP 的两小时短得多，理由不是协议而是这个短板本身 —— 不能删的映射, 一个崩掉的 daemon 只能留下等它到期, 十分钟让这种情况最快自愈, 代价只是每五分钟一次 upsert。PCP 仍然排除：锁定的 `portmapper` 续租 PCP 时会重抽 nonce（RFC 6887 §15 里那是新映射而不是续租），既续不上也还不回。
- **UPnP 申请先要地址再建映射**：`GetExternalIPAddress` 在前, `AddAnyPortMapping` 在后。反过来时, 一个拒绝地址的网关会每轮拿到一条新映射却一条也不被公布 —— 一小时约 720 条, 把网关映射表写满并影响同一网关下的其它设备。
- **候选随租约变化**：`renew_registration` 每次续期先把租约对齐到当前 link（申请/续租/归还），再把仍属当前 link、未到期且**没有被判为不可发布**的外部位址并进既有 IP/QAD 候选发布；外部位址这一项变了就记一行 `iroh receiver mapping candidate=<addr|->`。`Unreachable` 会把这个标志关掉（候选撤下）但不归还。
- **代际失效的旧写不能复活旧候选**：目录 `Registry` 为每个名字记 `generations`，注册写入带可选 `generation`；小于已接受代际的写入按 `iroh_registration_stale` 拒绝。映射与 `bind:"auto"` 都关闭时帧仍不带该字段，可用不认识它的旧目录。daemon 进程内由 [`RegistrationSequence::next`](../src/control_iroh.rs) 为每次写递增，绑定切换不重置序列。
- **有界正常关机**：开关打开时 SIGINT/SIGTERM 一到就停止接受新连接（`accept` 分支带 `!draining` 门）、关闭本实例正在服务的连接（每个连接句柄以 `Arc<Connection>` 记在 `serving` 里，任务结束时按 `Arc::ptr_eq` 摘除，所以这张表不会随会话数增长）、并把 `stop` 立刻交给续期任务。**续期任务里每一个 await 都和 `stop` 抢**（`settle()`、`register()`、心跳 sleep），所以一次挂住的网关调用不会把预算耗光、再被 drop 在半路；信号落在慢调用里只会让它结束这一轮。退出顺序是**先归还租约、再撤回注册**：前者一个包, 且是唯一能让网关条目提前消失的动作。日志只写发生过的：`shutdown=cut_off` 表示任务被预算截断（此时不能声称归还跑过），归还有没有发生只看 task 自己那行 `release=`。循环退出后（任何退出路径，包括开关关闭时的普通退出）剩余句柄统一关闭并清空；非信号退出走同一个 `SHUTDOWN_BUDGET`，不是把续期任务直接丢掉。
- **目录故障时的边界**：目录不可达时撤回做不到，旧候选可能在本机一侧继续被自己用作候选，最长不超过一次 `LEASE`；网络断开期间不承诺瞬时一致。

隔离验收见 [#227](https://github.com/raiscui/rustdog/pull/227)，两套夹具、两头都是自己的伪设备：

**NAT-PMP 夹具**（`netns.sh` 默认跑的 `check2.py`）：两个自有网络 namespace 只经一个伪 NAT-PMP 网关相连，同一构建只翻接收端开关。

```
off: strict upload did not land, gateway received no requests
on: mapped endpoint selected, both endpoints direct, 65536 bytes, SHA-256=7daca2...
replace: prior port 60001 gone, 60002 carried a real 65536 B upload, mapping still held
lease expiry: last external port withdrawn, receiver address still registered
packet loss: 2 requests dropped, same external port kept, no zero-lifetime request
burst: five lost requests, same external port, candidate never withdrawn, no release
WAN address: candidate moved to 10.91.0.9:60003 without changing the port
long lease: the 60 s address clock moved the candidate to 10.91.0.9:60004
sigterm: admitted idle reader returned in 0.02s, daemon exited 0 in 0.03s, nothing accepted after the signal
```

读数：OFF `exit=1`、未落盘、网关 `requests` 为空；ON `selected_address=ip:10.91.0.1:60001`、两端 `path_class=direct`、两端 SHA-256 一致、`verdict=relay_bytes_zero`；换口后 `direct_addr=ip:10.91.0.1:60002` 仍搬完 65,536 字节、网关侧映射仍在、转发计数单调增长、**换口那一步零时长请求 0 条**；丢包相位连丢两包后**外端口不变、零时长请求 0 条、候选仍在**；突发相位连丢五个请求（一整轮重传无人应答）后**外端口不变、零时长请求 0 条、`candidate=-` 一次都没出现、下一轮续租成功**；WAN 地址相位网关换外网 IP 但端口不变, 候选在一个刷新周期内换成新地址; **长租约**相位用两小时的 grant(续租要一小时后才发生)再证一次 —— 只有 60 s 的地址钟能在窗口内发现它, 断言那条 `iroh receiver mapping address=` 日志确实由钟触发；SIGTERM 时一个已准入的空闲 shell 读者 0.02 s 内返回、daemon 0.03 s 内以 0 退出、信号后无新连接、映射已撤回。另有一段「开关关闭的新 daemon 对 `origin/main` 编出的旧目录注册成功」（旧目录日志有 `iroh directory registered`）。

**UPnP 夹具**（`CHECK=check-upnp.py`，伪 IGD `upnp_gateway.py`：应答 SSDP、提供 description/SCPD、实现 `GetExternalIPAddress`/`AddAnyPortMapping`/`AddPortMapping` 并记录每个动作与参数，把外端口真的转发到内网口；网络里**没有** NAT-PMP 应答）：

```
refused external IP: 0 mapping requests, 0 entries created
acquire: AddAnyPortMapping internal=10.92.0.2:47335 protocol=UDP lease=600 -> external 10.91.0.1:50001
upload: 65536 B via 10.91.0.1:50001 sha256=7daca209... forwards=[86, 45]
renew: AddPortMapping kept external 50001, lease=600, refreshes=1, mappings=1
exit: DeletePortMapping count=0, mapping left to expire
```

**家宽与公网路径未验**，没有现场成功率读数；真实 IGD 的厂商实现差异也未覆盖（同一伪 IGD 只校验协议面）。
### 目录的 relay 承载（`directory.via_relay`）

数据路径可以走 relay，目录原本不行：目录端点只能按 `id + SocketAddr` 拨，两端都没有入站地址时连"去哪儿查这个 daemon"都发不出去。拨号目标由 [`Directory::dial`](../src/control_iroh.rs) 决定，`directory` 写 `via_relay: true` 配 `relay: {url, root_cert}` 时改走 relay（两个字段都必填：见下面的信任面）：

- **拨号目标只有 `TransportAddr::Relay(url)`**，不带任何 IP 候选。客户端的 [`query_directory`](../src/control_iroh.rs) 在 `via_relay` 下创建不绑定 UDP 的独立查询端点, 避免查询在收到回复前切到直连。这只约束 `List` / `Lookup`, 不改变后续到目标的 `path` 或 daemon 共享端点的注册行为。[`directory_call`](../src/control_iroh.rs) 对整次调用限时。活租约仍按 `renewal_budget` 限制；已过期时，[`renew_registration`](../src/control_iroh.rs) 给同一身份一次有界的重新注册尝试，只有收到 `Registered` 才更新本地到期时间，失败后仍按 `RENEW` 间隔重试。该路径关闭 QAD，不从配置值推断实际路径：**查询成功拿到回复之后**才落 `iroh_directory_path=<relay|direct>`，稳态日志仍按路径变化分级。
- **目录侧**（rendezvous profile 的 `directory_relay: {url, root_cert}`，同样两项都必填）把自己的目录端点挂到该 relay 上（同一个 key，id 不变），并把自身 id 加进自建 relay 的准入表，否则它自己会被自己的 ACL 拒掉；ready 行随之多出 `directory_relay=<url>`。
- **daemon 侧不能有第二个端点**：一条对端身份在一个 relay 上只有一条连接，目录端点与服务端点同时挂同一个 relay 会互相顶掉（实测原文 `Relay server reports problem: Another endpoint connected with the same endpoint id`，随后注册超时、daemon 非零退出）。所以打开开关时 daemon 复用服务端点本身（ALPN 同时带 `CONTROL` 与 `DIRECTORY`，relay map 是 lane relay ∪ directory relay）；关掉开关时仍是"目录端点无 relay + 服务端点挂 lane relay"两个端点。服务端点上的 `DIRECTORY_ALPN` **不对内服务**：它只是为了从该端点拨出目录请求；对端若用该 ALPN 拨进来，daemon 记 `iroh directory alpn not served peer=<id>` 并按 `UNSERVED_CODE`（44）关闭，不留一个"看起来支持"的空洞。
- **宽化只挂在显式的信任锚上**：一个 endpoint 只有一份 TLS 配置，根集合由 [`relay_roots`](../src/control_iroh.rs) 一处决定：
  - 只拨目录的端点（rendezvous 的目录端点、client 的查找端点）用 `custom_roots(directory.relay.root_cert)`，**不引入公共根**；
  - daemon 的共享端点（lane + 目录同一个 endpoint）用 `custom_roots(lane 链).with_extra_roots(directory 链)`，也就是两份**显式链**，**不**打底任何公共根：私有目录 relay 的场景根本不需要 WebPKI，无条件 `embedded()` 会让整条私有链路信任全量公共 CA。公共目录 relay 需要操作者把那份根包作为 `root_cert` 交进来。

  `root_cert` 因此是**必填字段**：打开 `via_relay` 却不给信任锚时 profile 直接解析失败，不存在"开关一开顺带放宽 TLS"的路径 —— 功能维度（开不开目录的 relay 承载）与安全维度（信任面）不共用一个布尔量；用公共 relay 就必须显式给出那份 CA 链，这是"操作者知道自己信什么"的价格。关掉开关时仍是 `custom_roots(lane 链)`。
- **地址策略不放宽**：目录 relay 的 URL 必须 https，非 `routable` profile 还必须是回环主机。四种半配置一律 fail closed：有 `relay` 没 `via_relay`、有 `via_relay` 没 `relay`、两者都没有又不给 `addr`、以及**同时给了 `addr` 与 `via_relay`**（两个拨号答案不静默取其一）。

实测（`tests/manual/iroh_directory_relay.sh` → `iroh_directory_relay.py`，三网络栈，目录端点绑在中转机回环上、任何对端都拨不到它；回执 `handoffs/rai426/receipts/directory-relay.log`）：

| 用例 | 结果 |
|---|---|
| 不带开关、`directory.addr` 填一个没人听的地址（今天的行为） | daemon exit=1 且从未注册，client exit=1 |
| 打开开关，`path:"auto"` | `@ping` 应答，`iroh_path=direct` |
| 打开开关，`path:"relay"` | 应答，`iroh_path=relay` |
| 打开开关，`path:"auto"` + 黑洞掉 daemon 地址 | 先 `iroh_path=direct unavailable`，再 `iroh_path=relay` 应答 |

**客户端不能发 UDP 时（RAI-1795）**：[锁定的 `iroh-relay` 1.4.1](../Cargo.lock) 的 [HTTPS relay 客户端](https://docs.rs/crate/iroh-relay/1.4.1/source/src/client.rs) 使用 WebSocket over TCP/TLS；QAD 的 UDP 不承载此 relay 数据。macOS 回归可运行 `python3 tests/manual/iroh_directory_relay_no_udp.py target/debug/rdog`。测试只在自有客户端子进程禁用出站 UDP，限制出站 TCP 到回环 fixture 的 HTTPS 端口。IPv4 和 IPv6 的对照探针均先在无沙箱时收到数据报，再验证沙箱内发送被拒且收端无包。

同一 fixture 中，无沙箱的显式 `direct` 成功；禁用出站 UDP 后，`via_relay` 的 [`List`](../src/control_iroh/peers.rs) 仍返回已注册 daemon，显式 `direct` 在目录查询成功后拒绝回退，允许的 `auto` `@ping` 返回 pong 且客户端与 daemon 都报告实际走 relay。只有目录查找权限、未获 daemon 准入的身份仍收到 `iroh_target_denied`，没有 pong，也未进入 ping handler。该验收只证明本机回环 fixture 在客户端无法发 UDP 时的行为，不代表公网、NAT 或双端断 UDP 的表现。

`data.online()` 的语义要读准：它只表示「relay map 里**至少一条** home 连接已建立」，当 endpoint 同时挂着 lane relay 与目录 relay 时，先通的可能是后者。**注册成功证明的是「目录这一跳可达」**；lane relay 是否承载这个 daemon 要另看该 relay 自己的连接状态 —— Registry 的 `Register` 只做形状校验（id、IP 候选、恰好 1 个等于配置值的 relay），不做任何可达性探测，而注册本身走的是目录 relay。

注册契约的形状（[`Registry::request`](../src/control_iroh.rs) 的 `Register` 分支）。**registry 期望的那个 relay 默认是 rendezvous 自己广告的 relay**；当 daemon 的数据路径使用别的 relay（典型是两端都在 NAT 后、lane 走公共 relay）时，rendezvous 必须用 `registry_relay` 显式声明它 —— 否则合法配置会被 `iroh_registration_denied` 拒掉。这条只改「期望值是哪个」，校验本身不变：注册带的 relay 仍须**恰好等于**期望值。`registry_relay` 是**这个 rendezvous 的单一期望值** —— 在它这里注册的所有 daemon 必须共用同一条 lane relay；两个 daemon 各用一条不同的公共 relay 时，只有与期望值一致的那个能注册。该值启动时按目录 relay 同一套 URL 门禁校验，并在 ready 行以 `registry_relay=<url>` 露出；任何注册拒绝都会落 `expected_relay=… carried_relay=…`，让跨 profile 的配对错位可归因。

形状细节：
- **至少 1 个 IP 候选 + 恰好 1 个 relay，且该 relay 等于配置值**；每个 IP 候选单独过 [`candidate_ok`](../src/control_iroh.rs)（`network` + 端口非 0）且端口非 0。通配绑定朝多网卡展开，所以候选数不设上限——这是"多候选"的唯一合法来源。
- **`routable` 下回环地址不是候选**：对端拨 `127.0.0.1` 只会打到它自己，既浪费一次拨号又会让日志出现误导性的前半段失败。daemon 通告前用同一个 `candidate_ok` 过滤，registry 收到回环候选同样拒（与未指定地址同类，仍是 `iroh_registration_denied`）；非 `routable`（回环 profile）不变。
- **去重不需要单独代码**：`EndpointAddr.addrs` 是 `BTreeSet<TransportAddr>`，重复地址在容器层就不存在。
- **一个名字只有一个 owner**：`owners[name] == Some(peer)` 与 `addr.id == peer` 两条保留不动。名字是别人拨的地址索引，允许改绑或抢占等于允许冒名注册；这条与候选数量无关，放宽候选数不动它。
- 拒绝仍只报一个 `iroh_registration_denied`：0 个 IP、未指定地址（`0.0.0.0` 字面值或端口 0）、relay 不匹配、非 owner 注册，四种都走这一个码。

实测（模拟 1:1 NAT 的三个网络栈，`tests/manual/iroh_pty_advertise.sh` → `iroh_pty_lane.py --advertise`，回执 `receipts/u10/advertise.log`）：绑私网通告公网时 daemon 的 relay home 是通告值、注册被接受、ping 通过；不写 `advertise` 时注册被拒；通告一个没人持有的地址时 daemon 非零退出且从未注册。公网真机由 RAI-302 侧另判。

通配绑定的实测（`receipts/u12/`）：daemon 通配绑定（netns 双接口）注册成功、client 省略 `bind` 后从非回环接口 ping 通过（`routable-wildcard.log` 18/18，`routable.log` 18/18）；两轮的 `iroh directory registered … candidates=` 都只列非回环候选（通配那轮双接口也只出现 `10.42.0.2:<port>`）；`bind` 填本机没有的地址仍非零退出。注册契约的多候选正例与五个负例（0 个 IP、未指定地址、回环候选、relay 不匹配、非 owner）由 `src/control_iroh/registry_tests.rs` 覆盖。

写帧失败即作废该流：[`FrameGuard`](../src/control_iroh.rs) 在帧被完整写入之前不放行下一帧，任何一次写失败或写超时都把这条流标记成不可用，之后的所有写直接返回 [`FRAME_BROKEN`](../src/control_iroh.rs)，lane 随之结束并用同一 reason 关闭会话（[`abort_broken_frame`](../src/control_iroh.rs)）。理由是残留半帧会让后续帧错位解析，宁可断开也不继续发。

单帧写预算由 profile 的 `frame_timeout_ms` 给出，覆盖 lane 上的帧写（目录那一跳用固定预算：走 IP 时 `CONNECT`，走 relay 时 `RELAY_CONNECT`），两侧都校验：低于 [`MIN_FRAME_TIMEOUT`](../src/control_iroh.rs) 或高于 [`MAX_FRAME_TIMEOUT`](../src/control_iroh.rs) 直接按字段名报错，缺省 3s。

实测边界（三主机拓扑，`tests/manual/iroh_pty_routable.sh`，`RAI305_STALL` / `RAI305_BURST` / `RAI305_FRAME_MS` 驱动）：

- 链路整段消失 2s、6s、以及 6s 配 12s 预算：会话都以连接层的 `connection lost`（无可用路径）结束，写预算不改变结果 —— 路径消失归连接活性管。
- 冻结读端 20s + 16MB 积压，配 **1s** 预算（短于连接活性）：写挂起在 1s 到点，daemon 记录 `iroh lane aborted reason=iroh_frame_broken`，会话以该 reason 关闭。回执 `receipts/u7/u7-stall-budget1s.log`。

所以写预算的实际作用范围是"路径仍在但对端停止读取、窗口写满"的写挂起，且只有当它短于连接的 idle 判定时才会成为约束条件；预算长于连接活性时，连接层先收掉会话。

交互路径回退是 [`Route::Auto`](../src/control_iroh.rs)：先试直连地址，直连不可得再走显式 relay。每个候选由 [`candidate_endpoint`](../src/control_iroh.rs) 建立与它自己那份固定 profile 相同的 endpoint（`direct` = 绑定 IP、无 relay；`relay` = 不绑定、仅 relay），因为一条已经卡死的远端路径会被复用重试，同 endpoint 换候选拿不到新的 QAD 应答。候选预算按性质分开：`direct` 用 `CONNECT`，`relay` 用 `RELAY_CONNECT`（relay 候选要先建 home）。最终实际路径由 [`connect_with_path`](../src/control_iroh.rs) 记录并打印 `iroh_path=`，且实际路径与预期候选不一致时按串路拒绝。`direct` / `relay` 两个固定取值仍按 profile 强制，不允许串路。

## 身份、签发和租约

- **H1 = B：** 每 daemon 登记一枚长期公钥。会话 token 由本地签发，接收端验证签名以及签发身份、握手身份、目标和会话绑定。地址、目录结果和另一个 daemon 的身份都不能代用。密钥私有部分不进仓库或回执。
- 会话 token 有期限，可显式续租，不能发行无期限授权。单份 token 的运行时上限是 [`MAX_SESSION_TTL`](../src/control_iroh/admission.rs)，下限是 [`MIN_SESSION_TTL`](../src/control_iroh/admission.rs)（低于下限的 `lease_ttl_ms` 与签发都拒绝，避免续租线程空转）。续租由客户端按 TTL/3 发起（[`spawn_lease_renewer`](../src/control_iroh.rs)），服务端重新校验许可（[`Admission::renew`](../src/control_iroh/admission.rs)）；会话进行中续租帧由 lane 侧的 [`LaneIo`](../src/control_iroh.rs) 在桥接层截获并处理，绝不写进远端 PTY 的 stdin，否则续租会被当成输入、租约到点自动杀掉会话。失败不延长旧期限，已到期会话不能续活。全会话总时长和续租次数不设上限（H4 = B）。
- 跨主机签发的 grant 允许接收侧时钟落后，容忍窗口是 [`CLOCK_SKEW`](../src/control_iroh/admission.rs)；超出窗口才拒绝。否则时钟快几毫秒的对端会被判成 `iroh_target_denied`，与策略拒绝无法区分。
- 一条租约只持有一个 PTY 会话：`@pty` 打开前检查租约已持有的会话，仍存活就拒绝（[`Admission::session_of`](../src/control_iroh/admission.rs)）。detach 后进程按设计继续活着，若允许同租约再开一条，第一条就再无回收路径。
- [`Admission`](../src/control_iroh/admission.rs) 以解析后的 UUID 保证实例内防重，确认终止后也保留已消费标识。跨重启的单次使用保证仍未验证。
- 未准入不创建子进程：准入在 `@pty` 分派之前完成，`serve_lane` 先校验活动租约（[`require_active`](../src/control_iroh.rs)）再调用 PTY 打开。
- 截止回收由生产定时器 [`lease_sweeper`](../src/control_iroh.rs) 驱动，无需后续请求，覆盖活动及已 detach 的会话。拒绝码与 PTY 终帧分别证明授权和生命周期，socket EOF 不等于终帧。

## 上传选路协商

客户端先发原有的签名 `admit`, 收到 `admitted` 后可发送 [`Handshake::BulkUploadV1`](../src/control_iroh.rs)（`op:"bulk_upload_v1"`, `transfer_id`, `policy`）。daemon 在活动租约上回复 [`UploadAgreement`](../src/control_iroh.rs)（`kind:"rdog.bulk-upload.v1"`, 同一 `transfer_id` 和生效 `policy`）。旧端回复原 lane 拒绝码时, 客户端按严格模式处理。

管理员可在 daemon 的 `policy_file` JSON 中用 [`Policy::bulk_relay`](../src/control_iroh/admission.rs) 列出允许 relay 文件上传的 endpoint ID。这些 ID 同时需要在 `allow` 中, 协商与后续请求由 [`Admission::upload_policy`](../src/control_iroh/admission.rs) 检查租约、授权以及 emergency 撤权标记。空列表或缺字段时生效策略为 `direct_only`。新握手或换路重新准入仍验证原 grant 的签名、主体、目标和有效期。

[`UploadAdmission`](../src/control_iroh.rs) 只给匹配 `transfer_id` 的 `@put-file` 及其确认后的 `@file-chunk` / `@file-end` 使用协商策略。`auto` 允许独立的数据连接使用已批准的直连和 relay。当接收端缺少即时路径样本, 诊断仍保留 `unknown`。只读入口、探针、下载与 PTY 沿用各自已有准入。

分块阶段的传输故障可触发同 ID 重新准入。授权拒绝、完整性错误和不匹配的分块回执终止本次上传。`@file-end` 的实际回执丢失或被统一输出预算替换时, 客户端报告 `commit_unknown` 并停止。回执字段和实时事件见 [bulk 规格](rdog-bulk-direct-only-spec.md#01-准入上传的请求级选路)。

## 策略权威、角色和 ownership

- **H2 = A：** 唯一策略权威是本地 allowlist 文件，读取入口为 [`Admission::policy`](../src/control_iroh/admission.rs)，没有中心或环境回退。准入通道上的 `@ping` 也由同一文件决定（[`Admission::admits_ping`](../src/control_iroh/admission.rs)）。策略不可读或损坏时拒绝新请求。生产 `rdog` 的本地策略管理子命令属未来范围：当前由操作者在 daemon 侧直接维护该文件。
- 本地管理员管理 allowlist 与撤销；申请者只能用已登记身份请求自己的授权；目标 daemon 校验授权并跟踪租约。目录、传输和本地管理员角色不能被普通会话继承。
- PTY 会话 ID 仅标识子进程，不等于控制权。准入 lane 每次 close / detach / attach 都按主体判定（[`authorize_pty_subject`](../src/pty_control.rs)），同主体跨连接可以操作自己的会话，异主体拒绝。旧通道仍按 id 关闭（[`close_active_pty_session`](../src/pty_control.rs)），其语义是"可达即全权"，在本契约里不作为 owner 授权使用。Detach 不终结进程，也不延长租约。

## 操作者路径

本地管理员用 `rdog policy --config <daemon profile> <list|admit|revoke|emergency>` 管理准入方（profile 的 `policy_file` 指到哪个文件就改哪个文件），不再需要手改 JSON：

- `list` 打印每个准入方的 endpoint id、SHA-256 指纹前缀、登记时间与备注，以及是否已 `revoked` / `terminate`。
- `admit` 写入 `allow` 并记录备注与登记时间（幂等）。对仍处于 `revoked` 的主体拒绝并明说"仍被撤销，先解封"，不会在撤销状态下谎报成功。
- 读-改-写全程持有策略文件的排他锁（`<policy>.lock` 上的 `flock`），两个操作者并发不会用旧快照覆盖掉别人刚落盘的撤销标记。
- `revoke`（graceful）先把主体写进 `revoked` 并落盘，返回即代表标记已持久化；此后新会话与续租被拒，现存会话跑到自身租约截止。revoke 同时把主体留在 `allow` 里作为"已登记但已撤销"的记录，准入判定仍以 `revoked` 一票否决，不靠从 allow 里删条目表达撤销。
- `emergency` 在 `revoked` 之外再写 `terminate`，同样先落盘再返回；服务侧在下一个 sweep 见到 `terminate` 后终止现存会话（按进程组，见下）。

落盘用 [`save_policy`](../src/control_iroh/admission.rs)：写临时文件、替换、同步父目录。写失败报"未写入"，替换后持久性无法确认报"已替换但持久性未确认"，两种情况命令都非零退出，不会假装成功。撤销标记只在文件里，所以 daemon 重启后仍然拒新（验收用例覆盖）。命令的实现入口是 [`run_policy`](../src/control_iroh.rs)。

## 撤销排序和错误语义

**H3 = C：** 默认 graceful，持久写入撤销标记后拒绝新会话及续租，旧会话只运行到当前租约截止。仅显式 emergency 在完成同样两步后通知现存活会话终止。策略文件用 `revoked` 表达第一步、`terminate` 表达第二步，两步都落盘后才生效。存储与撤销状态区分写入前失败、替换后持久性未确认及标记持久但终止待确认；未确认持久性时拒绝新的准入，不声称写入成功。待终止记录在同一实例的重试中保留，只有观察到终帧并回收进程后才确认结束。

回收选择与终帧收尾都在 [`Admission::sweep`](../src/control_iroh/admission.rs) 里，同一把锁、同一次时钟读取；重启后的待终止恢复与中心分发仍未保证。

终止按进程组执行（[`signal_pty_group`](../src/pty_control.rs)）：portable-pty 把命令启动成会话首进程，因此负 pid 的组信号覆盖该命令派生的一切，而不是只杀直接子进程；[`escalate_pty_group_kill`](../src/pty_control.rs) 走满 [`PTY_KILL_GRACE`](../src/pty_control.rs) 之后才探测组并升级为 SIGKILL。宽限期按组是否还在判断、不依赖会话注册表，因此 sweep、`@pty-close` 和断链三条关闭路径是同一套升级语义，忽略挂断的子进程不会让 sweep 永久停在待终止。

| 情形 | 拒绝阶段与真相源 |
|---|---|
| 默认入口收到非 `@ping` 的行 | 本地或服务端只读门禁拒绝；错误来自 [`readonly_request`](../src/control_iroh.rs)，不能声称已建立可写会话。 |
| 严格 bulk 在 relay 路径上、或读不出路径 | 该 lane 拒绝，码来自 [`bulk_path::decide`](../src/bulk_path.rs)。 |
| 准入通道收到非 ping、非 PTY、非 bulk 的 control 行 | 该 lane 拒绝，文案取自 [`LANE_REFUSED`](../src/control_iroh.rs)。 |
| 身份、授权或绑定校验失败 | 在处理器前拒绝，不执行操作。拒绝码与原因取自 [`DENIED_CODE` / `DENIED`](../src/control_iroh.rs)；准入通道上的拒绝以握手回复或连接关闭码两种形式送达。 |
| 活动会话租约到期 | 关闭授权并回收该会话；拒绝取自 [`Rejection::Expired` 的 `code_reason`](../src/control_iroh/admission.rs)，终帧 reason 取自 [`EXPIRED`](../src/control_iroh/admission.rs)。 |
| Graceful / emergency 撤销 | 新会话和续租归目标拒绝；emergency 的已建会话终止须显式可观测，终帧 reason 取自 [`REVOKED_REASON`](../src/control_iroh/admission.rs)。 |
| 同一租约再开一个 PTY | 拒绝，reason 取自 [`LEASE_BUSY`](../src/control_iroh.rs)，与 lane 能力拒绝区分。 |
| 过期/异主的操作 | 证据须显示原会话未受影响；不能把"没有收到响应"当作命令执行或回收成功。 |

## 验收证据

RAI-305 交付的回执分两层：

- 隔离回环矩阵（[`tests/manual/iroh_pty_lane.py`](../tests/manual/iroh_pty_lane.py)）：准入前零进程、attach/stdin/退出码、会话活过 TTL/3 的续租且续租帧不进终端、撤销时孙进程随进程组消失、同主体跨连接关闭、异主体拒绝且目标仍在、detach 后无后续请求的到期回收、graceful 拒绝新会话而保留现存、emergency 终止现存，以及真 TTY 恢复。
- 非回环矩阵（`tests/manual/iroh_pty_routable.sh` 搭三主机拓扑：客户 / 中转（目录 + relay，开转发）/ daemon，再以 `--routable` 跑同一脚本）：真实握手、长会话、relay-only 可达、直连被黑洞时 `direct` 必失败而 `auto` 落到 `iroh_path=relay`，以及缺省路径仍 ping-only + 回环。

RAI-179 的隔离夹具矩阵（[`fixed_fixture_lifecycle_and_revocation_over_isolated_iroh`](../src/control_iroh/lifecycle_tests.rs)）在搬迁后重跑仍通过，用于证明同一份准入语义没有被搬移改变。

仍未验证：公网与多 NAT 拓扑、真实远端设备、bulk 并发、跨重启单次使用保证、Windows 同 SHA 产物。只看局部单测、只读 ping 或旧 TCP 进程回执均不能签成正式 Iroh PTY 验收。
