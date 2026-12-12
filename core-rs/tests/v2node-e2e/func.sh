#!/bin/bash
# Functional e2e for both node types. env: FLOW, CORE
D=$(cd "$(dirname "$0")" && pwd)
E=$HOME/.cache/v2node-e2e; R=$E/run; LG=${LOADGEN:-loadgen}; T=45.45.45.45:19000
LEVEL=info FLOW=${FLOW:-} bash $D/setup.sh || exit 1
bash $D/stack.sh up
ms() { date +%s%3N; }
scenario() { curl -s -X POST "http://127.0.0.1:18080/_mock/scenario?name=$1" >/dev/null; }
dl() { timeout ${4:-30} $LG dl -socks 127.0.0.1:$1 -n ${2:-1} -mb ${3:-1} -target $T; }
ok() { dl "$@" | grep -q 'failed=0 '; }
pushes() {  # node uid from_line -> "up down"
  tail -n +$3 $R/mock.jsonl | python3 -c "
import sys, json
up = down = 0
for l in sys.stdin:
    e = json.loads(l)
    if e['path'].endswith('/push') and e['query'].get('node_id') == '$1':
        v = e.get('body', {}).get('$2')
        if v: up += v[0]; down += v[1]
print(up, down)"
}
alive_ips() {  # node -> all "uid:ip" ever reported
  python3 -c "
import sys, json
s = set()
for l in open('$R/mock.jsonl'):
    e = json.loads(l)
    if e['path'].endswith('/alive') and e['method'] == 'POST' and e['query'].get('node_id') == '$1':
        for u, ips in e.get('body', {}).items():
            for ip in ips: s.add(u + ':' + ip)
print(' '.join(sorted(s)))"
}
echo "core: $(readlink -f /proc/$(pgrep -x v2node-core-rs || pgrep -x v2node-core)/exe)  flow='${FLOW:-}'"
grep -h 'Added .* new users' $R/v2node.err

for kind in vless anytls; do
  if [ $kind = vless ]; then B=22100; NODE=51; PORT=20051; else B=22200; NODE=52; PORT=20052; fi
  echo "=========== $kind (node $NODE)"
  scenario s1; sleep 6
  # 1 wrong uuid / users
  ok $((B+1)) && echo "user1: PASS" || echo "user1: FAIL"
  ok $((B+5)) && echo "wrong uuid rejected: FAIL (it worked)" || echo "wrong uuid rejected: PASS"
  ok $((B+6)) && echo "user300 (last of 300): PASS" || echo "user300: FAIL"
  ok $((B+7)) && echo "user301 before add: FAIL (it worked)" || echo "user301 rejected before add: PASS"
  # no PROXY header -> refused
  if [ $kind = anytls ]; then
    curl -sk --max-time 3 https://127.0.0.1:$PORT/ >/dev/null 2>&1 && echo "no PROXY header refused: FAIL" || echo "no PROXY header refused: PASS"
  fi
  # 2 traffic accounting
  sleep 6; L=$(($(wc -l < $R/mock.jsonl)+1))
  dl $((B+1)) 2 64 60
  sleep 7
  read up down <<< "$(pushes $NODE 1 $L)"
  echo "traffic user1: sent=134217728 reported_down=$down reported_up=$up  diff=$(python3 -c "print('%.4f%%' % (abs($down-134217728)/134217728*100))")"
  # 3 speed limit: user2 = 10 Mbps, 4 connections, 4 x 8 MiB
  t0=$(ms); out=$(dl $((B+2)) 4 8 90); t1=$(ms)
  echo "speed limit user2 (10 Mbps): $out"
  python3 -c "
b=4*8*1048576; s=($t1-$t0)/1000
print('  avg %.2f Mbps over %.1fs; after the 1.25 MB initial burst: %.2f Mbps' % (b*8/s/1e6, s, (b-1250000)*8/s/1e6))"
  # 4 device limit: user3 device_limit=1
  ok $((B+3)) && echo "user3 from 198.51.100.10 (alive=0): PASS" || echo "user3 first ip: FAIL"
  ( for i in $(seq 1 16); do dl $((B+3)) >/dev/null 2>&1; sleep 1; done ) &
  KEEP=$!
  scenario s2; sleep 12
  ok $((B+3)) && echo "user3 same ip after panel alive=1: PASS" || echo "user3 same ip after alive=1: FAIL"
  ok $((B+4)) && echo "user3 second ip 198.51.100.20 rejected: FAIL (it worked)" || echo "user3 second ip 198.51.100.20 rejected: PASS"
  ok $((B+1)) && echo "user1 unaffected: PASS" || echo "user1 unaffected: FAIL"
  wait $KEEP
  # 5 hot remove / add
  $E/e2etool hold -socks 127.0.0.1:$((B+8)) > $R/hold4.$kind 2>&1 &
  H4=$!
  $E/e2etool hold -socks 127.0.0.1:$((B+1)) > $R/hold1.$kind 2>&1 &
  H1=$!
  sleep 2
  echo "holds: user4=$(head -1 $R/hold4.$kind | cut -d' ' -f1) user1=$(head -1 $R/hold1.$kind | cut -d' ' -f1)"
  N0=$(grep -c "user deleted.*$kind" $R/v2node.err)
  C0=$(ss -Htn state established dst $T | wc -l)
  scenario s3; tsw=$(ms)
  for i in $(seq 1 400); do [ "$(grep -c "user deleted.*$kind" $R/v2node.err)" -gt "$N0" ] && break; sleep 0.02; done
  tdel=$(ms)
  for i in $(seq 1 150); do [ "$(ss -Htn state established dst $T | wc -l)" -lt "$C0" ] && break; sleep 0.02; done
  echo "core closed the removed user's target connection $(( $(ms) - tdel )) ms after the control plane logged the deletion (20 ms polling; held target conns $C0 -> $(ss -Htn state established dst $T | wc -l))"
  for i in $(seq 1 150); do grep -q closed $R/hold4.$kind && break; sleep 0.02; done
  tclosed=$(awk '/closed/{print $2}' $R/hold4.$kind)
  grep -h "user deleted.*$kind" $R/v2node.err | tail -1
  if [ -n "$tclosed" ]; then echo "removed user4: connection closed $((tclosed-tdel)) ms relative to the control plane's log line ($((tclosed-tsw)) ms after the panel change): PASS"; else echo "removed user4 connection still open: FAIL"; fi
  sleep 2
  grep -q closed $R/hold1.$kind && echo "user1 held connection survived: FAIL" || echo "user1 held connection survived: PASS"
  ok $((B+8)) && echo "removed user4 new connection rejected: FAIL (it worked)" || echo "removed user4 new connection rejected: PASS"
  ok $((B+7)) && echo "added user301 works: PASS" || echo "added user301: FAIL"
  ok $((B+1)) && echo "user1 still works: PASS" || echo "user1: FAIL"
  sleep 6
  echo "alive reports (uid:ip): $(alive_ips $NODE)"
  kill $H4 $H1 2>/dev/null
done
echo "--- core/control warnings+errors"
grep -v 'level=info\|level=debug' $R/v2node.err | tail -10
echo "--- rejected / ended lines (sample)"
grep -c 'ended:' $R/v2node.err
grep 'ended:' $R/v2node.err | sed 's/.*ended: //' | sort | uniq -c | sort -rn | head -12
