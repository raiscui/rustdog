# rdog: 发现主机、验证路径、映射服务

目标是让 agent 不知道 daemon 名字也能列出可见的主机, 然后验证真正可用的路径。发现记录、连接证据和拨号授权是三件事。

## 一个视图, 两份证据

`rdog peers --all --iroh-config client.json --json` 同时查询现有 LAN 发现和该 profile 指定的一个认证目录。LAN 默认走 scout, 也可指定 `--broadcast` 或 `--subnet`。传 `--directory` 时仍须和 profile 匹配。单独的 LAN 与目录查询保留原有输出。

- 用完整的 `namespace/name` 归组, 按名称排序, 不截断点后缀。同名只表示名字相同, **不证明是同一个设备**。`sources` 标明来源, `lan` 保留本机观察的入口和时间, `directory` 保留目录认证的 endpoint ID、候选地址、relay 和剩余租约。两份数据不能相互补写。
- `--all --probe` 只对目录返回的身份做现有的认证 `@ping`。不向 LAN 应答地址发送凭据。目录可读不代表能控制目标; 观察不到路径就不能宣称直连。
- 联合查询的 JSON 是 `{ "peers": [...], "errors": {...}, "directory_list_received_at_unix_ms": ... }`。
  `directory.lease_remaining_ms` 是目录处理 List 时的余额 (表格 `LEASE_MS_AT_LIST`)，不是输出时的有效期。
  时间字段是客户端收到成功 List 答复的本地 Unix 毫秒，在后续探测和合并前记录；目录失败或时钟不可读时为 `null`。
  一个来源失败时保留另一来源的记录, 标出失败来源并非零退出。两个来源都成功且没有记录时才是成功的空视图。
- `--cached` 是独立的离线读取, 只用上次成功的目录快照, 不扫描 LAN、不发探测、不用于建立会话。没有命中或已经过期要显式报错。实时失败不能用快照伪装为成功。缓存与现有目录的契约见 [目录注册项](rdog-crossnet-p1-readonly.md#枚举目录注册项)。

## 中继不是另一份目录

沿用 [iroh 准入契约](rdog-iroh-admission-contract.md)。`directory.via_relay` 决定如何到达目录, `path` 约束目标连接。内嵌 relay 已经支持 TCP/TLS 上的 WebSocket; 不新增一套 relay 协议, 不改变证书根、读者名单、目标准入或 bulk 的 `direct_only`。在隔离环境分别验证无法通过 UDP 直连、可通过 relay 查表和收到授权目标的 pong。能连 HTTPS 站点不等于能完成 WebSocket 握手。

## 多服务与整段子网的边界

调试同一台主机上的 CDP、网页和 API 需要一个启动入口, 不需要改变系统的 IP 路由。按 [forward 契约](rdog-port-forward-plan.md) 用重复的 `--map` 显式列服务。本端只监听回环, 每个远端目的地按原策略裁定，并且所有回执必须证明来自同一个 daemon 进程。组内任一项建不起来就撤回整组, 不留下半组监听。

透明子网路由还需要接管非本进程流量, 处理本地同名网段、路由冲突、撤销和系统权限。这里不安装虚拟网卡、不写路由表、不自动把 `allow_hosts` 中的 CIDR 变成监听或转发规则。整段可达性不能从若干端口成功推出。
