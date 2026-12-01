#!/usr/bin/env bash
set -euo pipefail

# Linux 3-node broadcast/multicast replication test.
#
# Topology: a, b and c each get a veth into a Linux bridge, so every node has a
# direct iroh path to every other node. The overlay itself is L3 (TUN), exactly
# like production.
[[ $EUID -eq 0 ]] || { echo "run as root (needs netns + TUN)" >&2; exit 1; }
BIN="${BIN:-$(pwd)/target/release/stellaris-agent}"
[[ -x "$BIN" ]] || { echo "missing Linux binary: $BIN" >&2; exit 1; }
DIR="${DIR:-/tmp/stellaris-mcast}"
BR="${BR:-stellaris-mbr0}"
rm -rf "$DIR"; mkdir -p "$DIR"/{a,b,c}-state
cleanup() {
  kill "${A_PID:-}" "${B_PID:-}" "${C_PID:-}" 2>/dev/null || true
  # Wait for the agents to close their TUNs; otherwise the netns (and the veth
  # pair inside it) outlives the mount and the next run sees "File exists".
  wait 2>/dev/null || true
  for ns in sa sb sc; do ip netns del "$ns" 2>/dev/null || true; done
  ip link del "$BR" 2>/dev/null || true
  sleep 0.5
}
trap cleanup EXIT

for ns in sa sb sc; do
  ip netns del "$ns" 2>/dev/null || true
  ip netns add "$ns"
  ip netns exec "$ns" ip link set lo up
done
ip link del "$BR" 2>/dev/null || true
ip link add "$BR" type bridge
ip link set "$BR" up
make_link() { # name ns ip
  ip link add "v$1" type veth peer name "${1}0"
  ip link set "v$1" master "$BR"
  ip link set "v$1" up
  ip link set "${1}0" netns "$2"
  ip netns exec "$2" ip addr add "$3/24" dev "${1}0"
  ip netns exec "$2" ip link set "${1}0" up
}
make_link a sa 10.200.0.1
make_link b sb 10.200.0.2
make_link c sc 10.200.0.3

cat > "$DIR/mcast.py" <<'PY'
#!/usr/bin/env python3
import argparse, json, socket, struct, sys, time, urllib.request


def ifindex(name):
    return socket.if_nametoindex(name)


def recv_v4(args):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("0.0.0.0", args.port))
    if args.group:
        mreq = socket.inet_aton(args.group) + socket.inet_aton(args.iface_addr)
        sock.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP, mreq)
    data = []
    deadline = time.time() + args.timeout
    while len(data) < args.count and time.time() < deadline:
        sock.settimeout(max(0.1, deadline - time.time()))
        try:
            packet, _ = sock.recvfrom(4096)
        except socket.timeout:
            break
        data.append(packet)
    with open(args.out, "w", encoding="utf-8") as handle:
        for packet in data:
            handle.write(packet.decode("utf-8", "replace") + "\n")
    print(len(data))


def send_v4(args):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind((args.src, 0))
    if args.group:
        sock.setsockopt(
            socket.IPPROTO_IP, socket.IP_MULTICAST_IF, socket.inet_aton(args.src)
        )
        sock.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_TTL, 1)
    for index in range(args.count):
        sock.sendto(f"{args.tag}-{index}".encode(), (args.dst, args.port))


def recv_v6(args):
    sock = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("::", args.port))
    group = socket.inet_pton(socket.AF_INET6, args.group)
    mreq = group + struct.pack("=I", ifindex(args.iface))
    sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_JOIN_GROUP, mreq)
    data = []
    deadline = time.time() + args.timeout
    while len(data) < args.count and time.time() < deadline:
        sock.settimeout(max(0.1, deadline - time.time()))
        try:
            packet, _ = sock.recvfrom(4096)
        except socket.timeout:
            break
        data.append(packet)
    with open(args.out, "w", encoding="utf-8") as handle:
        for packet in data:
            handle.write(packet.decode("utf-8", "replace") + "\n")
    print(len(data))


def send_v6(args):
    index = ifindex(args.iface)
    sock = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
    sock.bind((args.src, 0, 0, index))
    for n in range(args.count):
        sock.sendto(
            f"{args.tag}-{n}".encode(),
            (args.dst, args.port, 0, index),
        )


def status(args):
    with urllib.request.urlopen(
        f"http://127.0.0.1:{args.port}/v1/status", timeout=3
    ) as response:
        value = json.load(response)
    if args.counter:
        print(value.get("stats", {}).get(args.counter, 0))
    elif args.remote:
        print(json.dumps(value.get("multicast", {}), sort_keys=True))
    else:
        print(json.dumps(value, sort_keys=True))


def policy(args):
    body = {
        "acl": {
            "default_action": "allow",
            "rules": [
                {
                    "name": "deny-mcast",
                    "action": "deny",
                    "direction": "outbound",
                    "dst": "224.0.0.0/4",
                }
            ],
        },
        "qos": {"enabled": False, "classes": []},
    }
    request = urllib.request.Request(
        f"http://127.0.0.1:{args.port}/v1/policy",
        data=json.dumps(body).encode(),
        method="PUT",
        headers={"content-type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=3) as response:
        print(response.status)


parser = argparse.ArgumentParser()
sub = parser.add_subparsers(dest="command", required=True)

p = sub.add_parser("recv-v4")
p.add_argument("iface")
p.add_argument("iface_addr")
p.add_argument("port", type=int)
p.add_argument("count", type=int)
p.add_argument("timeout", type=float)
p.add_argument("out")
p.add_argument("--group")
p.set_defaults(fn=recv_v4)

p = sub.add_parser("send-v4")
p.add_argument("src")
p.add_argument("dst")
p.add_argument("port", type=int)
p.add_argument("count", type=int)
p.add_argument("tag")
p.add_argument("--group", action="store_true")
p.set_defaults(fn=send_v4)

p = sub.add_parser("recv-v6")
p.add_argument("iface")
p.add_argument("group")
p.add_argument("port", type=int)
p.add_argument("count", type=int)
p.add_argument("timeout", type=float)
p.add_argument("out")
p.set_defaults(fn=recv_v6)

p = sub.add_parser("send-v6")
p.add_argument("iface")
p.add_argument("src")
p.add_argument("dst")
p.add_argument("port", type=int)
p.add_argument("count", type=int)
p.add_argument("tag")
p.set_defaults(fn=send_v6)

p = sub.add_parser("status")
p.add_argument("port", type=int)
p.add_argument("--counter")
p.add_argument("--remote", action="store_true")
p.set_defaults(fn=status)

p = sub.add_parser("deny-mcast")
p.add_argument("port", type=int)
p.set_defaults(fn=policy)

args = parser.parse_args()
args.fn(args)
PY
chmod 755 "$DIR/mcast.py"

write_config() { # name index api-port local_pps peer_pps
  local name="$1" index="$2" api="$3" local_pps="$4" peer_pps="$5"
  cat > "$DIR/$name.toml" <<TOML
[node]
name = "$name"
state_dir = "$DIR/$name-state"
overlay_ip = "10.111.0.$index"

[network]
name = "mcast-test"
cidr = "10.111.0.0/16"

[transport]
relay_urls = []
disable_relay = true
listen_port = 4630$index
advertise = ["10.200.0.$index:4630$index"]

[routing]
link_state = true

[dataplane]
enabled = true
tun_name = "stellaris0"
mtu = 1280

[multicast]
enabled = true
snooping = true
querier = true
query_interval_secs = 10
local_rate_pps = $local_pps
peer_rate_pps = $peer_pps
max_fanout = 0
relay_recipients = true
max_groups = 64

[api]
bind = "127.0.0.1:$api"
TOML
}
write_config a 1 17701 50 50
write_config b 2 17702 0 0
write_config c 3 17703 0 0

A_ID=$("$BIN" --config "$DIR/a.toml" --print-id)
B_ID=$("$BIN" --config "$DIR/b.toml" --print-id)
C_ID=$("$BIN" --config "$DIR/c.toml" --print-id)
add_peer() { # file name id ip port
  cat >> "$1" <<TOML
[[peers]]
name = "$2"
endpoint_id = "$3"
overlay_ip = "10.111.0.$4"
addrs = ["10.200.0.$4:4630$4"]
TOML
}
add_peer "$DIR/a.toml" b "$B_ID" 2
add_peer "$DIR/a.toml" c "$C_ID" 3
add_peer "$DIR/b.toml" a "$A_ID" 1
add_peer "$DIR/b.toml" c "$C_ID" 3
add_peer "$DIR/c.toml" a "$A_ID" 1
add_peer "$DIR/c.toml" b "$B_ID" 2

ip netns exec sa "$BIN" --config "$DIR/a.toml" > "$DIR/a.log" 2>&1 & A_PID=$!
ip netns exec sb "$BIN" --config "$DIR/b.toml" > "$DIR/b.log" 2>&1 & B_PID=$!
ip netns exec sc "$BIN" --config "$DIR/c.toml" > "$DIR/c.log" 2>&1 & C_PID=$!

status_counter() { # ns api counter
  ip netns exec "$1" python3 "$DIR/mcast.py" status "$2" --counter "$3"
}
status_remote() { # ns api
  ip netns exec "$1" python3 "$DIR/mcast.py" status "$2" --remote
}
fail() {
  echo "FAIL: $*" >&2
  for name in a b c; do echo "--- $name.log ---"; tail -40 "$DIR/$name.log" || true; done
  exit 1
}

echo "--- wait for mesh ---"
for _ in $(seq 1 30); do
  connected=$(ip netns exec sa python3 "$DIR/mcast.py" status 17701 2>/dev/null \
    | python3 -c 'import json,sys; print(json.load(sys.stdin)["peers"]["connected"])' 2>/dev/null || echo 0)
  [[ "$connected" == "2" ]] && break
  sleep 1
done
[[ "${connected:-0}" == "2" ]] || fail "a did not connect to both peers"
ip netns exec sa ping -4 -c 2 -W 3 10.111.0.2 >/dev/null || fail "unicast a->b"
ip netns exec sa ping -4 -c 2 -W 3 10.111.0.3 >/dev/null || fail "unicast a->c"
# 255.255.255.255 is not covered by the overlay's connected route.
ip netns exec sa ip route add 255.255.255.255/32 dev stellaris0
ip netns exec sb ip route add 255.255.255.255/32 dev stellaris0

# The TUN starts at a conservative MTU while the underlay path is unknown.
# Linux removes IPv6 state below 1280, so wait for path MTU discovery to raise
# it and for the agent to replace the kernel's random link-local address with
# the identity-derived one.
EXPECTED_A_LL=$(python3 - "$A_ID" <<'PY'
import hashlib, ipaddress, sys
iid = hashlib.sha256(bytes.fromhex(sys.argv[1])).digest()[:8]
print(ipaddress.IPv6Address(b"\xfe\x80" + b"\x00" * 6 + iid))
PY
)
A_LL=""
for _ in $(seq 1 20); do
  A_MTU=$(ip netns exec sa cat /sys/class/net/stellaris0/mtu)
  A_ADDRS=$(ip netns exec sa ip -6 -o addr show dev stellaris0 scope link | awk '{print $4}' | cut -d/ -f1)
  if [[ "$A_MTU" -ge 1280 && "$A_ADDRS" == "$EXPECTED_A_LL" ]]; then
    A_LL="$EXPECTED_A_LL"
    break
  fi
  sleep 1
done
[[ -n "$A_LL" ]] || fail "agent did not install the expected link-local $EXPECTED_A_LL (mtu ${A_MTU:-?}, got ${A_ADDRS:-none})"

echo "--- limited broadcast ---"
ip netns exec sb python3 "$DIR/mcast.py" recv-v4 stellaris0 10.111.0.2 9001 1 4 "$DIR/b9001.out" > "$DIR/b9001.count" &
B_RX=$!
ip netns exec sc python3 "$DIR/mcast.py" recv-v4 stellaris0 10.111.0.3 9001 1 4 "$DIR/c9001.out" > "$DIR/c9001.count" &
C_RX=$!
sleep 1
ip netns exec sa python3 "$DIR/mcast.py" send-v4 10.111.0.1 255.255.255.255 9001 1 bcast
wait "$B_RX" || true; wait "$C_RX" || true
[[ "$(cat "$DIR/b9001.count")" == "1" ]] || fail "b missed limited broadcast"
[[ "$(cat "$DIR/c9001.count")" == "1" ]] || fail "c missed limited broadcast"

echo "--- directed broadcast ---"
ip netns exec sb python3 "$DIR/mcast.py" recv-v4 stellaris0 10.111.0.2 9002 1 4 "$DIR/b9002.out" > "$DIR/b9002.count" &
B_RX=$!
ip netns exec sc python3 "$DIR/mcast.py" recv-v4 stellaris0 10.111.0.3 9002 1 4 "$DIR/c9002.out" > "$DIR/c9002.count" &
C_RX=$!
sleep 1
ip netns exec sa python3 "$DIR/mcast.py" send-v4 10.111.0.1 10.111.255.255 9002 1 dbcast
wait "$B_RX" || true; wait "$C_RX" || true
[[ "$(cat "$DIR/b9002.count")" == "1" ]] || fail "b missed directed broadcast"
[[ "$(cat "$DIR/c9002.count")" == "1" ]] || fail "c missed directed broadcast"

echo "--- snooped multicast: only the subscriber receives ---"
ip netns exec sb python3 "$DIR/mcast.py" recv-v4 stellaris0 10.111.0.2 9003 5 5 "$DIR/b9003.out" --group 239.130.0.5 > "$DIR/b9003.count" &
B_RX=$!
ip netns exec sc python3 "$DIR/mcast.py" recv-v4 stellaris0 10.111.0.3 9003 5 5 "$DIR/c9003.out" > "$DIR/c9003.count" &
C_RX=$!
# The IGMP report is snooped by b and published in b's LSA immediately.
sleep 3
A_MCAST_REMOTE=$(status_remote sa 17701)
echo "$A_MCAST_REMOTE" | grep -q "239.130.0.5" || fail "a never learned b's subscription"
C_BEFORE=$(status_counter sc 17703 mcast_delivered)
ip netns exec sa python3 "$DIR/mcast.py" send-v4 10.111.0.1 239.130.0.5 9003 5 group --group
wait "$B_RX" || true; wait "$C_RX" || true
[[ "$(cat "$DIR/b9003.count")" == "5" ]] || fail "b did not receive the subscribed group"
[[ "$(status_counter sb 17702 mcast_skipped_control)" -gt 0 ]] || fail "b did not consume IGMP/MLD control packets"
[[ "$(cat "$DIR/c9003.count")" == "0" ]] || fail "c received a group it did not join"
C_AFTER=$(status_counter sc 17703 mcast_delivered)
[[ "$C_BEFORE" == "$C_AFTER" ]] || fail "c agent delivered a non-subscribed group (counter $C_BEFORE -> $C_AFTER)"

echo "--- unknown group falls back to flooding ---"
C_BEFORE=$(status_counter sc 17703 mcast_delivered)
ip netns exec sa python3 "$DIR/mcast.py" send-v4 10.111.0.1 239.200.0.1 9004 1 unknown --group
sleep 1
C_AFTER=$(status_counter sc 17703 mcast_delivered)
[[ "$C_AFTER" -gt "$C_BEFORE" ]] || fail "c did not receive the unknown-group flood"

echo "--- IPv6 link-scoped multicast ---"
EXPECTED_B_LL=$(python3 - "$B_ID" <<'PY'
import hashlib, ipaddress, sys
iid = hashlib.sha256(bytes.fromhex(sys.argv[1])).digest()[:8]
print(ipaddress.IPv6Address(b"\xfe\x80" + b"\x00" * 6 + iid))
PY
)
B_LL=""
for _ in $(seq 1 20); do
  B_MTU=$(ip netns exec sb cat /sys/class/net/stellaris0/mtu)
  B_ADDRS=$(ip netns exec sb ip -6 -o addr show dev stellaris0 scope link | awk '{print $4}' | cut -d/ -f1)
  if [[ "$B_MTU" -ge 1280 && "$B_ADDRS" == "$EXPECTED_B_LL" ]]; then
    B_LL="$EXPECTED_B_LL"
    break
  fi
  sleep 1
done
[[ -n "$B_LL" ]] || fail "b did not install the expected link-local $EXPECTED_B_LL (mtu ${B_MTU:-?}, got ${B_ADDRS:-none})"
ip netns exec sb python3 "$DIR/mcast.py" recv-v6 stellaris0 ff02::fb 9005 3 5 "$DIR/b9005.out" > "$DIR/b9005.count" &
B_RX=$!
sleep 3
C_BEFORE=$(status_counter sc 17703 mcast_delivered)
ip netns exec sa python3 "$DIR/mcast.py" send-v6 stellaris0 "$A_LL" ff02::fb 9005 3 v6
wait "$B_RX" || true
[[ "$(cat "$DIR/b9005.count")" == "3" ]] || fail "b did not receive ff02::fb (got $(cat "$DIR/b9005.count"))"
C_AFTER=$(status_counter sc 17703 mcast_delivered)
[[ "$C_BEFORE" == "$C_AFTER" ]] || fail "c received an IPv6 group it did not join"

echo "--- local rate limit ---"
ip netns exec sb python3 "$DIR/mcast.py" recv-v4 stellaris0 10.111.0.2 9006 200 5 "$DIR/b9006.out" > "$DIR/b9006.count" &
B_RX=$!
sleep 0.5
ip netns exec sa python3 "$DIR/mcast.py" send-v4 10.111.0.1 255.255.255.255 9006 200 rate
wait "$B_RX" || true
RATE_RX=$(cat "$DIR/b9006.count")
[[ "$RATE_RX" -ge 10 && "$RATE_RX" -le 160 ]] || fail "local rate limit delivered $RATE_RX/200 (expected about 50)"

echo "--- per-peer rate limit ---"
A_LIMITED_BEFORE=$(status_counter sa 17701 mcast_peer_limited)
ip netns exec sb python3 "$DIR/mcast.py" send-v4 10.111.0.2 255.255.255.255 9007 200 peerrate
sleep 1
A_LIMITED_AFTER=$(status_counter sa 17701 mcast_peer_limited)
[[ "$A_LIMITED_AFTER" -gt "$A_LIMITED_BEFORE" ]] || fail "a did not apply the per-peer multicast limit"

echo "--- ACL denies replicated egress ---"
ip netns exec sa python3 "$DIR/mcast.py" deny-mcast 17701 >/dev/null
sleep 0.5
B_BEFORE=$(status_counter sb 17702 mcast_delivered)
A_ACL_BEFORE=$(status_counter sa 17701 acl_denied)
ip netns exec sa python3 "$DIR/mcast.py" send-v4 10.111.0.1 239.130.0.5 9008 3 acl --group
sleep 1
B_AFTER=$(status_counter sb 17702 mcast_delivered)
A_ACL_AFTER=$(status_counter sa 17701 acl_denied)
[[ "$B_AFTER" == "$B_BEFORE" ]] || fail "ACL-denied group still reached b"
[[ "$A_ACL_AFTER" -gt "$A_ACL_BEFORE" ]] || fail "ACL denial was not counted"

echo "--- counters ---"
A_STATUS=$(status_remote sa 17701)
B_STATUS=$(status_remote sb 17702)
C_STATUS=$(status_remote sc 17703)
A_REPLICATED=$(status_counter sa 17701 mcast_replicated)
A_COPIES=$(status_counter sa 17701 mcast_copies)
B_DELIVERED=$(status_counter sb 17702 mcast_delivered)
[[ "$A_REPLICATED" -gt 0 ]] || fail "a did not replicate anything"
[[ "$A_COPIES" -gt 0 ]] || fail "a did not send any copies"
[[ "$B_DELIVERED" -gt 0 ]] || fail "b did not deliver anything"
echo "a replicated=$A_REPLICATED copies=$A_COPIES b delivered=$B_DELIVERED"
echo "a remote subscriptions: $A_STATUS"
echo "b remote subscriptions: $B_STATUS"
echo "c remote subscriptions: $C_STATUS"

echo "--- unicast regression ---"
ip netns exec sa ping -4 -c 2 -W 3 10.111.0.3 >/dev/null || fail "unicast a->c after multicast"
echo "OK: Linux 3-node broadcast/multicast replication works."
