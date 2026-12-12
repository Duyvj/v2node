#!/bin/bash
# env: CORE (core binary), CP (control plane), SPEED_RUNS (default 10)
S=$(cd "$(dirname "$0")" && pwd)
T=$HOME/.cache/v2node-proto-test
bash $S/setup.sh || exit 1
bash $S/stack.sh up
python3 $S/run.py main
python3 $S/run.py v121
sleep 5
python3 $S/run.py traffic
python3 $S/clockwatch.py 300 > $T/run/clock.txt &
python3 $S/run.py speed ${SPEED_RUNS:-10}
python3 $S/run.py hold
echo "--- core errors"; grep -iE "error|panick" $T/run/pcp.err | grep -v "ended:" | tail -10
bash $S/stack.sh down
wait
cat $T/run/clock.txt
