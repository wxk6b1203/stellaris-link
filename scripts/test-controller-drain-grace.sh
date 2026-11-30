#!/usr/bin/env bash
# Controller/agent drain grace API test: routes stay for grace_secs, then the
# background task removes them. No TUN/root required.
set -euo pipefail
BIN="${BIN:-$(pwd)/target/release/stellaris-agent}"
DIR="$(mktemp -d "${TMPDIR:-/tmp}/stellaris-drain.XXXXXX")"
PID=""
cleanup() { kill "${PID:-}" 2>/dev/null || true; rm -rf "$DIR"; }
trap cleanup EXIT
[[ -x "$BIN" ]] || { echo "missing binary: $BIN" >&2; exit 1; }
PEER=0202020202020202020202020202020202020202020202020202020202020202
cat > "$DIR/a.toml" <<TOML
[node]
name = "a"
state_dir = "$DIR/state"
overlay_ip = "10.118.0.1"
[network]
name = "drain"
cidr = "10.118.0.0/16"
[dataplane]
enabled = false
[api]
bind = "127.0.0.1:4799"
[[peers]]
name = "b"
endpoint_id = "$PEER"
overlay_ip = "10.118.0.2"
[[routes]]
prefix = "10.9.0.0/16"
via = "b"
TOML
"$BIN" --config "$DIR/a.toml" > "$DIR/a.log" 2>&1 & PID=$!
for _ in $(seq 1 50); do
  curl -fsS http://127.0.0.1:4799/v1/status >/dev/null 2>&1 && break
  sleep 0.2
done
COUNT() {
  curl -fsS "http://127.0.0.1:4799/v1/routes?view=rib&include_disconnected=true" \
    | python3 -c 'import json,sys;print(sum(1 for r in json.load(sys.stdin)["routes"] if r["prefix"]=="10.9.0.0/16"))'
}
[[ "$(COUNT)" -eq 1 ]] || { echo "FAIL: seeded route missing" >&2; exit 1; }
BODY=$(curl -fsS -H 'content-type: application/json' \
  -d "{\"node\":\"$PEER\",\"grace_secs\":2}" \
  http://127.0.0.1:4799/v1/routes/drain)
echo "drain response: $BODY"
[[ "$(COUNT)" -eq 1 ]] || { echo "FAIL: grace drain removed the route immediately" >&2; exit 1; }
sleep 3
[[ "$(COUNT)" -eq 0 ]] || { echo "FAIL: route still present after grace" >&2; exit 1; }
echo "OK: drain kept the route for 2s and removed it afterwards"
