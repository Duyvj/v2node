#!/bin/bash
# RSS idle / with HOLD_N held connections per node type. env: CORE, HOLD_N, FLOW
D=$(cd "$(dirname "$0")" && pwd)
E=$HOME/.cache/v2node-e2e; R=$E/run; LG=${LOADGEN:-loadgen}; T=45.45.45.45:19000
HOLD_N=${HOLD_N:-2000}
LEVEL=warning FLOW=${FLOW:-} bash $D/setup.sh || exit 1
bash $D/stack.sh up
ulimit -n 1048576
P=$(pgrep -x v2node-core-rs || pgrep -x v2node-core)
rss() { awk '/VmRSS/{print int($2/1024)}' /proc/$1/status; }
cpu() { awk '{printf "%.2f", ($14+$15)/100}' /proc/$1/stat; }
echo "core: $(readlink -f /proc/$P/exe)  users=300 x 2 nodes  flow='${FLOW:-}'"
sleep 10
echo "idle_rss_mb=$(rss $P) threads=$(ls /proc/$P/task | wc -l)"
for kind in vless anytls; do
  if [ $kind = vless ]; then port=22101; nport=20051; else port=22201; nport=20052; fi
  fifo=$R/hold.$kind; rm -f $fifo; mkfifo $fifo
  c0=$(cpu $P); t0=$(date +%s%3N)
  $LG hold -socks 127.0.0.1:$port -n $HOLD_N -target $T <$fifo >$R/hold.$kind.out &
  HP=$!
  exec 9>$fifo
  for i in $(seq 1 600); do grep -q held $R/hold.$kind.out 2>/dev/null && break; sleep 0.5; done
  t1=$(date +%s%3N)
  echo "$kind: $(cat $R/hold.$kind.out)  setup_s=$(( (t1-t0)/1000 )).$(( (t1-t0)%1000/100 )) core_cpu_s=$(awk -v a=$c0 -v b=$(cpu $P) 'BEGIN{printf "%.2f", b-a}')"
  sleep 10
  echo "$kind: hold_${HOLD_N}_rss_mb=$(rss $P)  estab_on_node_port=$(ss -Htn state established "( sport = :$nport )" | wc -l)  core_to_target=$(ss -Htn state established dst $T | wc -l)"
  exec 9>&-; wait $HP
  sleep 30
  echo "$kind: after_close_30s_rss_mb=$(rss $P)  estab_on_node_port=$(ss -Htn state established "( sport = :$nport )" | wc -l)"
done
dlout=$($LG dl -socks 127.0.0.1:22101 -n 16 -mb 256 -target $T); echo "vless  dl 16x256MB: $dlout"
dlout=$($LG dl -socks 127.0.0.1:22201 -n 16 -mb 256 -target $T); echo "anytls dl 16x256MB: $dlout"
echo "after_dl_rss_mb=$(rss $P) hwm_mb=$(awk '/VmHWM/{print int($2/1024)}' /proc/$P/status)"
echo "--- stderr (warning level)"; cat $R/v2node.err | head -20
bash $D/stack.sh down
