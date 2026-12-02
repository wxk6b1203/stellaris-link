# 广播/组播复制设计（L3）

> 状态：**已实施并在 Linux 三节点 netns 验证**（2026-12-01；实施评审见 §19）。
> 关联：[ARCHITECTURE.md](ARCHITECTURE.md)、[PROTOCOL.md](PROTOCOL.md)、[ADVANCED-ROUTING.md](ADVANCED-ROUTING.md)、[MULTI-NETWORK.md](MULTI-NETWORK.md)、[examples/policy.toml](examples/policy.toml)

## 0. 背景

数据面是 L3 TUN。目的地址是广播/组播的 IP 包从本机 TUN 读出后，在 `route_outbound_priority` 里查 FIB 得不到可用的下一跳，被静默丢弃；从 mesh 收到的广播/组播在 `decide_inbound_inner` 里被当成中转流量，以 `no transit route` 丢弃。数据面目前没有任何广播/组播处理。

本设计在现有 L3 数据面上增加**复制**：本机发出的广播/组播复制给一组已连接 peer，对端直接投递到 TUN。不改 MeshHeader 的长度，不做 L2。

[ARCHITECTURE.md](ARCHITECTURE.md) §0.2 的非目标是“L2 广播/组播/ARP 完整模拟”。本设计不做 L2，两者不冲突。

适用场景：mDNS/SSDP 等服务发现、局域网游戏的 UDP 广播发现、组播流。Minecraft 这类“填 IP 加入”的联机走单播，不依赖本设计。

## 1. 目标与非目标

目标：

- IPv4 有限广播（255.255.255.255）、子网定向广播、组播（224.0.0.0/4）；
- IPv6 组播（ff00::/8）；
- 复制流量经过 ACL 和 QoS；
- IGMP/MLD 侦听加订阅同步，只发给有成员的节点；
- 每 peer 限速，防广播风暴。

非目标：

- L2、ARP、MAC；
- DHCP（源 0.0.0.0 仍被反欺骗拦截，继续用 IPAM）；
- IPv6 `fe80::` 与 NDP 端到端；
- 非直连 peer 接收复制（中转节点后面的成员收不到）；
- 子网网关后面 LAN 网段的广播。

## 2. 行为不变量

1. **只在本机 TUN 读到的包上复制。** 从 mesh 收到的复制包只投递到 TUN，绝不再次复制。所以没有环，不需要生成树。
2. **广播/组播绝不产生 ICMP。** PTB 和 admin prohibited 都不发（RFC 1812 §4.3.2.7、RFC 4443 §2.4）。
3. **不改 TTL，不做 MSS clamp，不做 PTB。** 复制是一跳直达，接收方内核按自己的组关系决定投不投递。
4. **控制协议不复制：** IGMP、MLD、ICMPv6 NDP（133–136）。overlay 里由订阅同步代替，复制过去只是噪音。
5. **没有已知订阅者的组仍然泛洪。** 正确性优先，侦听只减少“已知有人订阅”的组的流量。

## 3. 配置

`crates/stellaris-types/src/config.rs` 新增 `MulticastConfig`，挂到 `Config.multicast`：

```toml
[multicast]
enabled = true              # false = 完全恢复旧行为（广播/组播静默丢弃）
snooping = false            # IGMP/MLD 侦听 + 订阅同步；默认关。开启会改变 LSA/快照的签名内容，
                            # 旧版本节点无法验签（§9.4），整网升级后再开。关闭 = MVP 行为，全量复制
max_fanout = 0              # 每帧最多复制给多少个 peer；0 = 不限。超出的部分总是截掉同一批 peer（见下表）
relay_recipients = true     # 是否复制给只有 relay 路径的 peer
local_rate_pps = 500        # 本机发出的广播/组播限速；0 = 不限
local_rate_bps = 4000000
peer_rate_pps = 500         # 每个远端 peer 发来的复制流量限速；0 = 不限
peer_rate_bps = 4000000
querier = true              # 周期性向 TUN 注入 IGMP General Query（仅 IPv4）
query_interval_secs = 125
max_groups = 64             # 每节点向 LSA 宣告的组数上限
```

| 字段 | 说明 |
|---|---|
| `enabled` | 总开关。关闭时行为与现状一致 |
| `snooping` | 默认 `false`，即 MVP：所有已连接 peer 都收到。设为 `true` 后只发给有订阅者的节点，代价是 LSA 和 controller 快照开始携带订阅，旧版本节点会拒收；因此只在本功能上线且全部节点已升级后开启。未开启时 LSA 与旧格式逐字节兼容 |
| `max_fanout` | 放大倍数的硬上限，和限速互补。候选 peer 按“直连优先、同路径按 NodeId”排好后截断，顺序固定，所以超过上限时每次被略过的都是同一批 peer（NodeId 较大的那些），不是轮转 |
| `relay_recipients` | relay 路径上的复制会消耗 relay 带宽；关闭后这些成员收不到广播 |
| `local_rate_*` | 约束本机应用泛洪广播时的放大倍数 |
| `peer_rate_*` | 约束单个远端成员发来的复制流量 |
| `querier` / `query_interval_secs` | 见 §8.3 |
| `max_groups` | LSA 大小上限，防成员宣告过多组 |

`Config::validate()` 增加：`query_interval_secs >= 10`。

## 4. 目的地址分类（wire.rs）

新增：

```rust
pub enum Destination { Unicast, Broadcast, Multicast }

pub fn classify(dst: IpAddr, overlay: &IpNet) -> Destination;

/// IGMP、MLD、ICMPv6 NDP：不复制。
pub fn is_membership_control(info: &PacketInfo, packet: &[u8]) -> bool;
```

| 目的地址 | 判定 |
|---|---|
| 255.255.255.255 | 广播 |
| overlay CIDR 的广播地址（如 10.7.0.0/16 的 10.7.255.255） | 广播 |
| 224.0.0.0/4 | 组播 |
| ff00::/8 | 组播；其中 ff01::/16（接口本地）不复制，计数 |
| 其他 | 单播，走原路径 |

**ICMP 护栏：** `icmp_too_big` 和 `icmp_admin_prohibited` 的入口增加判断，目的地址是广播/组播时直接返回 `None`。所有调用方因此自动满足不变量 2，不需要逐处修改。

**MeshHeader：** `flags` 的 bit2 定义为 `FLAG_REPLICATED`（bit0 是 control，bit1 是 ECN）。旧节点只解码不校验 `flags`，兼容。

## 5. 订阅与限速状态（新模块 `multicast.rs`）

```rust
pub struct MulticastTable {
    local: RwLock<BTreeMap<IpAddr, Membership>>,                    // 从本机 TUN 侦听到的组
    remote: RwLock<HashMap<IpAddr, BTreeMap<NodeId, Instant>>>,     // 组 -> 已宣告的节点
    version: watch::Sender<u64>,                                    // local 变化时 +1
    local_limiter: TokenBucket,                                     // 出站复制限速
    peer_limiters: Mutex<HashMap<NodeId, TokenBucket>>,             // 每 peer 入站限速
}

pub enum Recipients { All, Some(SmallVec<[NodeId; 8]>) }

pub fn recipients(&self, group: Option<IpAddr>, peers: &PeerRegistry, cfg: &MulticastConfig)
    -> Recipients;
```

`recipients()` 的选择规则，按顺序：

1. 广播，或组属于“本链路所有节点”集合（224.0.0.1、224.0.0.2、ff02::1、ff02::2）→ `All`。这些组每台主机都隐式加入，不靠报告。
2. 未开 `snooping`，或该组没有任何已知远端订阅者 → `All`。
3. 否则 → 订阅者与已连接 peer 的交集。

`All` 和 `Some` 都按“直连路径优先、relay 路径排后、同路径按 NodeId 排序”排好，再按 `max_fanout` 截断。排序稳定是为了截断时总是同一批 peer。`relay_recipients = false` 时在排序后剔除 relay peer。

出站复制还会给 `resolve()` 传一个“是否允许发给这个 peer”的判定（ACL，见 §6）；被 ACL 拒绝的候选不占 `max_fanout` 的名额。

**性能：** `PeerRegistry::list()` 会克隆全部 `PeerState`，不能每个广播包调一次。给 `PeerRegistry` 增加带版本号的 `connected_snapshot() -> Arc<ConnectedSet>`，只在连接状态变化时重建，`recipients()` 复用它。

`AgentState` 增加 `pub multicast: Arc<MulticastTable>`。

## 6. 出站复制（dataplane.rs）

`route_outbound_priority` 目前返回 `Option<(NodeId, Bytes, i32, Option<usize>)>`，改为返回判定：

```rust
pub enum OutboundDecision {
    Unicast { next: NodeId, frame: Bytes, priority: i32, class: Option<usize> },
    Replicate { frame: Bytes, recipients: Recipients, priority: i32, class: Option<usize> },
}
```

新流程，在查 FIB 之前插入：

```text
PacketInfo::parse
  → 是 IGMP/MLD 且开了 snooping？→ 更新 local 表，返回 None（不复制）
  → 是控制协议（IGMP/MLD/NDP）？  → mcast_skipped_control++，返回 None
  → classify == Unicast？         → 走原路径，不变
  → 广播/组播：
      目标   recipients = multicast.recipients(group)
      ACL    逐个候选 peer：policy.check(Outbound 或 Forward, info, peer = 该 peer, zone = 该 peer 的 zone)
             被拒的 peer 从接收方里去掉；全部被拒 → 审计日志 + acl_denied++ → None
             部分被拒 → 审计日志（列出被拒 peer）+ acl_denied++，其余照常复制
      QoS    policy.apply_qos(模板, Outbound) 一次
             RateLimited → qos_rate_limited++ → None
      限速   local_limiter.allow(len) → 否则 mcast_local_limited++ → None
      封装   frame = MeshHeader(flags |= FLAG_REPLICATED) + 模板
      → Replicate
```

说明：

- **ACL 按接收方逐个判定。** 每个“将要收到这份拷贝的 peer”都以自己的 NodeId 和 zone 过一遍完整规则，所以 `peer = X`、`zone = Y` 这类规则对复制流量同样生效：`deny peer = X` 只去掉 X 那一份，其余 peer 照常收到；默认拒绝加一条 `allow peer = X` 则只有 X 收到。没有任何 peer 匹配的规则（按 `dst` 前缀等）自然对每个候选都成立，等价于整包拒绝。审计日志每个源包最多记一条，`peer` 字段列出被拒的 peer；`acl_denied` 按源包计一次。
- **QoS 只对模板做一次。** DSCP 标记和类令牌桶都按“源包”计一次，而不是按份数。各份拷贝共享同一个 `Bytes`。
- **`Forward` 方向**与单播一致：源地址属于 `dataplane.advertise` 的包按 `Forward` 处理（子网网关转发 LAN 广播的场景）。
- **先定接收方，再扣 QoS 和限速。** 没有任何合法接收方的包不消耗令牌。

`outbound_loop`：`Replicate` 跳过 `outbound_ptb`，只入队**一个** `EgressFrame`。

`EgressFrame.next: NodeId` 改为：

```rust
enum Next { One(NodeId), Many(SmallVec<[NodeId; 8]>) }
```

`egress_worker` 出队时展开：`Many` 逐个 `transport.send`，失败按现有逻辑计数（`datagram_too_large` 等）。这样队列里一个广播只占一个槽位，按包数的队列上限不会被广播瞬间撑爆，单播不受影响。按字节数的上限则按实际份数计（`frame 长度 × 接收方数`），因为一份复制帧上线路时是 N 个报文。`IrohTransport::send` 内部没有真正的 await，N 次发送不会让 worker 长时间让出。

## 7. 入站投递（dataplane.rs）

`decide_inbound_inner` 在反欺骗检查之后、`too_big_action` 之前插入：

```text
classify(info.dst) 是广播/组播：
  1. peer 限速   peer_limiters[from].allow(len) → 否则 Drop("mcast rate limited")
  2. direction = Inbound，policy.check(...)
        拒绝 → Drop("acl denied")     // 不发 ICMP，由 §4 的护栏保证
  3. policy.apply_qos(Inbound) → RateLimited 则 Drop
  4. Deliver
```

并且**显式跳过** `too_big_action`（组播不发 PTB）和 transit 分支。组播包即使 FIB 里碰巧有匹配前缀，也只能投递，不能转发。

第 1 步的 peer 限速属于增强阶段；MVP 阶段 `peer_rate_*` 不生效。

**防御性检查：** `flags` 带 `FLAG_REPLICATED` 但目的是单播的包，丢弃并计数。即使将来有代码路径出错，复制包也不会被当成单播中转。

反欺骗不用改：源地址仍须属于该 peer 的凭据，或持有 `transit` 能力，组播同样适用。

## 8. IGMP/MLD 侦听

### 8.1 解析（wire.rs）

```rust
pub enum MembershipChange { Join(IpAddr), Leave(IpAddr) }
pub fn membership_changes(packet: &[u8], info: &PacketInfo) -> Option<Vec<MembershipChange>>;
```

传输层偏移由 `wire.rs` 的 `upper_layer()` 给出：上层协议、它的起始偏移，以及分片偏移。**非首片分片不解析**：它的载荷是数据流的中间部分，不是 IGMP/MLD 头；把它当报告读会把任意字节当成组地址宣告出去。`is_membership_control()` 为真而偏移非零时返回空变更（照旧不复制）。

| 协议 | 识别 | Join | Leave |
|---|---|---|---|
| IGMPv2 | IPv4 proto 2，type 0x12 / 0x16 | 组地址字段 | type 0x17 |
| IGMPv3（Linux 默认） | type 0x22，逐条记录 | 记录类型 1/2/4/5；或 3 且源列表非空 | 记录类型 1 或 3 且**源列表为空** |
| MLDv1 | ICMPv6 type 131 | 组地址字段 | type 132 |
| MLDv2（Linux 默认） | type 143 | 记录语义同 IGMPv3 | 同上 |

所有解析严格做边界检查。任何截断或畸形都返回 `None`，然后按“不是控制协议”继续走复制：宁可多复制，不可误丢。

**不宣告的组：** 224.0.0.1、224.0.0.2、224.0.0.22、ff02::1、ff02::2、ff02::16，以及 solicited-node（ff02::1:ff00:0/104）。这些是每台主机都隐式加入的组，或纯控制组。

### 8.2 本机表

应用加入组播时，内核把 IGMP/MLD 报告写进 TUN，agent 在出站路径上截获并更新 `local` 表，同时 `version` 加一（触发 §9 的立即发布）。控制协议本身不复制。

### 8.3 老化与查询

- **IPv4**：`querier = true` 时，TUN 起来约 2 秒后注入一次 IGMP General Query，之后每 `query_interval_secs` 一次。源地址用本节点 overlay IP，目的 224.0.0.1，type 0x11，max response 1 秒。内核会回应现有的组关系，agent 借此刷新时间戳。超过 3 个周期没有报告的组移除。
- **启动时补一次查询是必要的。** agent 重启后 `local` 表是空的，而内核里的组关系还在。Linux 没有查询器时只在入组那一刻发几次报告，之后不再周期性报告。
- **IPv6 不做查询。** MLD 报文要求链路本地源地址，TUN 上没有链路本地地址。所以 IPv6 组关系只在加入/离开时更新，不老化。这是已知限制。

## 9. 订阅同步（LSA）

### 9.1 结构

`crates/stellaris-linkstate/src/lib.rs` 的 `Lsa` 增加：

```rust
#[serde(default, skip_serializing_if = "Vec::is_empty")]
pub mcast: Vec<IpAddr>,   // 排序、去重、最多 max_groups 个
```

签名已经覆盖整个 JSON（`lsa_auth::signing_payload`），新字段自动受签名保护，不能被篡改。

### 9.2 发送

- `local_lsa()` 有两份（`link_state.rs` 和 `control_client.rs`），都从 `multicast.local_groups()` 填充。
- 目前 LSA 每 5 秒（P2P）或 10 秒（到 controller）才发一次，应用入组后要等这么久别人才知道。改为订阅 `MulticastTable.version`，有变化立即发布：`link_state::Service` 的主循环加一个 select 分支；`control_client` 记录上次发送时的版本号，版本变了就不等 10 秒。

### 9.3 接收

- **P2P 洪泛**：在 `link_state::Service::publish()` 里，验签、`lsa_authorized`、序列号下限都通过之后调用 `multicast.apply_remote(origin, &lsa.mcast)`。这些校验已经存在，订阅信息不需要新的安全逻辑。`on_down`、过期、撤销时调用 `remove_remote(origin)`。
- **controller 模式**：LSA 整体存在 controller 状态的 `lsas: BTreeMap<NodeId, Lsa>` 里并经 Raft 复制，`mcast` 字段自动随之复制，controller 的存储不用改。要改的是快照视图：`MemberView` 增加 `mcast` 字段，从对应的 LSA 填充。`members` 本来就在快照签名范围内，该字段自动受保护。成员侧在 `apply_verified_snapshot` 的 `apply_members` 之后调用 `apply_remote`。

### 9.4 校验与兼容

- 收到的 `mcast` 只保留合法组播地址，超过 `max_groups` 的截断，其余忽略。
- `skip_serializing_if` 让没有订阅的节点产生的 LSA 与旧格式逐字节相同，旧节点可以验签。有订阅的节点发出的 LSA 会被旧节点拒收（旧节点重新序列化时丢掉未知字段，验签不匹配）。controller 模式更重：`MemberView.mcast` 在快照和 manifest 的签名范围内，只要有一个成员带订阅，所有旧版本成员都会拒绝整个快照。
- **所以 `snooping` 默认关闭。** 关闭时 `apply_local` 不记录任何本机组，LSA 和快照永远不会带 `mcast`，新旧版本可以混跑（新节点照常泛洪复制）。只有确认整网都升级到支持 `mcast` 的版本之后才打开 `snooping`；打开时 agent 会在启动日志里给出一条 WARN。
- 没开 `routing.link_state` 也没有 controller 的部署，订阅信息传不出去，自动退回“未知组泛洪”，也就是 MVP 行为。

## 10. 限速与风暴抑制

三层，各管一件事：

| 层 | 管什么 | 实现 |
|---|---|---|
| QoS 类 | 源速率、优先级、DSCP | 不用改。`QosClass` 按 `dst = "224.0.0.0/4"` 匹配即可，每个源包计一次 |
| `local_rate_*` | 本机应用泛洪广播时的放大倍数 | 出站复制路径上的一个令牌桶，按源包计数 |
| `peer_rate_*` | 某个远端成员大量发复制流量 | 每 `from` 一个令牌桶，入站路径 |

令牌桶复用 `policy.rs` 的 `Bucket`（改成 `pub(crate)`）。peer 桶惰性创建，顺带清理空闲 peer 的桶。

QoS 类的示例：

```toml
[qos]
enabled = true
[[qos.classes]]
name = "mcast"
dst = "224.0.0.0/4"
priority = -5
rate_pps = 200
burst = 400
```

## 11. 可观测性

`stats.rs` 新增计数：

| 计数 | 含义 |
|---|---|
| `mcast_replicated` / `mcast_copies` / `mcast_bytes` | 复制的源包数、发出的总份数、总字节 |
| `mcast_delivered` | 入站复制并投递到 TUN 的包数 |
| `mcast_local_limited` / `mcast_peer_limited` | 被本地限速、peer 限速丢弃的包数 |
| `mcast_fanout_capped` | 因 `max_fanout` 被截断的帧数 |
| `mcast_skipped_control` | 未复制的 IGMP/MLD/NDP 包数 |
| `mcast_no_recipients` | 没有任何已连接 peer 可发的帧数 |

- `/v1/status` 增加 `multicast` 段：配置、本机组列表、远端订阅（组到节点列表）、上面的计数。
- `/metrics` 增加 `stellaris_mcast_*`。
- CLI 加 `stellaris mcast list`，Web UI 加一张小表。这两项可选。

## 12. 时序示例

节点 A 上的应用加入 239.1.1.1：

```text
A 的应用 join → A 内核发 IGMP 报告 → A 的 TUN → A agent 更新 local 表
  → version+1 → A 立即发布 LSA（带 mcast）→ B、C 验签后更新 remote 表
A 的应用发往 239.1.1.1 → A agent：ACL / QoS / 本地限速 → recipients = [C]
  → C agent：peer 限速 / ACL / QoS → C 的 TUN → C 内核投给已加入的 socket
```

## 13. 改造清单

| 模块 / 文件 | 改动 | 阶段 |
|---|---|---|
| `crates/stellaris-types/src/config.rs` | `MulticastConfig`、`Config.multicast`、`validate()` | MVP |
| `crates/stellaris-agent/src/multicast.rs`（新） | `MulticastTable`、`Recipients`、令牌桶 | MVP（全量）/ 增强 |
| `crates/stellaris-agent/src/wire.rs` | `Destination`、`classify`、`is_membership_control`、ICMP 护栏 | MVP |
| `crates/stellaris-agent/src/wire.rs` | `membership_changes`、`igmp_general_query` | 增强 |
| `crates/stellaris-agent/src/peers.rs` | `connected_snapshot()` 带版本号 | MVP |
| `crates/stellaris-agent/src/dataplane.rs` | `OutboundDecision`、`EgressFrame.next`、`egress_worker` 展开、`outbound_loop`、`decide_inbound_inner`、`FLAG_REPLICATED` | MVP |
| `crates/stellaris-agent/src/dataplane.rs` | 查询器定时注入 | 增强 |
| `crates/stellaris-agent/src/lib.rs` | `AgentState.multicast` | MVP |
| `crates/stellaris-agent/src/stats.rs`、`api.rs` | 计数、`/v1/status`、`/metrics` | MVP / 增强 |
| `crates/stellaris-agent/src/policy.rs` | `Bucket` 改为 `pub(crate)` | 增强 |
| `crates/stellaris-linkstate/src/lib.rs` | `Lsa.mcast` | 增强 |
| `crates/stellaris-agent/src/link_state.rs` | `local_lsa` 填充、`publish` / `on_down` 更新订阅表、`version` 触发发布 | 增强 |
| `crates/stellaris-agent/src/control_client.rs` | `local_lsa` 填充、版本变化立即上报、`apply_members` 更新订阅表 | 增强 |
| `crates/stellaris-agent/src/controller.rs`、`controller_model.rs` | `MemberView.mcast` 并从 LSA 填充 | 增强 |
| `crates/stellaris-cli`、`static/index.html` | `mcast list`、组播表（可选） | 增强 |
| `scripts/test-netns-multicast.sh`（新） | 集成测试 | MVP / 增强 |

## 14. 测试

### 14.1 单元测试

沿用 `dataplane.rs` 现有测试的写法。`decide_inbound` 已经是不依赖 TUN 的纯函数。

- **wire**：`classify` 的完整判定表；IGMPv2/v3、MLDv1/v2 的 Join 和 Leave 解析；截断输入返回 `None`；`icmp_*` 对组播目的返回 `None`；注入的 IGMP 查询校验和正确。
- **出站**：子网广播和 255.255.255.255 复制给所有已连接 peer 且排除自己；未连接的 peer 不在列表里；组播在无订阅者时泛洪、有订阅者时只给订阅者；`max_fanout` 截断且直连优先；ACL 拒绝 `224.0.0.0/4` 后不复制；QoS 的 DSCP 在每一份上都生效、限速后不复制；IGMP 报告更新 `local` 表且不被复制；IPv6 组播复制、solicited-node 的 NS 不复制。
- **入站**：广播直接 `Deliver`；ACL 拒绝时是 `Drop` 且不发 ICMP；超大的组播包不产生 PTB；组播永远不进 transit。
- **multicast**：peer 限速在 burst 之后开始丢；`recipients()` 的三条规则。
- **LSA**：`local_lsa` 带上排序去重后的组；`lsa_auth` 的篡改测试覆盖 `mcast` 字段；空订阅的 LSA 与旧格式签名一致。
- **controller_model**：`ApplyLsa` 后快照的 `MemberView.mcast` 正确。
- **config**：`[multicast]` 的默认值和校验。

### 14.2 集成测试

新增 `scripts/test-netns-multicast.sh`，照 `scripts/test-linux-netns-3node.sh` 的骨架（三个 netns，veth 互联，static 模式，`routing.link_state = true`）。收发用 `socat` 或 python 的 UDP socket。

| 用例 | 期望 |
|---|---|
| a 发 255.255.255.255:9999 | b、c 各收到 1 份 |
| a 执行 `ping6 ff02::1` | 收到 b、c 各一个应答 |
| b 加入 239.130.0.5，等 LSA 同步后 a 往该组发 | b 的 `mcast_delivered` 增长，c 的不增长 |
| 同上，`snooping = false` | b、c 都增长 |
| a 上 ACL 拒绝 `224.0.0.0/4` 出站 | b 收不到，`acl_denied` 增长，a 上抓不到 ICMP |
| a 的 `local_rate_pps = 50`，发 200 pps 持续 2 秒 | b 收到的份数接近 100 加 burst |
| b 大量发送 | a 的 `mcast_peer_limited` 增长 |
| 停掉 c 后 a 发广播 | 不出现报错风暴，`mcast_no_recipients` 或发送失败计数符合预期 |
| 重启 b 的 agent | 查询器注入后 b 的 `local` 表恢复 |
| 单播 ping | 仍然正常（回归） |

## 15. 实施顺序与工作量

| 阶段 | 内容 | 人日 |
|---|---|---|
| MVP | §4 分类和 ICMP 护栏，§6 出站（含本地限速），§7 入站，`EgressFrame` 展开，§3 配置，计数，对应单测，脚本用例 1、2、5、6、8、10 | 2–3 |
| 增强 | §8 侦听和查询，§9 LSA 同步和 `MemberView`，§10 peer 限速，`/v1/status`，剩余单测和脚本用例 | 再加 3–4 |

先把 MVP 做完并跑通 netns 脚本，再加订阅表。增强只改 `recipients()` 的返回值，其余路径不动。

## 16. 待决策

1. **默认开还是关。** 默认开并带保守限速，升级后的存量部署会开始复制广播；安全敏感场景可以先关。
2. **默认限速值。** 500 pps / 4 Mbps 对 mDNS 和游戏发现足够，组播视频流会被限，需要用 QoS 类或配置放开。
3. **NDP 是否一律不复制。** 当前的判断是不复制：在 TUN 上 NA 回到 `fe80::` 不可达，复制过去也没用。如果以后要做 `fe80::` 端到端，可以给每个成员分配一个由 NodeId 派生的 `fe80::/128` 并写进凭据和 FIB，届时再打开。

## 17. 已知限制

- **只有直连 peer 能收到。** 中转节点后面的成员收不到复制。iroh 目前是全互联，所以影响小。
- **应用不一定从 overlay 网卡发广播/组播。** 没绑定网卡的 socket 发 255.255.255.255 走默认路由网卡，发组播走组播路由，默认都不经过 TUN。mDNS 这类按网卡开 socket 的程序没问题；只发一次广播的游戏进不了 overlay。缓解办法是把 overlay 设成默认路由（`dataplane.allow_default_route` 加 exit node）。
- **IPv6 组关系不老化**，见 §8.3。
- **IPv6 组播要求 TUN MTU ≥ 1280。** Linux 在 MTU < 1280 时会移除接口的 IPv6 状态；
  本实现的 TUN 初始 MTU 可能是 1200（未知 underlay path MTU），因此 IPv4 overlay 上
  的 IPv6 组播要等 path-MTU 提升到 1280 后才可用。underlay 实际只有 1200 字节时 IPv6
  组播不可用，仅 IPv4 广播/组播工作。见 §19.2。
- **`ping6 ff02::1` 收不到单播应答。** 应答目的地址是发送方的 `fe80::`，overlay 没有
  NDP/链路本地单播路由；mDNS 这类“用组播回复”的协议不受影响。测试已改用 UDP
  `ff02::fb`。见 §19.2。
- **relay 路径上的复制会消耗 relay 带宽。** `relay_recipients = false` 可以关掉，代价是那些成员收不到广播。
- **开启 `snooping` 后不能混版本**，见 §9.4。默认关闭，未开启时与旧版本兼容；`enabled` 本身可以混版本（旧节点照旧丢弃广播/组播）。
- **子网网关后面的主机进不来广播。** 内核不转发 255.255.255.255，所以 LAN 主机发的有限广播不会被网关送进 TUN，也就不会复制到 overlay；只有网关本机发出的广播会。LAN 游戏发现要经过网关时，这个场景不成立，需要每台主机自己跑 agent。定向广播（`bc_forwarding`）不在此列。

## 18. 结论

**MVP 只动 `wire.rs` 和 `dataplane.rs` 的两个决策函数加一个队列类型，不需要改 wire 格式，也不需要 L2。**
增强部分（侦听、LSA 同步、peer 限速）只替换“复制给谁”这一步的答案，其余路径不动。建议先落地 MVP 并用 netns 脚本验证，再决定增强的优先级。

## 19. 实施评审与验证（2026-12-01）

### 19.1 可行性结论

**可行，已按本设计的 MVP + 增强完整落地。** 数据面仍是 L3 TUN，不加 L2、不改
MeshHeader 长度。先在 `10.0.10.42`（Linux 5.15 x86_64）用独立 netns/TUN 探针确认了
设计依赖的内核行为：

- TUN 设备带 `POINTOPOINT,MULTICAST,NOARP`；应用发往 `255.255.255.255` 和 overlay
  定向广播的 UDP 包可以被 agent 从 TUN 读出；
- 写回 TUN 的广播包会被内核投递给绑定了 `0.0.0.0` 的 UDP socket；
- 应用 join IPv4 组播时内核发出 IGMPv3 报告（到 `224.0.0.22`，带 Router Alert IP
  option）；IPv6 join 发出 MLDv2 报告（到 `ff02::16`，带 Hop-by-Hop Router Alert）；
- 写回 TUN 的 IPv4/IPv6 组播包会被已 join 的 socket 收到，DSCP 标记和 TTL 不变；
- IPv6 链路本地组播的源地址天然是 TUN 的 `fe80::`，不是 overlay 地址。

### 19.2 实施中发现、必须修正的设计点

1. **IPv6 组播依赖 TUN MTU ≥ 1280。** Linux 在接口 MTU < 1280 时会移除该接口的
   IPv6 状态（`/proc/sys/net/ipv6/conf/<dev>` 消失），`ip -6 addr add` 返回
   `EINVAL`。本实现初始 TUN MTU 可能是 1200（underlay path MTU 未知），所以增加了
   `spawn_multicast_link`：等 MTU 提升到 1280 后安装稳定 link-local；MTU 回落时记录
   并等待恢复。underlay 实际只有 1200 字节的部署没有 IPv6 组播，只有 IPv4。
2. **IPv6 `fe80::` 源地址必须纳入 anti-spoof。** 设计 §7 原写“反欺骗不用改”，但
   `ff02::/16` 的源是发送方 TUN 随机生成的 link-local，不在凭据里；按原逻辑会被
   `spoofed source` 丢弃。实现改为：每个节点安装由 `SHA-256(NodeId)` 派生的稳定
   `fe80::`，入站复制组播的 link-local 源必须等于该 peer 的派生地址。这样既恢复
   mDNS，又把源地址绑定到已认证 NodeId。
3. **IGMP General Query 的源必须是 `0.0.0.0`。** 探针显示内核会忽略“源地址等于本接口
   地址”的查询，设计里的“源用本节点 overlay IP”无法触发内核重报。改为标准
   `0.0.0.0 → 224.0.0.1` 后内核会回应所有现有组。
4. **`ping6 ff02::1` 用例不成立。** 内核会把应答单播回发送方的 `fe80::`，而 overlay
   没有 link-local 单播路由/NDP，应答到不了。mDNS 这类用组播回复的协议正常。集成测试
   改用 UDP `ff02::fb`（见 §19.4），并在 §17 记录限制。
5. **IPv6 扩展头的上层协议解析 bug。** 原 `PacketInfo::parse_v6` 在只有 Hop-by-Hop /
   Destination Options 时把 `protocol` 报成 0/43/60，导致 MLDv2 报告既不被识别为控制
   协议、也不被侦听，反而被当成组播数据复制。已修正为取扩展头链的最终 next-header；
   这同时修正了带扩展头报文的 ACL 五元组匹配。
6. **分片重组会丢 `FLAG_REPLICATED`。** 重组后的 frame 重新构造 MeshHeader 时必须保留
   标志，否则大广播分片重组后会被当成单播/中转。已保留。
7. **`max_fanout` 截断顺序**依赖 `PeerRegistry` 的稳定排序；新增
   `connected_snapshot()`（直连优先、relay 在后、同路径按 NodeId）并只在连接/路径/MTU
   变化时重建，避免每个广播包克隆 `PeerRegistry::list()`。
8. `ff01::/16` 不复制；`ff02::1/2/16`、solicited-node、`224.0.0.1/2/22` 作为隐式组
   不侦听、不宣告，但按“所有节点”处理。

### 19.3 实际实现

- `MulticastConfig` 默认 `enabled=true`、`snooping=false`（见 §19.7）、`querier=true`、
  `max_fanout=0`、`relay_recipients=true`、500 pps/4 Mbps（本机与每 peer）、
  查询间隔 125s、`max_groups=64`；`query_interval_secs >= 10`、`max_groups > 0`。
- 出站：`classify()` → `recipients()` 候选逐个过 ACL（peer/zone 生效）→ QoS（整个源包
  标记/计数一次）→ 本机令牌桶 → 单个 `EgressFrame{Next::Many}`；队列按源包占一个槽位，
  出队时展开为 N 次发送。ICMP PTB/admin prohibited 对广播/组播直接返回 `None`。
- 入站：反欺骗 → 复制包单播目的丢弃 → 每 peer 限速 → ACL(Inbound) → QoS(Inbound) →
  投递 TUN；不 `too_big`、不 decrement TTL、不 MSS clamp、不进 transit。
- 侦听：IGMPv2/v1、IGMPv3、MLDv1、MLDv2 记录解析（严格边界检查）；本机表带时间戳，
  IPv4 在 3×查询间隔后老化，IPv6 不老化；订阅变化立即 bump `watch` 版本。
- 订阅同步：`Lsa.mcast`（空数组不序列化）、P2P `link_state` 立即发布并在 `publish`
  应用远端订阅，controller 模式 `MemberView.mcast` + `apply_members` 全量对账；
  `on_down`/LSA 过期/撤销时清理。
- IPv6：MTU 达标后安装 `fe80::<SHA-256(NodeId)[..8]>` 稳定 link-local；查询器只对
  IPv4 注入；`PacketInfo` 扩展头协议修复。
- 可观测性：`/v1/status.multicast`（配置、本机组、远端组→节点）、`/metrics` 的
  `stellaris_mcast_*`、`stellaris mcast list`；新增 12 个计数器。
- 未做 Web UI 小表（设计 §11 标注为可选）；`policy::Bucket` 没有复用，而是在
  `multicast.rs` 内实现独立 `Limiter`，避免改动 QoS 的每方向桶语义。

### 19.4 验证结果

本机（macOS arm64）：

- `cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`
  通过；
- `cargo test --workspace`：**284 macOS / 285 Linux passed, 0 failed, 2 ignored**（含新增 wire/dataplane/
  multicast/peers/LSA/controller/config/API 测试）。

Linux 测试机 `10.0.10.42`（Ubuntu 5.15，root/netns/TUN）：

- 新增 `scripts/test-netns-multicast.sh` 全绿：IPv4 有限广播/定向广播到 b、c；b 加入
  `239.130.0.5` 后 a 只发给 b（c 的 `mcast_delivered` 不增长，且 a 的 LSA 在 3s 内
  学到订阅，证明“变化立即发布”）；未知组回退泛洪；IPv6 `ff02::fb` 只到 b；本机
  `local_rate_pps=50` 时 200 个广播只送达约 50 个；b 发 200 个广播触发 a 的
  `mcast_peer_limited`；ACL 拒绝 `224.0.0.0/4` 后 b 收不到且 `acl_denied` 增长；
  最后单播 ping 回归；
- 回归：`test-linux-netns-tun.sh`、`test-netns-acl-reject.sh`、
  `test-netns-qos-runtime.sh`、`test-netns-reassembly.sh`、
  `test-netns-ipv6-mtu1280.sh`、`test-linux-netns-ipv6.sh` 全部通过；
- 独立内核探针确认 IGMPv3/MLDv2 报告格式、`0.0.0.0` 查询触发重报、TUN 广播/组播投递。

真实多地域云主机（2026-12-02，临时机，结果详见 [TEST-RESULTS.md](TEST-RESULTS.md) §12）：

- 深圳 VPC 4 节点 `scripts/test-real-multicast.sh` 全绿，含 2000B 分片广播、H4
  TUN MTU=1200（无 IPv6）与其余 1280 的异构路径、`max_fanout=2`、`snooping=false`；
- 深圳 ↔ 乌兰察布公网直连：54 ms RTT、MTU 1414，跨地域广播/组播/IPv6 组播通过；
- 强制 iroh relay（阻断直连端口）：`relay_recipients=false` 时广播 0 份且
  `mcast_no_recipients` 增长；改为 `true` 后经 relay 收到 1 份（RTT 478ms、MTU 1162）；
- 3 节点 IPv6 overlay（fd00:251::/64、TUN 1398）通过；
- 跨地域 IPv6 overlay（fd00:165::/64）+ IPv6 `ff02::fb` 组播通过；
- 单 controller + 2 member 的 controller 模式：广播、组播、`/v1/snapshot` 的
  `MemberView.mcast` 均同步；接收 socket 退出后 snapshot 清空是正确的 IGMP leave 行为；
- IGMP querier 刷新：join 后 38s（超过 30s 老化期）本机表仍在，关闭 socket 后
  leave 立即清除，证明 `0.0.0.0` 查询确实让内核重报了组关系。

### 19.5 剩余限制

- 只有直连 peer 能收到复制；中转节点不二次复制。
- IPv4 overlay + underlay MTU < 1296 时无 IPv6 组播（见 19.2.1）。
- `ping6 ff02::1` 无应答（见 19.2.4）；mDNS 类组播回复正常。
- 含非空 `mcast` 的 LSA/manifest 需要整网升级；空订阅与旧格式兼容，`snooping` 因此默认关闭（§19.7）。
- 应用不把广播/组播路由到 TUN 时仍然收不到（设计 §17 已记录）。
- macOS 数据面不支持 IP 组播；相关功能仅 Linux。
- IPv6 组关系不老化；agent 重启会重建 TUN，应用需要重新 join。

### 19.6 结论

原设计的复制模型（只在本机 TUN 入站复制、从 mesh 收到的只投递、无生成树）成立，
代码路径与设计基本一一对应；需要修正的是 IPv6 链路本地/MTU、IGMP 查询源和扩展头
解析这几个“设计假设与 Linux 实际行为不一致”的点。修正后 MVP 与增强功能均已在真实
Linux 内核上验证。

### 19.7 合并前 review 修复（2026-12-02）

| # | 问题 | 修复 |
|---|---|---|
| 1 | `clamp_tcp_mss` 跟随扩展头时会穿过 Fragment 头，把 IPv6 **非首片分片**的载荷当 TCP 头解析；载荷碰巧像带 MSS 选项的 TCP 头时改写 4 个字节（MSS + 校验和）。IPv4 分支一直有同样的隐患 | `wire.rs` 的头链遍历收敛为 `upper_layer()`，同时给出分片偏移；`clamp_tcp_mss` 对非首片直接返回 `false`（v4/v6）。`membership_changes()` 对非首片不再解析，避免把载荷中间的字节当成组地址宣告 |
| 2 | `snooping` 默认开启，而带 `mcast` 的 LSA/快照在旧版本节点上验签失败：P2P 下旧节点丢弃该节点的 LSA，controller 模式下所有旧成员拒绝整个快照 | `snooping` 默认改为 `false`；`apply_local()` 在关闭时不记录任何组，保证 LSA 与旧格式逐字节一致。开启时启动日志给 WARN。测试脚本本来就显式配置了 `snooping`，不受默认值影响 |
| 3 | `PeerRegistry` 各修改函数先释放 `inner` 写锁再刷新 `connected` 缓存，两次重叠的刷新可以让旧视图覆盖新视图，刚连上的 peer 因此收不到任何复制流量 | `refresh_connected(&guard)` 在持有 `inner` 写锁期间完成快照安装（锁序 inner → connected） |
| 4 | 出站复制的 ACL 以 `peer = None` 判定，`peer`/`zone` 规则对复制流量不生效 | `Recipients::resolve()` 接受逐候选的判定；每个候选 peer 以自己的 NodeId 和 zone 过完整规则，被拒的不占 `max_fanout` 名额。`ConnectedPeer` 增加 `zone` |
| 5 | `Limiter::allow` 包数桶先扣减、字节桶后拒绝，包数被多计 | 两个桶先判定后一起扣减 |
| 6 | `peer_allow` 的 `Instant - Duration` 在运行时长不足 300s 时可能 panic | 改为 `checked_sub` |
| 7 | 队列字节上限按一份计复制帧，fanout 大时被低估 | `EgressFrame::wire_bytes()` = 帧长 × 接收方数 |
| 8 | `max_fanout` 的截断语义不明确 | 行为不变（固定顺序、同一批被略过），配置注释和 §3 写清 |
| 9 | 子网网关后的 LAN 广播不在 §17 | 已补充 |

验证（Windows，本机）：`cargo fmt --check` 通过；`cargo clippy -D warnings` 只剩既有的 `gateway.rs` 未使用导入。
`cargo test --workspace` 从 116 通过 / 98 失败变为 159 通过 / 69 失败，新增和修改的单元测试全部通过；剩余 69 个失败都是
既有的 Windows 测试可移植性问题（TOML 路径反斜杠 67、`/proc` 路径 1、Raft WAL 截断 1），与本次修改无关。
本次顺手把改动涉及的测试助手（dataplane `state()`、`control_client::agent()`、`peers` 和 `link_state` 的用例）
改成用正斜杠写 `state_dir`，所以这些模块的测试现在在 Windows 上也能跑。netns 与真实多主机脚本未在本次修复后
重跑，需要 Linux 环境确认。
