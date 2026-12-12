#!/bin/bash
# Builds the e2e helpers and writes fixtures + client config into $HOME/.cache/v2node-e2e.
# env: FLOW ("" or xtls-rprx-vision), PP (1 = acceptProxyProtocol, default 1)
set -eu
export PATH=/usr/local/go/bin:$HOME/.cargo/bin:$PATH
D=$(cd "$(dirname "$0")" && pwd)
E=$HOME/.cache/v2node-e2e
mkdir -p $E/fx $E/run $E/tool
cp $D/e2etool/main.go $E/tool/main.go
(cd $E/tool && { [ -f go.mod ] || go mod init e2etool >/dev/null 2>&1; } && go build -o $E/e2etool .)
command -v "${LOADGEN:-loadgen}" >/dev/null || { echo "build the loadgen tool to ${LOADGEN:-loadgen} first"; exit 1; }
XC=${XRAY_CLIENT:-xray-client}
if [ ! -f $E/reality.keys ]; then $XC x25519 > $E/reality.keys; fi
if [ ! -f $E/anytls.key ]; then
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 3650 \
    -keyout $E/anytls.key -out $E/anytls.crt -subj "/CN=test.example.com" \
    -addext "subjectAltName=DNS:test.example.com" 2>/dev/null
fi
PIN=$(openssl x509 -in $E/anytls.crt -outform der | sha256sum | cut -d' ' -f1)
PIN=$PIN FLOW=${FLOW:-} PP=${PP:-1} python3 - <<'PY'
import json, os, uuid
E = os.path.expanduser('~/.cache/v2node-e2e')
flow = os.environ['FLOW']; pp = os.environ['PP'] == '1'
keys = dict(l.strip().split(': ', 1) for l in open(E + '/reality.keys') if ': ' in l)
priv = keys['PrivateKey']; pub = [v for k, v in keys.items() if 'Public' in k][0]

def uid(i):
    if i <= 9: return '%d%d%d%d%d%d%d%d-%d%d%d%d-4%d%d%d-8%d%d%d-%s' % ((i,) * 18 + (str(i) * 12,))
    return str(uuid.UUID(int=i * 7919 + 12345, version=4))

def users(ids):
    out = []
    for i in ids:
        out.append({"id": i, "uuid": uid(i), "speed_limit": 10 if i == 2 else 0, "device_limit": 1 if i == 3 else 0})
    return {"users": out}

base = {"push_interval": 5, "pull_interval": 5, "device_online_min_traffic": 0, "node_report_min_traffic": 0}
ns = {"acceptProxyProtocol": True} if pp else {}
vless = {"protocol": "vless", "listen_ip": "127.0.0.1", "server_port": 20051, "routes": [], "base_config": base,
         "tls": 2, "tls_settings": {"server_name": "reality.test", "dest": "45.45.45.45", "server_port": "8443",
                                     "short_id": "abcd", "private_key": priv, "xver": "0"},
         "network": "tcp", "network_settings": ns, "encryption": "", "flow": flow}
anytls = {"protocol": "anytls", "listen_ip": "127.0.0.1", "server_port": 20052, "routes": [], "base_config": base,
          "tls": 1, "tls_settings": {"server_name": "test.example.com", "cert_mode": "remote",
                                      "cert_file": E + "/run/anytls52.cer", "key_file": E + "/run/anytls52.key",
                                      "tls_cert": open(E + '/anytls.crt').read(), "tls_key": open(E + '/anytls.key').read()},
          "network": "tcp", "network_settings": ns,
          "padding_scheme": ["stop=8", "0=30-30", "1=100-400", "2=400-500,c,500-1000,c,500-1000,c,500-1000,c,500-1000",
                             "3=9-9,500-1000", "4=500-1000", "5=500-1000", "6=500-1000", "7=500-1000"]}
scen = {
    's1': (users(range(1, 301)), {"alive": {}}),
    's2': (users(range(1, 301)), {"alive": {"3": 1}}),
    's3': (users([i for i in range(1, 302) if i != 4]), {"alive": {"3": 1}}),
}
for name, (u, a) in scen.items():
    d = E + '/fx/' + name; os.makedirs(d, exist_ok=True)
    json.dump(vless, open(d + '/node_51.json', 'w')); json.dump(anytls, open(d + '/node_52.json', 'w'))
    json.dump(u, open(d + '/users.json', 'w')); json.dump(a, open(d + '/alive.json', 'w'))

json.dump({"Log": {"Level": os.environ.get("LEVEL", "warning"), "Output": "", "Access": "none"},
           "Nodes": [{"ApiHost": "http://127.0.0.1:18080", "NodeID": n, "ApiKey": "test-token-123", "Timeout": 5, "DisableSniffing": True} for n in (51, 52)]},
          open(E + '/v2node.json', 'w'))

# client: socks 221xx -> vless node, 222xx -> anytls node
# +1 user1, +2 user2 (10 Mbps), +3 user3 via shim A, +4 user3 via shim B, +5 wrong uuid, +6 user300, +7 user301, +8 user4
slots = {1: (uid(1), 'A'), 2: (uid(2), 'A'), 3: (uid(3), 'A'), 4: (uid(3), 'B'),
         5: ('deadbeef-dead-4ead-8ead-deadbeefdead', 'A'), 6: (uid(300), 'A'), 7: (uid(301), 'A'), 8: (uid(4), 'A')}
inb, outb, rules = [], [], []
for kind, base_port, node_port in (('vless', 22100, 20051), ('anytls', 22200, 20052)):
    for slot, (u, shim) in slots.items():
        tag = '%s%d' % (kind, slot)
        port = (node_port + (3000 if shim == 'A' else 3100)) if pp else node_port
        inb.append({"tag": 'i-' + tag, "listen": "127.0.0.1", "port": base_port + slot, "protocol": "socks", "settings": {"udp": False}})
        if kind == 'vless':
            user = {"id": u, "encryption": "none"}
            if flow: user["flow"] = flow
            outb.append({"tag": 'o-' + tag, "protocol": "vless",
                         "settings": {"vnext": [{"address": "127.0.0.1", "port": port, "users": [user]}]},
                         "streamSettings": {"network": "tcp", "security": "reality",
                                            "realitySettings": {"serverName": "reality.test", "fingerprint": "chrome",
                                                                "publicKey": pub, "shortId": "abcd"}}})
        else:
            outb.append({"tag": 'o-' + tag, "protocol": "anytls",
                         "settings": {"address": "127.0.0.1", "port": port, "password": u},
                         "streamSettings": {"network": "tcp", "security": "tls",
                                            "tlsSettings": {"serverName": "test.example.com", "pinnedPeerCertSha256": os.environ['PIN']}}})
        rules.append({"type": "field", "inboundTag": ['i-' + tag], "outboundTag": 'o-' + tag})
json.dump({"log": {"loglevel": "warning"}, "inbounds": inb, "outbounds": outb, "routing": {"rules": rules}},
          open(E + '/client.json', 'w'), indent=1)
PY
echo setup ok
