# P1/P2 审计清单与处置决定（2026-11-27，第二轮）

> 来源：5 个子代理的只读审计（安全 `S`、Raft/控制面 `R`、传输 `T`、数据面 `D`、
> 测试证据 `E`）+ 本轮主 agent 复核与真实环境验证。
> 证据等级：`真实主机` > `本机进程/netns` > `单测` > `代码路径`（静态）。
> 本轮范围决定：**单 controller（非 Raft）继续受支持，但标记 deprecated + 启动告警**；
> 其 generation/seed 持久化按 P2 处理，不再作为本轮 P1 门槛。
>
> 状态：`已修` = 本轮或上一轮已改代码并有测试/真实环境证据；`部分` = 关键路径已修但
> 仍有明确边界；`开放` = 未修；`弃用` = 随非 Raft deprecated 一起关闭；`误报` = 复核后
> 不成立。

---

## 0. 分级标准（本轮统一口径）

- **P1**：已认证成员可破坏他人/全网安全控制；或受支持的主路径在常见部署下不可用；
  或数据面正确性在真实异构网络中会静默丢包。
- **P2**：边缘条件、可观测性、性能、文档/测试证据、legacy 模式，或修复成本远高于收益。
- **P0**：未认证远程接管/全集群沦陷。本轮未发现仍开放的 P0。

---

## 1. P1 清单

| ID | 问题 | 来源 | 状态 | 处置/证据 |
|---|---|---|---|---|
| P1-01 | HTTP `/v1/lsa` 完全不验签，持共享 secret 的成员可伪造他人 origin/前缀 | S-6 | **已修** | 默认要求 `{lsa,signature}` 的 Ed25519；`control.allow_unsigned_lsa` 仅显式开启；agent HTTP 客户端自动签名；单测 `http_lsa_requires_a_valid_signature` |
| P1-02 | 撤销 tombstone 不进快照/清单，revision floor 只在内存 | S-1/T-7 | **已修** | Snapshot/Manifest 增加签名 `revoked[{node,revision}]`；成员持久化 `control-state.json`；`apply_members` 对 revoked 设 floor+close；单测 `revoked_snapshot_fences_a_node_never_seen_before`、`revoked_member_can_be_reinstated_explicitly` |
| P1-03 | manifest 无 generation/epoch 单调校验，可重放旧成员表 | S-3 | **已修** | 成员持久化 manifest floor；`manifest_floor_allows` 拒绝旧 `(epoch,generation)`；单测 `revisions_and_control_floors_survive_restart` |
| P1-04 | 认证前按 64MiB 长度预分配控制帧 | T-6 | **已修** | `read_frame_limited` + `MAX_REQUEST_FRAME=8MiB`；服务端请求路径使用 |
| P1-05 | 最后一条 link 关闭与新建 link 竞态，旧清理会清掉新 link 的 grant/connected | T-1 | **已修** | 清理移入 `remove_conn` 的连接锁临界区；新增逻辑注释 |
| P1-06 | 多跳 LSA 授权依赖直连 credential grant，非全网状拓扑丢 LSA | T-4 | **已修** | `apply_members` 用签名成员表安装 `install_snapshot_grant`，A 可授权 B 洪泛来的 C LSA |
| P1-07 | LSA `links` 无反向校验，成员可广告虚假 0 成本链路做黑洞 | T-5 | **已修** | SPF 只使用双向 link（`link_is_bidirectional`）；单测 `one_way_link_claim_is_not_used_by_spf` |
| P1-08 | 已建立连接不再校验 credential `not_after`，controller 不可达时永不过期 | S-1 | **已修** | Grant 记录 `expires_at`；30s 周期 `expire_grants` 并触发重认证；单测 `expired_handshake_grant_is_dropped` |
| P1-09 | revoke 未知 NodeId 也写 tombstone，且被撤销节点无法重新准入 | R-3 | **已修** | revoke 未知返回 404；新增 admin `POST /v1/members/{node}/reinstate`；单测 `revoked_member_can_be_reinstated_explicitly` |
| P1-10 | 审批制 Raft controller 启动时 `strict_membership=false`，LSA 授权终生失效 | R-0/S-5 | **已修**（上一轮） | 有 members/revoked/pending 时强制 model 授权；`test-controller-approval-auth.sh` |
| P1-11 | HTTP ACK 比较 `ControllerState.epoch`（恒 0），epoch 发布后全部 409 | R-1 | **已修**（上一轮） | HTTP `/v1/ack` 统一 `record_ack_current`；`test-controller-ack.sh` |
| P1-12 | ACK 命令递增 generation，形成每 2s 全量快照 + Raft 写死循环 | R-2 | **已修**（上一轮） | ACK 不参与 generation；单测 + `test-controller-ack.sh`（idle gen 3→3） |
| P1-13 | IPAM 改址不迁移租约，旧租约到期删除在线成员 | D-3 | **已修**（上一轮） | UpsertMember 迁移/释放旧租约；ExpireLeases 守卫；2 个模型单测 |
| P1-14 | 双 relay 任一不可达 `online().await` 永久挂起启动 | T-0 | **已修**（上一轮） | 10s 超时后继续启动；不可达 relay 探针 11s 就绪 |
| P1-15 | revision bump 复用 `close_peer` 把合法成员加入 blocked | T-2 | **已修**（上一轮） | 拆出 `reconnect_peer`；单测 + IPAM reassign 真实测试 |
| P1-16 | 配置 relay 后丢弃 `peer.addrs`，direct 永不尝试 | T-8 | **已修**（上一轮） | 仅 dual-endpoint 模式强制 pinned relay；roaming 初始 direct |
| P1-17 | `/v1/peers` path/rtt/mtu 建连后不再刷新 | T-7 | **已修**（上一轮） | 2s path watcher；真实 roaming `direct→relay` 可观测 |
| P1-18 | 中转不按下一跳 MTU 检查/回 PTB，异构 MTU 静默丢包 | D-2 | **已修** | transit 超限时向上一跳回 ICMP PTB；单测 `transit_too_big_returns_ptb_to_previous_hop` |
| P1-19 | IPv6 underlay <1296B 时 PTB 不可达、MSS 被 clamp 进黑洞 | D-1 | **已修** | `path_mtu` 不再锁 1280，MSS/PTB 使用真实容量；新增 `test-netns-ipv6-mtu1280.sh`：veth MTU 1280、peer max_datagram=1192 下，1000B ping 0% loss、TCP 1MiB 完整传输 |
| P1-20 | FIB 选中失联下一跳，ECMP 槽黑洞 | D-18 | **已修**（P2 顺带） | `FibEntry::select_where` + dataplane 只选 connected peer |
| P1-21 | `commit_command` 丢弃状态机 apply 结果，多个写端点失败仍 200 | R-4 | **已修** | `CommandResult.changed` + `commit_command` 对 no-op 返回 409；create/update/delete pool、lease、reserve、reassign、approve/deny 等统一生效 |
| P1-22 | IPAM 校验只在 handler，状态机可绕过（duplicate overlay/越界/exclude） | R-5 | **已修（入口层）** | `validate_overlay` 增加 CIDR/range/exclude/quarantine；enroll、approve、reinstate、grants、reserve 均复用；状态机 `overlay_taken` 仍是最后一道防线 |
| P1-23 | member 只配 follower URL 时 snapshot/LSA/enroll 永久 503 | R-6 | **已修** | 新增 `control.failover_urls`；客户端在 503/连接失败时轮换 endpoint；`scripts/test-controller-failover.sh` 真实 3-controller 单机测试 follower→leader 通过 |
| P1-24 | Raft 日志 rotate/reset/legacy 迁移崩溃窗口 | R-7 | **已修（reset）；legacy 迁移删除** | rotate/reset 目录 fsync；reset 先写 `reset.pending` 日志，崩溃后 `LogFiles::open` 自动重放；单测 `log_files_complete_an_interrupted_reset`。legacy `raft-log.json` 迁移已删除（只支持全新部署） |
| P1-25 | LSA 授权在 client_write 前，revoke 与在途 LSA 竞争 | R-8 | **已修** | `ApplyLsa` 在状态机里拒绝 revoked origin；若 LSA 先提交，`RevokeMember` 会删除该 origin 的 LSA。两种提交顺序最终都不会留下已撤销 LSA |
| P1-26 | Raft 初始状态来自各副本本地 config/legacy 文件，副本可分歧 | R-9 | **已修** | Raft 副本从空 model 启动；leader 通过 `CreatePool/ApproveAdmission/MarkSeeded` 复制自己的 bootstrap 种子；旧状态有 members/pools/revoked 时视为已 seed。`test-controller-bootstrap-divergence.sh` 用 3 个不同本地 seed 验证三副本收敛到 leader |
| P1-27 | control endpoint 与 data endpoint 同 NodeId/同 relay，relay 可能把一路置 inactive | T-3 | **已修（设计）** | 数据 endpoint 同时注册 DATA/CONTROL ALPN；`control.endpoint_id` 在有 transport 时直接复用该 endpoint，不再创建同 NodeId 的第二 endpoint；accept 侧按 ALPN 过滤；`test-real-iroh-raft.sh` 通过。relay-only 真实链路仍建议补一条专项测试 |
| P1-28 | 只有 NodeId 较小一侧拨号，单边配置/出站故障时不连接 | T-17 | **已修** | 较小侧立即拨号；较大侧先等 5s，若仍无 link 则也拨号。双向都配置时不会产生重复 role；真实 3 机静态 mesh + 单边 rogue 拒绝通过 |
| P1-29 | 非 Raft controller 重启 generation 归零、config seed 复活 revoked | S-2/S-4 | **弃用** | 单 controller 标记 deprecated，启动告警；generation/seed 持久化列为 P2 |

---

## 2. P2 清单

### 2.1 安全 / 成员 / 配置

| ID | 问题 | 来源 | 状态 |
|---|---|---|---|
| P2-01 | 启动加载 `credential.json` 不验签/不查过期，bootstrap 检查被它满足 | S-1 | **已修**：`load_credential` 后用 `SignedCredential::verify` 校验 network/node/Ed25519/expiry/controller_keys；`cached_credential_signature_expiry_and_trust_anchor_are_enforced` |
| P2-02 | `controller_keys` 大小写敏感字符串比较，大写 hex 导致快照全拒 | S-2 | **已修**：统一 parse 成 `NodeId` 比较；`controller_key_hex_comparison_is_case_insensitive` |
| P2-03 | 静态 overlay 不校验 CIDR/冲突（enroll/grants 两条路径） | S-3 | **已修**：config 校验 control.members 的 CIDR/重复 overlay；enroll/approve/grants/reinstate/reserve 统一 `validate_overlay` |
| P2-04 | `admin_secret` 缺省回落 member secret | S-4 | 已缓解：启动告警；部署必须显式配置 admin_secret 才能完全分权 |
| P2-05 | 非 Raft 快照 epoch 用启动副本，revoke bump 不反映 | S-5 | 弃用 |
| P2-06 | 撤销后本地 LSA DB 不清理，旧路由最多残留 30s | S-6 | **已修**：`apply_members` 写 revoked 集合，link-state 每秒清理 tombstone 的 LSA/签名/floor 并重算 |
| P2-07 | 被撤销节点无法重新审批（reinstate 已补） | S-7 | 已修（P1-09） |
| P2-08 | HMAC 快照共享 secret 即签发权 + 非恒时比较 | S-8 | 开放（legacy 模式） |
| P2-09 | enroll 签名不覆盖 auto/pool/addrs，无 nonce/时间戳 | S-9 | **已修**：Ed25519 payload 改为覆盖 network/node/overlay/zone/auto/pool/addrs/issued_at/nonce 的 JSON；server 拒绝 ±5min 外时间戳和空/超长 nonce（nonce 未做重放缓存） |
| P2-10 | CLI 离线签发临时文件非 O_EXCL/O_NOFOLLOW | S-10 | **已修**：唯一临时名 + `create_new(true)`，不跟随已存在路径/符号链接 |
| P2-11 | LSA 签名载荷未绑定 network_id | S 附注 | **已修**：sign/verify 增加 network 参数，跨网络签名测试拒绝 |
| P2-12 | discovery UDP/mDNS 无认证/无上限/无淘汰 | T-12 | **已修（限流/校验）**：UDP 限制 4KiB、每源 1s 一条、要求 announced addr 含发送方 IP；mDNS 事件每节点 1s 一条；动态 peer 受 P2-35 上限/TTL 约束 |
| P2-13 | 共享 secret 下 admin/member 权限未真正分离 | S-4/R | **已修（生产 fail-closed）**：未配置 `admin_secret` 时生产模式 admin 端点返回 401，不再回退 member secret；单测构建保留 legacy 路径 |

### 2.2 控制面 / Raft / 持久化

| ID | 问题 | 来源 | 状态 |
|---|---|---|---|
| P2-14 | `Ack` 可回退；DenyAdmission 对已有成员无效且 generation 不变 | R-1 | **已修**：ACK 只接受更大的 `(epoch,generation)`；Deny 也移除已批准成员、释放租约、bump revision/generation |
| P2-15 | 非 Raft LSA TTL 忽略配置、legacy members 自授权前缀、无 leader fence | R-2 | 弃用 |
| P2-16 | release/reserve/delete_pool 破坏 member↔lease 不变量 | R-3 | **已修**：member 的 lease 不能直接 release；reserve 会同步 member overlay/revision；delete_pool 即使 force 也拒绝仍有 member lease 的 pool |
| P2-17 | `AllocStrategy` 是死配置；IPv6 探测可能 4096 次失败 | R-4/D-24 | **已修（策略）**：`find_free` 读取 LowestFree/HashProbe；IPv6 两种策略均最多 4096 个候选（大池仍可能穷举失败，属于容量边界） |
| P2-18 | snapshot transfer 只按 total+checksum 去重、先删后验、512MB 预分配、阻塞 IO | R-5 | **已修（关键）**：不再按 total 预分配；去重同时比较 vote/meta；先校验 size/checksum 再删除 transfer；chunk 持久化仍是同步 IO（P3） |
| P2-19 | `install_snapshot` 先改内存后写盘，失败不回滚 | R-6 | **已修**：先原子写 state 文件，成功后才替换内存；WAL 截断失败只告警，重启按 last_applied 跳过旧条目 |
| P2-20 | 动态 membership 吞 add_learner 错误、无 CAS、无 leader hint | R-7 | **已修**：新增 `expected_voters` CAS；新 learner 失败直接返回；follower ForwardToLeader 返回 503 + `x-stellaris-raft-leader` |
| P2-21 | `/v1/status.routes` 不含 controller 路由；读端点不 linearize；member 可见 admin 元数据 | R-8 | **已修**：status 返回 local/member/controller/total 路由；model 对 member 脱敏（隐藏 leases/acks/pools/pending）且先 linearize |
| P2-22 | 非 Raft command log 半行粘连、members/lsas/acks 无 fsync | R-9 | 弃用 |
| P2-23 | 只配 raft client cert 时静默退回 HTTP Raft；raft_bind 临时端口；pending admission 无上限 | R-10 | **已修**：client cert 必须配 server TLS；生产模式 raft_bind 必须显式非 0 端口；pending admissions 上限 256 |
| P2-24 | `/readyz` 对失去 quorum 的旧 leader 仍返回 ready | R-11 | **已修**：leader 必须持有 `last_quorum_acked` 且在 `2×election_timeout_max` 内；单节点/ follower 不受影响 |
| P2-25 | 非 Raft controller 无 quorum/durable generation | S-2 | 弃用（启动告警） |

### 2.3 传输 / 链路状态

| ID | 问题 | 来源 | 状态 |
|---|---|---|---|
| P2-26 | LSA 签名缓存按 origin 无条件覆盖，旧 seq 签名可污染 | T-1 | **已修**：只有被 DB 接受的 LSA 才替换缓存；旧 seq 重放不再覆盖 |
| P2-27 | LSA 无时间戳/过期字段，30s 后可重放复活 | T-2 | **已修（seq floor）**：controller model 与 member link-state 都保留每 origin 最高 seq，过期后旧 seq 不再复活；未新增时间戳字段 |
| P2-28 | 全量 LSA snapshot 先写后 spawn reader，可能流控死锁 | T-3 | **已修**：先启动 reader，再逐帧写 snapshot |
| P2-29 | link-state reader 出错静默，坏帧后单向失联 | T-4 | **已修**：read/accept/pong 错误记录并 close_link/on_down |
| P2-30 | 双 relay 快速清理依赖 `routing.link_state=true` | T-5 | **部分**：新增 1s relay TCP 健康探测、健康候选轮换和 dual relay 首选钉扎；快速清理仍走现有 close/reconnect |
| P2-31 | send 不尝试更大 MTU 的 standby link | T-6 | **已修**：active link datagram 太小则继续尝试 standby；全部太小才报错 |
| P2-32 | accept loop 串行握手/认证，可被慢连接 HOL 阻塞 | T-9 | **已修**：每个 inbound 握手/认证独立 task，accept loop 不再等待 |
| P2-33 | blocked 检查 TOCTOU（认证后/insert 前不复检） | T-10 | **已修**：insert_conn 在连接锁内复检 blocked；close_peer 改为先清 link、再置 tombstone、再清一次，避免锁序死锁 |
| P2-34 | `install_grant` 无 revision 单调，双 link 并发旧凭据可覆盖 | T-11 | **已修**：只接受更高 revision；同 revision 保留已安装 grant；旧 revision 忽略 |
| P2-35 | 动态 peer 无上限/无 TTL/无原子 add_peer | T-12 | **已修**：动态 peer 上限 128、按 NodeId 原子准入、300s 无 link/无刷新淘汰；配置 peer 不计入 |
| P2-36 | inbound peer 未写入 registry，LSA/API 不显示单向连接 | T-13 | **已修**：认证后的 inbound 连接先 upsert 占位 PeerState，再 mark path/connected |
| P2-37 | 快照过滤未连接下一跳后不再补装（已改为 FIB 过滤，保路由） | T-15 | 已修（P1-20 顺带） |
| P2-38 | 控制客户端无 HTTP/iroh 超时，controller 半死卡住续签 | T-16 | **已修**：HTTP connect 5s / total 10s；iroh control request 60s timeout |
| P2-39 | LSA seq 用墙钟，时钟回拨被旧 LSA 挡住；peer.relay_url 未预解析；transport 无 shutdown | T-17 | 开放 |
| P2-40 | 流控/链路心跳参数文档写 2s/7s，代码 1s/4s | T-文档 | 开放（文档） |

### 2.4 数据面 / IPAM / 路由

| ID | 问题 | 来源 | 状态 |
|---|---|---|---|
| P2-41 | 重组表全局 256 条，无 per-peer/字节配额，单成员可占满 | D-1 | **已修**：per-peer 32 条 + 全局 8MiB 缓存上限；单测 `per_peer_reassembly_quota_is_enforced` |
| P2-42 | 分片在 peer/anti-spoof 校验前进入重组表 | D-2 | **已修**：进入重组前校验 mesh network、peer 存在、IP 源地址 grant；非首片/扩展头也按 IP 头提取源 |
| P2-43 | IPv4 重组校验和只算 20 字节，带 options 重组包被内核丢 | D-3 | **已修**：按 IHL 全头重算 checksum；单测带 options |
| P2-44 | IPv4 重组 total_length 截断/越界载荷 | D-4 | **已修**：payload 按 total_length 截断，total>packet/小于 IHL 丢弃；单测 padding |
| P2-45 | IPv6 只拒绝同 offset，不拒绝部分重叠/非 8 字节对齐 | D-5 | **已修**：任意区间重叠拒绝；more 片段 payload 必须 8 字节对齐 |
| P2-46 | IPv6 扩展头在 Fragment 前时绕过应用层重组 | D-6 | **已修**：解析 Hop-by-Hop/Routing/Dest/AH 链定位 Fragment，重组后保留扩展头并修正 Next Header/总长 |
| P2-47 | ACL reject 引用最后一个分片而非重组报文，ICMP 无法关联 | D-7 | **已修**：ACL reject 引用完整重组后的 inner packet，而不是最后一个分片 |
| P2-48 | fragment_cache 无 TTL，满 4096 整表清空 | D-8 | **已修**：ACL fragment cache 30s TTL，过期条目在查找/插入时淘汰 |
| P2-49 | MTU monitor 初值/60s 低通窗口/无 datagram_too_large 指标 | D-9/D-10 | **已修**：初值按当前 max_datagram 计算，保留 60s 下限窗口，新增 mtu_changes/mtu_current/datagram_too_large/mtu_ptb_sent 指标 |
| P2-50 | peer MTU 语义混用（max_datagram vs path MTU） | D-11 | **已修**：`effective_mtu` 与 `path_mtu` 统一按 `max_datagram - HEADER_LEN`；文档标明 PeerState.mtu 是 QUIC application datagram |
| P2-51 | ICMP PTB 对全部 ICMP 不回，`is_icmp_error` 固定偏移 | D-12 | **已修**：按 IPv4 IHL/IPv6 扩展头定位 ICMP；只抑制 ICMP error，Echo 可收 PTB |
| P2-52 | `effective_mtu` 32B 余量与 `path_mtu` 不一致 | D-13 | **已修**：去掉额外 32B，统一 mesh header 开销 |
| P2-53 | 路由回收只在 Drop；macOS 安装失败无日志 | D-14 | **已修**：路由 journal + 启动 orphan 清理覆盖 SIGKILL；macOS add/delete 失败会 warn |
| P2-54 | 逐前缀 fork `ip route`，30s 全量重算 | D-15 | 开放 |
| P2-55 | 替换外部路由后不恢复原路由 | D-16 | **已修**：替换前捕获 `ip route show` 原始行并写 journal，正常移除/下次启动恢复 |
| P2-56 | 路由 owner 用字符串子串匹配 | D-17 | **已修**：`dev`/`proto` 按 whitespace token 精确匹配；单测覆盖 `stellaris0x`/`proto 2400` |
| P2-57 | peer 掉线不撤路由（FIB 已过滤，路由仍保留） | D-18 | **已修（视图）**：RIB 默认隐藏已知 disconnected next-hop；`include_disconnected=true` 可排查；FIB 仍过滤 |
| P2-58 | 运行期 policy 更新后 per-class caps 仍用启动快照 | D-19 | **已修**：egress worker 每次入队读取当前 Policy 的 class caps |
| P2-59 | QoS 分类依赖端口，非首片 DSCP 不一致 | D-20 | **已修**：首片 class 写入 fragment cache，后续无端口分片复用同一 class |
| P2-60 | 出入/中转共用一个 token bucket | D-21 | **已修**：QosDirection::{Inbound,Outbound,Transit} 各自独立 bucket |
| P2-61 | 计数器缺字节/route_miss/ttl/datagram_too_large/per-class | D-22 | **已修**：新增 bytes/route_miss/ttl/datagram_too_large/mtu_ptb/mtu_changes/current/qos_class_limited |
| P2-62 | `burst_bytes < 包长` 时该类永久 100% 丢包 | D-23 | **已修**：容量取 `max(burst, packet)`，首次填满；`qos_byte_shaper_allows_a_packet_larger_than_burst` |
| P2-63 | `AllocStrategy` 死配置；IPv4 线性扫描 O(n²) | D-24/D-26 | **策略已修**：IPv4 LowestFree/HashProbe 生效；性能仍是线性扫描，等 1k+ 规模再优化 |
| P2-64 | `UpdatePool` 可把 CIDR 改到不含现有租约 | D-25 | **已修**：状态机拒绝 CIDR/range/exclude 排除现有 lease 的更新；`update_pool_rejects_stranding_existing_leases` |
| P2-65 | `PathHint`/`set_path_hint` no-op | D-27 | **已修**：`RouteEngine::set_policies` 明确拒绝 `SetPathHint`，不再静默接受 |
| P2-66 | `routes(RouteView::Fib)` 恒空 | D-28 | **已修**：移除空 Fib variant，`/v1/routes?view=fib` 直接走 `fib_view()` |
| P2-67 | 每次路由变更全量克隆 intents + 重建 FIB | D-29 | **指标已加**：`route_intents`/`route_rebuilds`/`route_last_rebuild_seconds` 与 status 字段；增量重建待 benchmark 后再做 |
| P2-68 | `Drain` 忽略 grace_secs | D-30 | **已修**：grace>0 先保留 route 到 expiry，后台到期移除；grace=0 立即删除 |
| P2-69 | ARCHITECTURE/GAPS 与实际实现/测试相反 | D-31/D-32 | **已修**：ARCHITECTURE 标注设计 vs 实现入口；GAPS 测试数字/关联文档更新 |

### 2.5 测试证据 / 脚本

| ID | 问题 | 来源 | 状态 |
|---|---|---|---|
| P2-70 | `test-netns-pmtud-blackhole.sh` 零断言，硬编码已释放主机 | E-A1 | **部分**：强制 `HOST`，校验 baseline >1MB、最终 TOTAL、恢复 HTTP；仍依赖已有 a/r2/b netns 拓扑 |
| P2-71 | `test-raft-persistence.sh` 只打印不断言 | E-A2 | 已修（上一轮） |
| P2-72 | `test-real-dualnic-multipath.sh` RTT/丢包不切换无断言，SKIP 仍 OK | E-A3 | **已修（断言）**：延迟/丢包后必须切换，否则 FAIL；非目标路径明确 exit 2 |
| P2-73 | `test-real-wan-loss-ha.sh` 无 set -e/pipefail，未验证丢包注入 | E-A4 | **已修**：`set -euo pipefail`，检查 `tc qdisc` netem 存在且 ping 实际丢包 |
| P2-74 | `test-linux-netns-ipv6.sh` 三处 `ping || true` | E-A5 | **已修**：三处改为 0% loss 断言，失败即退出 |
| P2-75 | CI debug 构建 vs release 路径、TLS/Docker 路径错配 | E-A6 | 已修（上一轮） |
| P2-76 | 3host HA 只从 leader 断言，无逐副本校验；mTLS 无负向 | E-B | **已修**：写入/故障后逐副本 snapshot 校验；Raft 端口无 client cert 必须握手失败 |
| P2-77 | `test-real-iroh-raft.sh` member 进程不在 PIDS，失败泄漏 | E-B | **已修**：cleanup 杀 `AGENT_PID`；follower 拒绝日志缺失即失败 |
| P2-78 | `test-real-static-mesh.sh` rogue 断言死代码/无第 3 项验证 | E-B | **已修**：删除死断言，ping 断言 0% loss |
| P2-79 | `test-real-ipam.sh` 假定分配顺序 | E-B | **已修**：从 credential 收集地址并断言唯一/在 CIDR 内；ping/restart/reassign/revoke 全用实际地址 |
| P2-80 | 多个脚本 `ping -c 2` 只看退出码，非 0% loss 断言 | E-B | **已修**：3host overlay/IPv6/static/HA 关键 ping 断言 0% loss |
| P2-81 | PMTUD 三个脚本拓扑不可复现/`-M dont` 语义误读 | E-A/E-C | 开放（`-M dont` 已复核为“不置 DF”，不是 bug） |
| P2-82 | 脚本端口/目录冲突（5801/5900/47001/opt 路径） | E-C | 开放 |
| P2-83 | 3host overlay/IPv6 不做 loss/path/connected 断言 | E-B | **已修**：每台断言 peers 全部 connected 且有 path，ping 0% loss |
| P2-84 | legacy `raft-log.json` 迁移无 marker：崩溃后可能只读新目录、丢失 vote/committed | R-7 | **不适用（已删除）**：只支持全新部署；移除 legacy `raft-log.json` 迁移代码及测试，新 state_dir 直接使用分段日志 |

> 说明：`-M dont` 在 iputils 里是“不设置 DF”，因此原脚本的 2000B ping 确实会
> 本地分片，evidence-review 的“DF 假绿”判断是误报；本轮已实测 0% loss。

---

## 3. 本轮修复的横切设计

1. **签名/可信输入统一**：HTTP LSA 与 iroh LSA 都验 Ed25519；Snapshot/Manifest 的
   签名载荷包含 `revoked` 和成员 revision；成员端所有 controller 输入先验签再应用。
2. **单调 floor 持久化**：`control-state.json` 保存每节点 revision、snapshot floor、
   manifest floor；重启后旧快照/旧 manifest/旧凭据不能复活。
3. **撤销闭环**：controller tombstone → 签名快照/清单 → 成员 floor+close →
   旧凭据 revision/expiry 双重拒绝 → 管理员显式 reinstate。
4. **多跳拓扑**：成员用 controller 签名成员表安装 grant；SPF 只信双向 link。
5. **MTU/转发**：FIB 只选 connected 下一跳；transit 超下一跳 MTU 回 PTB；
   IPv6 可用 MTU 不再被 1280 下限掩盖。
6. **测试**：新增/修复单测覆盖签名、撤销、floor、SPF、transit PTB、MTU、grant expiry、
   reinstate；真实 3 机测试见 §4。

---

## 4. 真实环境测试矩阵（新 3 台）

主机：`47.112.160.125`（10.0.0.99）、`47.112.188.27`（10.0.0.97）、
`120.77.233.189`（10.0.0.95），同 VPC 10.0.0.0/24，公网 5689–6000 开放。

| 测试 | 结果 |
|---|---|
| `cargo test --workspace` | 248 local passed / 0 failed / 2 ignored；10.42 release controller 23、routing 14、transport 7 通过 |
| 3 机 controller HA + mTLS + failover | **通过**（leader 1→2，snapshot/failover 正常；test-real-3host-ha.sh） |
| 3 机 IPv4 TUN overlay | **通过**（3/3、1000B/2000B 各 3/3，0% loss） |
| 3 机 IPv6 TUN overlay | **通过**（1200B 3/3，0% loss） |
| 3 机 IPAM + 热改址 + 撤销 | **通过**（.1→.9 热切换、旧地址 quarantine、撤销后剩余成员互通；test-real-ipam.sh） |
| HTTP LSA 签名 | **单测通过**（未签名 403、签名 200、篡改 403）；真实 IPAM 中 agent 走默认拒绝未签名配置并通过 |
| 审批制 LSA 授权 | **通过**（rogue/越权 403，自身 overlay 200；test-controller-approval-auth.sh） |
| ACK epoch / idle generation | **通过**（正确 epoch 200、陈旧 409、idle gen 3→3；test-controller-ack.sh） |
| manifest/snapshot 重放 | **单测通过**（floor 持久化、旧 epoch/generation 拒绝） |
| follower URL failover | **通过**（member 初始指向 follower，轮换到 leader；test-controller-failover.sh） |
| iroh control 与 data 共用 endpoint | **通过**（test-real-iroh-raft.sh；不再创建同 NodeId 的第二 endpoint） |
| IPv6 over 1280B underlay | **通过**（peer max_datagram=1192，TCP 1MiB 完整；test-netns-ipv6-mtu1280.sh） |
| Raft bootstrap 配置分歧 | **通过**（三副本不同本地 seed 收敛到 leader；test-controller-bootstrap-divergence.sh） |
| P2 批次单测 | **通过**（cached credential、controller key 大小写、QoS 超 burst、UpdatePool 租约） |
| P2-01/02 真实进程 | **通过**：有效 credential 启动后 `/v1/status.credential` 非空；篡改签名后为空；`controller_keys` 用大写 hex 仍能验签 |
| P2-38 真实进程 | **通过**：假 controller 接受连接后挂起，agent 10s 内报 `TimedOut` 并重试 |
| P2-64 真实 API | **通过**：pool 缩到不含现有 lease 返回 409；合法 range 更新 200 |
| 新 3 机回归 | **通过**：HA、IPAM、静态 mesh、3host overlay、roaming（direct→relay）、netns TUN/IPv6/1280B/3node/exit-NAT/ACL |
| P2-14 ACK/Deny | **通过**：`test-controller-ack.sh`；单测 stale ACK 不回退、Deny 已批准成员会 bump |
| P2-18/19 snapshot | **通过**：`test-controller-raft-3node.sh` snapshot/failover/crash-recovery + 现有 chunk/checksum/install 单测 |
| P2-24 quorum readyz | **通过**：`test-controller-quorum-ready.sh` 停 2 个 follower 后 leader 503，恢复后 200 |
| P2-26/27 LSA replay | **通过（单测）**：controller seq floor 过期后拒绝旧 seq；签名缓存只随被接受的 LSA 更新 |
| P2-41/48 reassembly | **通过**：netns reassembly + `per_peer_reassembly_quota_is_enforced`；fragment cache 30s TTL |
| P2-84 legacy WAL | **删除**：只支持全新部署，不再有 legacy `raft-log.json` 迁移路径 |
| P2-09/11/34 安全 | **通过**：enroll payload 字段绑定单测、LSA 跨 network 拒绝、grant revision 单测；IPAM/HA 真机走新 enroll/LSA |
| P2-20 membership CAS | **通过**：`test-controller-membership-cas.sh` leader stale CAS 409，follower 503 + leader header |
| P2-28/29/32 传输 | **通过**：3host overlay/static/roaming、17MiB iroh snapshot、link-state reader 正常 |
| P2-42..46 重组 | **通过**：netns reassembly + IPv4 options/padding、IPv6 overlap/对齐/扩展头单测 |
| P2-12/35 discovery/动态 peer | **通过**：netns UDP/mDNS discovery；静态 mesh/roaming 回归 |
| P2-13 权限分离 | **通过**：无 admin_secret 时 member 调 `/v1/ipam/leases` 返回 401，`/v1/model` 不含 leases |
| P2-21 model 脱敏/linearize | **通过**：member 读取的 model 无 leases/acks/pools/pending；status 含 local/member/controller 路由数 |
| P2-23 raft_bind/TLS | **通过**：raft_dir 无 raft_bind 启动失败；client cert 单独配置被 config 拒绝 |
| P2-16 IPAM 不变量 | **单测 + 409**：release 被拒、force delete member pool 被拒 |
| P2-06/36/47 | **通过**：撤销清理单测路径、inbound registry、ACL reject 完整重组包 |
| P2-85 routes/policy 原子持久化 | **已修**：`write_atomic`（临时文件+fsync+rename）；routes/policy 不再可能留下截断 JSON |
| P2-86 relay Phase 1 | **已修（基础）**：1s TCP 健康探测（3 次失败 down）、健康候选轮换、dual relay 首选钉扎、`/v1/status.relays` + relay metrics；真 multipath 仍未做 |
| P2-87 路由持久化错误 | **通过**：10.42 只读 state_dir 下 `POST /v1/routes` 返回 500 `PERSISTENCE`，`route_persist_failures_total=1` |
| P2-88 AllocStrategy | **通过**：10.42 release controller_model 23 tests（含 IPv4 LowestFree/HashProbe、IPv6 LowestFree） |
| P2-57/65/67 | **通过**：API RIB disconnected 过滤测试、PathHint 拒绝单测、route rebuild metrics 单测 |
| OS 路由接管 | **通过**：`test-linux-route-takeover.sh`（10.42）foreign route 捕获/journal、kill -9 后恢复原 gateway、orphan proto-240 清理 |
| Relay Phase 1 | **通过**：10.42 release `transport::tests`（dual relay failover、relay probe、候选健康）；本机 1pps 假 relay 标 down 后 `/v1/status.relays=false`、metrics 增长 |
| 原子持久化 | **通过（单测）**：routes/policy 临时文件 + fsync + rename，无 `.tmp` 残留 |
| 10.0.10.42 额外验证 | **通过**：Ubuntu 22.04/glibc 2.35 本机构建后，netns QoS/drain/route takeover/IPv6；relay 专项 release tests |
| MTU/PTB 批次 | **通过**：IPv6/1280 underlay TCP 1MiB；3host overlay 2000B 分片 ping 0% loss；reassembly 双向 |
| QoS/指标批次 | **通过**：`test-netns-qos-runtime.sh`：1pps 限速→1 包、runtime PUT 后 5/5、方向 bucket 独立、`qos_class_limited` 计数；单测覆盖分片 class/超大 burst |
| Drain grace e2e | **通过**：`test-controller-drain-grace.sh` grace=2s 时路由保留 2s 后删除 |
| P2-03/66/68/69 | **通过**：overlay 校验单测、Fib API 回归、drain grace 单测、文档更新 |
| 3 机静态 mesh + 单边 rogue | **通过**（6 方向 connected/ping；较大 NodeId 侧 5s 后补拨号，rogue 被 allowlist 拒绝） |
| 撤销后旧凭据/新成员 | **单测通过**（revoked tombstone 对未见节点设 floor+close；reinstate 后恢复） |
| netns 套件 | **16/16 通过**（route-safety、acl-reject、reassembly、tun、3node、3node-controller、ipv6、nat44、nat66、mdns、discovery、raft-tls、raft-membership、iroh-large、persistence；3node-controller/ipv6 需 12–14s 收敛等待） |

---

## 5. 结论与下一轮

- 本轮把安全边界上最危险的 P1 闭环：HTTP LSA 签名、撤销持久化、manifest 重放、
  预认证帧上限、link 竞态、多跳授权、LSA 双向校验、凭据过期重检、reinstate、
  中转 PTB、FIB 过滤、非 Raft deprecated 告警；并把 `commit_command` 的 no-op
  统一改为 409、IPAM range/exclude/quarantine 校验放到所有入口。
- 真实 3 机与 netns 回归均通过；本轮新增 9 个单测/回归断言（HTTP LSA 签名、
  撤销 tombstone、control floor 持久化、reinstate、transit PTB、IPv6 path MTU、
  单边 link SPF、grant expiry、no-op 409、IPAM range/exclude）。
- **P1 清单已全部闭环**；本轮 P2 批次目标项均已处理，legacy WAL 迁移明确不支持。
  （`commit_command` changed/409、IPAM 入口校验、follower URL failover 已补齐。）
- 非 Raft 按用户决定标记 deprecated，不再投入 P1 级修复；启动日志会明确告警。
