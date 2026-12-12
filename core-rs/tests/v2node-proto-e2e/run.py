import os
import json, socket, statistics, struct, sys, time, urllib.request, threading

T = os.path.expanduser('~/.cache/v2node-proto-test')
TARGET = '45.45.45.46'
ECHO, SOURCE, UDP_ECHO = 31990, 31991, 31992
NODES = {61: 'trojan+TLS', 62: 'vmess', 63: 'ss aes-128-gcm', 64: 'ss 2022-aes-128', 65: 'vless',
         66: 'ss chacha20-poly1305', 67: 'ss aes-256-gcm', 68: 'trojan+REALITY', 69: 'vmess+REALITY'}

def port(node, slot): return 31000 + (node - 60) * 100 + slot

def socks(p, dport, timeout=5):
    s = socket.create_connection(('127.0.0.1', p), timeout=timeout)
    s.sendall(b'\x05\x01\x00'); assert s.recv(2) == b'\x05\x00'
    s.sendall(b'\x05\x01\x00\x01' + socket.inet_aton(TARGET) + struct.pack('>H', dport))
    r = recvn(s, 10); assert r[1] == 0, r
    return s

def recvn(s, n):
    b = b''
    while len(b) < n:
        d = s.recv(n - len(b))
        if not d: raise EOFError('closed after %d of %d' % (len(b), n))
        b += d
    return b

def echo(p, size):
    s = socks(p, ECHO)
    data = bytes(range(256)) * (size // 256)
    threading.Thread(target=s.sendall, args=(data,), daemon=True).start()
    got = recvn(s, len(data)); s.close()
    assert got == data
    return len(data)

def download(p, size):
    s = socks(p, SOURCE, timeout=30)
    s.sendall(struct.pack('>Q', size)); t = time.monotonic()
    recvn(s, size); dt = time.monotonic() - t; s.close()
    return dt

def udp(p, payloads):
    c = socket.create_connection(('127.0.0.1', p), timeout=5)
    c.sendall(b'\x05\x01\x00'); assert c.recv(2) == b'\x05\x00'
    c.sendall(b'\x05\x03\x00\x01\x00\x00\x00\x00\x00\x00')
    r = recvn(c, 10); assert r[1] == 0, r
    relay = (socket.inet_ntoa(r[4:8]), struct.unpack('>H', r[8:10])[0])
    u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); u.settimeout(3)
    hdr = b'\x00\x00\x00\x01' + socket.inet_aton(TARGET) + struct.pack('>H', UDP_ECHO)
    ok = 0
    for pl in payloads:
        u.sendto(hdr + pl, relay)
        try:
            d, _ = u.recvfrom(65536)
            if d[10:] == b'echo:' + pl: ok += 1
        except socket.timeout:
            pass
    u.close(); c.close()
    return ok

def wrong(p):
    socket.create_connection(('127.0.0.1', p), timeout=3).close()  # the socks inbound is up
    try:
        s = socks(p, ECHO, timeout=3)
        s.sendall(b'hello'); d = s.recv(5); s.close()
        return 'rejected' if d == b'' else 'RELAYED!'
    except (OSError, EOFError, AssertionError):
        return 'rejected'

def pushes():
    out = {}
    for line in open(T + '/run/mock.jsonl'):
        r = json.loads(line)
        if '/push' not in r.get('path', ''): continue
        q = r['query']['node_id']
        nid = int(q[0] if isinstance(q, list) else q)
        body = r['body']
        if isinstance(body, str): body = json.loads(body)
        for uid, (up, down) in body.items():
            k = (nid, int(uid)); a = out.get(k, [0, 0]); out[k] = [a[0] + up, a[1] + down]
    return out

UDP_PAYLOADS = [b'p%d' % i * (i + 1) for i in range(5)]  # 30 bytes up, 55 down

phase = sys.argv[1]
if phase == 'main':
    print('| node | wrong uuid | user1 TCP echo 1 MiB | UDP echo | VMess AuthenticatedLength echo |')
    print('|---|---|---|---|---|')
    for n, name in NODES.items():
        w = wrong(port(n, 5))
        size = echo(port(n, 1), 1 << 20)
        u = udp(port(n, 1), UDP_PAYLOADS)
        al = '-'
        if n in (62, 69):
            al = 'ok (%d B)' % echo(port(n, 3), 1 << 20)
        print('| %s | %s | ok (%d B) | %d/5 | %s |' % (name, w, size, u, al))
elif phase == 'v121':
    # v1.2.1: VMess AuthenticatedLength + Mux.Cool (concurrency and XUDP) for user 4 on the VMess
    # nodes, and v1/v7 UUID users 301/302 on every node; billing compared with the pushes.
    before = pushes()
    expect = {}
    def add(k, up, down):
        a = expect.setdefault(k, [0, 0]); a[0] += up; a[1] += down
    rows = []
    for n in (62, 69):
        sizes = [64 << 10, 128 << 10, 256 << 10, 512 << 10]
        done = []
        th = [threading.Thread(target=lambda z=z: done.append(echo(port(n, 4), z))) for z in sizes]
        for t in th: t.start()
        for t in th: t.join()
        u = udp(port(n, 4), UDP_PAYLOADS)
        add((n, 4), sum(done) + 30 * u // 5, sum(done) + 55 * u // 5)
        rows.append('| %s | user4 mux+AuthenticatedLength | %d parallel TCP echoes %s B | %d/5 |' % (NODES[n], len(done), '+'.join(map(str, sorted(done))), u))
    for n in NODES:
        for slot, uid in ((6, 301), (7, 302)):
            size = echo(port(n, slot), 256 << 10)
            u = udp(port(n, slot), UDP_PAYLOADS)
            add((n, uid), size + 30 * u // 5, size + 55 * u // 5)
            rows.append('| %s | user%d (%s UUID) | TCP echo %d B | %d/5 |' % (NODES[n], uid, 'v1' if uid == 301 else 'v7', size, u))
    print('| node | client | TCP | UDP echo |')
    print('|---|---|---|---|')
    print('\n'.join(rows))
    time.sleep(8)
    after = pushes()
    print()
    print('| node | user | expected up/down | pushed up/down | exact |')
    print('|---|---|---|---|---|')
    for k in sorted(expect):
        b = before.get(k, [0, 0]); a = after.get(k, [0, 0])
        got = [a[0] - b[0], a[1] - b[1]]
        print('| %s | %d | %d/%d | %d/%d | %s |' % (NODES[k[0]], k[1], expect[k][0], expect[k][1], got[0], got[1], 'yes' if got == expect[k] else 'NO'))
elif phase == 'speed':
    reps = int(sys.argv[2]) if len(sys.argv) > 2 else 10
    print('| node | 4 MiB downloads at 10 Mbps, seconds (%d runs) | min | mean | aggregate Mbps |' % reps)
    print('|---|---|---|---|---|')
    for n, name in NODES.items():
        times = [download(port(n, 2), 4 << 20) for _ in range(reps)]
        agg = reps * (4 << 20) * 8 / sum(times) / 1e6
        print('| %s | %s | %.2f | %.2f | %.1f |' % (name, ' '.join('%.2f' % t for t in times), min(times), statistics.mean(times), agg))
elif phase == 'traffic':
    p = pushes()
    print('| node | user | pushed up | pushed down |')
    print('|---|---|---|---|')
    for k in sorted(p): print('| %s | %d | %d | %d |' % (NODES[k[0]], k[1], p[k][0], p[k][1]))
elif phase == 'hold':
    conns = {n: socks(port(n, 1), ECHO, timeout=30) for n in NODES}
    for s in conns.values(): s.sendall(b'ping'); assert recvn(s, 4) == b'ping'
    t0 = time.monotonic()
    urllib.request.urlopen(urllib.request.Request('http://127.0.0.1:31080/_mock/scenario?name=s2', method='POST')).read()
    res = {}
    for n, s in conns.items():
        s.settimeout(15)
        try:
            d = s.recv(10)
            res[n] = 'closed after %.1fs' % (time.monotonic() - t0) if d == b'' else 'data?'
        except socket.timeout:
            res[n] = 'STILL OPEN'
        except OSError as e:
            res[n] = 'closed (%s) after %.1fs' % (type(e).__name__, time.monotonic() - t0)
    print('| node | held conn of removed user | new conn |')
    print('|---|---|---|')
    for n in NODES:
        print('| %s | %s | %s |' % (NODES[n], res[n], wrong(port(n, 1))))
