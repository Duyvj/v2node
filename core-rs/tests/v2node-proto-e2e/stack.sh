#!/bin/bash
# up|down for the own stack (never touches shared processes: only pcp, pcore, pmock, xc, pe2e-targets).
T=$HOME/.cache/v2node-proto-test
S=$(cd "$(dirname "$0")" && pwd)
down() {
  pkill -x pcp 2>/dev/null; sleep 0.5
  pkill -x pcore 2>/dev/null; pkill -x pmock 2>/dev/null; pkill -x xc 2>/dev/null
  pkill -f "pe2e-targets" 2>/dev/null
  sleep 0.5
}
up() {
  down
  ulimit -n 65536
  rm -f $T/run/*
  cd $T/run
  setsid python3 $S/targets.py pe2e-targets >$T/run/targets.log 2>&1 &
  setsid $T/pmock -addr 127.0.0.1:31080 -fixtures $T/fx -scenario s1 -log $T/run/mock.jsonl >/dev/null 2>$T/run/mock.err &
  sleep 0.8
  V2NODE_CORE_RS=$T/pcore setsid $T/pcp server -c $T/pcp.json >$T/run/pcp.out 2>$T/run/pcp.err &
  setsid $T/xc run -c $T/client.json >$T/run/client.log 2>&1 &
  for i in $(seq 1 60); do
    n=$(ss -Htln | grep -cE '127.0.0.1:3106[1-9]\b')
    [ "$n" = 9 ] && break
    sleep 0.25
  done
  echo "listening TCP nodes: $(ss -Htln | grep -cE '127.0.0.1:3106[1-9]\b'), UDP: $(ss -Hulpn | grep -cE '127.0.0.1:3106[1-9]\b')"
  sleep 1
}
"$@"
