# Stellaris Linking

**A fully controllable, Rust-native L3 overlay network with optional control plane, per-node route query, and route adjustment.**

> 状态：**controller HA + P1 数据面生产化基线已完成**（2026-11-23）；**2026-12-01 新增 L3 广播/组播复制**（IGMP/MLD 侦听、LSA 订阅同步、每 peer 限速、Linux 三节点 netns 验证，见 [MULTICAST.md](MULTICAST.md)）。3 节点 openraft/mTLS/快照/故障恢复、真实物理三主机 HA、IPv4/IPv6 overlay、NAT44/66、public exit、MSS/MTU/PTB、fragment ACL、direct→relay 切换、per-class queue 已验证。
> **2026-11-24 已按 [AUDIT.md](AUDIT.md) 修复 P0/P1 并继续完成 P2**：LSA Ed25519 签名、transit capability、OS 路由防护、iroh 走 Raft、Raft 鉴权/超时、routes/LSA TTL/epoch 入 Raft、签名 join、admin secret、动态 membership、签名审批入网、ACL ICMP reject、应用层分片重组、IPv6 最小 MTU、discovery/relay 配置校验、metrics/audit、systemd/CI。剩余边界（真 multipath、真实互联网 PTB 未观测、macOS NAT、Windows）仍以 AUDIT.md 为准。设计记录见 [OPENRAFT-HA.md](OPENRAFT-HA.md)。
> **2026-11-27 安全复核修复**：HTTP `POST /v1/lsa` 现在默认要求
> `{ "lsa": ..., "signature": ... }` 的 Ed25519 签名（`control.allow_unsigned_lsa = true`
> 仅用于 legacy 测试）；撤销节点以签名 `revoked` 列表进入 Snapshot/Manifest，成员把
> revision/snapshot/manifest floor 持久化到 `control-state.json`，重启后旧快照/旧 manifest/
> 旧凭据不能复活；新增 `POST /v1/members/{node}/reinstate` 显式恢复被撤销成员；
> `transport.disable_discovery = true` 同时关闭 LSA 自动加 peer；transit 超下一跳 MTU
> 会回 ICMP PTB；SPF 只使用双向 link；IPAM 的 CIDR/range/exclude/quarantine 在
> enroll/approve/grants/reserve 入口统一校验；管理写命令的确定性 no-op 返回 409
> 而不是 200。**非 Raft 单 controller 模式已标记 deprecated**，启动会打印告警；
> `control.admin_secret` 未配置但 `control.secret` 存在时也会告警（成员 secret 可调
> admin 接口），生产请配置 `control.raft_dir` 和独立的 `admin_secret`。
> Raft 模式下 `[[control.members]]`/`control.ipam.pools` 只作为 **leader 一次性 bootstrap
> 种子**通过 Raft 复制（`MarkSeeded`），各副本不再用本地 config 直接构造状态；副本间
> 配置不一致时以 leader 为准。
>
> **2026-11-28 P2 批次**：`/readyz` 的 leader 现在要求 quorum lease 新鲜（失去 quorum
> 返回 503）；cached `credential.json` 启动先验签/过期；snapshot 安装先原子写 state
> 再替换内存，transfer 先校验 checksum 再删除；ACK 只能前进，Deny 会撤销已批准成员；
> LSA 保留每 origin 最高 seq（过期后旧 seq 不再复活），签名缓存只随被接受的 LSA 更新；
> 重组表增加 per-peer/字节配额，ACL fragment cache 加 30s TTL。**只支持全新部署**：
> 不再读取/迁移 legacy `raft-log.json`，旧 WAL 需先清空 `raft_dir` 再启动。
> 同一批还加了：LSA 签名绑定 network_id；enroll 签名覆盖 auto/pool/addrs 并带
> `issued_at/nonce`（±5min）；`install_grant` revision 单调；Raft membership 支持
> `expected_voters` CAS 和 follower leader hint；inbound 握手/认证并发；LSA snapshot
> 先启动 reader；IPv4 options/total_length、IPv6 扩展头/重叠/对齐等重组修复。
>
> **2026-11-28 权限/DoS 批次**：未配置 `admin_secret` 时生产环境 admin 端点直接
> 401（不再回退 member secret）；Raft 必须有显式非 0 `raft_bind`，client cert 不能
> 单独退回 HTTP；动态 peer 上限 128 + 300s TTL，discovery 限流并校验发送方地址；
> `/v1/model` 对普通成员脱敏并 linearize；撤销立即清本地 LSA；member lease 不能被
> 直接 release/force delete pool；inbound peer 入 registry；ACL reject quote 重组后的
> 完整报文。
>
> **2026-11-29 MTU/QoS 批次**：`effective_mtu`/`path_mtu` 统一为
> `max_datagram - mesh_header`，初始 TUN 取保守 1200 后再按真实路径上调；
> ICMP PTB 按 IPv4 options/IPv6 扩展头定位且只抑制 ICMP error（Echo 可收 PTB），
> 重组后的完整报文不再被“路径 MTU 不够”误丢；新增 bytes/route_miss/ttl/
> datagram_too_large/mtu_ptb/mtu_changes/per-class 指标；QoS 按 Inbound/Outbound/
> Transit 独立 bucket，非首片复用首片 class，运行期 policy caps 生效；Drain 支持
> grace；`/v1/routes?view=fib` 删除空 variant；补充静态 overlay 校验与文档状态。
> 已在 `10.0.10.42` 用 netns 验证 runtime QoS caps、方向独立 bucket、class 计数和
> drain grace API。
>
> **2026-11-30 路由/relay 批次**：OS 路由接管现在按 `dev`/`proto` token 精确判断 owner，
> 替换外部路由前写 atomically-journaled 备份，正常退出/下次启动恢复原路由，并清理
> SIGKILL 残留；`routes.json`/`policy.json` 改为临时文件 + fsync + rename。Relay 增加
> 1s TCP 健康探测（连续 3 次失败 down）、健康候选轮换、dual relay 首选钉扎、
> `/v1/status.relays` 与 relay metrics。测试假绿清理覆盖 IPv6 ping、3host overlay/HA、
> IPAM 分配顺序、static rogue、iroh-raft PID、WAN loss 注入和 dual-NIC 断言。
> 仍需注意：真 multipath、relay 亚秒级切换、PMTUD blackhole 脚本依赖已有远程拓扑。
>
> **2026-11-30 运维正确性小批次**：路由持久化失败现在返回 500
> `PERSISTENCE` 并计入 `route_persist_failures_total`；`AllocStrategy` 的
> LowestFree/HashProbe 真正生效（IPv6 仍限制 4096 候选）；`set_path_hint`
> policy 明确拒绝；RIB 默认隐藏已断连 next-hop（`include_disconnected=true`
> 可查看）；新增 route intents/rebuild 指标；send 在 active link 太小 continue，
> 尝试更大 MTU 的 standby link。
>
> **2026-11-25 入网收敛为单一凭据**：删除 PSK、join token、`admission` 的 legacy/allowlist；controller 签发带 `revision` 和过期时间的 `MembershipCredential`，peer 在 iroh 握手时用 `control.controller_keys` 验签；撤销 ≤10s 内断连并丢弃 grant/LSA；新增 `POST /v1/enroll` 与 `POST /v1/members/{node}/grants`。
> 设计基线：[ARCHITECTURE.md](ARCHITECTURE.md)、[PROTOCOL.md](PROTOCOL.md)、[PLAN.md](PLAN.md)。

## MVP 已实现

- **路由引擎**：Intent / RIB / FIB 三层（Path 层未实现，`set_path_hint` 当前为空操作）；LPM、admin distance、local_pref、metric、ECMP、pin、drain、reset、dry-run、generation、持久化。
- **HTTP API**：`/v1/status`、`/v1/peers`、`/v1/routes`、`/v1/routes/lookup`、`/v1/routes/explain`、`/v1/routes/pin`、`/v1/routes/drain`、`/v1/routes/reset`、`/v1/routes/{id}`。
- **controller**：持久化为分段追加日志 + 状态快照/WAL（5.1k LSA 导入 16.4s、重启 0.14s）；openraft 3 节点 HA；HTTP Raft RPC + mTLS；snapshot/manifest 带 epoch、member、underlay addrs；leader failover、partition recovery、crash recovery；member 通过单个 controller URL 接入并由 Raft 复制；`control.iroh_port` 的 iroh 控制入口同样走 Raft（线性化快照读 + Raft 写，2026-11-24 起）。
- **Link-state 自动路由**：两种模式：① member 通过 iroh control stream 直接洪泛 LSA，节点本地 SPF；② controller 汇聚 LSA 并按节点计算。LSA 带 underlay `addrs`，节点会自动发现并连接新 peer；link metric 使用当前 RTT（每 5s 刷新 LSA）+ 跨 AZ penalty；LSA 30s 过期（分布式模式；Raft controller 模式由 leader 周期提交 `ExpireLsa`，`control.lsa_ttl_secs` 可配）；等代价路径生成 ECMP；Ping/Pong heartbeat（2s/7s）自动撤回故障链路。
- **ACL/QoS**：ACL allow/deny（方向、五元组、peer、zone、优先级）；QoS 按类设置 DSCP + 包速率/字节速率 token-bucket（`rate_pps/rate_bps`）+ egress 优先级队列（`qos.queue_depth` 可配，默认 4096）；`/v1/status` 暴露 ACL/QoS/转发 counters 和每 ACL 规则命中数 `acl_hits`；`/metrics` 提供 Prometheus counters/gauges；ACL 拒绝写 `stellaris_audit` 日志；可通过 `GET/PUT /v1/policy` 动态更新并持久化到 `state_dir/policy.json`；在 TUN 收发包路径执行。
- **AZ 选路**：`zone` 标签 + 同 AZ `local_pref` 加成 + 跨 AZ link penalty（`routing.cross_zone_penalty`），`explain` 可见 zone。
- **事件驱动 OS 路由**：RouteEngine 通过 `watch` 通知；非 overlay 前缀变更立即 reconcile，30s fallback。
- **CLI**：`stellaris status`、`peer list`、`route list/lookup/explain/add/delete/pin/unpin/drain/reset`。
- **传输**：iroh 1.5（QUIC）静态 peer；direct/relay 路径与 RTT 可见；固定 UDP 端口，便于 LAN/实验环境直连。
- **数据面**：TUN（Linux/macOS）+ 16 字节 MeshHeader；IPv4 + IPv6 overlay；TTL/转发/anti-spoof；subnet gateway；NAT44/NAT66 public exit；fragment 解析/ACL；TCP MSS clamp、peer path MTU、ICMPv4/v6 PTB；初始 MTU 1100 + 自适应；需要 root/CAP_NET_ADMIN。
- **广播/组播**：本地 TUN 发出的 IPv4 有限/定向广播、IPv4/IPv6 组播复制给已连接 peer；入站只投递、不转发、不发 ICMP；ACL 对每个接收方逐个生效；隐式组泛洪、未知组泛洪、`max_fanout`、relay 过滤、本机/每 peer 令牌桶；`/v1/status.multicast`、`/metrics`、`stellaris mcast list`。可选的 IGMPv2/v3、MLDv1/v2 侦听 + LSA 立即同步（`multicast.snooping`，**默认关闭**，因为会改变 LSA/快照的签名内容，旧版本节点无法验签，需整网升级后再开）。Linux 下为 IPv6 组播安装由 NodeId 派生的稳定 link-local；IPv6 组播要求 TUN MTU ≥ 1280。
- **API/控制面**：非 loopback `api.bind` 必须配置 `api.token`；`api.read_token` 只允许读操作，写操作仍需要 admin token；`api.previous_tokens` / `control.previous_secrets` 支持轮换窗口；controller 可配置 `control.leader_id`，legacy 路径非 leader 拒绝写入（Raft 路径由 quorum/leader hint 处理）；非 loopback `control.bind`/controller iroh 必须配置 `control.secret`。
- **入网安全**：无控制面的小规模部署可用 `network.auth.mode = "static"`（WireGuard 式：只接受 `[[peers]]` 里的 node key，iroh 握手本身已完成 key 认证）；生产多节点用 controller 签发的 `MembershipCredential`（network/node/overlay/prefixes/capabilities/revision/not_after），peer 在 iroh 握手时用 `control.controller_keys` 验签；没有共享秘密、没有 join token。`POST /v1/enroll` 是唯一签发入口（预注册即签发，否则进 Raft 待审队列由管理员 `approve/deny`）；`POST /v1/members/{node}/grants` 独立更新授权；`POST /v1/revoke` 撤销后 member ≤10s 断连并丢弃 grant；数据面 source grant（转发他人源地址需要 `transit` capability）、LSA 前缀 grant 与凭据同源；`control.admin_secret` 与 member secret 分权。
- **IPAM**：controller 侧地址池/CIDR/范围/排除项、租约与隔离期、`/v1/ipam/*` CRUD、enroll/approve 自动分配；member 用 `node.ipam = "auto"` 从凭据取地址并配置 TUN，重启复用缓存地址。DHCP 明确不做。
- **RoutePolicy**：配置化 policy engine（Accept/Deny/SetLocalPref/SetMetric/SetAdminDistance/SetWeight），在 RIB→FIB 前执行；`Match.zone` 已实现 AZ 匹配。
- **测试**：FIB/路由/持久化/报文解析/数据面决策/ACL/QoS/API 鉴权/controller 签名/SPF 单元测试；`demo-two-node.sh` 双节点 iroh（static 模式）；`test-real-static-mesh.sh` 4 主机 static 全互联；`test-real-ipam.sh` 4 主机自动地址分配、mesh ping、重启复用、撤销隔离；`docker-two-node-tun.sh` 双容器 TUN；`docker-subnet-gateway.sh` a→b→c 1000B ping；`demo-linkstate.sh`/`demo-distributed-linkstate.sh` 自动路由与 `TEST_FAILOVER=1` 撤路；`demo-iroh-controller.sh` iroh control；`demo-controller-discovery.sh` controller 自动发现成员；`test-real-3host-ha.sh` / `test-real-3host-overlay.sh` / `test-real-3host-ipv6.sh` / `test-real-3host-roaming.sh` 真实物理三主机 HA、IPv4/IPv6、roaming；`test-netns-multicast.sh` 三节点广播/组播、IGMP/MLD 订阅同步、IPv6 链路本地组播、限速与 ACL。

## 尚未实现（剩余硬化）

- 真实物理三主机 controller/overlay 已完成；真实物理 **多路径/公网 NAT** 仍待覆盖。
- 完整 PMTUD 状态机：现有 peer path MTU + MSS + ICMP PTB；真实互联网路径 MTU 均为 1500，未观测到路由器 PTB（见 TEST-RESULTS）。
- 强制 multipath（已有 direct→relay roaming / relay 故障重连）。
- 磁盘满/撕裂写注入（只读磁盘已测）。
- Windows、低功耗 gateway/leaf、macOS NAT。

## 快速开始

### 1. 构建

```bash
cargo build --release
# 二进制：
#   target/release/stellaris-agent
#   target/release/stellaris-controller
#   target/release/stellaris
```

### 2. API-only（不需要 root）

```bash
./target/release/stellaris-agent --config examples/agent.toml
# 另一个终端
./target/release/stellaris status
./target/release/stellaris route add 10.7.0.0/16 --via <node-id> --metric 10
./target/release/stellaris route explain 10.7.0.5
```

内置 Web UI：<http://127.0.0.1:7777/>（如果配置了 `api.token`，点右上角 "API token" 填入）。

ACL/QoS 动态更新：

```bash
curl -X PUT http://127.0.0.1:7777/v1/policy \
  -H 'content-type: application/json' \
  -d '{"acl":{"default_action":"allow","rules":[]},"qos":{"enabled":true,"classes":[{"name":"https","dscp":46,"rate_pps":1000,"burst":100}]}}'
```

### 3. 双节点 iroh 连通性演示（不需要 root）

```bash
./scripts/demo-two-node.sh
```

脚本会：

1. 生成两个临时 identity（`--print-id`）；
2. 写入 peer 配置，固定 iroh 端口；
3. 启动两个 agent，确认 `connected: true`、`path: direct`、RTT；
4. 在 A 上加一条 `10.7.0.2/32 via B` 的路由并展示 `explain`。

### 4. Docker 双节点 TUN 验证（推荐，不需要本机 root）

```bash
./scripts/docker-two-node-tun.sh
```

脚本自动：

1. 构建 Linux 二进制（首次会拉 Rust 镜像/编译，几分钟）；
2. 构建最小 runtime 镜像；
3. 创建两个 `--privileged` 容器，分别给 `172.28.0.2/.3`，各带独立 TUN；
4. 验证 `connected: true`、`path: direct`、RTT；
5. 双向 `ping`，包含 1000 字节包；
6. 退出时清理容器/网络。

> 实测结果：A/B 双向 100% 收包，1000B ICMP RTT 约 1～3ms；A 的 TUN MTU 会从 1100 自适应到 1114（iroh 报告 `max_datagram_size` 后）。

### 5. Docker a → b → c Subnet Gateway（c 无 agent）

```bash
./scripts/docker-subnet-gateway.sh
```

验证：

- a/b 是 agent，c 是普通容器（**没有安装 agent**）；
- b 广告 `192.168.50.0/24`，a 路由该前缀 via b；
- a ping c：3/3、0% 丢包；1000B 包也通过；
- a 的 OS 路由由 agent 自动安装（`192.168.50.0/24 -> TUN`）。

可选 NAT 模式（c 完全不需要回程路由）：

```bash
NAT=1 ./scripts/docker-subnet-gateway.sh
```

这就是“网关/子网路由”场景，不是 L4 端口代理。细节见 [ADVANCED-ROUTING.md](ADVANCED-ROUTING.md)。

### 6. 可选 MVP controller（HTTP + link-state 自动路由）

```bash
# 终端 1：controller
./target/debug/stellaris-controller --config examples/controller.toml

# 终端 2：member（dataplane 可开/可关）
./target/debug/stellaris-agent --config examples/member.toml

# member 会在 2s 内拉到 controller 的 192.168.50.0/24 -> node-b
./target/debug/stellaris --api http://127.0.0.1:7781 route list --view rib

# 动态加一条 network route
curl -X POST http://127.0.0.1:7800/v1/routes \
  -H 'content-type: application/json' \
  -H 'x-stellaris-secret: change-me' \
  -d '{"prefix":"10.99.0.0/16","via":"0202020202020202020202020202020202020202020202020202020202020202","metric":5}'
```

当前限制：HTTP/iroh 都已支持；controller 使用 openraft quorum；peer 初始仍靠静态配置。

### 7. controller 自动发现成员（无静态 peer）

```bash
./scripts/demo-controller-discovery.sh
```

两个 member 只配置 controller URL 和 `transport.advertise`，**不配置 `[[peers]]`**：

- member LSA 上报 overlay_ip/addrs
- controller 把它们放进 member manifest
- member 从 snapshot 自动 `add_peer` 并建立 iroh 连接
- 脚本检查 `peer list` 出现 `auto-*` 且 `connected: true`

### 8. Raft controller HA（真实三节点）

```bash
# 本机 3 进程 Raft
./scripts/test-controller-raft-3node.sh

# 真实 LAN macvlan 3 controller + mTLS
PARENT=eth0 SUBNET=... ./scripts/test-docker-controller-raft-macvlan.sh

# 真实三地：滚动重启（mTLS）
H1=root@<chengdu> H2=root@<shenzhen> H3=root@<shanghai> \
BIN=/opt/stellaris/stellaris-controller ./scripts/test-real-rolling-restart-ha.sh

# 真实三地：20% 丢包 + 50ms 单向时延下的选举
H1=root@<chengdu> H2=root@<shenzhen> H3=root@<shanghai> \
./scripts/test-real-wan-loss-ha.sh

# 本机：Raft 状态复制（路由/LSA TTL/epoch/签名 join/admin secret）
./scripts/test-controller-state-ha.sh

# 本机：iroh 入口必须经 Raft
./scripts/test-real-iroh-raft.sh

# root + netns：OS 路由安全（默认路由 opt-in、外部路由不覆盖、proto 标记）
sudo BIN=./target/release/stellaris-agent ./scripts/test-netns-route-safety.sh

# root + netns：ACL reject/drop 语义（reject 回 ICMP admin-prohibited）
sudo BIN=./target/release/stellaris-agent ./scripts/test-netns-acl-reject.sh

# root + netns：应用层分片重组（600/1500 MTU 阶梯，ping 1000B）
sudo BIN=./target/release/stellaris-agent ./scripts/test-netns-reassembly.sh
```

systemd 单元与安装步骤见 [packaging/README.md](packaging/README.md)。

member 只配置一个入口：

```toml
[control]
url = "http://10.0.0.1:7800"
secret = "change-me"
```

controller 集群内部通过 `raft_peers` + mTLS 复制。旧 `control.urls` active-active fanout 已移除；配置中出现会直接报错。无 controller 的离线部署可省略 `control.url`，改用离线签发的 `credential.json`；
`mode = "controller"` 且两者都没有时，启用 transport 的启动会直接失败（API-only 模式除外）。

选举超时是正式配置项，默认值按**跨地域**部署取值（深圳/上海/成都三地滚动重启验证通过的值）：

```toml
[control]
raft_dir = "/var/lib/stellaris/raft"
raft_id = 2
raft_bind = "0.0.0.0:5701"
raft_secret = "change-me"
raft_bootstrap = false

# 最小选举超时（ms）；省略即跨地域默认 1000。
# max = 2x，heartbeat = min/4；允许范围 50..=60000。
raft_election_timeout_ms = 1000

[[control.raft_peers]]
id = 1
addr = "203.0.113.10:5701"
[[control.raft_peers]]
id = 2
addr = "203.0.113.11:5701"
[[control.raft_peers]]
id = 3
addr = "203.0.113.12:5701"
```

- 省略 `raft_election_timeout_ms` → `1000/2000/250` ms（min/max/heartbeat），日志
  `source="default-cross-region"`。
- 同机房希望更快换主可显式设 `300`（`600/75`）；跨地域不要低于默认值。
- 越界值（`<50` 或 `>60000`）在配置加载时报错，不静默 clamp。
- `/v1/status` 的 `raft` 字段返回生效的 min/max/heartbeat 与来源。
- 环境变量 `STELLARIS_RAFT_ELECTION_TIMEOUT_MS` 已废弃：仅在 TOML 未配置时生效并打 warn。

### 9. iroh controller demo（不需要 HTTP 轮询）

```bash
./scripts/demo-iroh-controller.sh
```

controller 配置：

```toml
[control]
bind = "127.0.0.1:7800"   # HTTP 仍保留
secret = "change-me"
iroh_port = 43100         # 开启 iroh control
```

member 配置：

```toml
[control]
endpoint_id = "<controller endpoint id>"
addrs = ["10.0.0.1:43100"]
secret = "change-me"
```

controller 可用 `stellaris-controller --config ... --print-id` 输出 endpoint id。demo 会检查 controller 收到 iroh ACK、member 应用 snapshot。

### 10. Link-state 自动路由 demo（不需要 root）

两种都可用：

```bash
# 分布式：a—b—c，节点间 iroh control stream 洪泛 LSA，本地 SPF
./scripts/demo-distributed-linkstate.sh

# controller-mediated：member 上报 LSA，controller 汇聚/SPF
./scripts/demo-linkstate.sh
```

分布式脚本会检查 a 自动发现 c、且 RIB 出现 `10.101.0.3/32`，输出 `OK`；controller 脚本检查 `192.168.70.0/24`。

失败收敛测试：

```bash
TEST_FAILOVER=1 ./scripts/demo-distributed-linkstate.sh
# OK: link-state route withdrawn after c failure.
```

### 11. Linux netns TUN 回归（单机、需要 root）

```bash
sudo BIN=./target/release/stellaris-agent ./scripts/test-linux-netns-tun.sh
```

在 Linux 上用两个 network namespace + veth 启动两个 agent 和各自的 TUN，做双向 ping 与 1000B 包测试。已在本机 x86_64 Linux 上实测通过。

### 12. Linux 3 节点 TUN/LSA transit 回归（单机、需要 root）

```bash
sudo BIN=./target/release/stellaris-agent ./scripts/test-linux-netns-3node.sh
```

三个 network namespace + 两个 veth，a—b—c；验证 LSA 自动路由、b 的 transit 转发、双向 ping 和 1000B 包。已在 bee x86_64 实测通过。

### 13. mDNS bootstrap discovery（Linux netns）

```toml
[transport]
mdns = true
advertise = ["192.168.1.10:41000"]
```

```bash
sudo BIN=./target/release/stellaris-agent ./scripts/test-linux-netns-mdns.sh
# OK: mDNS discovery + PSK works.
```

mDNS 服务类型：`_stellaris._udp.local.`；发现后仍必须通过 PSK/controller 认证。

### 14. Docker mDNS 完整验证

```bash
BIN=./target/release/stellaris-agent ./scripts/test-docker-mdns.sh
# OK: container mDNS discovery + PSK works.
```

两个 Docker bridge 容器完成 mDNS 发现、iroh 连接、PSK 认证。

### 15. macvlan 真实局域网 mDNS

```bash
PARENT=enp1s0 SUBNET=10.0.10.0/23 GATEWAY=10.0.10.1 \
IP_A=10.0.10.240 IP_B=10.0.10.242 \
BIN=./target/release/stellaris-agent \
./scripts/test-docker-mdns-macvlan.sh
# OK: macvlan mDNS discovery + PSK works on real LAN.
```

用两个 macvlan 容器接入物理 LAN，完整验证 mDNS 发现、iroh 连接和 PSK。

### 16. 真实局域网 mDNS 验证

见 [REAL-LAN-MDNS.md](REAL-LAN-MDNS.md)。已在 macOS + bee 同一 /24 上验证：
- bee agent 发现 macOS mDNS 服务
- macOS `dns-sd` 发现 bee 服务

完整双向 agent 连接受 macOS firewall/local-network 权限影响，未宣称通过。

### 17. UDP bootstrap discovery（Linux netns）

```toml
[transport]
discovery_port = 47000
discovery_broadcast = "192.168.1.255:47000" # 可选；默认 255.255.255.255
```

```bash
sudo BIN=./target/release/stellaris-agent ./scripts/test-linux-netns-discovery.sh
# OK: UDP broadcast discovery + PSK works.
```

发现只产生候选 peer，仍必须通过 PSK/controller 认证。

### 18. Controller + 3 members（本机）

```bash
./scripts/demo-controller-3node.sh
```

一个 controller + 三个 member，验证 controller ACK、snapshot 成员、LSA 路由学习。

### 19. Controller + 3 TUN 节点（Linux netns）

```bash
sudo BIN=./target/release/stellaris-agent \
     CTRL=./target/release/stellaris-controller \
     ./scripts/test-linux-netns-3node-controller.sh
```

验证 controller 路由、LSA、TUN transit、双向 ping/1000B ping 和 controller status；2026-11-24 起失败会以非零退出（有断言）。转发成员需要 `capabilities=["transit"]`。

### 19. 单进程多网络 runtime

```bash
./scripts/demo-single-process-multi-network.sh
# OK: one agent process runs two isolated network runtimes.
```

启动方式：

```bash
stellaris-agent --config net-a.toml --config net-b.toml
```

每个 config 必须有独立 `state_dir` 和 network id/name。

### 20. 多网络凭证隔离

```bash
./scripts/demo-multi-network-isolation.sh
# OK: different network IDs reject the same PSK.
```

### 21.5 3 controller Raft E2E

真实 LAN（Docker macvlan）：

```bash
PARENT=enp1s0 SUBNET=10.0.10.0/23 GATEWAY=10.0.10.1 \
IP1=10.0.10.240 IP2=10.0.10.242 IP3=10.0.10.244 IP_CLIENT=10.0.10.245 \
BIN=./target/release/stellaris-controller \
./scripts/test-docker-controller-raft-macvlan.sh
# OK: 3 macvlan controller raft join/LSA/snapshot/failover/partition-recovery works.
# 脚本自动启用 Raft mTLS
```

```bash
cargo build -p stellaris-agent --bin stellaris-controller
./scripts/test-controller-raft-3node.sh
# OK: 3-controller raft join/LSA/snapshot/failover/crash-recovery works.
```

### 21.6 Raft TLS E2E

```bash
cargo build -p stellaris-agent --bin stellaris-controller
./scripts/test-controller-raft-tls-3node.sh
# OK: 3-controller raft TLS join/LSA/snapshot works.
```

### 21.6 Public exit + NAT44/NAT66

IPv4：

```bash
sudo BIN=./target/release/stellaris-agent ./scripts/test-linux-netns-exit-nat.sh
# OK: public exit + NAT44 works.
# NAT mapping consistent
```

IPv6：

```bash
sudo BIN=./target/release/stellaris-agent ./scripts/test-linux-netns-exit-nat66.sh
# OK: public exit + NAT66 works.
# NAT66 mapping consistent
```

### 21.7 Public exit + NAT44

```bash
sudo BIN=./target/release/stellaris-agent ./scripts/test-linux-netns-exit-nat.sh
# OK: public exit + NAT44 works.
# NAT mapping consistent
```

A 通过 exit B 访问 192.0.2.2；B 安装 MASQUERADE 并转发。

### 21.7 Dataplane IPv6 基础

- `node.overlay_ip` / `network.cidr` 可为 IPv6
- TUN 创建 IPv6 地址
- Linux/macOS IPv6 route 安装
- IPv6 outbound FIB / inbound local delivery 单测通过
- IPv6 gateway 支持 forwarding + NAT66（`ip6tables MASQUERADE`）
- Linux netns IPv6 TUN 双向测试：

```bash
sudo BIN=./target/release/stellaris-agent CTRL=./target/release/stellaris-controller \
  ./scripts/test-linux-netns-ipv6.sh
# OK: IPv6 TUN overlay bidirectional works.
```
- TCP MSS clamp：overlay MTU 1100 时 IPv4 MSS <=1060、IPv6 MSS <=1040
- IPv4/IPv6 分片解析：非首片不读取伪端口，分片 flow hash 保持一致
- 分片 ACL：首片决定 ACL verdict，后续分片复用；未见首片的分片 fail-closed
- 超大 inbound overlay 包会生成 ICMPv4 Fragmentation Needed / ICMPv6 Packet Too Big

### 21.8 Raft mTLS E2E

```bash
cargo build -p stellaris-agent --bin stellaris-controller
./scripts/test-controller-raft-tls-3node.sh
# OK: 3-controller raft TLS join/LSA/snapshot works.
```

脚本生成 CA/server/client 证书，启用 `raft_tls_require_client_cert=true`。

### 21.9 大 snapshot 分块

Raft snapshot > 4 MiB 时客户端自动走：

```text
POST /raft/snapshot/begin
POST /raft/snapshot/chunk
POST /raft/snapshot/finish
```

每块 2 MiB，总大小上限 512 MiB，最终 SHA-256 校验。

### 22. API / controller TLS

```bash
./scripts/test-tls.sh
# OK: API TLS, controller TLS, and member HTTPS snapshot work.
```

配置：

```toml
[api]
tls_cert = "/path/server.pem"
tls_key  = "/path/server.key"

[control]
tls_cert = "/path/server.pem"
tls_key  = "/path/server.key"

# member:
tls_ca = "/path/ca.pem"
```

TLS 只保护 HTTP 控制面；认证仍走 API token / `control.secret`。证书需使用 CA 签发的 server cert，不要把 CA 证书直接当 leaf 使用。

### 23. 旧 fanout/threshold 已移除

`control.urls` 和 `control.controller_threshold` 不再是有效配置：

- 非空 `control.urls` 会配置报错
- `control.controller_threshold != 1` 会配置报错
- 多 controller 一致性由 openraft 负责

### 24. 双网卡/跨批次

```bash
# 批2 双网卡 direct path failover
H1=root@... H2=root@... H3=root@... \
P1=192.168.0.162 P1B=192.168.0.164 P2=192.168.0.161 P3=192.168.0.163 \
./scripts/test-real-dualnic-multipath.sh

# 批1↔批2 公网 direct UDP / relay
./scripts/test-real-crossbatch-direct.sh
./scripts/test-real-crossbatch-relay.sh

# 成都 netns PMTUD 实验（命名空间已预先配置）
HOST=root@47.109.58.88 ./scripts/test-netns-pmtud-lab.sh
```

### 25. 真正的 TUN overlay（两台机器，需要 root）

两台 Linux 机器（或 macOS + Linux；macOS `utun42`）：

```toml
# node-a.toml
[node]
name = "node-a"
state_dir = "./state/node-a"
overlay_ip = "10.7.0.1"

[network]
name = "demo"
cidr = "10.7.0.0/16"

[transport]
listen_port = 41001

[dataplane]
enabled = true
tun_name = "stellaris0"   # macOS: utun42
mtu = 1280

[api]
bind = "0.0.0.0:7777"

[[peers]]
name = "node-b"
endpoint_id = "<node-b endpoint id>"
overlay_ip = "10.7.0.2"
addrs = ["<node-b-ip>:41002"]
```

```bash
# 先分别 --print-id 生成 identity，再填 peer endpoint_id
sudo ./target/release/stellaris-agent --config node-a.toml
# 两台都起来后
ping 10.7.0.2
```

> TUN 创建需要 root/CAP_NET_ADMIN；macOS 要求 `utunN`（本实现默认 `utun42`）。如果没有 TUN 权限，使用上面的 transport-only/API-only 模式。

## 目录

```text
crates/
  stellaris-types/      # ID、路由类型、配置、错误
  stellaris-fib/        # LPM、ECMP、FIB 编译
  stellaris-routing/    # Intent/RIB、route engine、持久化
  stellaris-agent/      # agent、API、iroh 传输、TUN 数据面
  stellaris-cli/        # stellaris CLI
scripts/                # demo-two-node.sh
examples/               # 示例 TOML
```

## 文档

| 文档 | 内容 |
|---|---|
| [ARCHITECTURE.md](ARCHITECTURE.md) | 完整实现架构与后续模块 |
| [PROTOCOL.md](PROTOCOL.md) | 控制协议/API/MeshHeader |
| [PLAN.md](PLAN.md) | 里程碑、Epic、第一 sprint |
| [GAPS.md](GAPS.md) | 能力/测试审计与未验证项 |
| [FOLLOWUP.md](FOLLOWUP.md) | 已接受的边界与后续工作 |
| [TEST-RESULTS.md](TEST-RESULTS.md) | 真实环境测试原始结果 |
| [ADVANCED-ROUTING.md](ADVANCED-ROUTING.md) | 静态路由、AZ 分段、subnet gateway 设计 |
| [PRIORITIES.md](PRIORITIES.md) | 当前缺口、优先级与下一阶段路线 |
| [MEMBERSHIP-AUTH.md](MEMBERSHIP-AUTH.md) | 入网、成员凭据、静态模式、撤销与授权（实现说明） |
| [IPAM.md](IPAM.md) | 控制面 IPAM/地址池/租约的设计规划（明确不含 DHCP） |
| [IPAM-RECONFIG.md](IPAM-RECONFIG.md) | IPAM 地址热重配的设计与限制 |
| [RELAY-FAILOVER.md](RELAY-FAILOVER.md) | relay 故障切换/多 relay 的规划与 TODO（未实施） |
| [MULTI-NETWORK.md](MULTI-NETWORK.md) | 多网络隔离与单进程多网络设计 |
| [MULTICAST.md](MULTICAST.md) | L3 广播/组播复制：设计、实施评审、IGMP/MLD 侦听、订阅同步、测试结果 |
| [CONTROL-PLANE-SCALING.md](CONTROL-PLANE-SCALING.md) | 控制面扩展性设计：LSA 按内容洪泛与水平分离、快照瘦身、按 generation 条件拉取（未实施） |
| [STRESS-TEST-PLAN.md](STRESS-TEST-PLAN.md) | 控制面压测方案（ip netns，不用 Docker）：环境、拓扑、用例、判定标准 |
| [REAL-LAN-MDNS.md](REAL-LAN-MDNS.md) | 真实局域网 mDNS 验证记录 |
| [OPENRAFT-HA.md](OPENRAFT-HA.md) | openraft controller HA 设计与实现记录 |
| [examples/policy.toml](examples/policy.toml) | ACL/QoS 配置示例 |
| [examples/offline-node.toml](examples/offline-node.toml) | 离线凭据成员配置示例 |
| [scripts/test-real-multicast.sh](scripts/test-real-multicast.sh) | 真实多主机广播/组播、IGMP/MLD 同步、IPv6、限速/ACL 测试（需 4 台互通的 Linux 主机） |
| [scripts/mcast_client.py](scripts/mcast_client.py) | 上述测试的收发/状态/ACL 辅助脚本 |
| [scripts/demo-linkstate.sh](scripts/demo-linkstate.sh) | controller-mediated link-state 演示 |
| [scripts/demo-distributed-linkstate.sh](scripts/demo-distributed-linkstate.sh) | 分布式 LSA/SPF 演示 |
| [stellaris-linking-routing-design.md](stellaris-linking-routing-design.md) | 路由/低功耗设计背景 |
| [stellaris-linking-architecture.md](stellaris-linking-architecture.md) | 早期架构与 Rust 选型 |
| [virtual-network-survey-2026-11.md](virtual-network-survey-2026-11.md) | 方案调研 |

### 13. 入网：controller 签发的成员凭据

入网只有一种凭据：controller 用 Ed25519 签名的 `MembershipCredential`。它绑定 node
公钥（iroh endpoint id）、overlay IP、前缀、capability、revision 和过期时间；peer 在
iroh 握手时用 `control.controller_keys` 验签，所以节点之间不需要分发任何共享秘密。

controller 侧（预注册或审批二选一，预注册启动即签发）：

```toml
[control]
secret = "member-secret"
admin_secret = "admin-secret"
raft_dir = "/var/lib/stellaris/raft"
raft_secret = "raft-secret"
credential_ttl_secs = 3600

[[control.members]]
node_id = "<node-id>"
overlay_ip = "10.7.0.2"
prefixes = ["192.168.50.0/24"]
capabilities = ["member"]
```

成员侧：

```toml
[node]
overlay_ip = "10.7.0.2"

[network.auth]
mode = "controller"

[control]
url = "http://controller:5801"              # 或 endpoint_id = "<controller-endpoint>"
secret = "member-secret"
controller_keys = ["<controller-node-id>"]  # 必填：所有 controller 的签名 key
```

未预注册的节点会自动发签名 enroll，进入 Raft 复制的待审队列：

```bash
curl -H "x-stellaris-secret: admin-secret" http://controller:5801/v1/admissions
curl -X POST -H "x-stellaris-secret: admin-secret" -H 'content-type: application/json' \
  -d '{"prefixes":["192.168.50.0/24"],"capabilities":["member"]}' \
  http://controller:5801/v1/admissions/<node-id>/approve
curl -X POST -H "x-stellaris-secret: admin-secret" \
  http://controller:5801/v1/admissions/<node-id>/deny
```

语义：

- 凭据默认 1 小时有效，member 在 2/3 生命周期自动续签，落盘到 `state_dir/credential.json`。
- 无 controller 的小规模部署可用 `stellaris credential issue` 离线签发（读取 controller
  `identity.key`，输出 0600 的 `credential.json`）；成员配置可省略 `control.url`。
  详见 [MEMBERSHIP-AUTH.md](MEMBERSHIP-AUTH.md) §3.1。
- 撤销（`POST /v1/revoke` 或 deny）：controller 递增该节点 revision，并把
  `{node,revision}` 写入签名 Snapshot/Manifest 的 `revoked` 列表；恢复用
  `POST /v1/members/{node}/reinstate`（admin，显式提供或自动分配 overlay）。
  撤销后 member 在下一个快照（≤10s）主动断开该 peer、丢弃 grant 并拒绝其 LSA；
  撤销前签出的旧凭据因 revision/expiry 被拒绝。
- 改前缀/能力用 `POST /v1/members/<node>/grants`，不需要重新入网。
- 过期凭据和 revision 回滚都会被拒绝；撤销前签出的旧凭据无法重放。
- 若 `control.url` 指向 Raft follower，可配置
  `control.failover_urls = ["http://other-controller:5801", ...]`；客户端在
  503/连接失败时轮换 endpoint（写仍只提交给一个 controller，不是 fanout）。

`network.auth.mode = "none"` 仅用于隔离实验室，此时 discovery 还需要显式
`transport.allow_unauthenticated_discovery = true`。验证见 [TEST-RESULTS.md](TEST-RESULTS.md)
与 `credential::tests`、`transport::tests::controller_credentials_gate_connections_and_install_grants`。

### 14. IPAM：地址池与自动分配

controller 可以代替手工 `overlay_ip`：

```toml
# controller
[control]
secret = "member-secret"
admin_secret = "admin-secret"

[control.ipam]
[[control.ipam.pools]]
id = "overlay-v4"
cidr = "10.7.0.0/16"
range = ["10.7.0.10", "10.7.0.250"]   # 可选；IPv4 池建议 <= /16
exclude = ["10.7.0.1/32"]
lease_secs = 3600
quarantine_secs = 60
```

```toml
# member：不要写 overlay_ip
[node]
name = "member"
ipam = "auto"

[network.auth]
mode = "controller"

[control]
url = "http://controller:5801"
secret = "member-secret"
controller_keys = ["<controller-node-id>"]
```

流程：agent 签名 enroll（`auto=true`）→ controller 待审队列 → 管理员 approve 时分配地址 →
凭据携带 `overlay_ip` → agent 用该地址创建 TUN（等待上限 120s）并落盘
`credential.json`；重启直接复用。

API（admin secret）：

```text
GET/POST   /v1/ipam/pools
PATCH/DELETE /v1/ipam/pools/{id}[?force=true]
GET        /v1/ipam/leases
POST       /v1/ipam/leases/{node}/renew|release
POST       /v1/ipam/reservations
DELETE     /v1/ipam/reservations/{node}
POST       /v1/ipam/allocate           {node, pool?, zone?}
POST       /v1/ipam/leases/{node}/reassign   {ip?, pool?, zone?}
```

行为：最低空闲分配（IPv6 用 hash probe）、池内排除/保留/隔离、租约到期由 leader
批量回收、revoke 释放并隔离、重复/池外静态地址被 409 拒绝。设计细节与限制见
[IPAM.md](IPAM.md)。

### 15. 控制面运维接口

controller 的 `control.bind` 上新增：

```text
GET /healthz    # 存活探针，无需认证
GET /readyz     # Raft 运行状态；异常返回 503
GET /metrics    # Prometheus text，需要 x-stellaris-secret（member secret）
```

`/metrics` 暴露 generation/epoch、members、LSAs、routes、pools、leases、
pending admissions、revoked，以及 Raft 的 enabled/is_leader/term/last_log_index/
last_applied。示例：

```bash
curl -H "x-stellaris-secret: $SECRET" http://controller:5801/metrics
```

### 16. 控制器运维 CLI

`stellaris` 通过 control HTTP 管理 controller（`--url`/`STELLARIS_CONTROLLER`，
`--admin-secret`/`STELLARIS_ADMIN_SECRET`）：

```bash
stellaris controller --url http://ctrl:5801 --admin-secret "$ADMIN" status
stellaris controller --url http://ctrl:5801 --admin-secret "$ADMIN" admissions list
stellaris controller ... admissions approve <node> --prefix 192.168.50.0/24 --capability member
stellaris controller ... members list
stellaris controller ... members revoke <node>
stellaris controller ... ipam pools list
stellaris controller ... ipam pools create --id p --cidr 10.7.0.0/16 --range 10.7.0.10-10.7.0.200 --lease-secs 3600
stellaris controller ... ipam leases list
stellaris controller ... ipam leases reassign <node> --ip 10.7.0.9
stellaris controller ... ipam reservations add <node> --ip 10.7.0.50 --note vip
```

输出统一为 JSON，便于脚本/管道。`/v1/model` 和 `/v1/status` 现在同时接受 admin
与 member secret，方便运维只持有一把 admin secret。

离线凭据可用 `stellaris credential verify --file ... --network ... --node ...
--issuer <controller-node-id>` 在无 controller 的环境校验签名/网络绑定/过期；
`--issuer` 是**本地信任的 controller NodeId**（不是购买的 X.509 证书）；只想做
完整性检查时显式加 `--allow-untrusted-issuer`。这里也支持自签身份/自建 controller：
信任锚就是配置的 controller 公钥，不需要 CA 或购买证书。重新签发时递增 `--revision`。

## 已知限制

- controller 已完成 openraft quorum/leader election/mTLS/snapshot/failover；在线 member 入口仍是单 URL（可指向 LB/任一 controller），离线签发模式不需要 URL。旧 fanout 已移除。
- 数据面 IPv4/IPv6 overlay 已启用；应用层分片重组、ACL ICMP reject、IPv6 ≥1280 MTU 已实现；完整 PMTUD 状态机仍以 iroh/内核为主。
- 初始 bootstrap 仍需要 controller URL 或静态 peer；之后可由 controller manifest/LSA `overlay_ip/addrs` 自动发现/连接。
- agent 的路由写 API 只接受 `scope=local`；network scope 目前只能通过 controller 配置/静态路由（`api.rs:365-369` 会拒绝 network scope）。
- ACL/QoS 支持 API 动态更新 + token-bucket + per-priority/per-class queue depth/bytes + DSCP；内置静态 Web UI（`crates/stellaris-agent/static/index.html`）只覆盖 peers/routes/status/policy。anti-spoof 允许 peer 自身 overlay IP + 它广告的前缀；subnet gateway 的 NAT66 目前仅 Linux（macOS 待做）。
- **控制帧没有逐帧签名**：iroh 连接在 controller 模式下由 membership credential 双向认证（绑定 node key），static 模式由 peers 白名单认证；LSA 另有 Ed25519 签名；但控制帧本身没有逐帧签名，仍不要把 MVP 直接暴露在不可信网络。
- **NAT 穿透**：已验证 NAT 后的 member 主动出站到公网 controller/peer（direct 路径，
  无需端口映射或 relay），空闲 3 分钟和双方重启可恢复；NAT↔NAT（尤其对称 NAT）、
  relay-only 回退和弱网重绑定仍未验证。公网 peer 无法反向拨入 NAT 内网地址，连接
  由 NAT 侧发起。
- **static 模式不支持动态成员**：discovery/LSA 不能引入不在 `[[peers]]` 里的节点；增删成员要改每台配置。多节点/需要撤销与自动地址时用 controller。
- **IPAM 地址热切换**：`POST /v1/ipam/leases/{node}/reassign` 可在不重启 agent 的情况下
  切换 TUN 地址（Linux，旧地址隔离、切换瞬间在途 TCP 会断）；静态 `overlay_ip` 不参与。
  详见 [IPAM-RECONFIG.md](IPAM-RECONFIG.md)。
- relay 双连接热备初版：`relay_urls` ≥2 时每 peer 两条 relay link（一主一备），active 故障可立即切换，heartbeat 4s 清理死链；仍是 active/standby，不做带宽聚合，真 multipath 未实现。生产建议自建 relay 并监控（见 [RELAY-FAILOVER.md](RELAY-FAILOVER.md)）。
- 2026-11-24 完成静态审计（[AUDIT.md](AUDIT.md)）并修复 P0：LSA 签名、transit 强制、OS 路由防护、iroh 走 Raft、Raft RPC 必须配 `raft_secret` 且有超时、admin secret、routes/LSA TTL/epoch 入 Raft、动态 membership。2026-11-25 进一步把入网收敛为 controller 签名的成员凭据。仍没有第三方安全审计，MVP 仅用于开发/实验。
- 2026-11-25 配置变更（不兼容）：删除 `network.auth.secret`、`network.auth.allowed_nodes`、`control.join_token(s)`、`control.require_join_signature`、`control.admission`、`control.request_admission`；新增 `control.credential_ttl_secs`。`network.auth.mode` 只剩 `none`（仅实验）和 `controller`，配 `controller` 时必须给 `control.controller_keys`；`control.endpoint_id`/`control.url` 在线模式必填，离线签发可省略。`POST /v1/join` 由 `POST /v1/enroll` 取代，`GET /v1/status` 不再有 `join_config_hash`。
- 之前新增的配置仍然有效：`control.admin_secret`、`control.lsa_ttl_secs`、`dataplane.allow_default_route`、`dataplane.replace_existing_routes`、`transport.disable_discovery`（测试用：强制 relay-only）、`transport.allow_unauthenticated_discovery`（仅隔离实验）、`transport.relay_mode`（auto/n0/custom/disabled，`custom` 必须带 `relay_urls`）、`acl.deny_action`；`transport.listen=false`、`routing.rib_mode!=full`、`set_path_hint` 会直接报错。子网网关/exit 转发需要给对应成员 grant `capabilities = ["transit"]`。MeshHeader 的 `network_hash` 是 SHA-256 前 32 位，混合版本节点必须一起升级。

## 贡献

- 每个 PR 关联 issue；Conventional Commits。
- `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test` 必须全绿。
- 外部输入（packet/API）必须有边界检查/测试。


## 真实物理三主机

使用三台物理/云主机（root SSH，私网互通，已装 Rust）验证：

```bash
export H1=root@<public-1> H2=root@<public-2> H3=root@<public-3>
export P1=<private-1> P2=<private-2> P3=<private-3>
export BIN=/opt/stellaris/stellaris-controller

# Raft mTLS + failover
./scripts/test-real-3host-ha.sh

# IPv4 TUN overlay + 1000/2000-byte ping
export BIN=/opt/stellaris/stellaris-agent
./scripts/test-real-3host-overlay.sh

# IPv6 TUN overlay + 1200-byte ping
./scripts/test-real-3host-ipv6.sh

# direct -> relay roaming（阻断私网/公网 direct UDP）
./scripts/test-real-3host-roaming.sh
```

已在三台同 VPC 云主机上实际跑通：

- 3 controller + Raft mTLS + leader failover
- 3 agent IPv4 overlay，1000/2000-byte ping 0% loss（2000-byte 包经 1366-MTU TUN，验证分片转发 + 目的端重组）
- 3 agent IPv6 overlay，1200-byte ping 0% loss
- direct path -> relay path 切换
- 双网卡 direct path failover（.162 → .164）
- 跨批次公网 direct UDP / relay
- 深圳↔上海 25ms 公网 TUN overlay + 2000-byte 分片 ping
- 深圳/上海 3 controller 公网 quorum + mTLS + failover
- 跨地域 25ms TUN overlay + 2000-byte 分片 ping
- 成都 netns PMTUD：1500/1400/1300、tracepath、PTB 黑洞/恢复
- PMTUD: peer MTU、MSS clamp、TUN 自适应、2 MiB TCP 传输
