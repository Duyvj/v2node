# v1.2.0 inventory: what v2node-core-rs refuses today (v1.1.3) and the Go core serves

Base: shoes fork `core-rs` at fd3a13d (v1.1.3), refusal code `src/v2node/node.rs`
`check_supported`; control-plane routing `rust/app/src/core.rs` (`rs_cert_mode`, `wants_rs`).
Original: wyx2685/v2node before migration; xray fork `wyx2685/xray-core@v0.0.0-20261105071511-0061c59f331a`
(Go module cache in WSL `$GOMODCACHE/github.com/wyx2685/`), lego v4.35.2.

Column "v1.1.3": **served** = the Rust core serves it; **refused** = `add_node`/`request_cert`
answers "v2node-core-rs does not support ..." and the node falls back to the Go core;
**differs** = served, but not like the original (see shoes `V2NODE.md`, "Differences").
Column "v1.2.0" is filled in at the end of this run (see the last section).

## 1. Node types (panel `protocol`)

The panel accepts `vmess trojan hysteria2 tuic anytls vless` (security from `tls`) and
`shadowsocks` (security forced 0); anything else is "unsupport protocol"
(`api/v2board/node.go:172-181`). Users per type: `core/user.go:116-136`.

| type | original | v1.1.3 | plan |
|---|---|---|---|
| vless | `core/inbound.go:193-258`; users `core/user.go:184-194` (uuid, node flow) | served for network tcp only, flow ""/vision | extend transports (section 2) |
| vless `encryption` mlkem768x25519plus | `core/inbound.go:197-215` builds `decryption` = `mlkem768x25519plus.<mode>.<ticket>[.<padding>].<key>`; other values: error "vless decryption method %s is not support" | refused | port xray `proxy/vless/encryption` (ML-KEM-768 + X25519, 1-RTT/0-RTT tickets, padding) |
| vmess | `core/inbound.go:260-305`, users `core/user.go:164-174` (uuid, security auto; AEAD only, alterId 0) | refused | table auth over AEAD auth-id in shoes `vmess` |
| trojan | `core/inbound.go:307-344` (network "" -> tcp; tcp/ws/grpc only), users `core/user.go:205-213` (password = uuid) | refused | table auth (SHA-224 hex of uuid) in shoes `trojan_handler` |
| shadowsocks (AEAD) | `core/inbound.go:352-432` (network list tcp,udp; random hidden default user), users `core/user.go:224-275`: aes-128-gcm, aes-256-gcm, chacha20-poly1305 (and aliases aead_*/chacha20-ietf-poly1305), password = uuid | refused | multi-user: try each user's key on the salt/first chunk, as xray does (`proxy/shadowsocks/validator.go`) |
| shadowsocks 2022 | same; `server_key` set -> 2022 multi-user (EIH), user key = base64(uuid[:16 or 32]) (`core/user.go:243-252`) | refused | shoes `shadowsocks` aead2022 + identity header lookup |
| shadowsocks HTTP obfs (`network_settings.path/Host`) | `core/inbound.go:382-423`: TCP header type http, TCP only | refused | xray `transport/internet/headers/http` server side |
| hysteria2 | `core/inbound.go:434-473`: brutal up/down unless `ignore_client_bandwidth`, obfs (salamander) via finalmask, ALPN h3 (`:151-154`), users auth = uuid (`core/user.go:277-285`) | refused | shoes `hysteria2_server` with table auth |
| tuic | `core/inbound.go:475-490`: congestion_control, zero_rtt_handshake, ALPN h3; users uuid+password=uuid (`core/user.go:296-305`) | refused | shoes `tuic_server` with table auth |
| anytls | `core/inbound.go:492-537` (any network), users password = uuid | served for tcp | extend transports |

## 2. Transports (`network` + `network_settings`)

| network | allowed for | original | v1.1.3 | plan |
|---|---|---|---|---|
| tcp (raw), no header | vless, vmess, trojan, anytls | `core/inbound.go:229,276,325,502` -> xray `TCPConfig` (`infra/conf/transport_method.go:241`) | served (vless, anytls) | keep |
| tcp header `http` (obfuscation) | same + SS http obfs | xray `transport/internet/headers/http` | refused | implement |
| ws | vless, vmess, trojan, anytls | `WebSocketConfig` (`transport_method.go:620`): path (with `?ed=` early data), host, headers, heartbeatPeriod, acceptProxyProtocol | refused | shoes `websocket` server |
| grpc | vless, vmess, trojan, anytls | `GRPCConfig` (`transport_method.go:585`): serviceName (with `/`-prefixed custom path), multiMode, idle_timeout, ... | refused | gun (`Tun`/`TunMulti`) over HTTP/2 |
| httpupgrade | vless, vmess, anytls (not trojan: `core/inbound.go:324-342`) | `HttpUpgradeConfig` (`transport_method.go:662`): path, host, headers, acceptProxyProtocol | refused | small HTTP/1.1 Upgrade server |
| xhttp / splithttp | vless, vmess, anytls | `SplitHTTPConfig` (`transport_method.go:266`): path, host, mode (auto/packet-up/stream-up/stream-one), extra, xmux, padding... | refused | shoes `xhttp` server |
| other (kcp, quic, ...) | - | error "the network type is not vail" | refused (correct: Go also fails) | keep refusing with the Go error text |
| `acceptProxyProtocol` | all | `core/inbound.go:76-97` | served on tcp | also on ws/httpupgrade/grpc/xhttp listeners |
| `trusted_x_forwarded_for` | needs stream settings (`core/inbound.go:99-107`) | refused | take client IP from those headers on HTTP-based transports |

## 3. Security

| item | original | v1.1.3 | plan |
|---|---|---|---|
| none | - | served | - |
| tls, cert_mode none/"" | plain inbound (`core/inbound.go:134-135`) | served | - |
| tls file/self/remote | `core/inbound.go:136-155`, `node/cert.go:33-91` | served (self = ECDSA P-256 instead of RSA-2048) | keep |
| tls `dns`/`http` (ACME) | `node/cert.go:41-55`, `node/lego.go` | refused (ADR-024) | ACME in Rust (section 5) |
| ALPN h3 for hysteria2/tuic | `core/inbound.go:151-154` | n/a (types refused) | set on QUIC listeners |
| reject_unknown_sni | `core/inbound.go:149` | served (not for wildcard certs) | keep |
| reality | `core/inbound.go:156-185` | served, except `xver` | xver: PROXY header to dest |
| reality `mldsa65Seed` | `core/inbound.go:184` | accepted (shoes signs) | verify with an xray client |
| reality on non-tcp transports (xhttp, grpc) | xray allows REALITY under xhttp/grpc | refused (network) | with transports |

## 4. Routing, DNS, sniffing (`core/custom.go`, dispatcher)

`GetCustomConfig` (`core/custom.go:45-240`) builds one xray router/DNS/outbound set from all nodes:
DNS server `localhost` with `QueryStrategy` UseIPv4 when there is no public IPv6
(`:47-60`), outbounds `Default` (freedom, UseIPv4v6), `block` (blackhole), `dns_out`
(`core/outbound.go`), rule `udp port 53 -> dns_out` (`:71-79`), then per route:

| action | original | v1.1.3 | plan |
|---|---|---|---|
| `block` | domain rule (`:101-111`), xray domain syntax: plain = substring, `domain:`, `full:`, `regexp:`, `keyword:`, `geosite:` | refused (any route) | rule engine + geosite.dat reader |
| `block_ip` | ip rule (`:112-122`): CIDR, `geoip:` | refused | rule engine + geoip.dat reader |
| `block_port` | port rule (`:123-133`), list/ranges | refused | rule engine |
| `protocol` | protocol rule (`:134-144`) on the sniffed protocol (http, tls, quic, bittorrent) | refused | sniffers incl. bittorrent |
| `dns` | name server per domain list, SkipFallback (`:87-100`) | refused | per-domain resolver for the default outbound |
| `route` / `route_ip` | domain/ip rule to an outbound built from `action_value` = any xray outbound JSON (`:145-198`) | refused | map the outbound JSON (freedom, socks, http, shadowsocks, vmess, vless, trojan, wireguard, blackhole) to shoes clients |
| `default_out` | all tcp,udp of the node to that outbound (`:199-225`) | refused | same |
| unknown action / bad JSON | skipped silently (`:226-227`, `continue`) | refused | skip |
| udp :53 -> `dns_out` | xray answers DNS itself (`core/custom.go:71-79`) | differs: relayed to the target | answer through the resolver |
| sniffing | enabled unless `DisableSniffing` (`core/inbound.go:121-125`), destOverride http/tls/quic, routeOnly false: the destination is replaced by the sniffed domain (`core/app/dispatcher/default.go:300-330`) | differs: not sniffed (warning logged) | sniff and override |
| freedom private-address block | VLESS inbounds blocked, AnyTLS not | served | per protocol, as xray |

## 5. Certificates (ACME)

| item | original | v1.1.3 | plan |
|---|---|---|---|
| `request_cert` http | lego HTTP-01 on :80 (`node/lego.go:70-75`), only when cert or key file is missing (`node/cert.go:41-55`) | refused (Go core) | Rust ACME (instant-acme), same files |
| `request_cert` dns | lego DNS-01, provider by name, env from `dns_env` (`node/lego.go:76-88`, `api/v2board/node.go:201-209`) | refused | Rust providers (ADR-026) |
| `renew_cert` | every 24 h, first run after 24 h (`node/task.go:34-48`), renews when <= 30 days left (`node/lego.go:132-142`); errors logged at info (`node/cert.go:19-31`) | Go core | Rust; served cert reloaded at once |
| ACME account | `<dir of cert_file>/user/user-<email>.json` (lego `User` JSON: Email, Registration{body,uri}, Key PEM EC) (`node/lego.go:34-38,185-281`) | Go | same file, read and written in the same format |
| key type | RSA-2048 certificate key (`node/lego.go:43`) | Go | RSA-2048 |
| CA | Let's Encrypt production (lego default) | Go | same; test override env |
| `{domain}`/`{email}` in file paths | replaced on write (`node/lego.go:143-166`) | Go | same |

## 6. Other configuration / ops

| item | original | v1.1.3 | plan |
|---|---|---|---|
| `PprofPort` | Go `net/http/pprof` (`cmd/server.go`, `rust/core/main.go:139-147`) | Go core only | no Go runtime left: cannot be identical |
| `Log.Access` (xray access log) | xray access log (`core/core.go:361-365`) | ignored | access log lines in xray format |
| Mux.Cool (vless/vmess/trojan) | xray inbounds demux Mux.Cool (`mux.cool` destination) | not supported | port the Mux.Cool server |
| policy (handshake 4, idle 120, uplinkOnly 2, downlinkOnly 4, buffer 128 KiB) | `core/core.go:375-385` | served | per protocol |
| limiter / speed / device limit | `limiter/limiter.go`, dispatcher `core/app/dispatcher/default.go:170-233` | served (vless, anytls) | every protocol, TCP and UDP (`CheckLimit(..., isTCP)`) |
| `"Core"` per-node key | v1.1.x addition (ADR-022) | routes nodes | ADR for single core |

## v1.2.0 status

Result: shoes branch `v2node-120` (merges of v2node-proto, -enc, -trans, -mux, -quic, -route,
the ACME commits and the v1.1.4 AnyTLS fixes from `v2node`). There is no Go core and no
fallback: what the core refuses now fails the node, as the original's errors do.

| section | v1.2.0 |
|---|---|
| 1. node types | all served: vless (+ mlkem768x25519plus), vmess (AEAD; auth-length too; `none`/`zero` refused as the wyx2685 fork does), trojan, shadowsocks AEAD + 2022 (+ HTTP obfs), hysteria2 (brutal, salamander), tuic, anytls |
| 2. transports | tcp (+ http header), ws (early data, heartbeatPeriod), grpc (multi, custom path, grpc-go keepalive), httpupgrade, xhttp (xray's hub: all modes, obfs padding, placements, h2Params); PROXY protocol and trusted XFF on all; REALITY on tcp/xhttp/grpc; other networks fail with Go's "not vail" |
| 3. security | none/tls (file/self/remote/http/dns)/reality (+ xver); unknown `tls` values are plain, as `buildInbound` does |
| 4. routing/DNS/sniffing | all actions; geoip/geosite from the .dat files; sniffing (destOverride http/tls/quic) with override; udp:53 to dns_out; SS UDP, mux, hysteria2/tuic all through the router |
| 5. ACME | Rust (ADR-026): http-01, dns-01 (cloudflare, alidns, dnspod, tencentcloud, httpreq, exec), renewal on the original schedule, hot reload; unsupported provider logs its name and the list |
| 6. ops | Log.Access in xray format; Mux.Cool for vless/vmess/trojan; limiter on every protocol, TCP and UDP; `Core` key accepted and ignored (ADR-027) |

Not identical (closest behaviour, logged where it applies):

- `PprofPort`: no Go runtime; the core logs "pprof is not available in v2node-core-rs".
- VLESS vision over a non-tcp transport, behind a TCP http header, or without TLS/REALITY/encryption:
  the node is refused at `add_node` (xray starts the inbound and fails every connection).
- DNS-01 providers other than the six above (lego has ~150): the request fails with a log line
  naming the provider.
- Route outbounds: mux, sendThrough, HTTP-outbound headers, freedom fragment/noise/proxyProtocol,
  the uTLS fingerprint and other sockopt options are ignored with a warning; wireguard has one
  peer; outbounds this core cannot dial (grpc, httpupgrade, tcp http header, tuic/anytls/mtproto
  clients) keep their tag and close the traffic routed to them; `h2c`/`quic+local` and fakedns
  DNS servers fail so the next server answers.
- xhttp: `MaxEncoderHeaderTableSize` != 4096 and `WriteByteTimeout` warned and ignored; HTTP/2
  flow control is hyper's. gRPC: fixed windows (no BDP), no TCP_USER_TIMEOUT, GOAWAY without
  debug text. ws: a client Close frame is not echoed.
- Hysteria2 Brutal: paced at `rate`, window `2 x rate x (RTT + 25 ms)`; 86-93 % of the rate in
  payload on loopback (header overhead included).
- Rate limiter takes tokens after a write (xray before); same long-run rate.
- `cert_mode self`: ECDSA P-256 certificate instead of RSA-2048.
