#!/usr/bin/env bash
# Linux twin of record-cases.ps1 (ADR-017): runs v2node (Go original or Rust port) against the
# mock panel for every case; stores requests.jsonl, stdout.txt, stderr.txt, exit.txt per case.
#   record-cases.sh <v2node binary> <out dir> [case-prefix...]
# Needs, next to this script: mockpanel/mockpanel (linux build), xray-client (linux build).
set -uo pipefail
BIN=$(readlink -f "$1"); OUT=$(mkdir -p "$2" && readlink -f "$2"); shift 2
ONLY=("$@")
TOOLS=$(cd "$(dirname "$0")" && pwd)
MOCK="$TOOLS/mockpanel"
BASE=http://127.0.0.1:18080

CFG='{
  "Log": { "Level": "debug", "Output": "", "Access": "none" },
  "Nodes": [ { "ApiHost": "http://127.0.0.1:18080", "NodeID": 50, "ApiKey": "test-token-123", "Timeout": 5 } ]
}'

post() { curl -s -X POST "$BASE$1" >/dev/null; }
client() {
  "$TOOLS/xray-client" run -c "$MOCK/run2/client.json" >"$D/client.out" 2>"$D/client.err" &
  PIDS+=($!); sleep 2
}
fetch() { curl -s -o /dev/null --max-time 10 --socks5-hostname 127.0.0.1:21080 "$1"; }

# name | start scenario | pre-start control call | steps (bash, run after v2node started)
CASES=(
  "F1-start-config-500|basic|/_mock/fail?path=/api/v2/server/config&status=500|sleep 4"
  "F2-start-no-users|empty-users||sleep 4"
  "F3-users-json|users-json||sleep 7; post '/_mock/scenario?name=users-changed'; sleep 6"
  "F4-user-timeout|basic||sleep 3; post '/_mock/fail?path=/api/v1/server/UniProxy/user&status=200&delay_ms=7000&count=2'; sleep 22"
  "F5-alivelist-500|basic||sleep 3; post '/_mock/fail?path=/api/v1/server/UniProxy/alivelist&status=500&count=1'; sleep 5"
  "F6-push-500|basic||client; fetch https://www.example.com/; post '/_mock/fail?path=/api/v1/server/UniProxy/push&status=500'; sleep 8"
  "F7-node-changed|basic||sleep 3; post '/_mock/scenario?name=node-changed'; sleep 9"
  "F8-config-500-tick|basic||sleep 3; post '/_mock/fail?path=/api/v2/server/config&status=500&count=1'; sleep 5"
  "F9-no-nodes|basic|NONODES|sleep 6"
  "F10-watch-edit|basic|WATCH|sleep 2.5; touchcfg; sleep 14"
  "F11-watch-replace|basic|WATCH|sleep 2.5; replacecfg; sleep 14; touchcfg; sleep 8"
  "F12-log-bad-output|basic|LOGBAD|sleep 4"
  "F13-log-file|basic|LOGFILE|sleep 7"
  "F14-tls-self|tls-self|CLEANTLS|sleep 4"
  "F15-tls-remote|tls-remote|CLEANTLS|sleep 4"
  "F16-tls-file-missing|tls-file-missing|CLEANTLS|sleep 3"
  "F17-tls-bad-mode|tls-bad-mode||sleep 3"
  "F18-ss|ss-node||sleep 7"
  "F19-reload-bad-config|basic|WATCH|sleep 2.5; breakcfg; sleep 10"
)
# config file edits for the watch cases
touchcfg() { printf ' ' >>"$D/config.json"; }
replacecfg() { cp "$D/config.json" "$D/c2"; mv "$D/c2" "$D/config.json"; }
breakcfg() { printf '{' >"$D/config.json"; }

for c in "${CASES[@]}"; do
  IFS='|' read -r NAME SCEN PRE STEPS <<<"$c"
  if [ ${#ONLY[@]} -gt 0 ]; then
    m=0; for o in "${ONLY[@]}"; do [[ $NAME == "$o"* ]] && m=1; done; [ $m = 1 ] || continue
  fi
  D="$OUT/$NAME"; rm -rf "$D"; mkdir -p "$D"; PIDS=()
  WFLAG=-w=false
  if [ "$PRE" = NONODES ]; then
    printf '%s' '{ "Log": { "Level": "debug" }, "Nodes": [] }' >"$D/config.json"; PRE=""
  elif [ "$PRE" = LOGBAD ]; then
    printf '%s' "$CFG" | sed 's#"Output": ""#"Output": "/nonexistent/dir/v2node.log"#' >"$D/config.json"; PRE=""
  elif [ "$PRE" = LOGFILE ]; then
    printf '%s' "$CFG" | sed "s#\"Output\": \"\"#\"Output\": \"$D/v2node.log\"#" >"$D/config.json"; PRE=""
  else
    printf '%s' "$CFG" >"$D/config.json"
  fi
  if [ "$PRE" = WATCH ]; then WFLAG=-w=true; PRE=""; fi
  rm -rf /tmp/v2t
  if [ "$PRE" = CLEANTLS ]; then mkdir -p /tmp/v2t; PRE=""; fi
  "$MOCK/mockpanel" -fixtures "$MOCK/fixtures" -scenario "$SCEN" -log "$D/requests.jsonl" 2>"$D/mock.err" &
  PIDS+=($!); sleep 0.8
  [ -n "$PRE" ] && post "$PRE"
  (cd "$D" && exec "$BIN" server -c "$D/config.json" $WFLAG >"$D/stdout.txt" 2>"$D/stderr.txt") &
  VP=$!; sleep 2
  eval "$STEPS"
  if kill -0 "$VP" 2>/dev/null; then
    echo running >"$D/exit.txt"; kill -TERM "$VP"; sleep 1; kill -KILL "$VP" 2>/dev/null
  else
    wait "$VP"; echo $? >"$D/exit.txt"
  fi
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null; done; wait 2>/dev/null
  if [ -d /tmp/v2t ]; then (cd /tmp/v2t && stat -c '%n %a' * 2>/dev/null) >"$D/tls-files.txt"; fi
  echo "$NAME : v2node $(cat "$D/exit.txt")"
done
