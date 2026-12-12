#!/bin/bash
# Own e2e stack for trojan/vmess/shadowsocks/vless on ports 31xxx. Process names: pcp, pcore, pmock, xc, pe2e-*.
# env: CORE (default: release build), CP (control plane, default v2node on PATH)
set -eu
T=$HOME/.cache/v2node-proto-test
mkdir -p $T/fx $T/run
cp "$(command -v "${CP:-v2node}")" $T/pcp
cp "$(command -v "${CORE:-v2node-core-rs}")" $T/pcore
cp "$(command -v "${MOCKPANEL:-mockpanel}")" $T/pmock
cp "$(command -v "${XRAY_CLIENT:-xray-client}")" $T/xc
if [ ! -f $T/test.key ]; then
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 3650 \
    -keyout $T/test.key -out $T/test.crt -subj "/CN=test.example.com" \
    -addext "subjectAltName=DNS:test.example.com" 2>/dev/null
fi
if [ ! -f $T/reality.keys ]; then $T/xc x25519 > $T/reality.keys; fi
ip addr add 45.45.45.46/32 dev lo 2>/dev/null || true
PIN=$(openssl x509 -in $T/test.crt -outform der | sha256sum | cut -d' ' -f1) python3 - <<'PY'
import json, os, base64
T = os.path.expanduser('~/.cache/v2node-proto-test')
keys = dict(l.strip().split(': ', 1) for l in open(T + '/reality.keys') if ': ' in l)
PRIV = keys['PrivateKey']; PUB = [v for k, v in keys.items() if 'Public' in k][0]
# 301/302: a v1 and a v7 UUID (xray accepts any UUID version).
ODD = {301: '6ba7b810-9dad-11d1-80b4-00c04fd430c8', 302: '01890a5d-ac96-7b4c-8ab2-4f6f2e1d3c4b'}
def uid(i): return ODD.get(i) or '%08x-1111-4111-8111-%012x' % (i, i)
def users(ids):
    return {"users": [{"id": i, "uuid": uid(i), "speed_limit": 10 if i == 2 else 0, "device_limit": 1 if i == 3 else 0} for i in ids]}
base = {"push_interval": 3, "pull_interval": 3, "device_online_min_traffic": 0, "node_report_min_traffic": 0}
IPSK = "MTIzNDU2Nzg5MDEyMzQ1Ng=="
def node(proto, port, **kw):
    d = {"protocol": proto, "listen_ip": "127.0.0.1", "server_port": port, "routes": [], "base_config": base}
    d.update(kw); return d
reality = {"server_name": "reality.test", "dest": "45.45.45.46", "server_port": "31443", "short_id": "abcd",
           "private_key": PRIV, "xver": "0"}
nodes = {
  61: node("trojan", 31061, tls=1, tls_settings={"server_name": "test.example.com", "cert_mode": "file",
           "cert_file": T + "/test.crt", "key_file": T + "/test.key"}, network="", network_settings=None),
  62: node("vmess", 31062, tls=0, network="tcp", network_settings={}),
  63: node("shadowsocks", 31063, cipher="aes-128-gcm", server_key=""),
  64: node("shadowsocks", 31064, cipher="2022-blake3-aes-128-gcm", server_key=IPSK, network_settings={"acceptProxyProtocol": False}),
  65: node("vless", 31065, tls=0, network="tcp", network_settings={}, encryption="", flow=""),
  66: node("shadowsocks", 31066, cipher="chacha20-ietf-poly1305", server_key=""),
  67: node("shadowsocks", 31067, cipher="aes-256-gcm", server_key=""),
  68: node("trojan", 31068, tls=2, tls_settings=reality, network="tcp", network_settings={}),
  69: node("vmess", 31069, tls=2, tls_settings=reality, network="tcp", network_settings={}),
}
for name, ids in (('s1', range(1, 303)), ('s2', range(2, 303))):
    d = T + '/fx/' + name; os.makedirs(d, exist_ok=True)
    for n, cfg in nodes.items(): json.dump(cfg, open('%s/node_%d.json' % (d, n), 'w'))
    json.dump(users(ids), open(d + '/users.json', 'w')); json.dump({"alive": {}}, open(d + '/alive.json', 'w'))
json.dump({"Log": {"Level": "info", "Output": "", "Access": "none"},
           "Nodes": [{"ApiHost": "http://127.0.0.1:31080", "NodeID": n, "ApiKey": "tok", "Timeout": 5, "Core": "shoes"} for n in nodes]},
          open(T + '/pcp.json', 'w'))
# client: socks 31000 + (node-60)*100 + slot: slot 1 user1, 2 user2 (10 Mbps), 3 user1 with VMess
# AuthenticatedLength, 4 user4 (VMess: AuthenticatedLength + mux with concurrency and xudp),
# 5 wrong uuid, 6 user301 (v1 UUID), 7 user302 (v7 UUID)
slots = {1: uid(1), 2: uid(2), 3: uid(1), 4: uid(4), 5: 'deadbeef-dead-4ead-8ead-deadbeefdead',
         6: uid(301), 7: uid(302)}
ss = {63: "aes-128-gcm", 66: "chacha20-poly1305", 67: "aes-256-gcm"}
inb, outb, rules = [], [], []
for n in nodes:
    for slot, u in slots.items():
        tag = '%d-%d' % (n, slot); port = 31000 + (n - 60) * 100 + slot
        inb.append({"tag": 'i' + tag, "listen": "127.0.0.1", "port": port, "protocol": "socks", "settings": {"udp": True, "ip": "127.0.0.1"}})
        sp = nodes[n]["server_port"]
        if n in (61, 68):
            o = {"protocol": "trojan", "settings": {"servers": [{"address": "127.0.0.1", "port": sp, "password": u}]}}
        elif n in (62, 69):
            user = {"id": u, "security": "auto"}
            if slot in (3, 4): user["experiments"] = "AuthenticatedLength"
            o = {"protocol": "vmess", "settings": {"vnext": [{"address": "127.0.0.1", "port": sp, "users": [user]}]}}
            if slot == 4: o["mux"] = {"enabled": True, "concurrency": 8, "xudpConcurrency": 8, "xudpProxyUDP443": "allow"}
        elif n in ss:
            o = {"protocol": "shadowsocks", "settings": {"servers": [{"address": "127.0.0.1", "port": sp, "method": ss[n], "password": u}]}}
        elif n == 65:
            o = {"protocol": "vless", "settings": {"vnext": [{"address": "127.0.0.1", "port": sp, "users": [{"id": u, "encryption": "none"}]}]}}
        else:
            upsk = base64.b64encode(u.encode()[:16]).decode()
            o = {"protocol": "shadowsocks", "settings": {"servers": [{"address": "127.0.0.1", "port": sp, "method": "2022-blake3-aes-128-gcm", "password": IPSK + ":" + upsk}]}}
        if n == 61:
            o["streamSettings"] = {"network": "tcp", "security": "tls", "tlsSettings": {"serverName": "test.example.com", "pinnedPeerCertSha256": os.environ['PIN']}}
        if n in (68, 69):
            o["streamSettings"] = {"network": "tcp", "security": "reality", "realitySettings": {
                "serverName": "reality.test", "fingerprint": "chrome", "publicKey": PUB, "shortId": "abcd"}}
        o["tag"] = 'o' + tag; outb.append(o)
        rules.append({"type": "field", "inboundTag": ['i' + tag], "outboundTag": 'o' + tag})
json.dump({"log": {"loglevel": "warning"}, "inbounds": inb, "outbounds": outb, "routing": {"rules": rules}}, open(T + '/client.json', 'w'), indent=1)
PY
echo setup ok
