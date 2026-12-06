# 控制面扩展性设计：LSA 洪泛、快照体积与条件拉取

> 状态：**设计稿，未实施**。压测与验收按 [STRESS-TEST-PLAN.md](STRESS-TEST-PLAN.md) 执行；2026-12-02 评审修订见 §13；**1000+ 区域 controller/客户端路由/部分网格方案见 §14**。
> 关联：[ARCHITECTURE.md](ARCHITECTURE.md)、[PROTOCOL.md](PROTOCOL.md)、[ADVANCED-ROUTING.md](ADVANCED-ROUTING.md)、[OPENRAFT-HA.md](OPENRAFT-HA.md)、[MULTICAST.md](MULTICAST.md)

## 0. 结论

- P2P 链路状态和 controller 两种模式，稳态控制面开销都按 **N³** 增长，与数据面无关。前者是"LSA 每 5 秒带新序号重发，每份在每条链路上各传一次，LSA 自带全部邻居"；后者是"每个成员每 2 秒拉一份 O(N²) 的完整快照"。按代码推算，100 节点时每个节点约 0.35 核、160 Mbps，200 节点约 2 核、1.3 Gbps。
- 本设计做三件事：
  1. LSA 只在内容变化时触发重算和转发（洪泛），内容不变时只由 origin 向直连邻居续约；转发按 origin 的邻居做水平分离。
  2. 快照去掉全量邻居。
  3. 成员按 generation 条件拉快照。
- 稳态开销降到 O(N²)，且系数很小。拓扑变化时仍有一次 O(N³) 字节的突发，但只发生一次，不再每 5 秒重复。
- 预期把可支撑规模从约 100 提到数百，具体数字待压测确认。
- **全部改动可以混版本运行**：`Lsa` 帧和 v1 快照逐字节不变，旧节点的行为和验签都不受影响；新帧只在双方声明支持时发送。这是 [MULTICAST.md](MULTICAST.md) §19.7 第 2 条的教训。

## 1. 现状与瓶颈

以下均为代码事实。表里的数字是推算：LSA 约 100N 字节，快照里每个成员的 `links` 约 67N 字节。实测方法见压测方案。

### 1.1 P2P 链路状态模式（`link_state.rs`、`stellaris-linkstate`）

| 行为 | 位置 | 后果 |
|---|---|---|
| 每 5 秒重发 LSA，序号每次递增 | `publish_local()`：`seq.fetch_add(1)` | 内容不变也是"新"LSA |
| 接收方只按序号判断新旧 | `LinkStateDb::apply()`：`existing.seq < lsa.seq` | 每份重发都写库、重算、再洪泛 |
| 每个节点把每份新 LSA 发给全部邻居 | `publish()` → `tx.send()`；`peer_task` 订阅 `tx` | 一份 LSA 在每条有向链路上各传一次，共 N(N-1) 次，没有水平分离 |
| 先验签再查序号 | `publish()` | 重复拷贝也各验一次 Ed25519 |
| LSA 带全部邻居 | `local_lsa()` → `links` | 单份约 100N 字节 |
| 每份新 LSA 触发一次 SPF 和 FIB 重建 | `recompute()` | 每节点每秒 N/5 次 |
| 新连接推送全量 LSDB | `peer_task()` → `service.snapshot()` | 每条新连接 O(N²) 字节；广播通道 `Lagged` 时重来一遍 |
| 链路 metric 是 `rtt_ms / 10` | `link_metric()` | RTT 在 10ms 边界抖动就让内容反复变化 |

每节点稳态：每秒收到 N(N-1)/5 份，收、发各约 20·N²(N-1) 字节/秒。

| N | 每节点收包/秒 | 每节点接收带宽 | 每节点 CPU（估） |
|---|---|---|---|
| 50 | 490 | 20 Mbps | 0.1 核 |
| 100 | 1,980 | 160 Mbps | 0.35 核 |
| 150 | 4,470 | 540 Mbps | 1 核 |
| 200 | 7,960 | 1.3 Gbps | 2.3 核 |
| 400 | 31,920 | 10 Gbps | 15 核 |

### 1.2 controller 模式（`controller.rs`、`control_client.rs`、`controller_model.rs`）

| 行为 | 位置 | 后果 |
|---|---|---|
| 成员每 2 秒无条件拉快照 | `run_http()` 末尾 `sleep(2s)` | 每次都是完整下载 |
| 快照里每个成员带全部邻居 | `members_from_model()` → `links` | 快照约 67N² 字节 |
| 每个请求整体克隆模型、重建视图、两次签名 | `snapshot_current()` → `store.model()`、`snapshot_from_model()` | controller CPU 随 N³ 增长 |
| 每个快照读先做 ReadIndex | `snapshot()` → `linearize()` | 每秒 N/2 次 |
| LSA 序号递增即视为变化并递增 generation | `ControllerModel::apply()` 的 `ApplyLsa` 分支 | 快照永远在变，条件拉取无从谈起 |
| 每次 LSA 上报都是一条 Raft 日志 | `client_write(ApplyLsa)` | 每秒 N/10 条 |
| 每次应用快照后 ACK，ACK 也是 Raft 命令 | `record_ack_current()` | 每秒 N/2 条 |
| manifest 每 10 秒拉一次，同样带 `links` | `run_http()` → `/v1/manifest` | 再加约 10% |

| N | 快照大小 | controller 出口带宽 | Raft 写入 |
|---|---|---|---|
| 50 | 190 KB | 39 Mbps | 30 条/秒 |
| 100 | 720 KB | 290 Mbps | 60 条/秒 |
| 150 | 1.6 MB | 950 Mbps | 90 条/秒 |
| 200 | 2.8 MB | 2.2 Gbps | 120 条/秒 |

`MemberView.links` 在代码里**只有生产方，没有消费方**：`control_client.rs` 的 `apply_members()` 和 `discover_members()` 用的是 `node_id`、`overlay_ip`、`addrs`、`prefixes`、`capabilities`、`mcast`，没有任何地方读 `links`。

## 2. 目标与非目标

目标：

1. 稳态控制面开销与"拓扑有没有变化"解耦：内容不变就不重算、不转发、不递增 generation。
2. 一份 LSA 的传播次数从 N(N-1) 降到"只在必要时转发"。
3. 快照体积从 O(N²) 降到 O(N)。
4. 成员只在 generation 变化时下载快照。
5. 可混版本运行，不破坏旧节点的验签。

非目标：

- 不改 `Lsa` 的结构（仍然带全部邻居）和 SPF 算法；
- 不做分层或区域化路由，不做 iroh 数据面的改动；
  （仅适用于 §13 的 200–500 阶段；1000+ 必须放宽，见 §14）
- 不改变快照线性化读的默认语义（条件请求的读策略见 §5.5）。

## 3. 改造一：LSA 只在内容变化时洪泛，并按 origin 的邻居做水平分离

这里的"洪泛"指两件事：接收方重算路由，以及中间节点向自己的邻居再转发。N³ 来自后者乘以"每 5 秒一次"。本改造让这两件事只在内容变化时发生；内容不变时只剩 origin 到每个直连邻居的一份续约。

### 3.1 发送方：内容变化才洪泛，否则续约

发布时构造 LSA 主体（除 `seq` 外的全部字段），与上次发布的主体比较。比较是规范化的：`links`、`prefixes`、`addrs`、`mcast` 排序后逐字段相等，避免顺序抖动造成假变化。`local_lsa()` 构造 `links` 时也按 NodeId 排序，让相同内容产生相同字节。

- **内容不同**：`seq` 加一、签名、保存、发布。接收方会重算路由，并按 §3.4 转发。
- **内容相同**：这是续约。**`seq` 同样加一并重新签名**，发布后接收方只刷新时间戳，不重算，也不向 origin 的邻居转发。

节奏：每 5 秒检查一次内容，有变化立即发布；没有变化每 `lsa_refresh_secs`（默认 10 秒）续约一次。连接 up/down 和组播订阅变化仍然立即触发检查。LSA 老化时间 30 秒不变，留 3 次续约的机会。

**续约为什么仍然递增序号。** 接收方的序号 floor 在条目老化后仍然保留，用来防止回放。如果续约不递增序号，一个与 origin 断开超过 30 秒的节点会老化掉这条 LSA，重新连上后收到的续约序号等于 floor，被当成回放丢弃，路由再也回不来，除非 origin 的内容恰好变化。递增序号之后，续约天然满足防回放，还带来两个好处：

- 旧版本的接收方也只认更大的序号。递增序号的续约对它们同样有效，所以**不需要任何"全网是否升级完"的判断**。
- 重新签名一次约 50 微秒，可以忽略。

续约不需要新的帧类型：它就是一份普通的、序号更大的 `Lsa` 帧。它的流量是 origin 到每个直连邻居每 10 秒一份（约 100N 字节），这是让 LSA 不过期所需的最小流量。

### 3.2 metric 抖动抑制

`link_metric()` 的 `rtt_ms / 10` 在 10ms 边界上抖动时，LSA 内容会反复变化，3.1 的"内容不变"就失效了。

规则：新算出的 metric 与已通告的值相差不足 2 且不足 25% 时保持不变；同一条链路因 metric 变化而发布，两次之间至少间隔 `metric_hold_secs`（默认 30 秒）。连接断开和新建不受此限制。

### 3.3 接收方：先查序号，再验签，按内容分流

`publish()` 调整为下面的顺序：

1. 先查 `seq_floor`，这一步不验签：
   - `seq <= floor`：旧回放或重复拷贝，丢弃。它本来就会被拒绝。
   - `seq > floor`：继续。
2. 验签、授权（与现状相同）。
3. 与库中旧 LSA 比较内容，忽略 `seq`：
   - **内容相同**：续约，或者旧版本 origin 的周期性重发。只更新 `seq`、签名和 `seen`。不重算路由；按 §3.4 决定是否转发，全互联下转发次数为零。
   - **内容不同**：写库，更新 `seq_floor`、签名、`seen`，标记重算（§3.6），按 §3.4 转发。

`LinkStateDb::apply()` 现在只返回"序号是否变大"，需要改成三态：`Stale`、`Refreshed`（序号变大、内容相同）、`Changed`。条目的 `seen` 在 `Refreshed` 和 `Changed` 时都刷新。

第 1 步省掉的是重复拷贝的验签。全互联下现状每个节点对每份 LSA 验 N-1 次，改后验一次。

### 3.4 转发规则：按 origin 的邻居做水平分离

现状是每个节点把每份新 LSA 再发给全部邻居，全互联下每个节点收到 N-1 份重复拷贝。经典水平分离（不回发给来源）在全互联里只能省掉发回 origin 的那一份，作用有限。这里用的是更强的规则，依据是 LSA 自带的、已签名的邻居列表。

节点 B 从 A 收到 origin O 的 LSA（变化或续约都一样），只转发给同时满足以下条件的邻居 C：

1. C 不是 A，也不是 O；
2. C 与 O **不是双向邻接**：C 不在 O 的 `links` 里，或者 O 不在 C 的 `links` 里。双向邻接时 O 会直接发给 C，B 不必代劳。

转发出去的仍是普通的 `Lsa` 帧，对任何版本的对端都有效，所以这条规则与对端版本无关。混版本网络里旧节点的 LSA 也能经新节点到达它够不着的节点。

O 自己总是把 LSA 发给全部邻居，与现状一致。

- **全互联**：O 的每个邻居都与 O 双向邻接，转发次数为零。一份 LSA 的传播从 N(N-1) 次降到 N-1 次。
- **部分互联**：只有 O 的非邻居才从中间节点收到。这样的节点仍会从它的每个邻居各收到一份，冗余没有完全消除，但只发生在真正需要转发的节点上。
- **新加入的节点**：还没有 LSA，不满足双向邻接，所有邻居都会转发给它。
- **续约**：同样按规则转发，所以部分互联下 O 的非邻居也能持续续命。
- **双向检查的原因**：只有一方的 LSA 声明了连接时不做抑制。SPF 本身也要求双向声明才使用链路，两边口径一致。

边界情况：O 与 C 双向邻接，但连接刚刚断开而 O 的 LSA 还没更新。这时 B 暂时不向 C 转发 O 的续约，C 最多漏掉一次续约，30 秒的老化窗口内有 3 次机会。O 的下一份 LSA 会去掉这条链路，之后恢复正常。

### 3.5 新连接：摘要同步代替全量推送

v2 对等方的控制连接建立后，双方各发一帧 `summary`，内容是 `[(origin, seq)]`，约 75N 字节。然后各自只发对方缺少的或落后的 LSA，使用保存的签名。广播通道 `Lagged` 时的恢复也改成同样的摘要交换。

v1 对等方保持全量推送不变。

写入顺序保持现状：先启动读任务再写，避免两个方向同时被 QUIC 流控卡死（见 `peer_task()` 里的注释）。

### 3.6 SPF 去抖

收到"内容变化"的 LSA 后不立即 `recompute()`，而是标记脏并启动一个 50ms 的定时器，到期统一算一次。持续有变化时最多每 50ms 一次，即每秒 20 次，与 N 无关。收敛时间最多增加 50ms。

去抖后的重算同样调用 `replace_link_state_routes()`，OS 路由对账沿用现有的差异比较，不产生额外动作。

### 3.7 能力发现与混版本

**线上格式。** `ControlFrame` 是内部带标签的 JSON（`"kind"`）。旧节点遇到未知的 `kind` 会读帧失败并关闭控制连接，所以新帧只能发给声明过能力的节点。本设计里**唯一的新帧是 `summary`**；续约是普通的 `Lsa` 帧。

能力位放进现有 `Ping` 帧的可选字段：

```json
{"kind":"ping","seq":n,"features":{"v2":true}}
```

旧节点忽略未知字段，行为不变。新节点从对端的 `Ping` 里读到 `features.v2` 才向它发送 `summary`；对端的第一个 `Ping` 在建连后 1 秒内到达，此前按 v1 对待，也就是全量推送。

| 帧或行为 | 对旧节点的影响 | 保护手段 |
|---|---|---|
| `Lsa` 帧、LSA 签名 | 无 | 格式不变，续约是普通的更大序号的 LSA |
| `Ping` 帧多一个字段 | 无 | 旧节点忽略未知字段 |
| `summary` 帧 | 会关闭连接 | 只发给声明了 `v2` 的对端 |
| 转发抑制 | 无 | 只影响新节点自己的发送，发出的仍是普通 `Lsa` 帧 |
| 接收方先查序号、按内容分流 | 无 | 纯本地 |

**混版本下的行为。**

- 新 origin，旧接收方：旧节点每 10 秒收到一份序号更大的 LSA，照常刷新条目，并按旧行为再洪泛给它的邻居。
- 旧 origin，新接收方：旧 origin 仍然每 5 秒递增序号。新节点按"内容相同"走廉价路径，不重算路由。但旧邻居的再洪泛它拦不住，仍然会收到 N-1 份，只是每份的处理成本降到了解码加一次验签。
- 任何顺序升级都安全，收益随升级比例增加，全部升级后才有完整收益。

## 4. 改造二：快照不携带全量邻居

### 4.1 v2 快照

新增 `MemberViewV2`，去掉 `links`：

```rust
pub struct MemberViewV2 {
    pub node_id: String,
    pub zone: Option<String>,
    pub overlay_ip: Option<IpAddr>,
    pub addrs: Vec<SocketAddr>,
    pub prefixes: Vec<String>,
    pub allowed_prefixes: Vec<String>,
    pub capabilities: Vec<String>,
    pub last_seq: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcast: Vec<IpAddr>,
    pub revision: u64,
}
```

`SnapshotV2` 和 `MembershipManifestV2` 使用它，签名的规范化负载也按 v2 类型序列化。`routes` 保留，成员的 FIB 来自它。

体积约 330N 字节：N=200 时约 66 KB，现在是 2.8 MB。

**为什么是新类型，而不是给现有结构加 `skip_serializing_if`：** v1 快照里允许出现 `"links":[]`（没有 LSA 的成员）。如果新成员用"空则省略"的同一个结构体验签，重序列化时会把 v1 的 `"links":[]` 丢掉，验签失败。分开类型才能保证 v1 逐字节不变，这正是 `mcast` 字段出过的问题。

### 4.2 拓扑视图

需要邻居关系的只有运维和界面。新增 `GET /v1/topology`（成员或管理员鉴权），按需从模型生成 `{members: [{node_id, links: [...]}]}`，不签名、不进快照。

### 4.3 两种传输上的协商

| 传输 | 请求 | 响应 |
|---|---|---|
| HTTP | `GET /v1/snapshot?v=2`、`GET /v1/manifest?v=2` | v2 结构；不带 `v` 时保持 v1 |
| iroh 控制通道 | `Request::Snapshot` 增加可选字段 `v: Option<u32>`（`#[serde(default)]`） | 按请求的版本返回 |

- 旧 controller 不认识 `v`，忽略后照旧回 v1，新成员按 v1 类型解析并验签。
- 旧成员不带 `v`，永远收不到 v2。
- `Request::Snapshot` 是内部带标签枚举的结构变体，多一个可选字段不影响旧 controller 解析。
- 响应沿用 `Response::Snapshot { snapshot }`，成员按自己请求的版本选择解析类型。

## 5. 改造三：按 generation 条件拉快照

### 5.1 验证器

验证器是 `(epoch, generation)` 这一对。

- HTTP：响应带 `ETag: "<epoch>-<generation>"`，请求带 `If-None-Match`，未变化时回 `304 Not Modified` 和当前的 `ETag`。
- iroh：`Request::Snapshot` 增加可选字段 `known_epoch`、`known_generation`，未变化时回新变体 `Response::NotModified { generation, epoch }`。新变体只会发给提出了条件请求的成员。

### 5.2 generation 只在内容变化时递增

这是本改造的前提。现状下每个成员每 10 秒上报一次序号加一的 LSA，`ApplyLsa` 一律视为变化并递增 generation，快照永远在变。

`ControllerModel::apply()` 的 `ApplyLsa` 分支改为：序号大于 floor 之后，与库中 LSA 比较内容（忽略 `seq`）。相同则只推进 floor、返回 `false`，不递增 generation；不同才插入并返回 `true`。

配套改动：

- **内容未变的 LSA 上报不写 Raft。** leader 在验签和授权通过后，发现内容与已应用模型中的 LSA 相同，只更新本地的 `lsa_seen`，直接回 `Ok`。`lsa_seen` 本来就是 controller 的本地状态（`controller.rs`），不在复制模型里，老化逻辑（默认 30 秒、每 5 秒检查）不用改。
- **成员的上报周期不变**（每 10 秒），liveness 语义不变。
- 成员上报的 LSA 可以同样按内容决定是否递增序号，这里不做要求：controller 侧的内容比较对两种情况都成立。

效果：稳态下 generation 不变，Raft 日志增长从每秒 N/10 条（LSA）加 N/2 条（ACK）降到接近零。ACK 之所以也降下来，是因为成员只在应用了新快照之后才 ACK（§5.4）。

### 5.3 成员侧行为

- 每 2 秒轮询时带上已应用的 `(epoch, generation)`。收到 `304` 或 `NotModified` 就不解析、不 ACK。
- **兜底**：每 `snapshot_full_secs`（默认 60 秒）强制一次不带条件的全量拉取，防止任何原因造成的"一直 304 但其实落后"。
- 旧 controller 不认识条件字段，永远回全量，新成员照常处理。

### 5.4 ACK

保持"应用了新 generation 之后才 ACK"。变化只是不再有每 2 秒一次的全量，所以 ACK 从每秒 N/2 次降到只在 topology 变化时发生。

### 5.5 条件请求的读策略（待决策）

现状每个快照读都先做 ReadIndex（leader 线性化读），每秒 N/2 次。

- **方案 A：条件请求保持 ReadIndex。** 正确性不变。controller 仍要处理 N/2 次 ReadIndex，单次成本未知。
- **方案 B：条件请求用已应用状态回答 `NotModified`，只有全量响应才走 ReadIndex。** 风险是落后的 follower 对一个实际已经变化的 generation 回了 `NotModified`。把影响限制在一个兜底周期内的两个条件：非 leader 的 follower 不回答 `NotModified`，保持现状的 503 加 leader hint；§5.3 的兜底全量。

建议先按 A 实现，零风险。压测方案里专门测 ReadIndex 的单次成本，有了数字再决定是否切到 B。

## 6. 兼容性与升级

| 改动 | 对旧节点的影响 | 何时生效 |
|---|---|---|
| `Lsa` 帧、LSA 签名 | 无 | 续约是普通的更大序号的 LSA |
| `Ping` 帧的可选字段 | 无 | 旧节点忽略 |
| `summary` 帧 | 会关闭连接 | 只发给声明 `v2` 的对端 |
| 接收方先查序号、按内容分流 | 无 | 立即，纯本地 |
| 转发抑制 | 无 | 立即，发出的仍是普通 `Lsa` 帧 |
| SPF 去抖、metric 抑制 | 无 | 立即，纯本地 |
| HTTP / iroh 快照 v2 | 无 | 成员显式请求时 |
| `NotModified` 响应 | 无 | 只发给提出条件请求的成员 |
| `ApplyLsa` 内容比较、不写 Raft | 无 | controller 升级后立即 |
| 快照 v1 结构 | 逐字节不变 | — |

任何顺序升级都可以。新节点先升级不会让旧节点出问题；旧节点的负载不变，新节点的负载随邻居的升级比例下降。

## 7. 安全性

- **`seq <= floor` 不验签即丢弃**：这些帧本来就会被拒绝，验签与否不改变结果。被接受的路径仍然逐份验签。
- **转发抑制依赖的 `links` 在 LSA 签名范围内**，节点只能声明自己的邻居。谎报的后果：
  - 少报邻居：双向检查不成立，其他节点照常转发，没有影响。
  - 多报邻居：只有对方也声明了到自己的连接时才会抑制转发，抑制的是"发往该邻居的本节点 LSA"。影响是对方暂时收不到本节点的续约，等对方的 LSA 更新后恢复。这相当于本节点拒绝为对方服务，本节点本来就能通过 ACL 做到。
- **`summary` 帧**：只对已认证的连接处理；条目数上限 4096，帧长受 `MAX_FRAME`（1 MiB）限制；对端少报自己已有的条目只会让我多发 LSA，总量不超过 LSDB 大小。
- **条件拉取**：`ETag` 来自签名快照里的 `epoch` 和 `generation`，`304` 不带数据。被篡改的后果只是多拉一次全量或少拉一次，后者由兜底全量纠正。

## 8. 可观测性

压测和运维都需要这些计数，建议在改造之前先加上（§10 阶段 0）。

| 计数 | 含义 |
|---|---|
| `lsa_tx_changed` / `lsa_tx_refresh` | 作为 origin 发布的变化 / 续约 |
| `lsa_rx_total` | 收到的 `Lsa` 帧总数 |
| `lsa_rx_stale` | 序号不大于 floor 直接丢弃的 |
| `lsa_rx_refreshed` / `lsa_rx_changed` | 验签后内容相同 / 内容不同 |
| `lsa_rx_forwarded` / `lsa_rx_suppressed` | 按规则转发 / 抑制的 |
| `spf_runs` / `spf_micros_total` | SPF 次数与耗时 |
| `lsdb_resync` | 摘要同步次数 |
| `snapshot_requests` / `snapshot_not_modified` | controller 收到的快照请求 / 其中未变化的 |
| `snapshot_bytes_total` / `snapshot_build_micros_total` | 下发字节与构建耗时 |
| `lsa_posts_unchanged` | 内容未变、未写 Raft 的 LSA 上报 |
| `raft_writes_total` | Raft 写入次数 |

`/v1/status` 增加 `link_state` 段：LSDB 条目数、最近一次 SPF 耗时、支持 `summary` 的对端数。

## 9. 测试计划

单元测试：

- 内容比较：顺序无关；`seq` 之外任一字段变化都算变化。
- metric 抑制：边界抖动不触发，跳变触发，保持时间生效。
- 接收方：`seq <= floor` 不验签直接丢弃；序号变大且内容相同只刷新；内容不同重算。
- 转发规则：全互联零转发；部分互联只转发给非邻居；新节点收到全部；单向声明不抑制；续约也按规则转发。
- 与 origin 断开超过老化时间的节点重连后，靠下一份续约恢复路由。
- 摘要同步：对方缺少、落后、旧回放三种响应；对端为 v1 时不发 `summary`。
- 混版本：用旧版本二进制跑一个节点，它到新 origin 的路由在 30 分钟内不老化。
- v1 快照序列化逐字节不变；v2 解析与验签；`ETag` 生成与比较。
- `ApplyLsa` 内容相同时返回 `false` 且不递增 generation。

集成测试：在 `scripts/test-netns-multicast.sh` 的骨架上建 10–20 个 netns，检查稳态 LSA 计数、加入和退出后的收敛。

压测：按 [STRESS-TEST-PLAN.md](STRESS-TEST-PLAN.md) 在实施前后各跑一轮，对照 §11 的预期。

## 10. 实施顺序与工作量

| 阶段 | 内容 | 人日 |
|---|---|---|
| 0 | §8 的计数器；用压测方案跑出基线 | 1–2 |
| 1 | controller 侧：§4 的 v2 类型与协商；§5.1–§5.4 的条件拉取与 `ApplyLsa` 改动 | 2–3 |
| 2 | P2P 接收方：§3.3、§3.6、§3.2 | 1–2 |
| 3 | P2P 发送方与能力：§3.1、§3.7 | 1 |
| 4 | 转发与同步：§3.4、§3.5 | 2 |
| 5 | 回归压测，结果写入 [TEST-RESULTS.md](TEST-RESULTS.md) | 1 |

合计约 8–11 人日。

先做 controller 侧的理由：§4、§5 不依赖 P2P 的改动，混版本安全，对 controller 模式的部署收益最大，也最容易单独验证。阶段 2 的接收方改动是纯本地的，和阶段 1 可以并行。

## 11. 预期收益

推算值，以压测为准。

P2P 链路状态模式，稳态，每个节点：

| N | 现状：接收带宽 | 改造后：接收带宽 | 现状：CPU | 改造后：CPU |
|---|---|---|---|---|
| 100 | 160 Mbps | 0.8 Mbps | 0.35 核 | 可忽略 |
| 200 | 1.3 Gbps | 3.2 Mbps | 2.3 核 | 可忽略 |
| 400 | 10 Gbps | 13 Mbps | 15 核 | 可忽略 |

改造后的稳态流量是每 10 秒从每个邻居收到一份续约。一次拓扑变化（一个节点加入或退出）仍然让 N 份 LSA 变化，全网共约 100N³ 字节：N=200 时全网约 800 MB、每节点约 4 MB，只发生一次，SPF 因去抖只算一次。

controller 模式：

| N | 现状：出口带宽 | 改造后：稳态 | 改造后：仅兜底全量 | 现状：Raft 写入 |
|---|---|---|---|---|
| 100 | 290 Mbps | 约 8 KB/s | 1 Mbps | 60 条/秒 → 接近 0 |
| 200 | 2.2 Gbps | 约 15 KB/s | 3 Mbps | 120 条/秒 → 接近 0 |

改造后的快照约 580N 字节，只在 generation 变化或兜底时下发。

改造之后，下一个限制会变成 iroh 全互联本身：每个节点 N-1 条 QUIC 连接的内存和建连风暴，以及数据面每包的 `PeerState` 克隆。这两项不在本设计范围内。

## 12. 待决策

1. **条件请求的读策略**：§5.5 的 A 还是 B。
2. **续约周期与老化时间**：10 秒续约、30 秒老化，是否需要按网络规模放宽。
3. **续约是否进一步压缩**：续约是完整的 LSA（约 100N 字节）。换成紧凑的保活帧能把稳态流量再降一个数量级，但需要新的签名格式和"全网升级完"的判断，因为旧节点认不出保活帧。只有 N 很大、续约流量成为瓶颈时才值得做。
4. **`routes` 里的 `via`**：现在是 64 字符的 NodeId，改成成员数组的下标可以在 N=200 时再省约 13 KB。可以后做。
5. **metric 抑制的参数**：2 与 25% 的阈值、30 秒的保持时间。
6. **是否需要进一步压缩 LSA**：LSA 仍然带全部邻居，一次拓扑变化的代价是 O(N³) 字节。要上千节点，需要二进制编码或分区洪泛，那是另一个设计。

---

## 13. 2026-12-02 评审修订：controller 路径的缓存缺口

### 13.1 结论

原方案的方向正确：去掉未消费的 `links`、按 generation 条件拉取、内容不变不写 Raft，
可以把 **稳态带宽和 Raft 写入** 从 N³ 降到接近 O(N)/接近零。

但**按当前文档直接实现，controller 仍不能达到预期的节点数**，原因是 §4/§5 只改了
“线上快照结构”和“是否返回 304”，没有改 controller 每次请求的内部工作：

| 当前/方案隐含的每请求工作 | 位置 | 后果 |
|---|---|---|
| `snapshot_current()` 调用 `store.model().await`，返回完整 `ControllerModel` 的 clone | `controller.rs:775`、`controller_raft.rs:791` | 即使返回 304，也要 clone 含全部 LSA（含 links）的模型；N=200、100 req/s 时每秒搬运数百 MB，N=1000 时不可接受 |
| `snapshot_from_model()` 对每个请求调用 `model.routes(local)` | `controller.rs:798` | 每次新建 `LinkStateDb`、clone/apply 全部 LSA 再跑 SPF；这是控制器 CPU 的主要 O(N²) 来源 |
| 每个请求重新构造 `members_from_model`、clone `routes`、计算 HMAC/Ed25519 | `controller.rs:798-850` | 304 命中前已经付出大部分 CPU 和内存分配 |
| `/v1/manifest` 每 10 秒走 `store.model().await` + `manifest_from_model` | `controller.rs:1191` | 同上，且 manifest 没有条件请求 |
| 条件请求仍逐次 `ensure_linearizable(ReadIndex)`（方案 A） | `controller.rs:789`、`controller.rs:2456` | N/2 次 ReadIndex/s，N=200 是 100/s，N=1000 是 500/s；成本未测 |

因此 `SnapshotV2` 的 66 KB 只是**响应体**变小；如果 controller 仍然每请求 clone 模型、
重建 routes、重新签名，CPU 不会随响应体线性下降，甚至可能在 304 路径上白做全部工作。
这是当前方案最大的缺口。

### 13.2 修订一：按 generation 预构建并缓存快照

新增一个 `PreparedSnapshot`，以 `(epoch, generation)` 为键，在 generation 变化时
**后台构建一次**，请求路径只读缓存：

```rust
struct PreparedSnapshot {
    epoch: u64,
    generation: u64,
    members: Arc<[MemberViewV2]>,
    revoked: Arc<[RevokedView]>,
    // 每个成员自己的 routes；全量更新时一次算完
    routes: HashMap<NodeId, Arc<[RouteEntry]>>,
    // 可选：预先序列化/签名的 body，避免每请求 JSON + 签名
    bodies: HashMap<NodeId, Arc<[u8]>>,
}
```

请求路径：

1. 鉴权；
2. `linearize()`（或 lease read，见 §13.4）；
3. `let prepared = state.prepared.load_full()`；
4. 用 `(epoch, generation)` 生成 ETag；`If-None-Match` 命中直接 304；
5. 否则返回该成员的预构建 body/签名。

要求：

- `StateMachineStore::model()` 改成返回 `Arc<ControllerModel>`（或 `ArcSwap`），
  不能在请求路径 clone 整个模型；
- `members_from_model`、routes、签名只在 generation 变化时做一次；
- manifest 使用同一个 `PreparedSnapshot.members/revoked`，只更新
  `issued_at/expires_at` 和签名，不再 clone model；
- 老 v1 成员仍走旧的逐请求构建路径，直到升级；混版本期间不能指望新缓存降低老成员成本。

### 13.3 修订二：路由不能在每个请求里重算，且当前 ECMP 本身是 O(N⁴)

`ControllerModel::routes(local)` 当前每次构造 `LinkStateDb`、把所有 LSA（含 links）
重新 apply 一遍，再对单个成员跑 SPF。方案 §4 只去掉**响应里的** links，内部仍有
O(N²) 的 LSA/链路数据，不能在每个快照请求里重算。

更严重的是，`LinkStateDb::compute_routes()` 调用的 `shortest_paths_ecmp()` 为了求
等代价多下一跳，会对 local 的**每个邻居各跑一次 `distances()`**。全互联时 local 有
N-1 个邻居，每次 Dijkstra 约 O(N²)，所以**单成员一次 routes 是 O(N³)**；如果每个
成员都算，全部成员是 O(N⁴)。这与 §4 的“快照 O(N)”是两回事。

用一个仅构造 `ControllerModel`（N 个 full-mesh LSA，无 prefix）的临时 benchmark
测得调试构建下单次 `model.routes(local)`：

| N | 单次 routes（debug） | 单次 routes（release） |
|---|---|---|
| 10 | 2.3 ms | 0.32 ms |
| 50 | 99.7 ms | 14.2 ms |
| 100 | 0.91 s | 115 ms |
| 200 | 9.56 s | 1.30 s |

（同一临时 benchmark，Linux/macOS 同架构；release 数字来自本机 release 构建。）

即使 release 快约 7 倍，N=200 时每个成员一次仍要 1.3 秒；每个 generation 为
N 个成员各算一次需要约 **260 秒**，更不可能每 2 秒为所有成员重建。N=100 时
115 ms/成员，50 个成员每秒一轮就要约 **5.75 核**，也已经超过单 controller 的
预算。**因此按当前实现，即使加了 §13.2 的 snapshot cache，v2/条件拉取也救不了
controller 的 CPU。**

修订要求：

- 用**一次 Dijkstra 同时求 ECMP 的 first-hop 集合**（或等价的前驱集合算法），
  把单成员从 O(N³) 降到 O(E log V)；
- 每个 generation 只构建一次 `LinkStateDb`，所有成员共享同一份不可变图；
- 若 N 更大，改为**全源最短路/批量**或客户端本地 SPF；不要为每个成员重复
  Dijkstra。

建议至少做到：

- 每个 generation 只构建一次 `LinkStateDb`（或保留增量邻接表），然后为所有成员
  各跑一次 SPF，结果放进 `PreparedSnapshot.routes`；
- `routes` 按成员缓存，不在请求路径 clone 所有 LSA；
- N ≤ 200 时，N 次 SPF 的结果是 O(N²) 条路由，可以接受；N 更大时改为
  **路由增量** 或 **把拓扑交给成员本地算**。

对于更大的 N，需要重新考虑“中心化下发每成员全量路由”：

- 方案 A（当前 v2）：controller 下发每个成员约 O(N) 路由，一次 generation 变化
  产生 O(N²) 路由体；N=200 约 13 MB，N=1000 约 330 MB；
- 方案 B：下发紧凑的全局拓扑/链路表，成员本地 SPF；链路全互联时 O(N²) 字节，
  但可只发变更；成员 CPU 换 controller CPU/带宽；
- 方案 C：下发按 prefix 的增量路由（delta），只发变化的 prefix/nexthop；
  适合拓扑稳定、局部变化的网络。

不建议继续把“全量 links + 每请求 SPF”留在 controller 中心。

### 13.4 修订三：ReadIndex 和请求频率

方案 A（每个条件请求都 ReadIndex）零风险，但 N/2 次/s 的 ReadIndex 成本必须实测。
如果压测显示它成为瓶颈，按以下顺序处理：

1. 保留 ReadIndex，但 304 检查放在 ReadIndex 之后、**不 clone model/不建 routes**；
2. 评估 openraft 的 lease read（或 leader lease + 有效期）是否满足一致性；满足则
   对 304 使用 lease，全量快照仍 ReadIndex；
3. 对 N 很大时使用 HTTP long-poll/iroh 控制流：成员发条件请求后等待 generation
   变化，controller 推送变更，避免 N/2 次空轮询；
4. 全量兜底（`snapshot_full_secs`）加随机抖动，避免所有成员同一秒拉全量。

### 13.5 修订四：mcast 变化不要触发全网全量快照

`MemberViewV2.mcast` 进入 generation 后，任意应用 join/leave 都会让所有成员
generation 变化并拉全量快照。snooping 打开且组播频繁时，这会变成新的放大点。

建议：

- 把 `mcast` 订阅做独立版本/增量（例如 `mcast_generation` + 每成员订阅 delta），
  或把它从主快照拆成独立小接口；
- 至少不要把 `last_seq`（当前没有消费方）放进会频繁变化的快照字段。

### 13.6 修订五：v1 成员和 P2P 仍会限制规模

- 老成员不请求 v2，controller 仍要按 v1 的 O(N²) 快照服务；只要还有老成员，
  controller 就仍受旧路径限制。升级策略必须明确“全部成员升级后才进入新容量模式”。
- P2P 模式的稳态改善成立，但一次拓扑变化仍是 O(N³) 字节（方案自己也写了
  N=200 约 800 MB）；N 到数百以上，拓扑变化本身就会打满网络。这不是 controller
  缓存能解决的，需要摘要/增量或分区。
- 全互联 iroh 的 N² 连接、每节点 `PeerState`/FIB 内存，仍是独立于本方案的规模上限。

### 13.7 修订后的容量判断

在补齐 §13.2/§13.3 的缓存后：

| N | 判断 |
|---|---|
| 100–200 | 有机会达到；关键是 cache + 预计算 routes + 304 前不 clone/recompute；需实测 ReadIndex |
| 300–500 | 需要路由增量/成员本地算、long-poll 或更低请求频率；单 controller 仍可能可用，但要压测 |
| 1000+ | 单 controller + 每成员全量路由 + 全局 generation 不现实；需要区域 controller/分片、路由 delta、推送或客户端本地 SPF |

**因此原方案“从约 100 提到数百”可以作为目标，但不能按当前 §4/§5 直接承诺
N=200；必须增加 §13.2/§13.3 的缓存与路由预计算，否则 304 路径仍会 clone 模型和
重建 SPF，CPU 不会真正下降。**

### 13.8 建议的实施顺序调整

原 §10 的顺序是 controller v2 → P2P；建议在 controller 阶段先加一个阶段 0.5：

1. 在现有代码加 `PreparedSnapshot`、`Arc<ControllerModel>`、每 generation 的
   routes cache，先不改线上格式；
2. 用现有 v1 快照测 N=10/20/50，确认 304 命中时 controller CPU 接近零；
3. 再上 v2/ETag/条件拉取；
4. 最后做 mcast 独立版本、long-poll 或 delta。

验收应增加：

- `snapshot_not_modified` 命中时 `snapshot_build_micros` 不增长、`store.model`
  不 clone；
- N=200 时每成员全量快照的 controller CPU/带宽；
- 同一 generation 下 N 个并发请求的 controller CPU；
- 旧 v1 成员存在时的退化曲线。

---

## 14. 1000+ 节点演进设计：区域 controller、客户端路由与部分网格

> 本节是对 §2“不做分层/区域化路由、不做数据面改动”的修正。
> 对 200–500 节点，§13 的缓存/ECMP 修订足够；对稳定 1000+，仅优化 controller
> 快照不够，必须同时改控制面拓扑和数据面连接模型。

### 14.1 结论

1000+ 不能靠“单 controller + 全互联 + 每个成员全量路由”实现。可行组合是：

1. **全局成员/认证/租约 Raft**：3 或 5 个节点，负责 membership、凭据、撤销、
   IPAM、region 映射和全局 epoch；
2. **区域 controller group**：每个 region 3 个 Raft 副本，负责本区域 LSA/拓扑/
   邻居分配/区域摘要；
3. **成员只连接有界邻居**（建议 degree 4–8），由 controller 分配邻居图；
4. **客户端 SPF + 拓扑增量**：成员本地维护 LSDB、自己算 FIB，controller 不再
   下发每个成员的全量 routes；
5. **跨 region 只传播摘要**：成员只保留本 region 明细 + 其他 region 的前缀摘要；
6. **组播需要分布树/区域范围**：当前“只复制给直连 peer、入站不二次复制”的模型
   在部分网格下不能覆盖 1000+，必须新增树或明确限制（见 §14.8）。

这个组合可以把控制面从“单点 O(N⁴) 路由计算”变成“每 region O(N_region²) 的
拓扑分发 + 客户端本地 SPF”，同时把数据面连接数从 N² 降到 N×degree。

### 14.2 为什么只改 controller 不够

| 维度 | 1000 节点全互联的代价 |
|---|---|
| iroh 连接 | 1000×999/2 ≈ **49.95 万**条无向连接；每节点 999 个 peer |
| 每节点 `PeerState`/连接/FIB | 千级 peer 状态、路径采样、QUIC 状态；内存和 fd 压力大 |
| 全网建连 | 启动风暴、重连风暴；一次 controller 抖动就可能触发大量重连 |
| LSA | 每份 LSA 带全部邻居，且洪泛到全图；拓扑变化是 N³ 级字节 |
| 组播 | 广播/组播只复制给直连 peer，1000 节点意味着 999 份/包，且中转不复制 |
| controller | 每成员一份全量 routes，N 个成员 = N² 路由状态；单点 CPU/带宽 |

所以：

- **只做 controller 分片**：控制面可能撑住，但数据面和组播仍然撑不住 1000；
- **只做客户端 SPF**：控制面 CPU 下降，但全互联数据面的 N² 连接仍在；
- **必须同时做区域化 + 有界邻居 + 客户端路由/摘要**。

### 14.3 调研参考与结论

这些不是照搬，而是用来确认 1000+ 的常见结构：

- **OSPF areas / LSA N² 问题**：区域化把拓扑明细限制在区域内，区域间只传摘要；
  全互联 LSA 洪泛的 N² 问题在 1990 年代已被系统研究。
  [RFC 2328](https://www.rfc-editor.org/rfc/rfc2328)、
  [Hierarchical networks and the LSA N-squared problem in OSPF](https://ieeexplore.ieee.org/document/892036)
- **BGP route reflector**：IBGP 全互联不 scale，用 RR cluster 把全互联变成层级；
  cluster 大小和冗余需要限制 blast radius。
  [RFC 4456](https://www.rfc-editor.org/rfc/rfc4456)、
  [BGP RR Deployment Considerations](https://datatracker.ietf.org/doc/draft-smith-idr-rr-deployment-considerations/)
- **分层/分布式 SDN controller**：大网络按 domain 分区，每个 domain 一个 controller；
  分层控制器做跨域汇总，flat 控制器做全网状态，二者是不同 trade-off。
  [Hybrid-Hierarchical Synchronization for Resilient Large-Scale SDN](https://ieeexplore.ieee.org/abstract/document/10833646)
- **控制面与数据面分离**：Tailscale 的 coordination service 只做密钥/策略/位置协调，
  数据面由节点直接转发；控制面不承载用户数据，因此数据面容量随节点分布扩展。
  [Tailscale: Control and data planes](https://tailscale.com/docs/concepts/control-data-planes)
- **增量配置**：Istio 的 Delta xDS 只发送变化的资源，而不是每次全量重建；
  这和本项目“LSA/拓扑增量、客户端本地应用”的方向一致。
  [Istio Delta xDS](https://tetrate.io/blog/istio-service-mesh-delta-xds)
- **Gossip/memberlist 的规模**：Consul 的 gossip 在数千 agent 规模可用，但成员状态
  传播、故障检测和一致性仍有明确上限；不能把 gossip 当作线性一致的认证源。
  [Consul scale test](https://www.hashicorp.com/de/blog/consul-scale-test-report-to-observe-gossip-stability)
- **compact routing / 实验性方案**：Yggdrasil 用紧凑路由做大规模 mesh，但其协议和
  成熟度不适合作为当前生产控制面的直接替代。
  [Yggdrasil](https://yggdrasil-network.github.io/)

**调研结论**：

- 业界共同点不是“更大的单 controller”，而是**分层/区域 + 摘要 + 增量**；
- 认证/成员这类强一致、低频率状态可以与高频拓扑状态分开；
- 数据面不能假设全互联，需要有界邻居/转发节点；
- 增量协议（xDS/LSA delta）比“全量快照 + 条件 304”更彻底，尤其当拓扑变化频繁时。

### 14.4 目标架构

```text
                    ┌─────────────────────────────────────┐
                    │ Global membership / auth Raft (3/5) │
                    │ members, credentials, pools, epoch  │
                    └───────────────┬─────────────────────┘
                                    │ region map / credentials
          ┌─────────────────────────┼─────────────────────────┐
          │                         │                         │
 ┌────────▼────────┐       ┌────────▼────────┐       ┌────────▼────────┐
 │ Region A ctrl   │       │ Region B ctrl   │       │ Region C ctrl   │
 │ Raft (3)       │       │ Raft (3)       │       │ Raft (3)       │
 │ LSA/topology   │       │ LSA/topology   │       │ LSA/topology   │
 └────────┬────────┘       └────────┬────────┘       └────────┬────────┘
          │ local LSA deltas        │                         │
   ┌──────▼──────┐            ┌─────▼──────┐            ┌─────▼──────┐
   │ members A   │◄──border──►│ members B  │◄──border──►│ members C  │
   │ local SPF   │  summaries │ local SPF  │            │ local SPF  │
   │ degree 4–8  │            │ degree 4–8 │            │ degree 4–8 │
   └─────────────┘            └────────────┘            └────────────┘
```

四个平面：

1. **全局 membership/auth plane**：强一致、低频写；不参与路由计算。
2. **区域 topology plane**：每 region 一个 Raft group；只管理本区域 LSA 和邻居图。
3. **成员本地路由 plane**：成员维护本区域 LSDB + 其他区域摘要，自己跑 SPF/FIB。
4. **数据面**：区域内部分网格 + 区域边界 transit 节点；不是全互联。

### 14.5 Region、地址与摘要

#### 14.5.1 Region 定义

- 新增 `node.region`（稳定字符串/ID），membership 记录里持久化；
- 每个 region 建议 **100–250 个节点**（按 controller/故障域/网络位置划分）；
- 1000 节点 ≈ 5–10 个 region；
- region 内节点尽量同 VPC/低 RTT；跨 region 走 border/transit。

#### 14.5.2 地址规划

保持现有 overlay `10.30.0.0/16` 可容纳 1000 节点；为支持摘要，建议按 region 分配：

```text
10.30.<region_id>.<node_id>/16      # region_id 0..255, node 0..255
```

- 每个 region 一个 /24（或更大）overlay 前缀；
- 区域外只通告 `10.30.<region>.0/24` 的摘要，而不是每个 /32；
- 现有扁平部署视为 `region = "default"`，地址不变；
- IPv6 overlay 同理，按 region 分配 /64 或 /48 摘要。

IPAM：

- 全局 controller 持有 region→pool 映射和全局唯一分配序列；
- 区域 controller 在 region pool 内分配，回报全局；
- 跨 region 迁移需要释放/重分配；避免地址冲突。

#### 14.5.3 Region summary

新增（概念上，不要求 v1 兼容）区域摘要：

```rust
struct RegionSummary {
    region: String,
    generation: u64,
    prefixes: Vec<IpNet>,        // 本 region 的 overlay 前缀
    border_nodes: Vec<NodeId>,   // 可进入本 region 的 transit 节点
    metric: u32,
}
```

- 由 region controller 或 border 节点签名；
- 成员只保留其他 region 的 summary，不保留其成员明细；
- 跨 region 路由的下一跳是某个 border node；
- summary 变化是低频事件，走单独的版本/条件接口。

### 14.6 Controller 分片与横向扩展

#### 14.6.1 全局 controller group

只放**强一致、低频率**状态：

- membership / credential / revocation；
- region 映射与节点→region 分配；
- overlay/underlay pool 与全局租约；
- 全局 epoch、控制器 key 列表、网络配置版本。

写频率：成员加入/退出、授权变更、租约续期；1000 节点在稳态下远低于拓扑事件。
用 3 或 5 节点 Raft；不承担每成员路由计算。

#### 14.6.2 区域 controller group

每个 region 一个 Raft group（3 副本）：

- 本区域 LSA 表、邻居图分配、区域摘要；
- 本区域成员的 topology delta 服务；
- 本区域 ACL/QoS/路由策略版本；
- 区域 leader 负责写，follower 可提供缓存读（见下）。

区域 controller 的写频率约为本 region 的 LSA 变化；按 200 节点、10s 上报周期，
稳态写入很低。区域 controller 不保存其他 region 的成员明细。

#### 14.6.3 读扩展

- **有状态写**：每个 Raft group 只有 leader 写；
- **只读快照/缓存**：区域 controller 的 follower 或独立 stateless snapshot cache
  可以缓存 `(region, generation)` 的已签名拓扑/成员响应；
- **ETag/If-None-Match** 用于增量；
- 认证/撤销这类安全读仍走 leader 或带 lease 的 follower，不能让过期 follower
  无限期回答“未撤销”。

当前项目中的 3 个 Raft controller 是**HA 副本**，不是横向吞吐扩展：它们复制同一份
全量模型，leader 写、follower 默认 503；增加副本只会增加 quorum 成本，不会增加
写吞吐。要横向扩展必须按 §14.6.1/§14.6.2 **分片**，或者增加无状态的只读边缘缓存。

#### 14.6.4 分片键与再平衡

- 主分片键：`region`；
- 网络/租户多时：`(network, region)`；
- 迁移：冻结 region 的 topology generation，双写新/旧 controller，成员按
  membership 的 region endpoint 切换；旧 controller 保留只读 grace；
- 不能把同一个 region 的成员同时分到两个 controller 写，否则 LSA 序号和
  generation 会分叉。

#### 14.6.5 Controller 横向扩展能力表

| 方式 | 扩展什么 | 不能扩展什么 |
|---|---|---|
| 当前 3 Raft 副本 | 故障切换、读（opt-in stale） | 单 leader 写吞吐、全量路由 CPU |
| 同 group 加副本 | quorum 冗余 | 写吞吐；副本越多写越慢 |
| 区域 controller 分片 | 拓扑/路由/读吞吐按 region 线性增加 | 全局 membership 写 |
| 全局 membership 分片 | 多租户/超大成员数 | 单网络全局 epoch 的强一致成本 |
| stateless snapshot cache | 读带宽/连接数 | 认证/撤销等强一致读 |

### 14.7 客户端 SPF 与拓扑增量

#### 14.7.1 不再下发每成员 routes

controller 的职责从“路由服务器”变为“拓扑分发器”：

- 成员从区域 controller 获取 **LSDB 初始快照 + LSA delta + region summaries**；
- 成员本地维护 `LinkStateDb`，自己跑 SPF/FIB；
- controller 不再为每个成员构建 routes，也不再把 N² 条路由放进快照。

这和当前 P2P 链路状态模式已有的 `LinkStateDb`/`compute_routes` 可以复用，但必须
先修 §13.3 的 ECMP：每成员一次 Dijkstra，而不是每邻居一次。

#### 14.7.2 拓扑接口

建议新增区域级接口（HTTP 和/或 iroh 控制流），与 membership 快照分离：

```http
GET /v1/topology?region=<id>&since=<generation>
If-None-Match: "<region>-<generation>"
```

响应：

```json
{
  "region": "a",
  "generation": 42,
  "lsas": [ ... 变化的 LSA ... ],
  "summaries": [ ... 其他 region 的摘要 ... ]
}
```

- `since` 是成员已应用的 generation；服务端只回增量；
- 首次加入回本 region 全量 LSDB + 所有 summary；
- 无变化回 304/NotModified；
- LSA 仍由 origin 签名，成员验签；controller 只做授权和转发；
- 大的初始同步可分页/分块，失败可重试，服务端幂等。

如果不想新增 HTTP 接口，也可以复用 iroh 控制流发送 `LsaDelta` 帧；但必须保留
“旧成员不认识的帧不能发”的能力协商规则（§3.7）。

#### 14.7.3 成员本地处理

1. 应用 LSA delta 到本地 `LinkStateDb`；
2. 摘要/内容去重，忽略只有 `seq` 变化但内容相同的 LSA；
3. 50–100ms 去抖，跑本 region SPF；
4. 对其他 region 只保留 summary 路由（border next-hop）；
5. 替换 FIB/OS 路由，沿用现有差异对账；
6. 回 ACK（区域 generation），失败重试。

#### 14.7.4 拓扑变化成本

- 只向本 region 成员分发变化的 LSA，不向全网广播全量成员表；
- 跨 region 只更新 summary，不传成员明细；
- 一次 region 内变化：O(region_size²) 字节量级，而不是 O(N³)；
- 一次 border/region 变化：只更新 summary。

#### 14.7.5 FIB 规模

- 本 region：最多 region_size 条 /32 + 前缀；
- 跨 region：每 region 1–数条 summary；
- 1000 节点、10 region 时，每节点 FIB ≈ 100–200 条本地 + 10–30 条摘要，
  而不是 1000 条全明细；
- 这对 TUN/FIB/OS 路由规模更友好。

### 14.8 部分网格、transit 与组播

#### 14.8.1 有界邻居图

controller 为每个成员分配 `neighbors`（例如 4–8 个）：

- region 内：环/树 + 少量随机 shortcut，保证连通和低直径；
- region 边界：3–5 个 border/transit 节点组成 backbone；
- 节点只连接分配到的邻居，不再 `discover_members` 全量；
- 邻居变更走 topology generation，成员平滑切换连接；
- 仍支持小规模全互联（配置 `topology = "full_mesh"`）。

现有数据面已经支持 `transit` capability 和 TTL/转发；需要做的是：

- 关闭/改造 `discover_members` 的“所有成员互连”语义；
- 给 border/backbone 节点 `capabilities = ["transit"]`；
- 数据面转发路径按 FIB，而不是只发给直连 peer；
- 对源地址/前缀做 grant 校验，防 transit spoof；
- 连接数从 O(N²) 降到 O(N×degree)。

#### 14.8.2 组播：必须单独设计

当前组播模型是：

- 本地 TUN 入站复制给直连 peer；
- mesh 入站只投递，不中转、不二次复制；
- 部分网格下，未直连的成员收不到组播。

1000+ 节点如果仍要求广播/组播：

- 不能全量 fanout（1000 份/包）；
- 需要**每组成员的分布树**：区域 controller 或 rendezvous 节点根据 IGMP/MLD
  订阅计算树；
- transit 节点在树的分支上复制，使用 `FLAG_REPLICATED` + TTL/树标记防环；
- 每个 peer/树节点限速，按 region 限制范围；
- 订阅同步走独立 mcast delta，不进入主 topology generation（§13.5）。

**如果 1000+ 不要求跨 region 组播**，可以只允许 region 内组播，跨 region 关闭；
这比实现全局树简单，也避免广播风暴。必须明确产品语义。

### 14.9 故障、分区与一致性

| 故障 | 影响 | 设计 |
|---|---|---|
| 全局 membership leader 丢失 | 新加入/撤销/租约续期暂停 | 3/5 Raft 选举；已有成员用缓存凭据继续数据面；凭据 TTL 内恢复 |
| 区域 controller leader 丢失 | 本 region 拓扑更新暂停 | 区域 Raft 选举；成员保留最后 FIB；其他 region 不受影响 |
| 区域 controller 全挂 | 本 region 新拓扑不可用 | 成员保留最后路由；border 摘要继续；controller 恢复后增量同步 |
| border/transit 节点故障 | 跨 region 路径中断 | 每 region 多个 border；summary 多 next-hop；FIB 重收敛 |
| 全局/区域分区 | 撤销/成员状态可能过期 | 全局 epoch + region lease；凭据 TTL；分区期间不签发新凭据；恢复后强制全量对账 |
| 旧 controller/成员 | v1 行为 | 单 region 扁平网络继续；新拓扑需显式启用 |

**一致性边界**：

- membership/auth/revocation：全局强一致（或按网络分片强一致）；
- region topology：region 内强一致；
- 跨 region 路由：最终一致（summary 传播），有 TTL/兜底；
- 成员 FIB：本地最终一致，失败保留旧 FIB。

### 14.10 功能保持与不保持

| 功能 | 1000+ 设计 |
|---|---|
| IPv4/IPv6 unicast overlay | ✅ 保留；本地 SPF + transit + summary |
| ACL/QoS | ✅ 保留；按成员/区域/transit 规则 |
| 入网认证、审批、撤销、IPAM | ✅ 保留；全局 membership/auth + region pools |
| controller HA | ✅ 全局 + 区域 Raft |
| direct/relay/NAT/MTU/PTB | ✅ 保留；部分网格下 transit 路径 |
| 多 controller | ✅ 区域分片 + 读缓存；不是简单加副本 |
| 广播/组播 | ⚠️ 当前实现不保留；需要分布树或限制 region 内；见 §14.8.2 |
| 全成员自动发现 | ❌ 不再默认全互联；由 controller 分配有界邻居 |
| v1 旧成员 | ✅ 单 region 扁平兼容；新区域/拓扑需升级 |
| 静态全互联小网络 | ✅ 保留为 `topology = full_mesh` |
| 控制面与数据面解耦 | ✅ controller 不再承载每成员路由 |

### 14.11 容量估算

假设 region 100–250 节点、degree 6、每节点 1 个 /32 + 少量前缀：

| N | region 数 | controller 节点（全局 3 + 每 region 3） | 每节点邻居 | 每节点 FIB | 备注 |
|---|---|---|---|---|---|
| 200 | 1–2 | 3–9 | 6 | ~200 + summary | §13 缓存后可单 region |
| 500 | 3–5 | 12–18 | 6 | ~150 本地 + 5 summary | 必须部分网格 |
| 1000 | 5–10 | 18–33 | 6 | ~150 本地 + 10 summary | 推荐目标 |
| 5000 | 20–50 | 63–153 | 6–8 | ~200 + summary | controller/运维成本显著 |

- 区域 controller 的 CPU 主要随 region 内 LSA 变化，而不是全局 N；
- 全局 membership Raft 写频率低；1000 节点不需要把 LSA 放进全局 Raft；
- 每节点 FIB 不再需要 1000 条全明细；
- 数据面连接数约 N×degree/2（无向），不是 N²。

### 14.12 代价

**工程代价（粗估，取决于是否重写数据面）**：

| 阶段 | 内容 | 量级 |
|---|---|---|
| 0 | §13 缓存 + ECMP + 现有 controller 200–300 | 2–4 人周 |
| 1 | 部分网格/邻居分配/transit/组播限制 | 4–8 人周 |
| 2 | 区域 controller/全局 membership/region summary | 8–12 人周 |
| 3 | 客户端 SPF/拓扑 delta/兼容迁移 | 6–10 人周 |
| 4 | 组播分布树（若要保留跨 region 组播） | 4–8 人周 |
| 5 | 1000 节点测试/混沌/运维 | 6–12 人周 |

合计约 **6–10 人月**（不含产品/运维），远大于 §10 的 8–11 人日。主要成本不是写
controller，而是：

- 部分网格数据面与 transit/MTU/环路/故障收敛；
- 区域 controller 的一致性和迁移；
- 组播树（如果要求保留）；
- 1000 节点测试基础设施（netns/云主机/故障注入）；
- 混版本/回滚/容量规划。

**运维代价**：

- 全局 + 多 region 的 Raft/证书/端口/监控；
- region 规划、border 容量、跨 region 带宽；
- controller 分片再平衡和故障演练；
- 旧 v1 网络/新 region 双轨。

### 14.13 分阶段落地

1. **先做 §13**：PreparedSnapshot、Arc model、ECMP 单次 Dijkstra；目标 200–300。
2. **再做客户端 SPF + 拓扑 delta**（可以先用全 region，不做多 region）：
   controller 只发 LSA/summary，成员本地算路由；目标 300–500。
3. **做有界邻居/transit**：关掉全成员 `discover_members`，引入 neighbor assignment；
   目标 500–1000。
4. **做区域 controller/全局 membership**：region summary、分片、读缓存；
   目标 1000+。
5. **最后做组播树/区域限制**：明确 1000+ 组播语义。
6. 每一阶段都要有 N=50/100/200/500 的稳态、收敛、故障和混版本测试；不要在
   1000 节点一次性切换。

### 14.14 决策点

1. **是否接受部分网格/transit**：不接受则 1000+ 只能靠更大的单机/full mesh，
   不现实。
2. **是否接受跨 region 组播降级**：若否，必须做分布树，工程/运维成本显著增加。
3. **全局 membership 是否按网络/租户再分片**：单网络 1000 可以先全局 3/5；
   多租户/上万再分片。
4. **旧 v1 网络是否允许单 region 永久保留**：建议允许；新 region 功能需升级。
5. **是否保留 “controller 下发每成员 routes”**：1000+ 建议不保留；改为拓扑/
   summary；若保留，只能作为小网络兼容模式。
