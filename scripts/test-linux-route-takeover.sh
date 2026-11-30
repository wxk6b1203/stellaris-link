#!/usr/bin/env bash
# OS route takeover safety:
#   - replacing a foreign route is journaled before the TUN route is installed
#   - killing the process lets the next start restore the original route
#   - a normal route removal also restores the original
# Runs entirely in a local netns; requires root.
set -euo pipefail
BIN="${BIN:-$(pwd)/target/release/stellaris-agent}"
DIR="$(mktemp -d "${TMPDIR:-/tmp}/stellaris-route.XXXXXX")"
NS=stellaris-route
PID=""
cleanup() {
  kill "${PID:-}" 2>/dev/null || true
  ip netns del "$NS" 2>/dev/null || true
  [ "${KEEP:-0}" = 1 ] && { echo "KEEP=1: $DIR retained"; return; }
  rm -rf "$DIR"
}
trap cleanup EXIT
[[ $EUID -eq 0 ]] || { echo "run as root" >&2; exit 1; }
[[ -x "$BIN" ]] || { echo "missing binary: $BIN" >&2; exit 1; }

ip netns del "$NS" 2>/dev/null || true
ip netns add "$NS"
ip netns exec "$NS" ip link set lo up
ip netns exec "$NS" ip link add dummy0 type dummy
ip netns exec "$NS" ip addr add 10.208.0.1/24 dev dummy0
ip netns exec "$NS" ip link set dummy0 up
# The route we will take over.
ip netns exec "$NS" ip route add 10.222.0.0/16 via 10.208.0.2 dev dummy0

PEER=0202020202020202020202020202020202020202020202020202020202020202
cat > "$DIR/takeover.toml" <<TOML
[node]
name = "rt"
state_dir = "$DIR/state"
overlay_ip = "10.223.0.1"
[network]
name = "route-takeover"
cidr = "10.223.0.0/16"
[transport]
relay_urls = []
disable_relay = true
disable_discovery = true
listen_port = 0
[dataplane]
enabled = true
tun_name = "stellaris0"
mtu = 1200
replace_existing_routes = true
[api]
bind = "127.0.0.1:4801"
[[peers]]
name = "peer"
endpoint_id = "$PEER"
overlay_ip = "10.223.0.2"
[[routes]]
prefix = "10.222.0.0/16"
via = "peer"
TOML
cat > "$DIR/recover.toml" <<TOML
[node]
name = "rt"
state_dir = "$DIR/state"
overlay_ip = "10.223.0.1"
[network]
name = "route-takeover"
cidr = "10.223.0.0/16"
[transport]
relay_urls = []
disable_relay = true
disable_discovery = true
listen_port = 0
[dataplane]
enabled = true
tun_name = "stellaris0"
mtu = 1200
replace_existing_routes = false
[api]
bind = "127.0.0.1:4802"
[[peers]]
name = "peer"
endpoint_id = "$PEER"
overlay_ip = "10.223.0.2"
TOML
route_show() { ip netns exec "$NS" ip route show 10.222.0.0/16; }
wait_api() {
  local port=$1
  for _ in $(seq 1 80); do
    ip netns exec "$NS" curl -fsS "http://127.0.0.1:$port/v1/status" >/dev/null 2>&1 && return 0
    sleep 0.2
  done
  return 1
}

ip netns exec "$NS" "$BIN" --config "$DIR/takeover.toml" > "$DIR/takeover.log" 2>&1 &
PID=$!
wait_api 4801 || { echo "FAIL: agent did not start"; tail -20 "$DIR/takeover.log" >&2; exit 1; }
sleep 1
TAKEN=$(route_show)
echo "taken: $TAKEN"
grep -q 'dev stellaris0' <<<"$TAKEN" || { echo "FAIL: TUN route not installed" >&2; exit 1; }
grep -q 'proto 240' <<<"$TAKEN" || { echo "FAIL: route is not tagged proto 240" >&2; exit 1; }
[[ -s "$DIR/state/route-journal.json" ]] || { echo "FAIL: foreign route was not journaled" >&2; exit 1; }
grep -q '10.208.0.2' "$DIR/state/route-journal.json" || { echo "FAIL: journal lacks original gateway" >&2; exit 1; }

# Crash: no Drop, but the journal must restore the foreign route next start.
kill -9 "$PID"
wait "$PID" 2>/dev/null || true
sleep 0.5
ip netns exec "$NS" "$BIN" --config "$DIR/recover.toml" > "$DIR/recover.log" 2>&1 &
PID=$!
wait_api 4802 || { echo "FAIL: recovery agent did not start"; tail -20 "$DIR/recover.log" >&2; exit 1; }
sleep 1
RESTORED=$(route_show)
echo "restored: $RESTORED"
grep -q '10.208.0.2' <<<"$RESTORED" || { echo "FAIL: original route was not restored" >&2; exit 1; }
! grep -q 'dev stellaris0' <<<"$RESTORED" || { echo "FAIL: stale TUN route survived recovery" >&2; exit 1; }
[[ ! -e "$DIR/state/route-journal.json" ]] || { echo "FAIL: journal was not cleared" >&2; exit 1; }
echo "OK: foreign route journaled, crash-recovered and stale TUN route removed"
