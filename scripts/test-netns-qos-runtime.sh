#!/usr/bin/env bash
# Runtime QoS / direction-bucket netns test.
#
# A has a UDP:9000 class at 1 pps:
#   1. five packets -> only one is delivered, A counts class drops
#   2. PUT /v1/policy raises the rate -> five packets all pass (runtime caps)
#   3. A's outbound bucket is exhausted, but an inbound packet still passes
#      (Inbound and Outbound buckets are independent)
# Also checks the new byte/class counters exposed by /v1/status.
set -euo pipefail
BIN="${BIN:-$(pwd)/target/release/stellaris-agent}"
DIR="$(mktemp -d "${TMPDIR:-/tmp}/stellaris-qos.XXXXXX")"
NS_A=stellaris-qos-a
NS_B=stellaris-qos-b
A_PID=""; B_PID=""
cleanup() {
  kill "${A_PID:-}" "${B_PID:-}" 2>/dev/null || true
  ip netns del "$NS_A" 2>/dev/null || true
  ip netns del "$NS_B" 2>/dev/null || true
  [ "${KEEP:-0}" = 1 ] && { echo "KEEP=1: $DIR retained"; return; }
  rm -rf "$DIR"
}
trap cleanup EXIT
[[ $EUID -eq 0 ]] || { echo "run as root" >&2; exit 1; }
[[ -x "$BIN" ]] || { echo "missing binary: $BIN" >&2; exit 1; }

ip netns del "$NS_A" 2>/dev/null || true
ip netns del "$NS_B" 2>/dev/null || true
ip netns add "$NS_A"; ip netns add "$NS_B"
ip link add va type veth peer name vb
ip link set vb netns "$NS_B"; ip link set va netns "$NS_A"
ip netns exec "$NS_A" ip link set lo up; ip netns exec "$NS_B" ip link set lo up
ip netns exec "$NS_A" ip addr add 10.207.0.1/24 dev va
ip netns exec "$NS_B" ip addr add 10.207.0.2/24 dev vb
ip netns exec "$NS_A" ip link set va up; ip netns exec "$NS_B" ip link set vb up

cat > "$DIR/a.toml" <<TOML
[node]
name = "qa"
state_dir = "$DIR/a-state"
overlay_ip = "10.117.0.1"
[network]
name = "qos-runtime"
cidr = "10.117.0.0/16"
[transport]
relay_urls = []
disable_relay = true
disable_discovery = true
listen_port = 46031
bind_ip = "10.207.0.1"
advertise = ["10.207.0.1:46031"]
[dataplane]
enabled = true
tun_name = "stellaris0"
mtu = 600
[api]
bind = "127.0.0.1:4797"
[qos]
enabled = true
[[qos.classes]]
name = "udp9000"
dscp = 46
rate_pps = 1
burst = 1
dst_port = 9000
TOML
cat > "$DIR/b.toml" <<TOML
[node]
name = "qb"
state_dir = "$DIR/b-state"
overlay_ip = "10.117.0.2"
[network]
name = "qos-runtime"
cidr = "10.117.0.0/16"
[transport]
relay_urls = []
disable_relay = true
disable_discovery = true
listen_port = 46032
bind_ip = "10.207.0.2"
advertise = ["10.207.0.2:46032"]
[dataplane]
enabled = true
tun_name = "stellaris0"
mtu = 600
[api]
bind = "127.0.0.1:4798"
TOML
A_ID=$("$BIN" --config "$DIR/a.toml" --print-id)
B_ID=$("$BIN" --config "$DIR/b.toml" --print-id)
cat >> "$DIR/a.toml" <<TOML
[[peers]]
name = "qb"
endpoint_id = "$B_ID"
overlay_ip = "10.117.0.2"
addrs = ["10.207.0.2:46032"]
TOML
cat >> "$DIR/b.toml" <<TOML
[[peers]]
name = "qa"
endpoint_id = "$A_ID"
overlay_ip = "10.117.0.1"
addrs = ["10.207.0.1:46031"]
TOML
ip netns exec "$NS_A" "$BIN" --config "$DIR/a.toml" > "$DIR/a.log" 2>&1 & A_PID=$!
ip netns exec "$NS_B" "$BIN" --config "$DIR/b.toml" > "$DIR/b.log" 2>&1 & B_PID=$!
for _ in $(seq 1 60); do
  if ip netns exec "$NS_A" ping -4 -c 1 -W 1 10.117.0.2 >/dev/null 2>&1; then break; fi
  sleep 0.5
done
ip netns exec "$NS_A" ping -4 -c 1 -W 2 10.117.0.2 >/dev/null

start_recv() {
  local ns=$1 out=$2 seconds=$3
  ip netns exec "$ns" python3 - "$out" "$seconds" <<'PY' &
import socket, sys, time
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("10.117.0.2", 9000))
s.settimeout(0.2)
end = time.time() + float(sys.argv[2])
n = 0
while time.time() < end:
    try:
        s.recvfrom(4096)
        n += 1
    except socket.timeout:
        pass
open(sys.argv[1], "w").write(str(n))
PY
  RECV_PID=$!
}
send() {
  local ns=$1 count=$2
  ip netns exec "$ns" python3 - "$count" <<'PY'
import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
for _ in range(int(sys.argv[1])):
    s.sendto(b"q" * 100, ("10.117.0.2", 9000))
PY
}
stat() { ip netns exec "$NS_A" curl -fsS http://127.0.0.1:4797/v1/status; }

# 1) Rate limit: 1 pps / burst 1, five packets in a burst.
start_recv "$NS_B" "$DIR/recv1" 1.2
sleep 0.2
send "$NS_A" 5
wait "$RECV_PID"
GOT1=$(cat "$DIR/recv1")
LIMITED=$(stat | python3 -c 'import json,sys; print(json.load(sys.stdin)["stats"]["qos_class_limited"].get("0", 0))')
echo "burst: received=$GOT1 class_limited=$LIMITED"
[[ "$GOT1" -eq 1 ]] || { echo "FAIL: expected one packet, got $GOT1" >&2; exit 1; }
[[ "$LIMITED" -ge 1 ]] || { echo "FAIL: qos_class_limited not incremented" >&2; exit 1; }

# 2) Runtime policy reload raises the class rate.
ip netns exec "$NS_A" curl -fsS -X PUT -H 'content-type: application/json' \
  --data '{"acl":{},"qos":{"enabled":true,"classes":[{"name":"udp9000","dscp":46,"rate_pps":1000,"burst":100,"dst_port":9000}]}}' \
  http://127.0.0.1:4797/v1/policy >/dev/null
start_recv "$NS_B" "$DIR/recv2" 1.2
sleep 0.2
send "$NS_A" 5
wait "$RECV_PID"
GOT2=$(cat "$DIR/recv2")
echo "reloaded: received=$GOT2"
[[ "$GOT2" -eq 5 ]] || { echo "FAIL: runtime policy reload did not raise the rate" >&2; exit 1; }

# 3) Direction independence: exhaust A's outbound bucket, then B sends inbound.
ip netns exec "$NS_A" curl -fsS -X PUT -H 'content-type: application/json' \
  --data '{"acl":{},"qos":{"enabled":true,"classes":[{"name":"udp9000","dscp":46,"rate_pps":1,"burst":1,"dst_port":9000}]}}' \
  http://127.0.0.1:4797/v1/policy >/dev/null
start_recv "$NS_B" "$DIR/recv3" 0.8
sleep 0.1
send "$NS_A" 3
wait "$RECV_PID"
GOT3=$(cat "$DIR/recv3")
[[ "$GOT3" -eq 1 ]] || { echo "FAIL: expected outbound limit, got $GOT3" >&2; exit 1; }
BEFORE=$(stat | python3 -c 'import json,sys; print(json.load(sys.stdin)["stats"]["bytes_delivered"])')
ip netns exec "$NS_B" python3 - <<'PY'
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.sendto(b"r" * 100, ("10.117.0.1", 9000))
PY
sleep 0.5
AFTER=$(stat | python3 -c 'import json,sys; print(json.load(sys.stdin)["stats"]["bytes_delivered"])')
echo "direction: outbound_received=$GOT3 inbound_bytes_delta=$((AFTER-BEFORE))"
[[ "$AFTER" -gt "$BEFORE" ]] || { echo "FAIL: inbound packet was blocked by the outbound bucket" >&2; exit 1; }

# 4) Counter wiring: bytes/MTU fields must be present.
stat | python3 -c '
import json,sys
s=json.load(sys.stdin)["stats"]
for key in ("bytes_delivered","bytes_forwarded","qos_class_limited","mtu_current","mtu_ptb_sent","datagram_too_large"):
    assert key in s, key
print("counters ok")
'
echo "OK: runtime QoS caps, class counters and direction buckets"
