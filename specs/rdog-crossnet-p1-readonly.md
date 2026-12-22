# P1 iroh 只读闭环临时契约

状态：私有候选，限 IPv4 回环，待 [#113](https://github.com/raiscui/rustdog/issues/113) 与 [#114](https://github.com/raiscui/rustdog/issues/114) 评审。不是生产跨网接口或授权政策。

## 入口和目标键

同一 `rdog` 提供 `rendezvous -c <profile>`、`daemon --transport iroh -c <profile>`、`control --transport iroh --iroh-config <profile> NAMESPACE/NAME @ping#42`。配置是显式 JSON，各角色字段以 [src/control_iroh.rs](../src/control_iroh.rs) 的 profile 类型为准。目标键校验由同文件的 `name_valid` 定义。启用 iroh 必须显式指定 transport，不会改变既有默认选择；不接受交互 stdin、PTY、UI script 或其他命令。目录、daemon 与 relay 在本阶段只允许 IPv4 回环。客户端指定目录 IPv4 地址和预置 iroh 公钥，通过 iroh 验证目录身份。

## 注册与租约

`Registry::request` 把目标键与配置中批准注册的 iroh 身份绑定。注册时验证握手认证的远端身份、宣告的 endpoint ID、一个回环 IP 候选和本进程的 TLS relay 地址。目录只允许已配置的 lookup 身份查询，返回尚未过期的条目；查不到有效条目返回 `iroh_target_not_registered`，与后续传输失败或准入拒绝分开。租约与续租的默认值分别以 `LEASE` / `RENEW` 为准，目录重启清空条目。daemon 持有进程级 iroh endpoint，单条 stream/connection 完成不会关闭 endpoint。注册失败会阻止初始上线；续租失败到本地租约期满后停止接纳新会话。

这是 #114 的单进程、静态名称所有权验证。不实现全局唯一性、分布式仲裁、同一密钥被多个进程复用时的实例 fencing、注销协议或生产离线语义。

### 枚举目录注册项

`{"op":"list"}` 返回 `{"status":"list","entries":[...]}`。每项含 `name`、`endpoint_id`、`relay`、
`candidates`、`generation` 和 `lease_remaining_ms`，字段定义见
[DirectoryEntry](../src/control_iroh.rs)。目录按名称返回此刻所有未过期的租约，不包含仅配置了所有者但
尚未注册的名称。没有记录 generation 的旧注册项返回 `null`。`List` 和 `Lookup` 共用读者白名单；
拒绝返回 `iroh_lookup_denied`。空目录返回 `entries:[]`，不是错误。

`rdog peers --iroh-config <profile>` 只列这一个目录的已注册主机, 可另加 `--directory <url>` 核对入口。`<url>` 与
profile 中的目录拨号方式一致：通过 relay 时用 `directory.relay.url`，直接拨号时用
`iroh://IP:PORT`。目录身份和 relay 的受信任证书仍来自 profile，命令不会因为 URL 变更而替换它们。
默认表格显示短 endpoint ID 和距最近一次注册或续租的时间，`--json` 返回数组；目录不可达时
非零退出并指出 URL。在线查询始终访问目录，不会自动回退到缓存。
加 `--all` 则同时收集 LAN 观察, 见 [联合视图与部分失败](rdog-peer-connectivity.md)。

`--probe` 用目录返回的地址和 profile 的路径策略逐项发一次 `@ping`。收到有效 pong 才报告
应用层 RTT，路径来自该次 ping 的 iroh 连接观测，而不是目录拨号方式或 profile 期望值；
拿不到路径时为 `unknown`。未收到有效 pong 时 RTT 为 `null`，该项附带错误，但不从列表移除。
能列出名称不代表有权探测或能够连到该主机。

### 显式读取已授权快照

`rdog peers --iroh-config <profile> --cached` 只读本地快照，不连接目录或目标，
不能与 `--probe` 或 `--all` 一起使用。表格首行标记 `directory_cached` 与 `observed_at_unix_ms`；
`--json` 返回 `{"source":"directory_cached","observed_at_unix_ms":…,"peers":[…]}`。
时间是发起成功 List 的本地 Unix 毫秒。快照不是在线或控制准入证明，不能用于 `rdog control` 等命令寻址。

在线 List 获准后，以该次完整结果（包括空列表）替换用户配置目录下的私有快照；只有目录 List 缓存，
没有 LAN 发现结果、探测数据、私钥或证书落盘。缓存按读者公钥、目录公钥、规范化目录地址及目录信任配置隔离。
目录明确拒绝后，旧快照失效；网络故障不等于拒绝。拒绝标记记录收到拒绝的本地时间，
阻止在此之前或同一毫秒发起的 List 重新填充。更新锁忙或主标记写入失败时尝试写备用标记；
只在持有更新锁时清理旧快照，保留在拒绝之后发起并获准的 List。若存储既不能记录拒绝，
也不能删除旧快照，本机无法持久化这次失效，旧记录仍按原租约到期。缓存写入失败不影响在线查询结果。

读快照会从每项租约扣除距发起 List 的时间、去掉已过期项，不续租。原本为空的快照最长可保留
[`LEASE`](../src/control_iroh.rs)；原本非空但所有项均已过期、没有匹配快照、内容损坏或时间来自未来时，
非零退出而不是输出空数组。生效代码见 [peers/cache.rs](../src/control_iroh/peers/cache.rs)。

## 会话准入

目录查找、relay 接入、daemon 的目标授权分别判定。允许查找或使用 relay 不等于有权向目标发请求。daemon 在 iroh 握手完成后根据 `Connection::remote_id()` 和本目标名单判定，不信任请求里自行声明的身份。拒绝发生在解析应用帧之前，使用 `DENIED_CODE` / `DENIED`，没有成功 pong。获准会话也只接受一条通过既有 parser 的 `ControlCommand::Ping`。回复由既有 ping handler 和 `ControlPeerSession` 经 `ControlTransport::Iroh` 发送；没有通用 dispatcher、shell、文件或其他命令接入。

这是 #113 的临时静态身份验证。内嵌 HTTPS relay 用显式信任证书，QAD 复用服务端 TLS 配置；目录及数据通道采用 iroh 的身份握手。没有实现云端 usrpwd/mTLS 分发与轮换、短期一次性会话 grant、生产撤销、审计或部署配置。身份种子从显式文件读取，测试凭据仅用于单次本机实验。

## 路径策略

本轮只有小量只读 `@ping`。客户端 profile 的 `direct` 不配置 relay，`relay` 不建立直连 IP 传输。客户端核对实际选中的路径；失败就失败，不回退 TCP 或 Zenoh。本阶段只有发起方本地策略选择，不宣称已经实现云端有效策略下发。RAI-169 证实共享的可中继 QUIC 连接无法保证单独 bulk 流全程直连；本阶段不开放 bulk，也不把 direct-only 降为尽力直连。
