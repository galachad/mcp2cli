#!/usr/bin/env bash
# Smoke test against the reference MCP server (needs node/npx and network access).
# Usage: scripts/smoke.sh [path/to/mcp2cli]
set -u
BIN=${1:-target/release/mcp2cli}
SERVER='npx -y @modelcontextprotocol/server-everything'
export NPM_CONFIG_LOGLEVEL=error

run() {
  echo "\$ mcp2cli $*"
  "$BIN" "$@" 2>&1 | grep -v '^Starting default'
  echo "[exit ${PIPESTATUS[0]}]"
  echo
}

run --stdio "$SERVER" tools
run --stdio "$SERVER" describe get-sum
run --stdio "$SERVER" call echo --arg message="hello world"
run --stdio "$SERVER" call get-sum --arg a=2 --arg b=40.5
run --stdio "$SERVER" call get-sum --json-args '{"a": 1, "b": 2}'
run --stdio "$SERVER" call get-structured-content --arg location=Chicago
run --stdio "$SERVER" call get-annotated-message --arg messageType=success --arg includeImage=true
run --stdio "$SERVER" call get-sum --arg a=notanumber --arg b=1
run --stdio "$SERVER" call get-sum --arg a=1
run --stdio "$SERVER" resources
run --stdio "$SERVER" read demo://resource/dynamic/text/7
run --stdio "$SERVER" prompts
run --stdio "$SERVER" prompt args-prompt --arg city=Zurich
run --stdio "$SERVER" tools --jq '.[].name'
run --stdio "$SERVER" call get-structured-content --arg location=Chicago --jq .temperature
run --stdio "$SERVER" call get-sum --arg a=2 --arg b=40.5 -o toon
run --stdio "$SERVER" tools -o toon --jq '[.[] | {name}]'
run --stdio "$SERVER" tools --jq '[['

# v0.5: binary results to files, elicitation, sampling, roots, list cache, watch, doctor (isolated dirs).
WORK=$(mktemp -d)
export MCP2CLI_CACHE_DIR="$WORK/cache"
run --stdio "$SERVER" call get-tiny-image --save-dir "$WORK/out"
file "$WORK/out/get-tiny-image-image.png" | sed "s|$WORK|<tmp>|"
echo
run --stdio "$SERVER" call trigger-elicitation-request --jq '.content[0].text'
run --stdio "$SERVER" --elicit-json '{"name": "Ada", "email": "ada@example.com"}' call trigger-elicitation-request
run --stdio "$SERVER" call trigger-url-elicitation --arg url=https://example.com/connect --arg errorPath=true
run --stdio "$SERVER" call trigger-sampling-request --arg prompt=hi
run --stdio "$SERVER" --sampling-cmd "echo 'forty-two'" call trigger-sampling-request --arg prompt="meaning of life?"
run --stdio "$SERVER" --root /tmp call get-roots-list
printf 'cache_ttl = "10m"\n[servers.everything]\nstdio = "%s"\n' "$SERVER" > "$WORK/servers.toml"
run --config "$WORK/servers.toml" -s everything tools --jq length
run --config "$WORK/servers.toml" cache status
run --config "$WORK/servers.toml" -s everything describe get-sum
run --config "$WORK/servers.toml" -s everything call trigger-list-changed --arg list=tools
run --config "$WORK/servers.toml" cache status
run --config "$WORK/servers.toml" cache clear
# server-everything only sends resource updates after toggle-subscriber-updates in the same session,
# so this shows the subscribe + initial read + timeout path (exit 124); tests/features.rs covers updates.
run --stdio "$SERVER" --timeout 3 watch demo://resource/dynamic/text/1 --once
run --config "$WORK/servers.toml" doctor --all --no-update-check
printf '[servers.broken]\ncommand = "/nonexistent/mcp-server"\n' > "$WORK/broken.toml"
run --config "$WORK/broken.toml" doctor --all --no-update-check
unset MCP2CLI_CACHE_DIR
rm -rf "$WORK"

# Streamable HTTP: start the same server in HTTP mode on a free port.
PORT=3187
PORT=$PORT $SERVER streamableHttp >/tmp/mcp2cli-smoke-http.log 2>&1 &
HTTP_PID=$!
trap 'kill $HTTP_PID 2>/dev/null; pkill -P $HTTP_PID 2>/dev/null' EXIT
for _ in $(seq 1 40); do
  curl -s -o /dev/null "http://127.0.0.1:$PORT/" && break
  sleep 0.5
done
URL="http://127.0.0.1:$PORT/mcp"
run --http "$URL" call echo --arg message="over http"
run --http "$URL" call get-sum --arg a=19 --arg b=23

# Background jobs (isolated state dir). server-everything has no MCP tasks, so this is the plain path.
export MCP2CLI_STATE_DIR=$(mktemp -d)
echo "\$ id=\$(mcp2cli --stdio \"$SERVER\" --bg call trigger-long-running-operation --arg duration=3 --arg steps=3)"
ID=$("$BIN" --stdio "$SERVER" --bg call trigger-long-running-operation --arg duration=3 --arg steps=3 2>/dev/null)
echo "$ID" | sed 's/[0-9a-f]\{10\}/<id>/'
echo
"$BIN" jobs list | sed 's/[0-9a-f]\{10\}/<id>      /; s/ [0-9]*s  / Ns  /'
echo
run jobs result "$ID" --wait --timeout 60
HID=$("$BIN" --http "$URL" --bg call get-sum --arg a=1 --arg b=2 2>/dev/null)
run jobs result "$HID" --wait -o json --jq '.content[0].text'
SLOW=$("$BIN" --http "$URL" --bg call trigger-long-running-operation --arg duration=60 2>/dev/null)
sleep 2
echo "\$ mcp2cli jobs cancel <id>"
"$BIN" jobs cancel "$SLOW" | sed 's/[0-9a-f]\{10\}/<id>/'
echo
run jobs prune --all-finished --dry-run
# Stored credentials: write-only headers per server and profile (isolated config + credentials file).
CRED_DIR=$(mktemp -d)
export MCP2CLI_CONFIG="$CRED_DIR/servers.toml" MCP2CLI_CREDENTIALS="$CRED_DIR/credentials.toml"
printf '[servers.everything-http]\nhttp = "%s"\n' "$URL" > "$MCP2CLI_CONFIG"
export DEMO_API_KEY='demo-secret-0123456789'
echo '$ mcp2cli creds set-header X-Api-Key -s everything-http --from-env DEMO_API_KEY'
"$BIN" creds set-header X-Api-Key -s everything-http --from-env DEMO_API_KEY
echo
echo '$ mcp2cli creds set-header x-api-key -s everything-http --from-env DEMO_API_KEY   # already stored'
"$BIN" creds set-header x-api-key -s everything-http --from-env DEMO_API_KEY 2>&1 | sed 's/^/  /'
echo
run creds set-header x-api-key -s everything-http --from-env DEMO_API_KEY --force
run creds list
run auth status -s everything-http
run -s everything-http call echo --arg message="sent with a stored header"
run creds set-header X-Api-Key -s everything-http --value nope
run creds rm -s everything-http --all-profiles

# Store first, then env fallback (sourced header in servers.toml).
printf '[servers.everything-http]\nhttp = "%s"\nheaders = { Authorization = { credential = "token", env = "SMOKE_TOKEN", format = "Bearer {}" } }\n' "$URL" > "$MCP2CLI_CONFIG"
echo '$ mcp2cli -s everything-http tools   # required sourced header missing'
"$BIN" -s everything-http tools 2>&1 | sed 's/^/  /' || true
echo
export SMOKE_TOKEN='smoke-env-token'
run -s everything-http call echo --arg message="via env fallback"
unset SMOKE_TOKEN
printf 'raw-token\n' | "$BIN" creds set-header token -s everything-http --stdin >/dev/null
run -s everything-http info -o json --jq '{sources: .credentialSources}'
run creds list -s everything-http
run creds rm -s everything-http --all-profiles
rm -rf "$CRED_DIR"
unset DEMO_API_KEY MCP2CLI_CONFIG MCP2CLI_CREDENTIALS
rm -rf "$MCP2CLI_STATE_DIR"
