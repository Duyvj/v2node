#!/bin/bash
# stack.sh up|down  : mock panel, target, REALITY dest, PROXY shims, control plane + v2node-core-rs, xray client.
E=$HOME/.cache/v2node-e2e
CORE=${CORE:-v2node-core-rs}
down() {
  pkill -x v2node 2>/dev/null; sleep 0.5
  pkill -x v2node-core-rs 2>/dev/null; pkill -x v2node-core 2>/dev/null
  pkill -x xray-client 2>/dev/null; pkill -x mockpanel 2>/dev/null; pkill -x e2etool 2>/dev/null; pkill -x loadgen 2>/dev/null
  sleep 0.5
}
up() {
  down
  ulimit -n 1048576
  ip addr add 45.45.45.45/32 dev lo 2>/dev/null
  rm -f $E/run/*; mkdir -p $E/run
  cd $E/run
  setsid ${LOADGEN:-loadgen} target -listen 45.45.45.45:19000 >/dev/null 2>&1 &
  setsid $E/e2etool tlsdest -listen 45.45.45.45:8443 >/dev/null 2>&1 &
  setsid $E/e2etool ppshim -listen 127.0.0.1:23051 -backend 127.0.0.1:20051 -src 198.51.100.10 -ver 2 >/dev/null 2>&1 &
  setsid $E/e2etool ppshim -listen 127.0.0.1:23151 -backend 127.0.0.1:20051 -src 198.51.100.20 -ver 1 >/dev/null 2>&1 &
  setsid $E/e2etool ppshim -listen 127.0.0.1:23052 -backend 127.0.0.1:20052 -src 198.51.100.10 -ver 2 >/dev/null 2>&1 &
  setsid $E/e2etool ppshim -listen 127.0.0.1:23152 -backend 127.0.0.1:20052 -src 198.51.100.20 -ver 1 >/dev/null 2>&1 &
  setsid ${MOCKPANEL:-mockpanel} -addr 127.0.0.1:18080 -fixtures $E/fx -scenario s1 -log $E/run/mock.jsonl >/dev/null 2>$E/run/mock.err &
  sleep 0.8
  V2NODE_CORE_RS=$CORE setsid ${V2NODE_APP:-v2node} server -c $E/v2node.json >$E/run/v2node.out 2>$E/run/v2node.err &
  setsid ${XRAY_CLIENT:-xray-client} run -c $E/client.json >$E/run/client.log 2>&1 &
  for i in $(seq 1 40); do
    ss -Htln 'sport = :20051' | grep -q . && ss -Htln 'sport = :20052' | grep -q . && break
    sleep 0.25
  done
  ss -Htln | grep -E ':2005[12]\b' | awk '{print "listening", $4}'
  sleep 1.5
}
"$@"
