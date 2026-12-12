#!/bin/bash
D=$(cd "$(dirname "$0")" && pwd)
E=$HOME/.cache/v2node-e2e; R=$E/run
CORE=${CORE:-v2node-core-rs}
bash $D/stack.sh down
echo "== process contract"
mkdir -p $R; rm -f $R/p.fifo $R/p.sock; mkfifo $R/p.fifo
$CORE --socket $R/p.sock < $R/p.fifo 2>$R/p.err &
CP=$!
exec 8>$R/p.fifo
sleep 0.5
[ -S $R/p.sock ] && echo "socket created: PASS" || echo "socket created: FAIL"
kill -TERM $CP; kill -INT $CP; sleep 0.5
kill -0 $CP 2>/dev/null && echo "SIGTERM+SIGINT ignored: PASS" || echo "SIGTERM+SIGINT ignored: FAIL"
exec 8>&-
sleep 0.5
kill -0 $CP 2>/dev/null && echo "exit on stdin close: FAIL" || echo "exit on stdin close: PASS (exit code $(wait $CP; echo $?))"
[ -e $R/p.sock ] && echo "socket removed: FAIL" || echo "socket removed: PASS"

LEVEL=info bash $D/setup.sh || exit 1
bash $D/stack.sh up
echo "== handshake timeouts (seconds until the server closes a silent connection)"
python3 - <<'PY'
import socket, time
for name, port in (('anytls, no PROXY header', 20052), ('anytls, PROXY header then silence', 23052), ('vless reality, PROXY header then silence', 23051)):
    s = socket.create_connection(('127.0.0.1', port)); t = time.time(); s.settimeout(20)
    try:
        d = s.recv(10); print('  %-42s closed after %.2f s' % (name, time.time() - t))
    except Exception as e:
        print('  %-42s %r after %.2f s' % (name, e, time.time() - t))
PY
echo "== private destinations (xray freedom default: blocked for vless, allowed for anytls)"
for p in 22101 22201; do
  for u in http://127.0.0.1:18080/ ; do
    code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 6 --socks5 127.0.0.1:$p $u); echo "  socks $p ip 127.0.0.1 -> http_code=$code"
    code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 6 --socks5-hostname 127.0.0.1:$p http://localhost:18080/); echo "  socks $p name localhost -> http_code=$code"
  done
done
echo "== domain destination"
for p in 22101 22201; do
  echo "  socks $p https://www.microsoft.com -> $(curl -s -o /dev/null -w '%{http_code}' --max-time 10 --socks5-hostname 127.0.0.1:$p https://www.microsoft.com/)"
done
echo "== idle timeout (120 s)"
$E/e2etool hold -socks 127.0.0.1:22101 > $R/idle.vless 2>&1 &
$E/e2etool hold -socks 127.0.0.1:22201 > $R/idle.anytls 2>&1 &
sleep 126
for k in vless anytls; do
  python3 - $R/idle.$k $k <<'PY'
import sys
d = dict(l.split() for l in open(sys.argv[1]) if len(l.split()) == 2)
print('  %s: %s' % (sys.argv[2], 'closed after %.1f s' % ((int(d['closed']) - int(d['up'])) / 1000) if 'closed' in d else 'still open: ' + str(d)))
PY
done
grep 'ended' $R/v2node.err | sed 's/.*ended: //' | sort | uniq -c
