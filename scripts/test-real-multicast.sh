#!/usr/bin/env bash
# Real-host broadcast/multicast replication test across four Linux hosts.
#
# Required:
#   H1..H4   SSH targets (root able to create a TUN device)
#   P1..P4   private/underlay IPv4 addresses of those hosts
# Optional:
#   BIN      remote agent binary (default /opt/stellaris/stellaris-agent)
#   DIR      remote state dir (default /opt/stellaris/mcast-real)
#   PORT1..4 underlay iroh ports inside the firewall opening (default 5701..5704)
#   API1..4  loopback API ports (default 5801..5804)
#
# The four hosts must be able to reach each other on the underlay ports. The
# test covers IPv4 limited/directed broadcast, IGMP snooping and LSA sync,
# unknown-group flooding, snooping=false, IPv6 ff02::fb, local/per-peer rate
# limits, ACL denial, max_fanout=2, a node with a smaller (1200) TUN MTU, and a
# 2000-byte fragmented broadcast.
#
# Example:
#   H1=sz90 H2=sz91 H3=sz92 H4=sz93 P1=10.0.0.90 P2=10.0.0.91 \
#   P3=10.0.0.92 P4=10.0.0.93 BIN=/tmp/stellaris-agent ./scripts/test-real-multicast.sh
set -euo pipefail
H1="${H1:?}"; H2="${H2:?}"; H3="${H3:?}"; H4="${H4:?}"
P1="${P1:?}"; P2="${P2:?}"; P3="${P3:?}"; P4="${P4:?}"
BIN="${BIN:-/opt/stellaris/stellaris-agent}"
RDIR="${DIR:-/opt/stellaris/mcast-real}"
HOSTS=("$H1" "$H2" "$H3" "$H4")
PIPS=("$P1" "$P2" "$P3" "$P4")
OVER=("10.162.0.1" "10.162.0.2" "10.162.0.3" "10.162.0.4")
PORTS=("${PORT1:-5701}" "${PORT2:-5702}" "${PORT3:-5703}" "${PORT4:-5704}")
APIS=("${API1:-5801}" "${API2:-5802}" "${API3:-5803}" "${API4:-5804}")
HELPER="$(cd "$(dirname "$0")" && pwd)/mcast_client.py"
[[ -f "$HELPER" ]] || { echo "missing $HELPER" >&2; exit 1; }
LOCAL_TMP=/tmp/stellaris-real-mcast-local
rm -rf "$LOCAL_TMP"; mkdir -p "$LOCAL_TMP"
r() { local h=$1; shift; ssh -o BatchMode=yes -o ConnectTimeout=8 "$h" "$@"; }
fail() {
  echo "FAIL: $*" >&2
  for h in "${HOSTS[@]}"; do echo "--- $h log ---"; r "$h" "tail -30 $RDIR/node*.log 2>/dev/null" || true; done
  exit 1
}
cleanup() {
  for h in "${HOSTS[@]}"; do
    r "$h" "for f in $RDIR/*.pid; do [ -f \"\$f\" ] && kill \$(cat \"\$f\") 2>/dev/null || true; done; pkill -f '^/tmp/stellaris-agent-linux' 2>/dev/null || true; ip link del stellaris0 2>/dev/null || true" >/dev/null 2>&1 || true
  done
}
trap cleanup EXIT

for h in "${HOSTS[@]}"; do
  r "$h" "for f in $RDIR/*.pid $RDIR/node*.pid; do [ -f \"\$f\" ] && kill \$(cat \"\$f\") 2>/dev/null || true; done; pkill -f '^/tmp/stellaris-agent-linux' 2>/dev/null || true; ip link del stellaris0 2>/dev/null || true; rm -rf $RDIR; mkdir -p $RDIR" || fail "prepare $h"
  scp -q "$HELPER" "$h:$RDIR/mcast.py"
done

write_config() {
  local i=$1
  local idx=$((i-1))
  local extra_peer=$2
  cat > "$LOCAL_TMP/node$i.toml" <<TOML
[node]
name = "sz$i"
state_dir = "$RDIR/n$i"
overlay_ip = "${OVER[$idx]}"

[network]
name = "real-mcast"
cidr = "10.162.0.0/16"

[transport]
relay_urls = []
disable_relay = true
listen_port = ${PORTS[$idx]}
advertise = ["${PIPS[$idx]}:${PORTS[$idx]}"]

[routing]
link_state = true

[dataplane]
enabled = true
tun_name = "stellaris0"
mtu = $([ "$i" = 4 ] && echo 1200 || echo 1280)

[multicast]
enabled = true
snooping = $([ "$i" = 3 ] && echo false || echo true)
querier = true
query_interval_secs = 10
local_rate_pps = $([ "$i" = 1 ] && echo 50 || echo 0)
peer_rate_pps = $([ "$i" = 1 ] && echo 50 || echo 0)
max_fanout = $([ "$i" = 4 ] && echo 2 || echo 0)
max_groups = 64

[api]
bind = "127.0.0.1:${APIS[$idx]}"
TOML
}

for i in 1 2 3 4; do write_config "$i" ""; scp -q "$LOCAL_TMP/node$i.toml" "${HOSTS[$((i-1))]}:$RDIR/node$i.toml"; done
IDS=()
for i in 1 2 3 4; do
  id=$(r "${HOSTS[$((i-1))]}" "$BIN --config $RDIR/node$i.toml --print-id")
  IDS+=("$id")
done
for i in 1 2 3 4; do
  for j in 1 2 3 4; do
    [[ "$i" == "$j" ]] && continue
    cat >> "$LOCAL_TMP/node$i.toml" <<TOML

[[peers]]
name = "sz$j"
endpoint_id = "${IDS[$((j-1))]}"
overlay_ip = "${OVER[$((j-1))]}"
addrs = ["${PIPS[$((j-1))]}:${PORTS[$((j-1))]}"]
TOML
  done
  scp -q "$LOCAL_TMP/node$i.toml" "${HOSTS[$((i-1))]}:$RDIR/node$i.toml"
done

for i in 1 2 3 4; do
  h=${HOSTS[$((i-1))]}
  r "$h" "cd $RDIR; nohup $BIN --config node$i.toml > node$i.log 2>&1 & echo \$! > node$i.pid"
done
sleep 8

connected() { r "$1" "python3 $RDIR/mcast.py status $2" | python3 -c 'import json,sys; print(json.load(sys.stdin)["peers"]["connected"])'; }
for i in 1 2 3 4; do
  ok=0
  for _ in $(seq 1 30); do
    n=$(connected "${HOSTS[$((i-1))]}" "${APIS[$((i-1))]}" 2>/dev/null || echo 0)
    if [[ "$n" == "3" ]]; then ok=1; break; fi
    sleep 1
  done
  [[ "$ok" == 1 ]] || fail "host $i peers=$n (want 3)"
done
r "${HOSTS[0]}" ping -4 -c 2 -W 3 "${OVER[1]}" >/dev/null || fail "overlay a->b"
r "${HOSTS[0]}" ping -4 -c 2 -W 3 "${OVER[2]}" >/dev/null || fail "overlay a->c"
r "${HOSTS[0]}" ping -4 -c 2 -W 3 "${OVER[3]}" >/dev/null || fail "overlay a->d"

# Broadcast needs a route; the connected overlay route does not cover /32 all-ones.
for h in "${HOSTS[0]}" "${HOSTS[1]}" "${HOSTS[2]}" "${HOSTS[3]}"; do r "$h" "ip route add 255.255.255.255/32 dev stellaris0" || true; done

start_rx() { # host iface-addr port count timeout out [group]
  local h=$1 addr=$2 port=$3 count=$4 timeout=$5 out=$6 group=${7:-}
  local extra=""
  [[ -n "$group" ]] && extra="--group $group"
  r "$h" "cd $RDIR; nohup python3 mcast.py recv-v4 stellaris0 $addr $port $count $timeout $out $extra > $out.count 2>&1 & echo \$! > $out.pid"
}
wait_rx() { # host out
  local h=$1 out=$2
  r "$h" "while kill -0 \$(cat $RDIR/$out.pid) 2>/dev/null; do sleep 0.2; done; cat $RDIR/$out.count"
}
counter() { r "$1" "python3 $RDIR/mcast.py status $2 --counter $3"; }
remote_status() { r "$1" "python3 $RDIR/mcast.py status $2 --remote"; }
send_v4() { # host src dst port count tag [group]
  local h=$1 src=$2 dst=$3 port=$4 count=$5 tag=$6 group=${7:-}
  local extra=""
  [[ -n "$group" ]] && extra="--group"
  r "$h" "python3 $RDIR/mcast.py send-v4 $src $dst $port $count $tag $extra"
}

echo "--- limited broadcast (all 3) ---"
for i in 2 3 4; do start_rx "${HOSTS[$((i-1))]}" "${OVER[$((i-1))]}" 9001 1 5 b9001; done
sleep 1
send_v4 "${HOSTS[0]}" "${OVER[0]}" 255.255.255.255 9001 1 bcast
for i in 2 3 4; do n=$(wait_rx "${HOSTS[$((i-1))]}" b9001); [[ "$n" == 1 ]] || fail "broadcast host$i=$n"; done

echo "--- directed broadcast (all 3) ---"
for i in 2 3 4; do start_rx "${HOSTS[$((i-1))]}" "${OVER[$((i-1))]}" 9002 1 5 b9002; done
sleep 1
send_v4 "${HOSTS[0]}" "${OVER[0]}" 10.162.255.255 9002 1 dbcast
for i in 2 3 4; do n=$(wait_rx "${HOSTS[$((i-1))]}" b9002); [[ "$n" == 1 ]] || fail "directed host$i=$n"; done

echo "--- snooped IPv4 group: only subscriber ---"
start_rx "${HOSTS[1]}" "${OVER[1]}" 9003 5 15 b9003 239.130.0.5
start_rx "${HOSTS[2]}" "${OVER[2]}" 9003 5 15 b9003c
start_rx "${HOSTS[3]}" "${OVER[3]}" 9003 5 15 b9003d
sleep 3
H2_LOCAL=$(remote_status "${HOSTS[1]}" "${APIS[1]}")
echo "$H2_LOCAL" | grep -q 239.130.0.5 || fail ""${HOSTS[1]}" did not snoop its own group: $H2_LOCAL"
A_REMOTE=$(remote_status "${HOSTS[0]}" "${APIS[0]}")
echo "$A_REMOTE" | grep -q 239.130.0.5 || fail ""${HOSTS[0]}" did not learn subscriber: $A_REMOTE"
C_BEFORE=$(counter "${HOSTS[2]}" "${APIS[2]}" mcast_delivered); D_BEFORE=$(counter "${HOSTS[3]}" "${APIS[3]}" mcast_delivered)
send_v4 "${HOSTS[0]}" "${OVER[0]}" 239.130.0.5 9003 5 group --group
[[ "$(wait_rx "${HOSTS[1]}" b9003)" == 5 ]] || fail "subscriber "${HOSTS[1]}" missed group"
[[ "$(wait_rx "${HOSTS[2]}" b9003c)" == 0 ]] || fail "non-subscriber "${HOSTS[2]}" got group"
[[ "$(wait_rx "${HOSTS[3]}" b9003d)" == 0 ]] || fail "non-subscriber "${HOSTS[3]}" got group"
[[ "$(counter "${HOSTS[2]}" "${APIS[2]}" mcast_delivered)" == "$C_BEFORE" ]] || fail ""${HOSTS[2]}" counter grew"
[[ "$(counter "${HOSTS[3]}" "${APIS[3]}" mcast_delivered)" == "$D_BEFORE" ]] || fail ""${HOSTS[3]}" counter grew"

echo "--- unknown group floods ---"
C_BEFORE=$(counter "${HOSTS[2]}" "${APIS[2]}" mcast_delivered); D_BEFORE=$(counter "${HOSTS[3]}" "${APIS[3]}" mcast_delivered)
send_v4 "${HOSTS[0]}" "${OVER[0]}" 239.200.0.1 9004 1 unknown --group
sleep 1
[[ "$(counter "${HOSTS[2]}" "${APIS[2]}" mcast_delivered)" -gt "$C_BEFORE" ]] || fail ""${HOSTS[2]}" no unknown-group flood"
[[ "$(counter "${HOSTS[3]}" "${APIS[3]}" mcast_delivered)" -gt "$D_BEFORE" ]] || fail ""${HOSTS[3]}" no unknown-group flood"

echo "--- snooping=false sender floods to everyone ---"
start_rx "${HOSTS[1]}" "${OVER[1]}" 9005 3 10 b9005 239.130.0.5
sleep 1
A_BEFORE=$(counter "${HOSTS[0]}" "${APIS[0]}" mcast_delivered); D_BEFORE=$(counter "${HOSTS[3]}" "${APIS[3]}" mcast_delivered)
send_v4 "${HOSTS[2]}" "${OVER[2]}" 239.130.0.5 9005 3 snoopoff --group
[[ "$(wait_rx "${HOSTS[1]}" b9005)" == 3 ]] || fail ""${HOSTS[1]}" missed snooping-off group"
[[ "$(counter "${HOSTS[0]}" "${APIS[0]}" mcast_delivered)" -gt "$A_BEFORE" ]] || fail "not flooded to "${HOSTS[0]}" with snooping off"
[[ "$(counter "${HOSTS[3]}" "${APIS[3]}" mcast_delivered)" -gt "$D_BEFORE" ]] || fail "not flooded to "${HOSTS[3]}" with snooping off"

echo "--- IPv6 ff02::fb (subscriber "${HOSTS[1]}") ---"
expected_ll() {
  python3 - "$1" <<'PY'
import hashlib, ipaddress, sys
iid = hashlib.sha256(bytes.fromhex(sys.argv[1])).digest()[:8]
print(ipaddress.IPv6Address(b"\xfe\x80" + b"\x00" * 6 + iid))
PY
}
A_LL=$(expected_ll "${IDS[0]}"); B_LL=$(expected_ll "${IDS[1]}")
for _ in $(seq 1 20); do
  A_ADDRS=$(r "${HOSTS[0]}" "ip -6 -o addr show dev stellaris0 scope link" | awk '{print $4}' | cut -d/ -f1 || true)
  A_MTU=$(r "${HOSTS[0]}" cat /sys/class/net/stellaris0/mtu || echo 0)
  B_ADDRS=$(r "${HOSTS[1]}" "ip -6 -o addr show dev stellaris0 scope link" | awk '{print $4}' | cut -d/ -f1 || true)
  B_MTU=$(r "${HOSTS[1]}" cat /sys/class/net/stellaris0/mtu || echo 0)
  [[ "$A_MTU" -ge 1280 && "$A_ADDRS" == "$A_LL" && "$B_MTU" -ge 1280 && "$B_ADDRS" == "$B_LL" ]] && break
  sleep 1
done
[[ "$A_ADDRS" == "$A_LL" && "$B_ADDRS" == "$B_LL" ]] || fail "missing stable link-local a=$A_ADDRS/$A_LL b=$B_ADDRS/$B_LL"
r "${HOSTS[1]}" "cd $RDIR; nohup python3 mcast.py recv-v6 stellaris0 ff02::fb 9006 3 15 b9006 > b9006.count 2>&1 & echo \$! > b9006.pid"
sleep 3
C_BEFORE=$(counter "${HOSTS[2]}" "${APIS[2]}" mcast_delivered); D_BEFORE=$(counter "${HOSTS[3]}" "${APIS[3]}" mcast_delivered)
r "${HOSTS[0]}" "python3 $RDIR/mcast.py send-v6 stellaris0 $A_LL ff02::fb 9006 3 v6"
[[ "$(wait_rx "${HOSTS[1]}" b9006)" == 3 ]] || fail ""${HOSTS[1]}" missed ff02::fb"
[[ "$(counter "${HOSTS[2]}" "${APIS[2]}" mcast_delivered)" == "$C_BEFORE" ]] || fail "non-subscriber "${HOSTS[2]}" got IPv6 group"
[[ "$(counter "${HOSTS[3]}" "${APIS[3]}" mcast_delivered)" == "$D_BEFORE" ]] || fail "non-subscriber "${HOSTS[3]}" got IPv6 group"

echo "--- local rate limit 50pps ---"
start_rx "${HOSTS[1]}" "${OVER[1]}" 9007 200 6 b9007
sleep 0.5
send_v4 "${HOSTS[0]}" "${OVER[0]}" 255.255.255.255 9007 200 rate
RATE_RX=$(wait_rx "${HOSTS[1]}" b9007)
[[ "$RATE_RX" -ge 10 && "$RATE_RX" -le 170 ]] || fail "local rate delivered $RATE_RX/200"

echo "--- per-peer rate limit ---"
A_LIMITED_BEFORE=$(counter "${HOSTS[0]}" "${APIS[0]}" mcast_peer_limited)
send_v4 "${HOSTS[1]}" "${OVER[1]}" 255.255.255.255 9008 200 peerrate
sleep 1
A_LIMITED_AFTER=$(counter "${HOSTS[0]}" "${APIS[0]}" mcast_peer_limited)
[[ "$A_LIMITED_AFTER" -gt "$A_LIMITED_BEFORE" ]] || fail "no peer rate limiting"

echo "--- ACL denies replicated egress ---"
r "${HOSTS[0]}" "python3 $RDIR/mcast.py deny-mcast ${APIS[0]}" >/dev/null
sleep 0.5
B_BEFORE=$(counter "${HOSTS[1]}" "${APIS[1]}" mcast_delivered); A_ACL_BEFORE=$(counter "${HOSTS[0]}" "${APIS[0]}" acl_denied)
send_v4 "${HOSTS[0]}" "${OVER[0]}" 239.130.0.5 9009 3 acl --group
sleep 1
[[ "$(counter "${HOSTS[1]}" "${APIS[1]}" mcast_delivered)" == "$B_BEFORE" ]] || fail "ACL-denied group still reached"
[[ "$(counter "${HOSTS[0]}" "${APIS[0]}" acl_denied)" -gt "$A_ACL_BEFORE" ]] || fail "ACL denial not counted"

echo "--- max_fanout=2 on ${HOSTS[3]} ---"
COPS_BEFORE=$(counter "${HOSTS[3]}" "${APIS[3]}" mcast_copies)
for i in 1 2 3; do start_rx "${HOSTS[$((i-1))]}" "${OVER[$((i-1))]}" 9010 1 5 f9001; done
sleep 1
send_v4 "${HOSTS[3]}" "${OVER[3]}" 255.255.255.255 9010 1 fanout
RX=0
for i in 1 2 3; do [[ "$(wait_rx "${HOSTS[$((i-1))]}" f9001)" == 1 ]] && RX=$((RX+1)); done
[[ "$RX" == 2 ]] || fail "max_fanout delivered to $RX hosts (want 2)"
COPS_AFTER=$(counter "${HOSTS[3]}" "${APIS[3]}" mcast_copies)
[[ $((COPS_AFTER - COPS_BEFORE)) == 2 ]] || fail "mcast_copies delta $((COPS_AFTER - COPS_BEFORE)) (want 2)"

echo "--- fragmented 2000-byte broadcast ---"
start_rx "${HOSTS[1]}" "${OVER[1]}" 9011 1 10 big
sleep 1
r "${HOSTS[0]}" "python3 -" <<'PY'
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
s.bind(("10.162.0.1", 0))
s.sendto(b"x" * 2000, ("255.255.255.255", 9011))
PY
[[ "$(wait_rx "${HOSTS[1]}" big)" == 1 ]] || fail "fragmented broadcast not received"
BYTES=$(r "${HOSTS[1]}" "wc -c < $RDIR/big")
[[ "$BYTES" -ge 2000 ]] || fail "fragmented broadcast payload only $BYTES bytes"

echo "--- counters ---"
for i in 1 2 3 4; do
  echo "host$i: $(remote_status "${HOSTS[$((i-1))]}" "${APIS[$((i-1))]}")"
done
echo "OK: real 4-host Shenzhen VPC broadcast/multicast replication works."
