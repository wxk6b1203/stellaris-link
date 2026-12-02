# 控制面压测方案（ip netns，不用 Docker）

> 状态：**方案，未执行**。用裸机上的 `ip netns` 起大量节点，不需要容器。
> 关联：[CONTROL-PLANE-SCALING.md](CONTROL-PLANE-SCALING.md)、[TEST-RESULTS.md](TEST-RESULTS.md)、[GAPS.md](GAPS.md)、[MULTICAST.md](MULTICAST.md)

## 0. 目的

1. 验证或证伪 [CONTROL-PLANE-SCALING.md](CONTROL-PLANE-SCALING.md) §1 的推算：两种模式的稳态控制面开销按 N³ 增长。
2. 找出当前实现的拐点，给出"最大支撑节点数"（判定标准见 §7）。
3. 作为 CONTROL-PLANE-SCALING.md 实施前后的对照基线：同一套脚本跑两轮，直接比较。

目前只在 4 台真实主机和 3 个 netns 上验证过功能。下面所有预期数字都是推算，允许有两倍左右的偏差，这正是要压测的原因。

## 1. 预期数字（待验证）

P2P 链路状态模式，稳态，每个节点：

| N | 收包/秒 | 接收带宽 | CPU | 全网合计核数 |
|---|---|---|---|---|
| 10 | 18 | 0.2 Mbps | 可忽略 | 0.1 |
| 25 | 120 | 2.6 Mbps | 0.02 核 | 0.5 |
| 50 | 490 | 20 Mbps | 0.1 核 | 5 |
| 100 | 1,980 | 160 Mbps | 0.35 核 | 35 |
| 150 | 4,470 | 540 Mbps | 1 核 | 150 |
| 200 | 7,960 | 1.3 Gbps | 2.3 核 | 460 |

controller 模式（单个 controller）：

| N | 快照大小 | controller 出口带宽 | Raft 写入 |
|---|---|---|---|
| 25 | 55 KB | 5.5 Mbps | 15 条/秒 |
| 50 | 190 KB | 39 Mbps | 30 条/秒 |
| 100 | 720 KB | 290 Mbps | 60 条/秒 |
| 150 | 1.6 MB | 950 Mbps | 90 条/秒 |
| 200 | 2.8 MB | 2.2 Gbps | 120 条/秒 |

验证方法：对每个 N 取稳态的每节点接收字节数，在双对数坐标下拟合 `log(字节) = k·log(N) + c`。现状预期 k ≈ 3；改造后 P2P 稳态预期 k ≈ 2（续约流量是 (N-1)/10 × 100N 字节）。

## 2. 环境要求

### 2.1 主机

每节点内存按 100 MB 估。主机数量按阶段给，不够就只跑到可行的那一档，并在结果里注明。

| 阶段 | 节点分布 | 单台规格 | 主机间网络 |
|---|---|---|---|
| 冒烟、N ≤ 25 | 1 台 | 4 核 8 GB | 不需要 |
| N = 50 | 2 台，各 25 节点 | 8 核 16 GB | 1 Gbps |
| N = 100 | 4 台，各 25 节点 | 16 核 16 GB | ≥ 10 Gbps |
| N = 150 | 8 台，各约 19 节点 | 16–32 核 16 GB | ≥ 25 Gbps |
| N = 200 | 8 台，各 25 节点 | 64 核 32 GB | ≥ 40 Gbps |

- 主机间网络是按"每台主机上所有节点的跨主机控制流量之和"估的。N=200 时每台约 28 Gbps。万兆网卡在这个档位会先被 LSA 洪泛打满，这本身就是一个结论。
- controller 模式另加 1 台专用主机跑 controller（4 核 8 GB），这样 controller 的 CPU 数字不受节点干扰。3 节点 HA 用例再加 2 台。
- 改造落地后重跑时，同样阶段需要的资源少得多：N = 200 用 4 台 8 核就够。
- 所有主机同一架构（x86_64）、内核 ≥ 5.x、可从控制机 SSH 以 root 登录。

### 2.2 每台主机的系统准备

```bash
sysctl -w net.ipv4.ip_forward=1
sysctl -w fs.file-max=1048576
# 启动 agent 前在同一 shell 里执行
ulimit -n 65535
# 时钟同步：收敛时间要跨主机比较，需要 chrony 或 ntpd 处于 synced 状态
chronyc tracking
# 工具
apt-get install -y iproute2 curl jq python3 iperf3 bc rsync chrony
```

- 测量期间主机上不要跑其他负载，否则 CPU 数字被污染。
- 关闭或放行防火墙：`firewalld` 会把 `FORWARD` 链设成 drop，至少保证 `br-st` 进出的流量被接受。
- 不需要 Docker。

### 2.3 构建与分发

- 在其中一台上用仓库固定的工具链构建：
  ```bash
  cargo build --release -p stellaris-agent -p stellaris-controller -p stellaris-cli
  ```
- 把 `target/release/` 下的 `stellaris-agent`、`stellaris-controller`、`stellaris` 分发到每台主机的 `/opt/stellaris/`。
- 实施改造后重新构建再跑第二轮；两轮使用同一套脚本，只换二进制。

## 3. 拓扑

### 3.1 编址

| 用途 | 网段 | 规则 |
|---|---|---|
| overlay | `10.30.0.0/16` | 节点 i（全局编号 1..N）→ `10.30.$((i/256)).$((i%256))` |
| underlay，主机 h（0 起） | `10.$((200+h)).0.0/16` | 节点 i → `10.$((200+h)).$((i/256)).$((i%256))/16` |
| 网桥上的主机地址 | 同上 | `10.$((200+h)).0.254`，作为 netns 的默认网关 |
| 主机的对外地址 | 记作 `U_h` | 云内网或物理网卡地址 |
| UDP 端口 | `P_i = 20000 + i` | netns 内监听端口，方式 B 下同时是主机上的映射端口 |
| API 端口 | 7100 | 每个 netns 内 |

节点到主机的映射：`h = (i-1) % H`。节点编号全局唯一，netns 名用 `n<i>`。主机数不超过 10 时 `200+h` 落在 200 到 209，下文把 `10.$((200+h)).0.0/16` 简写成 `10.20<h>.0.0/16`。

### 3.2 两种跨主机互通方式

**方式 A：直连路由。** 每台主机加一条到其他主机 underlay 网段的路由：

```bash
ip route add 10.$((200+k)).0.0/16 via U_k    # 对每台其他主机 k
```

`advertise` 写 `10.$((200+h)).0.<i>:<P_i>`。适合同一个二层里的物理机，或者允许自定义路由的 VPC。要求网络不按源地址过滤。

**方式 B：端口映射，默认。** 每个节点在它的主机上占一个 UDP 端口，由主机做目的地址转换，出方向做源地址转换：

```bash
iptables -t nat -A PREROUTING  -d U_h -p udp --dport P_i -j DNAT --to-destination 10.$((200+h)).0.<i>:P_i
iptables -t nat -A POSTROUTING -s 10.$((200+h)).0.0/16 ! -d 10.$((200+h)).0.0/16 -j MASQUERADE
```

`advertise` 写 `U_h:P_i`。与云厂商无关，在哪都能用，顺带验证了静态端口映射下的直连。云主机的安全组要放行 UDP `20001`–`20000+N`。

每个 netns 都需要默认路由：`ip netns exec n<i> ip route add default via 10.$((200+h)).0.254`。

### 3.3 搭建命令

每台主机执行一次（`<nodes>` 是分配给这台主机的节点编号）：

```bash
ip link add br-st type bridge && ip link set br-st up
ip addr add 10.$((200+h)).0.254/16 dev br-st
for i in <nodes>; do
  ip netns add n$i
  ip link add v$i type veth peer name p$i
  ip link set p$i master br-st up
  ip link set v$i netns n$i
  ip netns exec n$i ip link set lo up
  ip netns exec n$i ip link set v$i up
  ip netns exec n$i ip addr add 10.$((200+h)).0.$i/16 dev v$i
  ip netns exec n$i ip route add default via 10.$((200+h)).0.254
done
```

主机侧的对端接口 `p<i>` 的统计就是节点的收发，方向相反：`p<i>` 的 `tx_bytes` 是节点**收到**的字节。采集时读它即可，不需要进 netns。

### 3.4 清理

```bash
for i in <nodes>; do ip netns del n$i; done
ip link del br-st                  # 连带删除所有 veth 的主机侧
iptables -t nat -F                 # 方式 B；执行前确认 nat 表里没有其他规则
```

## 4. 配置生成

### 4.1 P2P 链路状态模式

分两步：先生成不含 `[[peers]]` 的配置，用 `stellaris-agent --config <文件> --print-id` 取到每个节点的 NodeId，再给每个节点追加其余 N-1 个节点的 `[[peers]]`。全互联用静态 peer 列表写死，收敛时间才有确定性。

```toml
[node]
name = "n<i>"
state_dir = "/var/tmp/stellaris-stress/state/<i>"
overlay_ip = "10.30.0.<i>"

[network]
name = "stress"
cidr = "10.30.0.0/16"

[network.auth]
mode = "static"

[transport]
relay_urls = []
disable_relay = true
listen_port = <P_i>
advertise = ["U_h:<P_i>"]              # 方式 A 改为 ["10.20<h>.0.<i>:<P_i>"]

[routing]
link_state = true

[dataplane]
enabled = true
tun_name = "stellaris0"
mtu = 1280

[multicast]
enabled = true

[api]
bind = "10.20<h>.0.<i>:7100"
token = "<admin-token>"
read_token = "<read-token>"

# 对每个 j ≠ i 追加一段
[[peers]]
name = "n<j>"
endpoint_id = "<NODE_ID_j>"
overlay_ip = "10.30.0.<j>"
addrs = ["U_hj:<P_j>"]
```

说明：

- 必须关闭 relay，否则 iroh 会去连公网 relay。
- API 绑定在非回环地址上，所以必须配置 `api.token`；采集用只读 token。
- 组播保持默认（开启、`snooping = false`），与旧版本兼容。
- 启动时固定 `TOKIO_WORKER_THREADS=4`，避免上百个节点线程超订。在 N=50 额外跑一次不限制线程的对照，量化这项影响。

### 4.2 controller 模式

controller 用单节点 Raft（这样 WAL、ReadIndex 都走真实路径）。配置骨架：

```toml
[node]
name = "ctrl"
role = "controller"
state_dir = "/var/tmp/stellaris-stress/ctrl/state"
overlay_ip = "10.30.0.254"

[network]
name = "stress"
cidr = "10.30.0.0/16"

[control]
bind = "0.0.0.0:46000"
secret = "<ctrl-secret>"
raft_dir = "/var/tmp/stellaris-stress/ctrl/raft"
raft_id = 1
raft_bind = "0.0.0.0:46001"
raft_secret = "<raft-secret>"
raft_bootstrap = true
iroh_port = 46002

[api]
bind = "0.0.0.0:46003"
token = "<admin-token>"
read_token = "<read-token>"

# 对每个成员追加一段，预先注册
[[control.members]]
node_id = "<NODE_ID_i>"
overlay_ip = "10.30.0.<i>"
capabilities = ["member"]
```

成员配置与 §4.1 相同，去掉 `[[peers]]` 和 `[network.auth]`，`[transport]` 的端口换成每个成员自己的，并加上：

```toml
[control]
url = "http://U_c:46000"
secret = "<ctrl-secret>"
discover_members = true
```

成员通过快照自动发现并两两建连，不需要静态 peer 列表。3 节点 HA 用例按 `scripts/test-controller-raft-3node.sh` 的方式生成三个 controller，需要 mTLS 时参照 `scripts/test-controller-raft-tls-3node.sh`。

### 4.3 启动

```bash
ip netns exec n<i> env TOKIO_WORKER_THREADS=4 /opt/stellaris/stellaris-agent \
  --config /var/tmp/stellaris-stress/conf/<i>.toml > /var/tmp/stellaris-stress/log/<i>.log 2>&1 &
echo $! > /var/tmp/stellaris-stress/run/<i>.pid
```

稳态用例按随机顺序启动，间隔 50ms；加入用例（§6.2）单独一次启动一个。

## 5. 度量与采集

### 5.1 指标

| 指标 | 来源 | 频率 |
|---|---|---|
| 进程 CPU 时间、RSS、线程数、fd 数 | `/proc/<pid>/{stat,status}` | 5 秒 |
| 节点 underlay 收发字节、包数 | `/sys/class/net/p<i>/statistics/{tx,rx}_{bytes,packets}` | 5 秒 |
| 连接数、FIB 条数、generation | `GET /v1/status` 的 `peers.connected`、`routes.fib`、`generation` | 稳态 5 秒，收敛用例 0.5 秒 |
| 每个对端的连接状态与 RTT | `GET /v1/peers` | 收敛用例 0.5 秒 |
| 可用路由 | `GET /v1/routes`（默认视图隐藏下一跳已断开的路由） | 收敛用例 0.5 秒 |
| controller：快照大小与耗时 | `curl -w '%{size_download} %{time_total}'` | 1 秒 |
| controller：Raft 日志增长 | `GET /metrics` 的 `stellaris_controller_raft_last_log_index` 差分 | 5 秒 |
| 日志里的 WARN、ERROR 行数 | `grep -c` | 每个用例结束时 |
| 主机：负载、conntrack 条目数 | `/proc/loadavg`、`/proc/sys/net/netfilter/nf_conntrack_count` | 5 秒 |

- 稳态阶段没有业务流量，underlay 上的字节全部按控制面计。数据面用例里用前后差分扣除。
- 现状没有应用层的 LSA 计数器，基线只能靠字节数和 CPU。CONTROL-PLANE-SCALING.md §8 的计数器加上之后，第二轮可以直接读 LSA 和快照次数。

### 5.2 采集方式

- 控制机通过 SSH 并行调度。每台主机本地跑采集循环，写 CSV 到 `/var/tmp/stellaris-stress/<run>/host-<h>/`，用例结束后 `rsync` 回控制机。
- 采集循环只读主机侧的 `/sys` 和 `/proc`，不要在循环里执行 `ip netns exec`，它本身有几十毫秒的开销。
- API 请求带 `authorization: Bearer <read-token>`。N=200 时每秒 200 个请求本身有开销，稳态阶段把 API 采样降到 5 秒一次。
- 时间戳统一用 UTC 纪元（`date +%s.%N`）。跨主机的时间只用于秒级结论，主机之间要求时钟同步。

## 6. 用例

每个 N 都跑 6.1 到 6.4；controller 模式另跑 6.5；最后在通过判定的最大 N 上跑 6.6。

### 6.1 稳态开销

1. 启动全部节点，等 3 分钟让连接和 LSA 稳定。
2. 采样 10 分钟。
3. 记录每个节点的 CPU（核）、收发 Mbps、包/秒的均值和最大值；controller 模式另记 controller 的 CPU、RSS、快照大小与耗时、出口带宽。

输出：每节点开销随 N 的曲线，与 §1 对比，并拟合指数 k。

### 6.2 收敛

**单节点退出。** 选一个普通节点 X：

```bash
ssh host_x 'date +%s.%N; kill -9 $(cat /var/tmp/stellaris-stress/run/<X>.pid)'
```

在其余所有节点上每 0.5 秒采样，持续 60 秒，各记两个时间点：

- **隐藏**：X 的 `/32` 从默认的 `/v1/routes` 视图里消失，即下一跳已断开、不再被转发使用；
- **移除**：X 的 `/32` 从 `view=fib` 里消失，即 LSA 已老化。

从杀掉 X 到"隐藏"的时间就是故障收敛时间；"隐藏"到"移除"之间是失效节点仍在 FIB 里的窗口。两个模式的老化时间都是 30 秒。

**单节点加入。** 预先生成节点 N+1 的配置并把它追加到其他节点的 peer 列表后重启全网，再单独启动它。记录：

- 新节点自己的 `peers.connected` 达到 N 的时间；
- 其余每个节点的 `/v1/routes` 里出现 N+1 的 `/32` 的时间（p50、p95、最大）。

P2P 模式下其余节点需要先与它建连才会把它写进自己的 LSA，这个用例能看出建连风暴的影响。

**批量重启。** 同时 `kill -9` 20% 的节点，2 秒后原样重启（保留 `state_dir`）。每秒采样，直到全网每个节点 `peers.connected == N-1` 且 `routes.fib` 不少于 N-1，最长等 5 分钟。记录恢复时间，以及期间每节点流量的尖峰——广播通道 `Lagged` 后的全量 LSDB 重推会在这里表现为尖峰。

**网络分区（可选）。** 用 iptables 在两台主机之间丢弃 underlay 流量 60 秒后恢复，观察两侧的路由变化和恢复后的收敛。

### 6.3 数据面

在 N = 10、50、100、150 各做一轮，每项重复 3 次取中位数：

| 项目 | 命令 | 组别 |
|---|---|---|
| 时延与丢包 | `ip netns exec n<i> ping -c 1000 -i 0.02 -q 10.30.0.<j>` | 同主机两节点；跨主机两节点 |
| TCP 单流 | `iperf3 -c 10.30.0.<j> -t 20 -P 1` | 同上 |
| TCP 8 流 | `iperf3 -c 10.30.0.<j> -t 20 -P 8` | 同上 |
| UDP 200 Mbps | `iperf3 -c 10.30.0.<j> -u -b 200M -t 20` | 同上 |

服务端：`ip netns exec n<j> iperf3 -s -B 10.30.0.<j>`。

同时起 10 对跨主机节点做 TCP 单流，测聚合吞吐。吞吐和时延的结论只采用跨主机那一组；同主机一组只用来比较每包成本随 N 的变化。

### 6.4 广播风暴

一个节点以 500 pps 向 `255.255.255.255:9999` 发 60 秒（沿用 `scripts/mcast_client.py` 的 `send-v4`），这是默认的本机限速值。N=200 时发送端要发出 500 × 199 份。

记录：发送端的 CPU 和 `mcast_copies`；接收端的 `mcast_delivered`、`mcast_peer_limited`；期间同时做一次跨主机 ping 的时延。广播流量计入 underlay 字节，与稳态分开统计。

### 6.5 controller 专项

- **快照大小与耗时**：对 `/v1/snapshot?node=<NODE_ID_i>` 每秒采样一次，持续 1 分钟，请求头带 `x-stellaris-secret`。
- **Raft 写入速率**：`stellaris_controller_raft_last_log_index` 每秒的增量，与 §1 的"N/10 条 LSA 加 N/2 条 ACK"对照。
- **ReadIndex 成本**（为 CONTROL-PLANE-SCALING.md §5.5 提供数据）：把成员的轮询间隔临时改成 1 秒再测一轮快照耗时，看耗时是否随请求数明显上升。
- **leader 切换**：3 节点 HA 下 `kill -9` leader，记录成员恢复拉取快照的时间。成员日志里会先出现 503 和 leader 提示，再恢复。

### 6.6 长稳

在通过判定的最大 N 上运行 2 小时，每 5 秒采样。检查 RSS、fd 数、线程数的趋势，generation 是否漂移，WARN 和 ERROR 的数量。

### 6.7 实施后对照

CONTROL-PLANE-SCALING.md 落地后，用同一套脚本和同样的阶段重跑。额外验证三个点：

1. 稳态指数从约 3 降到约 2，且 P2P 每节点收到的 LSA 帧数接近 (N-1)/10 每秒。
2. 稳态下 generation 不变，`snapshot_not_modified` 占快照请求的比例接近 100%。
3. 混版本：留一个节点跑旧二进制，确认它到新版本 origin 的路由在 30 分钟内不老化，并且新节点在它每 5 秒一次的序号递增下不重算路由（`spf_runs` 不随之增长）。

## 7. 判定标准

"支撑 N 个节点"指在 N 下同时满足：

1. 稳态每节点 CPU 不超过 0.2 核；
2. 稳态每节点控制面流量不超过 20 Mbps；
3. 单节点退出后，其余节点在 10 秒内（p95）隐藏它的路由；
4. 单节点加入后 10 秒内（p95）全网出现它的路由；
5. 跨主机一对节点的 TCP 吞吐不低于 N=10 时的 80%；
6. 长稳 2 小时 RSS 增幅小于 20%，没有 ERROR。

**最大支撑节点数是满足全部条件的最大 N。** 结果里同时列出每一条最先失效的 N，这样能看出是哪一项先到头。阈值是建议值，可以按部署目标调整。

按 §1 的推算，现状下 P2P 模式会在 50 到 100 之间先撞上第 1、2 条；改造后预期能过 200。

## 8. 执行流程

1. 准备主机（§2），确定互通方式（A 或 B）。
2. 构建并分发二进制（§2.3）。
3. 冒烟：跑一遍现有的 `scripts/test-linux-netns-3node.sh`，确认主机环境没问题。
4. 按阶段从 N=10 开始，每个阶段：搭拓扑（§3.3）→ 生成配置（§4）→ 启动并等收敛 → 依次跑 6.1、6.2、6.3、6.4，controller 模式再跑 6.5 → 取回 CSV → 清理（§3.4）。
5. 在通过判定的最大 N 上跑 6.6。
6. 结果汇总写入 [TEST-RESULTS.md](TEST-RESULTS.md) 新章节（模板见 §9）。原始 CSV 保留在控制机的运行目录里，不入库。

耗时：搭拓扑和启动约 5 分钟，稳态 13 分钟，收敛约 10 分钟，数据面约 15 分钟，每个阶段约 45 分钟；controller 模式每阶段再加 30 分钟；长稳 2 小时。全部阶段加排障约 1.5 到 2 天。

## 9. 结果记录模板

### 9.1 稳态

| N | 模式 | 每节点 CPU（均值/最大，核） | 每节点带宽（均值/最大） | 拟合指数 k | 备注 |
|---|---|---|---|---|---|

### 9.2 收敛

| N | 用例 | p50 | p95 | 最大 | 备注 |
|---|---|---|---|---|---|

### 9.3 数据面

| N | 组别 | ping p50 / p99 | TCP 单流 | TCP 8 流 | UDP 丢包 |
|---|---|---|---|---|---|

### 9.4 controller

| N | 快照大小 | 快照耗时 p50 / p95 | controller CPU | Raft 写入/秒 |
|---|---|---|---|---|

### 9.5 结论

- 最大支撑节点数：P2P 模式 __，controller 模式 __。
- 最先失效的条件：__。
- 与预期（§1）的偏差及解释。

## 10. 注意事项

- **同主机数字的含义**：同一台主机上的节点只能反映控制面开销和每包成本。吞吐和时延的绝对值没有参考价值，那部分只用跨主机一组。
- **conntrack**：方式 B 会经过 NAT。每台主机的表项数约为本机节点数乘以远端节点数，N=200 时每台四五千条，默认上限够用，采集时顺便记录。
- **文件描述符**：每个节点约有 N 到 2N 个 QUIC 流。启动前 `ulimit -n 65535`。
- **命名冲突**：netns 名带全局编号，underlay 网段用 `10.200.0.0/16` 起，通常不会和现有路由冲突；执行前用 `ip route` 确认。
- **关闭 relay**：配置里必须 `relay_urls = []` 和 `disable_relay = true`。
- **采集的开销**：采样循环里不要进 netns；API 采样频率在 N=200 时降到 5 秒。
- **可能先出问题的地方**，出现时在结果里注明：广播通道容量只有 256，落后方会重推整个 LSDB；启动时 N² 个连接同时建连；动态 peer 300 秒过期后的重连；数据面每个包克隆 `PeerState`。

## 11. 脚本清单（待实现）

放在 `scripts/stress/` 下，由控制机通过 SSH 调用。

| 脚本 | 职责 |
|---|---|
| `common.sh` | 主机列表、编址规则、SSH 并行执行 |
| `setup-topology.sh` | §3.3 的网桥、veth、netns、路由、NAT 规则 |
| `gen-configs.sh` | §4 的两阶段配置生成 |
| `launch.sh` / `stop.sh` | 按 pid 文件启动、停止 |
| `collect.sh` | §5.1 的采样循环，写 CSV |
| `steady.sh` | §6.1 |
| `converge.sh` | §6.2 的退出、加入、批量重启 |
| `dataplane.sh` | §6.3 |
| `storm.sh` | §6.4 |
| `controller.sh` | §6.5 |
| `soak.sh` | §6.6 |
| `teardown.sh` | §3.4 |
| `report.py` | 汇总 CSV，生成 §9 的表和拟合指数 |

## 12. 需要提供的输入

- 每个阶段可用的主机：SSH 目标、核数、内存、对外地址 `U_h`。
- 互通方式选 A 还是 B；云主机的话安全组放行 UDP `20001`–`20000+N`，以及 controller 主机的 TCP `46000`、`46002`（HTTP 与 iroh 控制端口）。成员 API 的 7100 端口只从本机经网桥访问，不需要对外放行。
- 是否能跑 3 节点 HA 用例（需要 mTLS 证书，或者接受自签）。
- 第一轮基线用当前分支的构建，第二轮在 CONTROL-PLANE-SCALING.md 落地之后。
