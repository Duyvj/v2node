# v2node-core-rs

The data plane of v2node since v1.2.0: the only core, built on shoes. It replaces the Go
`v2node-core` (xray), which is gone (control plane ADR-027). Every node type the original serves
is served here; what is not identical is listed under "Differences from the Go core" and in the
control plane's `rust/research/v120-inventory.md` ("v1.2.0 status"). A node it cannot build
gets the original's error where there is one, otherwise `v2node-core-rs does not support ...`,
and stays offline while the control plane continues serving independent nodes.

    cargo build --release --bin v2node-core-rs
    V2NODE_CORE_RS=target/release/v2node-core-rs v2node server -c config.json

Code: `src/v2node/` and `src/bin/v2node_core_rs.rs`, plus small hooks in shoes (listed at the
end). End-to-end scripts: `tests/v2node-e2e/`, `tests/v2node-proto-e2e/`.

## Scope (v1.2.0)

| | |
|---|---|
| VLESS | no flow or `xtls-rprx-vision` (Vision over raw TCP with TLS/REALITY, or VLESS encryption); `encryption` `mlkem768x25519plus` (decision 15) |
| AnyTLS | TLS (or none), `padding_scheme` |
| Trojan | TLS or REALITY (or none); CONNECT and UDP associate; networks tcp, ws, grpc |
| VMess | AEAD header, client security aes-128-gcm or chacha20-poly1305, authenticated length; TLS/REALITY or none |
| Shadowsocks | `cipher` aes-128-gcm, aes-256-gcm, chacha20-poly1305 (and xray's aliases) with one password per user; with `server_key`: 2022-blake3-aes-128/256-gcm multi-user (EIH); TCP and UDP on the same port, TCP only with HTTP obfuscation (`network_settings.path`/`Host`) |
| Hysteria2 | TLS, Brutal (`up_mbps`/`down_mbps`, `ignore_client_bandwidth`), salamander `obfs` |
| TUIC | TLS, `congestion_control` cubic/new_reno/bbr, `zero_rtt_handshake` |
| Transports | tcp (+ `http` header), ws, grpc, httpupgrade, xhttp/splithttp; REALITY on tcp, xhttp, grpc |
| Certificates | `cert_mode` none, file, self, remote, http and dns (ACME, control plane ADR-026) |
| Routing | panel routes (all actions), geoip/geosite, sniffing, DNS, `dns_out`, outbounds |
| PROXY protocol | v1 and v2 on accept when `network_settings.acceptProxyProtocol` is true |
| Users | hot add/remove, per-user counters, speed limit, device limit, online list |

Refused in `add_node` (each fails on the original too, or see the note): any other protocol or
network ("the network type is not vail"), flows other than Vision, every Shadowsocks cipher /
`server_key` combination the Go core cannot build or add users to (unknown ciphers, xchacha20,
2022 without `server_key`, 2022-blake3-chacha20-poly1305 multi-user, a `server_key` of the
wrong length), an unknown `cert_mode`. Note: Vision over a non-tcp transport, behind the
`http` header, or without TLS/REALITY/encryption is refused here; xray starts such an inbound
and fails each connection. Shadowsocks ignores `network`, as `buildShadowsocks` does.

### Controller isolation

The Rust control plane supervises each inbound separately. A failed start logs the panel,
node ID and reason. The controller continues checking the panel at the pull interval
(minimum one second for retries, 60 seconds without initial node info). It starts traffic
and user tasks only after a successful add. The limiter is installed after the tag has
been acquired and before users are added, so a duplicate cannot replace a live limiter.
A fresh user list is requested on every start, even if the previous response had an ETag.
A panel change replaces only that inbound unless shared routing inputs change. Route
changes and config-file reloads still rebuild the shared core. Unsupported Vision
combinations keep the existing explicit refusal instead of accepting doomed connections.

A failed certificate request leaves only its own listener offline. The control plane
checks for corrections on every pull. Only HTTP and DNS ACME requests back off
for 24 hours. File, self and remote failures retry on the next pull. Go has no separate initial failure timer.
Initial ACME requests are serialized because they may share port 80 and account files.
Other controllers can start while a request is pending. An existing pair skips issuance.
DNS failures identify the provider and list the supported names, even when the account
file or CA is unavailable.
ACME gets 290 seconds to return a node error before the control deadline. Challenge
solving stops at 270 seconds to allow cleanup. Renewals keep the current pair on failure.

Stopping a controller cancels pending startup, including panel reads, the issuance
lock and its RPC. The controller cleans up tags it acquired. Global reload then
closes the core before rebuilding. Signals remain active throughout reload.

### Protocol details

Per protocol (users are matched as xray matches them):
- Trojan: by the hex SHA-224 of the UUID string. UDP associate frames carry a CRLF after the
  length (Trojan's format); the request address is ignored. No sing-box h2mux. The limiter
  sees UDP associate as a TCP-sourced link (`isTCP` true), as xray does.
- VMess: the AEAD auth ID is decrypted with every user's key (O(users) per connection, as
  xray). Handlers share replay history by node tag across listener restarts. A process-local
  LRU retains the last 128 VMess tags without their user tables. Live handlers retain
  their own references even if the tag leaves the LRU. Xray checks timestamps within
  ±120 seconds and rotates two history maps every 120 seconds. Here the same inclusive wall-clock check applies.
  Entries age on a monotonic clock for 241 seconds from admission to cover both
  edges of the window. NTP adjustments neither flush the cache nor pause admission.
  To bound memory, each node keeps up to 65,536 entries, allocated on demand. A new ID
  evicts the oldest admission at capacity. Evicted IDs lose replay protection before
  expiry under sustained load. See `src/vmess/replay.rs`. Securities are
  those xray's inbound accepts: aes-128-gcm (3) and chacha20-poly1305 (4); `none` (5) and
  `zero` (6) are "unknown security type" errors there and here (the wyx2685 fork dropped
  them from `SecurityType`). Request options as in xray: chunk masking, global padding and
  authenticated length (chunk sizes sealed with `KDF16(request key, "auth_len")` and the
  request-IV nonce sequence in both directions, as xray's `EncodeResponseBody` does).
- Shadowsocks AEAD: the first length chunk is opened with every user's key, with a per-source
  IP cache of the last user (xray's validator does the same). UDP: one session per client
  address, its first packet picks the user, later packets only open with that user's key.
- Shadowsocks 2022: the identity header names the user (blake3 hash of the user PSK, O(1)).
  UDP sessions are keyed by the client session ID with a 1024-packet replay window; replies
  go to the address the session was last seen from.
- Shadowsocks UDP links are admitted with `isTCP = false`: speed limit only, no device limit
  and no online IP, as in xray. A session ends 60 s after its last packet or when its user is
  removed; private targets are dropped. Each node retains at most 16,384 UDP sessions,
  with 256 per canonical source IP. A full source can replace only its own oldest
  link. At either limit the victim must have been idle at least five seconds, otherwise
  the new packet is refused. SIP022 migration transfers the source charge. Authenticated
  client packets and target replies refresh recency. Eviction cancels the relay even
  while throttled, and task turnover is bounded by the same limit.

XHTTP packet-up keeps Xray's defaults of 30 buffered posts (`scMaxBufferedPosts`) and
1,000,000 bytes per post. The upper end of `scMaxEachPostBytes` applies to the combined
header, cookie and body payload. An oversized post returns 413. A session and each canonical source IP
on that node can retain the larger of 8 MB and one configured maximum POST, capped
at 64 MB (decimal). Each listener has 64 MB of pre-authentication space. Pending
uploads and GET-first handshakes each have 1,024 slots per listener and 64 per IP.
The effective IP follows the existing trusted forwarding rules. Unpaired uploads
expire after 30 seconds. A successful inner handshake releases the slot and moves
all outstanding bytes to the shared 64 MB budget. The limits include partial bodies,
queued posts, reordering and unread stream data. Requests exceeding a quota receive
429. If promotion fails, the stream closes without delivering further data.

## Control channel

Same as the Go core (`rust/core/main.go`): `--socket <path>`, gRPC unary `/v2node.Core/Call`,
JSON request and response with the Go field names, one operation at a time. The process exits
when stdin closes and removes the socket. SIGINT and SIGTERM are ignored.

The Rust control plane bounds each RPC by five times the periodic task interval,
capped at five minutes. Nonpositive panel intervals use one second. Startup and
reload calls use the five-minute cap. A transport failure logs the operation and
error before allowing the child exit watcher ten seconds to propagate its status.
Periodic deadlines cancel the task and request a reload. A coincident short
RPC timeout returns an error. Only a full 300-second call timeout logs the
operation and exits with status 2. The explicit shutdown RPC has a ten-second deadline. A valid
reply carrying a node error stays local to its controller.

| op | behaviour |
|---|---|
| `log` | level and output file; `first` installs the logger and resets the limiters |
| `core_start` | stop every node; build DNS, outbounds and router from the nodes' `routes` (see Routing); a malformed route refuses its tag at `add_node`; unsupported features get the closest behaviour and a warning |
| `core_close` | stop every node |
| `close_exit` | stop every node, exit 0 |
| `add_node`, `del_node` | start/stop the listener of one node; other nodes are not touched |
| `add_users`, `del_users` | hot; `added` is the number of users given |
| `traffic` | report-and-reset of users with `up + down > min * 1000` |
| `limiter_add/del/alive/update`, `online` | port of `limiter/limiter.go` |
| `request_cert` | Validate paths and obtain missing self, remote, HTTP-01 or DNS-01 certificates |
| `renew_cert` | Check ACME certificates immediately and every 24 hours |

## Decisions

1. **No reload.** A node is a listener task plus a user table. `del_node` aborts the task, which
   drops the listener and every connection of that node.
2. **Users** live in a per-node `UserTable` (VLESS: by UUID bytes; AnyTLS: by SHA-256 of the
   UUID string, the password). UUID-keyed tables (VLESS, TUIC, VMess) parse ids as xray's
   `uuid.ParseString` (`uuid_util::parse_uuid_xray`): any UUID version, or 1-30 bytes of text
   mapped to a version-5 UUID. TUIC uses those bytes for its TLS exporter label and the
   complete panel string for the password, including any `|` in the ID.
   Handlers authenticate against the table on every connection, so
   adding and removing users needs no handler rebuild. Removing a user cancels a token that all
   its connections watch.
3. **Admission** happens once the destination is known, as xray's dispatcher does it:
   `Limiter::check_limit(tag|uuid, client ip)` per VLESS connection and per AnyTLS stream.
4. **Metering** wraps the client-facing payload stream: counters, the user's shared rate bucket
   and the removal token. Protocol bytes (VLESS response header, AnyTLS framing, TLS) are not
   counted, as in xray. Vision's splice shortcut is given up for table users so bytes stay
   counted.
5. **Rate bucket** is a port of juju `ratelimit` as the Go core configures it (capacity = one
   second of the limit, refilled once per second), shared by all connections of a user and by
   both directions. One bucket per user and node (`tag|uuid`), created on the user's first
   admitted link, starting full as juju's does, dropped when the user is deleted (a re-added
   user starts a new one, as in `limiter.go`). Tokens are taken after a write and the wait is
   paid before the next one (xray waits before writing): the same long-run rate, one chunk
   (at most 16 KiB) earlier at the end of a burst. A single 4 MiB download at 10 Mbps takes 3
   or 4 s depending on where the 1 s ticks fall. Measure with a monotonic clock: under WSL the
   wall clock is stepped back about 1 s every ~32 s, which made some downloads look like
   they beat the limit (0.4 to 1.8 s) while the server's own monotonic timeline showed
   1.25 MB per second throughout.
6. **Limiter** is ported with its quirks: the device limit compares the *panel's* alive count
   and only for an IP not seen in the previous online report; `online` reports and forgets the
   IPs seen since the last call.
7. **Timeouts** (xray policy level 0 as v2node sets it): handshake 4 s, idle 120 s, 4 s after the
   client half-closes, 2 s after the target does. The handshake allowance is 8 s for REALITY,
   which first fetches the target's handshake. Connecting to a destination has its own 30 s.
8. **Outbound**: direct. VLESS, VMess, Trojan and Shadowsocks inbounds may not reach private
   addresses, AnyTLS inbounds may:
   this is what xray's freedom outbound does for those inbound names. Names are resolved by the
   system resolver, IPv4 first, IPv4 only on a host without a public IPv6 address.
8. **Outbound**: see Routing. Without routes everything goes to `Default` (freedom). VLESS
   inbounds may not reach private addresses, AnyTLS inbounds may: this is what xray's freedom
   outbound does for those inbound names. Names are resolved by xray's DNS (`localhost`, then
   the `dns` routes), IPv4 first, IPv4 only on a host without a public IPv6 address.
9. **REALITY**: one target per server name plus a default one, so an unauthenticated probe is
   relayed to `dest` whatever SNI it sends. `dest` may be an address (needed a one-line change
   in `reality_server.rs`: the temporary certificate was only labelled with the host name).
10. **TLS**: the certificate is read from `cert_file`/`key_file` at `add_node`, and the files are
    checked again every 60 s. Changed files are taken only when they are the same (content and
    modification times) at the next check, 10 s later: a file caught while it is written, even
    a chain cut exactly between two certificates (a valid leaf-only chain), is not used. A
    settled pair that is valid is used for new handshakes (established connections keep
    theirs; an invalid pair keeps the old one, with a warning). The Go core reloads the files
    hourly (`OcspStapling: 3600`). Keys written by the Go core's self-signed mode (PKCS#1 RSA
    under an `EC PRIVATE KEY` label) are accepted. `reject_unknown_sni` is applied by the exact
    names of the certificate in use, so it follows reloads (an unknown name is refused before
    the handshake, as before); with a wildcard certificate it is not applied (a warning says
    so, also when a reload brings one).
11. **Logging**: logrus-like lines on stderr or the control plane's log file. At `warning` the
    core is silent in normal operation; per-connection failures appear at `info`. A client that
    goes away (EOF, TLS without `close_notify`, reset, aborted, broken pipe, timed out:
    `util::is_disconnect`) is routine and logged at `debug` wherever shoes would otherwise log
    it at warn or error (XUDP, the UDP router, Vision, AnyTLS frame handling). shoes lines are
    shown one level quieter than they are logged (`v2node/logger.rs`), so genuine failures that
    must be visible at `warning` are logged at `error`: other XUDP inner-stream read errors.
    Text the client controls stays below `warning`, as in xray (which ends an AnyTLS session
    on a client alert with an `info` line and ends an XUDP session on an ERROR-option frame
    silently): AnyTLS alerts are shown at `info`, XUDP ERROR-option frames at `debug`.
    Why the server closed an AnyTLS session (write stall, unanswered or unwritable heartbeat,
    silent client without heartbeat, FIN that could not be queued) is logged at `info` (log
    target `shoes::v2node::anytls`, which keeps its level), so release builds, which compile
    out shoes' `debug` lines, still show it at `info` and nothing at `warning`.
12. **Memory**: jemalloc with a background purge thread, so pages freed by closed connections
    go back to the system without waiting for later allocations. A held but quiet connection
    keeps no data buffer: relay buffers are allocated on use (not zeroed) and dropped whenever
    drained, AnyTLS and XUDP buffers start empty (the AnyTLS frame buffer is kept while frames
    are queued), rustls server connections buffer at most 16 KiB of plaintext
    (`crypto::set_server_buffer_limit`, a default: a listener's own `tls_buffer_size` wins), an
    AnyTLS session queues at most 256 KiB of data for its client, all streams together (a byte
    budget, so small UoT datagrams are not limited by a chunk count), and rare large futures
    (UDP, setup, splice, shutdown) are boxed so they do not size every connection's task.
13. **UDP teardown**: after the client side of an XUDP / UDP-over-stream association ends with
    EOF the router still drains replies for up to 30 s (as before); when it fails with a reset
    or abort the router ends at once. A router without sessions that has read nothing from the
    client for 300 s (xray's default `connIdle`) ends.
14. **AnyTLS stream and session lifetime** (as sing-anytls and xray do it): a client FIN closes
    the stream both ways. Data still queued for the client is discarded, and what the target
    sends from then on is read and discarded (neither billed nor rate limited); what the client
    sent before its FIN is still delivered to the target in full, however slow the target is.
    Before upload completes, the relay can drain an early response up to the 8 MiB ceiling
    so a target can finish writing and resume reading. After upload completes, subtract
    all bytes already discarded from 256 KiB plus 4 times the delivered upload, saturating
    at zero. The total never exceeds 8 MiB per stream (discarded bytes
    are unbilled and unthrottled, so a target that streams without reading gets no more; the
    relay ends as soon as the 8 MiB are used up). Once the upload is written, at most 64 KiB
    more is read (enforced on every read; past a cap the target is simply not read), and the
    relay ends at once if the target has also ended, else after at most 2 s or when the cap is
    used up, and the server answers with its FIN. If the target's socket still holds upload the
    target has not acknowledged, the target connection is kept, reading and discarding what it
    sends within what is left of the allowance, until it has: closing it over unread replies
    would reset it and drop that upload. Once acknowledged, the target gets 2 s more to read
    it before the close (an application that sees the reset while writing may drop what it
    has not read); when the upload was acknowledged before the relay ended, those 2 s run from
    when the socket last sent data (kernel `tcp_info`), so a short request sent just before the
    FIN to a target that is still sending is not reset away, while a FIN long after the request
    closes at once. The relay's own FIN, which takes one unit of the socket queue until
    acknowledged, does not count as queued upload. That wait ends early when nothing was ever
    uploaded, when nothing is queued and nothing unread (the close is then a FIN), when the
    target ended, or when it sent nothing for 2 s with nothing unread (the kernel still
    delivers the rest), and gives up after 10 s without progress. The whole post-FIN phase
    ends at most 120 s after the FIN; the 4 s idle policy after the client's EOF does not
    apply to it (user removal still ends it). Upload that is lost anyway (read but never
    written, or dropped by a reset at those limits) is taken off the user's uplink, as far as
    it has not been reported to the panel yet (reported traffic stays billed); counting,
    refunding and reporting a user's upload hold one per-user lock, so a report between them
    cannot make reported bytes refundable.
    UDP over the stream (UoT, both modes) ends at the client's FIN: reads fail once what the
    client sent before is consumed and writes fail, so the UDP relay ends at once and no
    datagram is relayed or billed after the FIN (the UDP router's 30 s drain after an EOF does
    not apply).
    A server FIN that cannot be queued is retried in the background for 120 s, then the
    session is closed. A session whose writes to the client make no progress for 120 s is
    closed.
    Watchdog: the client counts as alive when it sends anything, or when it takes what it is
    sent: a write that had to wait for the socket and then completed (the client acknowledged
    data), or 1 MiB written without waiting since it last showed life. A write that merely
    lands in the socket buffer (a trickle into a frozen client, the server's own FIN) does not
    count. After 120 s without either, a protocol v2 client gets a heartbeat request and the
    session is closed if still nothing moves within 30 s; a heartbeat write that cannot
    complete within 30 s closes the session (part of a frame may be on the wire). A frozen v2
    client (reading and sending nothing) is so closed within about 150 s whatever its target
    sends; slow readers (their writes wait and complete) stay. A session without heartbeat
    (protocol v1, or a client that sent no Settings) follows xray's `ConnectionIdle`: it is
    closed after 150 s with no data either way (nothing from the client and no stream data
    written toward it), so quiet streams in use (an idle SSH, IMAP IDLE, a slow push read
    promptly) stay. A frozen v1 client fed a trickle is closed by the 120 s write stall once
    the buffers toward it are full, which at a few bytes a second takes long. xray probes on
    read silence alone and therefore also closes v1 clients during long downloads and slow
    readers whose heartbeat answer is queued behind the download.
15. **VLESS encryption** (`decryption` = `mlkem768x25519plus.<mode>.<ticket>[.<padding>].<key>`,
    built from `encryption_settings` as v2node's `buildVLess` does): shoes' native VLESS
    encryption (`src/vless/encryption/`), fed by `encryption/xray.rs`, which reproduces xray's
    config check (`VLessInboundConfig.Build`) and `ServerInstance.Init` with their accept/reject
    decisions and error texts (`build inbound error: ... unsupported "decryption": ...`,
    `add inbound error: proxy/vless/inbound: failed to use decryption > ...`; another
    `encryption` value: `vless decryption method X is not support`). Ticket lifetimes follow
    xray's `strconv.Atoi`/`RandBetween` semantics (`600s` scaled to 50-99 %, `a-b` ranges, `N-0`
    = scaled, `0s` = no 0-RTT and a 0-RTT attempt is closed without noise). Wire format: all
    three modes, X25519/ML-KEM-768 key chains, 1-RTT and 0-RTT, replay rejection, stale-ticket
    noise, server padding and gaps, AES-GCM/ChaCha20 chosen by the client, 8 KiB records, rekey.
    Users are still authenticated by UUID after decryption; metering and the limiter see the
    decrypted VLESS payload only. With `flow` `xtls-rprx-vision` Vision runs over the decrypted
    stream with or without TLS (xray's `CommonConn`); its direct mode bypasses the record layer
    for native/xorpub like xray, but nothing is spliced for table users (decision 4). Handshake
    allowance: 4 s + 4 s + the server padding's maximum gaps (xray has no limit on the ML-KEM
    handshake itself and starts its 4 s after it). Sessions: at most 262144 live tickets, 2^20
    replay markers (xray: unbounded); above 3/4 of that new tickets carry lifetime 0, so clients
    use 1-RTT. A ticket is kept for its maximum lifetime + 120 s (xray: + 60 to 180 s, minute
    buckets).

15. **Mux.Cool** (`v2node/mux_cool.rs`, xray `common/mux` server + XUDP): served for table
    users on VLESS command 3, VMess command 3 (xray decodes it as `v1.mux.cool`) and a TCP
    request to `v1.mux.cool` on VLESS, VMess and Trojan (entry point
    `v2node::mux_session(stream, initial, user, MuxContext)`). Sub-connections are set up
    with the node's selector, so they go through the node's router like any connection:
    sniffing (`destOverride`), panel rules, and freedom's private-destination block (xray's
    mux server dispatches every sub-link through the dispatcher, which sniffs and routes). As in
    xray's dispatcher, the Mux connection itself is neither admitted nor counted; every
    sub-connection (`New` frame) is admitted by the limiter and metered on its payload, and a
    refused sub-connection ends the whole Mux connection. Frames: metadata at most 512 bytes,
    packets at most 8192 bytes, stream data sent back in 8 KiB `Keep` frames, `End` (with the
    error option when the relay failed) when the target is done, `End` back for data to an
    unknown session, KeepAlive ignored. Mux.Cool has no half-close: a client `End` closes the
    sub-connection both ways. The relay delivers queued upload, drains replies within the
    same unbilled limits as AnyTLS and refunds undelivered, unreported upload. A Vision account may
    only carry UDP (`AllowedNetwork`); without the flow only XUDP (`isMuxAndNotXUDP`: the
    first frame must be session 0, UDP, so a Mux.Cool client, whose sessions start at 1, is
    refused as in xray). xray checks the bytes of its first read after the header; when the
    header's record holds fewer than 7 bytes of the frame this core waits for them, at most
    the 4 s handshake timeout, then refuses (xray would refuse a header sent alone). A Mux
    connection without sub-connections for a whole 60 s tick is closed (`monitor`). XUDP
    (Global ID): when the Mux connection goes away the UDP session waits 60 s for a new one
    presenting the same Global ID (`XUDP hit`, not admitted again); replies are dropped in
    between.
16. **REALITY `xver`** 1/2: the PROXY header go-proxyproto writes for
    `HeaderProxyFromAddrs(xver, client, local)` is sent to `dest` ahead of the ClientHello on
    every connection, as xray does (the client and local addresses are those of the
    accepted connection, i.e. of the incoming PROXY header when `acceptProxyProtocol` is on).
17. **TCP header `http`** (`v2node/http_header.rs`): inside TLS/REALITY, before the protocol.
    The request header (up to 8 KiB) must name one of `request.path` (default `/`); the
    response (`response.version/status/reason/headers`, xray's defaults, a value picked at
    random per connection, `Date` added) goes out ahead of the first bytes sent back. Path
    mismatch: 404, too long or malformed: 400, then closed; closed before any reply: 400.
    `HttpHeaderConfig::for_shadowsocks(path, host)` builds v2node's Shadowsocks obfuscation
    (`core/inbound.go`), used for Shadowsocks nodes with `path`/`Host` (TCP only, as v2node).
    With both fields empty, PROXY protocol alone still leaves the UDP listener enabled.
    UDP over the stream (UoT, both modes) ends at the client's FIN: reads fail once what the
    client sent before is consumed and writes fail, so the UDP relay ends at once and no
    datagram is relayed or billed after the FIN (the UDP router's 30 s drain after an EOF does
    not apply).
    A server FIN that cannot be queued is retried in the background for 120 s, then the
    session is closed. A session whose writes to the client make no progress for 120 s is
    closed.
    Watchdog: the client counts as alive when it sends anything, or when it takes what it is
    sent: a write that had to wait for the socket and then completed (the client acknowledged
    data), or 1 MiB written without waiting since it last showed life. A write that merely
    lands in the socket buffer (a trickle into a frozen client, the server's own FIN) does not
    count. After 120 s without either, a protocol v2 client gets a heartbeat request and the
    session is closed if still nothing moves within 30 s; a heartbeat write that cannot
    complete within 30 s closes the session (part of a frame may be on the wire). A frozen v2
    client (reading and sending nothing) is so closed within about 150 s whatever its target
    sends; slow readers (their writes wait and complete) stay. A session without heartbeat
    (protocol v1, or a client that sent no Settings) follows xray's `ConnectionIdle`: it is
    closed after 150 s with no data either way (nothing from the client and no stream data
    written toward it), so quiet streams in use (an idle SSH, IMAP IDLE, a slow push read
    promptly) stay. A frozen v1 client fed a trickle is closed by the 120 s write stall once
    the buffers toward it are full, which at a few bytes a second takes long. xray probes on
    read silence alone and therefore also closes v1 clients during long downloads and slow
    readers whose heartbeat answer is queued behind the download.

## Differences from the Go core

- `del_node` closes the node's connections; xray leaves them running until they end.
- A destination blocked as private is closed at once; xray holds it for 30-90 s first.
- When the target closes first the client side is half-closed immediately; xray waits its 2 s
  `UplinkOnly` and closes everything. Seen from an xray client a finished download returns
  about 2 s sooner.
- Mux.Cool (decision 15): removing a user closes its whole Mux connections (xray closes the
  user's links but the Mux connection could open new sub-connections). A UDP sub-connection
  uses one outbound socket per destination (shoes' UDP router), not one full-cone socket. An
  XUDP Global ID is only taken over by the same user (xray's map is global); there is no
  `Initializing` conflict state. A UDP packet that finds its sub-connection's queue full (64)
  is dropped instead of blocking the Mux reader; a TCP sub-connection queues 8 chunks and then
  blocks it, as xray's pipe does. Source/local addresses in `New` frames (reverse Mux only)
  are not read. Mux.Cool for non-table (shoes config) VLESS users is unchanged (shoes' XUDP).
  sing-box h2mux is not honoured for table users. Plain UDP over VLESS is served by shoes' own
  code (see "UDP" below).
- TCP `http` header: the request header is checked once complete (xray also parses partial
  headers while reading, which only changes which error a garbage stream gets); a header that
  matches but is followed by a protocol failure (e.g. unknown VLESS user) is closed without
  xray's 400 reply.
- REALITY `xver`: xray also sends the header on its own probe connections to `dest`
  (`DetectPostHandshakeRecordsLens`), which this core does not make.
- Mux.Cool over VMess/Trojan: a UDP request (VMess command 2, Trojan UDP associate) to
  `v1.mux.cool` is relayed as UDP; xray's mux server would take any network to that address
  over as a Mux session (no client sends it).
- UDP to port 53 is answered by the core's DNS (`dns_out`, see Routing), as xray does.
- Sing-box h2mux is not honoured for table users (Mux.Cool is, decision 15).
- AnyTLS also accepts sing-box UDP-over-TCP, which xray does not.
- An AnyTLS stream refused by the limiter gets an AnyTLS error reply and the session stays up
  (how xray answers was not compared).
- The self-signed certificate is ECDSA P-256, not RSA-2048.
- Certificate files are checked every 60 s, not hourly.
- ACME (`cert_mode` http/dns): `{domain}`/`{email}` in `cert_file`/`key_file` are replaced
  once when the node is read and that path is used for the existence check, the account
  directory, writing, renewal and serving; the original replaced them only when writing (so it
  ordered again at every start and its node loaded the literal path). The private key and the
  account file are written 0600 (original 0644, also tightened over an existing file). HTTP-01
  answers all challenges of an order from one :80 listener (lego listens once per
  authorization, in turn).
- `pprof` is ignored (logged once). Once a log file is set, an empty `output` does not switch back to stderr.
  The access log: see "Access log" under Routing.
- AnyTLS watchdog: see decision 14 (no heartbeat for v1 clients, closed after 150 s without
  data either way instead; for v2, what the client takes counts as life).
- REALITY: any SNI is given the REALITY treatment (xray relays names outside `serverNames` to
  the target without trying to authenticate them; the visible result is the same). Client
  version and time-difference limits are not applied.
- Error strings returned to the control plane are modelled on the Go ones, not identical
  (VLESS `decryption` errors are identical, see decision 15).
- VLESS `decryption` values that make the Go core panic (a short private key, an empty one,
  padding that runs past the string) are refused with the `unsupported "decryption"` error.
  Like the Go core, that error text includes the whole value, private key included.
- Hysteria2/TUIC: see "Hysteria2 and TUIC" below.
- The rate bucket and limiter quirks are kept on purpose (not differences).

## Test results (2026-12-11, WSL2 Ubuntu 24.04, release build)

Harness (`tests/v2node-e2e/`): mock panel, the Rust control plane with `V2NODE_CORE_RS` set to
this binary, xray 26.10.31 as client, a PROXY-protocol shim in front of each node (v2 from
198.51.100.10, v1 from 198.51.100.20), targets on 45.45.45.45, a local TLS 1.3 server as the
REALITY target. Two nodes at once: VLESS+REALITY (node 51) and AnyTLS+TLS remote cert
(node 52), 300 users each, `acceptProxyProtocol` on, push/pull interval 5 s.

`func.sh`, identical outcome with VLESS flow empty and `xtls-rprx-vision`:

| check | VLESS+REALITY | AnyTLS |
|---|---|---|
| wrong UUID | rejected | rejected |
| 300 users loaded, user 300 connects | yes | yes |
| connection without PROXY header | refused (unit test) | refused |
| traffic pushed for 2 x 64 MiB (134217728 B) | down 134217728, up 22 (0.00 %) | down 134217728, up 22 (0.00 %) |
| 10 Mbps user, 4 connections, 32 MiB | 27.0 s = 9.94 Mbps average | 26.0 s = 10.32 Mbps average |
| device limit 1: same IP after panel reports 1 alive | accepted | accepted |
| device limit 1: second IP | rejected | rejected |
| alive report | real client IP 198.51.100.10 only | same |
| user removed: its held connection | closed by the core by the time the control plane logs the deletion (4 ms later at 20 ms polling); another user's survived | same |
| removed user reconnects | rejected | rejected |
| user added by the panel | works after the next pull | same |

The average rate includes the bucket's initial burst of one second (1.25 MB); the xray client
adds about 1 s to every VLESS connection close, visible in the 27.0 s.

`misc.sh`:

- process: socket created; SIGTERM and SIGINT ignored; exits 0 on stdin close; socket removed.
- silent connection closed after 4.00 s (no PROXY header), 4.00 s (AnyTLS after the header),
  8.00 s (REALITY after the header).
- 127.0.0.1 and `localhost` destinations: refused through VLESS, served through AnyTLS.
- `https://www.microsoft.com` through both: 200.
- idle relay closed after 120 s (VLESS: 121.0 s at the client; AnyTLS: 120.0 s).

`rss.sh` (two nodes, 300 users each; connections held through the xray client):

| | v2node-core-rs | Go v2node-core |
|---|---|---|
| idle RSS | 14 MB | 59 MB |
| 2000 held VLESS+REALITY connections | 129 MB | 196 MB |
| 30 s after closing them | 38 MB | 200 MB |
| then 2000 held AnyTLS connections | 212 MB | 234 MB |
| 30 s after closing them (client keeps 2000 idle sessions) | 128 MB | 235 MB |
| core CPU to set up 2000 connections (VLESS / AnyTLS) | 1.04 s / 0.96 s | 2.02 s / 1.42 s |
| 16 x 256 MiB download, VLESS / AnyTLS | 1.81 s / 0.85 s | 3.83 s / 0.82 s |

Per held connection this is about 57 kB (VLESS+REALITY) to 87 kB (AnyTLS), against about 68 kB
for the Go core's VLESS: the idle footprint is 4x smaller, the per-connection cost is not yet.

### Per-connection memory, after tuning (2026-12-11)

Same harness, hybrid control plane, all nodes on one core, 2000 held connections per protocol
(VLESS first, closed, then AnyTLS, so the AnyTLS figure starts from the VLESS residue). "Quiet"
= the target sends 16 KiB per connection and the client reads it; "stalled" = the target sends
4 MiB that the client does not read, with TCP buffers capped at 64 KiB (`tcp_rmem`/`tcp_wmem`
4096 16384 65536), so the core itself holds what it cannot send. RSS in MB.

| | before (v1.1.0) | after | Go core |
|---|---|---|---|
| idle | 12 | 14-15 | 58 |
| 2000 quiet VLESS+REALITY | 128 | 51-58 | 189 |
| 2000 quiet AnyTLS | 210 | 86 | 230 |
| 2000 stalled VLESS+REALITY | 228 | 142 | 251 |
| 2000 stalled AnyTLS | 2537 | 772 | 2162 |
| 16 x 256 MiB download, VLESS (3 runs, s) | 1.82-1.97 | 1.78-1.86 | 3.88-3.92 |
| 16 x 256 MiB download, AnyTLS (3 runs, s) | 0.91-0.99 | 0.89-0.93 | 0.87-0.92 |

Per quiet connection: about 18-22 kB (VLESS+REALITY) and 26 kB (AnyTLS), against 65 kB for the
Go core's VLESS+REALITY (its AnyTLS figure cannot be separated: Go keeps the memory of the
closed VLESS connections and reuses it, 192 MB before the AnyTLS round). Where the rest goes (jemalloc heap profile, `_RJEM_MALLOC_CONF=prof:true`):
the rustls connection (deframer 4 KiB plus state), the AnyTLS session's receive buffer (8 KiB),
the connection and AnyTLS stream tasks (1.4 and 2.5 KiB of future state), and the kernel socket
memory that RSS does not show. A stalled AnyTLS session holds up to 16 relay chunks (256 KiB);
the Go core holds more than 1 MiB there.

### UDP (`udp.sh` in the scratch harness, 2026-12-11)

UDP echo server on 45.45.45.45:5353 and :53, user 1, both nodes, through the PROXY shims.
VLESS: xray client SOCKS UDP associate (XUDP for :5353, plain VLESS UDP for :53). AnyTLS: a
small Python AnyTLS client speaking sing-box UoT v2, since the xray fork's AnyTLS client parses
the server's UDP replies as if they were a UoT request ("unknown address family"), against
either core.

| | Rust core | Go core |
|---|---|---|
| XUDP, 50 x 1200 B / 20 x 1400 B | all echoed, 0.5 ms | all echoed, 0.5-0.6 ms |
| plain VLESS UDP to :53, 50 x 1200 B | all echoed | none echoed |
| AnyTLS UoT v2 connect, 50 x 1200 B | all echoed, 0.3 ms | all echoed, 0.4 ms |
| AnyTLS UoT v2 non-connect, 20 x 1400 B | all echoed | all echoed |
| pushed traffic = payload bytes | VLESS and AnyTLS exact | VLESS down missing the :53 part, AnyTLS exact |
| client killed (no close_notify) | node connections gone in 5 ms, no warning or error logged | same |

Before this round AnyTLS UoT counted the UoT framing too (length prefixes, per-packet
addresses, request header: +280 B on 88000 B here, far more on small DNS packets); the meter
now sits on the datagram stream for UoT.

### AnyTLS stream close (v1.1.2, reviewer scripts `anyfin.sh`, `abort.sh`)

A Python AnyTLS client reads 2 MiB of a paced 200 MiB download, sends FIN, then opens a second
stream on the same session; and, through the xray client, downloads aborted after 2 MiB (close
and RST), then a new download on the reused session.

| | v1.1.1 | v1.1.2 | Go core |
|---|---|---|---|
| sent to the client after its FIN | 198 MiB, for 31 s | 0 | 0 |
| server FIN for the stream | +31 s | +0.0 s | +0.0 s |
| pulled from the target for that stream | 200 MiB | 2.1 MiB | 2.1 MiB |
| billed (FIN test, both streams) | 400 MiB | 68.1 MiB | 67.3 MiB |
| xray client aborts: billed on the AnyTLS node | 22.2 MiB | 10.0 MiB | 10.0 MiB |
| xray client RST abort, then a new download | reset, then a hang | works | works |

Memory with the byte budget and the AnyTLS frame buffer kept while frames are queued (same
`rss2.sh` harness as above, MB): quiet 51 / 84 (VLESS / AnyTLS; v1.1.1: 54 / 80, Go 196 / 230),
stalled 139 / 809 (v1.1.1: 140 / 769, Go 250 / 2137). A stalled AnyTLS session now also keeps
its frame buffer (about 20 kB); it is closed after 120 s without write progress. Downloads
16 x 256 MiB: VLESS 1.79-2.00 s, AnyTLS 0.88-0.96 s (v1.1.1 the same; Go 3.87-4.01 / 0.85-0.99).

Unit tests: `cargo test --lib v2node` (33 tests; 52 with Mux.Cool, xver and the http header); the disconnect handling of the UDP router is
Unit tests: `cargo test --lib v2node` (69 tests at the routing milestone, routing in
`v2node::routing::tests`) and `cargo test --lib sniff::xray` (the xray sniffers); the disconnect handling of the UDP router is
tested in `routing::udp_router::tests` (`xudp_client_*`). `cargo clippy --lib --bins --tests --
-D warnings` is clean. The full `cargo test --lib` (2807 passed in v1.1.2) passes except
`wireguard::tests::wireguard_bind_selects_a_compatible_hostname_address`, which fails the same
way on the untouched base commit on this machine.

### VLESS encryption (2026-12-12, debug build)

Real xray client 26.10.31 (`encryption` from `xray vlessenc` keys) through a VLESS/TCP node on
this core and, side by side, on the Go core 1.1.3; each download 8 MiB through socks; `r` =
resumed (0-RTT) handshakes seen in this core's log; traffic = `traffic` op (up, down), "exact"
= equal to curl's request bytes and response header + body bytes.

| case | v2node-core-rs | Go core |
|---|---|---|
| native X25519 1rtt | 2/2, r=0, 164 / 16777626 exact | 2/2, 164 / 16777626 exact |
| native ML-KEM 0rtt | 3/3, r=2, 246 / 25166439 exact | 3/3, same, exact |
| xorpub X25519 0rtt | 3/3, r=2, exact | 3/3, exact |
| xorpub ML-KEM 1rtt, ticket 300-600s | 2/2, r=0, exact | 2/2, exact |
| random ML-KEM 0rtt | 3/3, r=2, exact | 3/3, exact |
| random X25519 1rtt, ticket `600` | 2/2, r=0, exact | 2/2, exact |
| native + xtls-rprx-vision 0rtt (no TLS) | 3/3, r=2, exact | 3/3, exact |
| xorpub + Vision 0rtt | 3/3, r=2, exact | 3/3, exact |
| random + Vision 0rtt | 3/3, r=2, exact | 3/3, exact |
| server padding with gaps + client padding, 0rtt | 3/3, r=2, exact | 3/3, exact |
| server ticket `0s`, client 0rtt | 3/3, r=0, exact | 3/3, exact |

`add_node` error texts for 16 settings (bad mode/ticket/key, padding errors, accepted odd
forms like `10-0`, `5--3`, `70000`, key chains) are identical to the Go core's.
Known answers: `tests/fixtures/vless_encryption/xray_transcripts.json`, recorded from xray's
own client and server (3 modes, X25519/ML-KEM/chains, AES and ChaCha,
1-RTT and 0-RTT); the Rust server accepts the client flights, resumes the ticket once and
rejects the replay, and writes byte-identical server hellos and records from xray's keys.
### Mux.Cool, REALITY xver, TCP http header (2026-12-12, debug build)

Scratch harness (`muxagent/e2e.sh`, `mt.py`): the core driven over its control socket, xray
26.10.31 client, targets on 45.45.45.45:36900 (TCP `N\n` -> N bytes) and :36901 (UDP echo), a
REALITY dest on :36443 that logs the PROXY header and relays to a TLS 1.3 site. N61: VLESS
REALITY xver 1, client mux concurrency 8 + xudpConcurrency 8; N62: VLESS REALITY Vision
xver 2, client mux concurrency -1 + xudpConcurrency 8; N63: VLESS raw TCP with the `http`
header (paths `/mux`, `/other`, response header `Server: nginx`).

| check | result | pushed `traffic` (up / down) |
|---|---|---|
| N61 mux: 8 parallel 4 MiB downloads | 8/8 | 64 / 33554432 (exact) |
| N61 mux XUDP: 50 x 1200 B | 50/50 echoed, 0.69 ms | 60000 / 60000 (exact) |
| N62 Vision TCP 2 x 4 MiB + XUDP 30 x 1000 B | 2/2, 30/30 | 30016 / 8418608 (exact) |
| N61 user with device limit 1, panel alive 1, new IP | sub-connection refused, Mux connection ended (`Limited ... by conn or ip`) | none |
| N63 http header: 3 x 2 MiB direct, 4 x 2 MiB mux, 20 x 500 B XUDP | all | 10056 / 14690064 (exact) |
| N63 `GET /wrong` | `HTTP/1.1 404 Not Found` | |
| user removed while a mux download is held | client connection closed 48 ms after `del_users`; reconnect refused | |
| PROXY header at dest | N61 `PROXY TCP4 127.0.0.1 127.0.0.1 <client port> 36051`, N62 v2 PROXY TCP4 same addresses, on every connection incl. unauthenticated probes (curl got the dest's page) | |

Unit tests: `v2node::mux_cool` (frame parsing/encoding, TCP sub-connections with exact
counting and End handling, UDP + XUDP Global ID takeover on a new Mux connection, Vision
UDP-only, refusal and user removal ending the connection, idle close),
`v2node::http_header` (config defaults, Go request parsing, 404/400, response once, 400 on
close without reply), `v2node::proxy_protocol` (headers written as go-proxyproto writes
them).

### Mux.Cool over VMess/Trojan/ws/grpc, Shadowsocks http obfuscation, xver behind PROXY (merged tree, 2026-12-12, debug build)

Scratch harness `muxagent/e2e2.sh` (same targets and dest as above), all with the xray client.
N71 Trojan TLS, N72 VMess tcp, N73 VLESS ws `/ws`, N74 VLESS grpc `g` (client mux concurrency
8 + xudpConcurrency 8 on all four), N75 Shadowsocks aes-128-gcm with
`network_settings {"path":"/ss","Host":"obfs.example"}`, N76/N77 VLESS REALITY xver 1/2 with
`acceptProxyProtocol`, reached through a shim that sends `203.0.113.7:4444 ->
198.51.100.9:<port>` (v1 to N76, v2 to N77).

| check | result | pushed `traffic` (up / down) |
|---|---|---|
| Trojan / VMess / VLESS-ws / VLESS-grpc mux: 8 x 2 MiB parallel + XUDP 30 x 1000 B (each) | 8/8 and 30/30 on each | 30064 / 16807216 on each (exact) |
| mux sub-connection to 127.0.0.1 (each of the four) | closed, `blocked private destination` | |
| VMess mux, user with device limit 1, panel alive 1, new IP | refused | none |
| Shadowsocks http obfuscation: 4 x 2 MiB | 4/4 | 32 / 8388608 (exact) |
| Shadowsocks without the header / `GET /wrong` | refused / `HTTP/1.1 404 Not Found` | none |
| REALITY via PROXY shim, 2 x 1 MiB each | 2/2 on N76 and N77 | 16 / 2097152 each (exact) |
| PROXY header at dest (incl. unauthenticated probes) | N76 `PROXY TCP4 203.0.113.7 198.51.100.9 4444 36066`, N77 v2 `203.0.113.7:4444 -> 198.51.100.9:36068` | |
| Trojan mux: user removed while a download is held | closed 40 ms after `del_users`; reconnect refused | |

Unit tests: `v2node::proto_tests::trojan_and_vmess_serve_mux_cool` (a request to `v1.mux.cool`
is a Mux session; only the sub-connection payload is counted),
`v2node::mux_cool::tests::sub_connections_go_through_the_node_router` (sniffed domain rule
blocks one sub-connection and the Mux connection goes on; VLESS private block).
## Hysteria2 and TUIC

Code: `src/v2node/quic_node.rs` (config mapping, TLS, endpoint), `src/v2node/brutal.rs`, and the
hooks in `hysteria2_server.rs` / `tuic_server.rs` listed at the end. One UDP endpoint per node on
`listen_ip:server_port`; `del_node` aborts its task, which drops the endpoint and closes every
connection. No PROXY protocol (it does not apply to QUIC).

As in the Go core (`buildHysteria2`, `buildTuic`) and xray:

- TLS from `cert_file`/`key_file` (cert modes as for TCP nodes, files re-read when they change),
  ALPN `h3`, `reject_unknown_sni` (the handshake fails with no certificate, as in xray).
- Hysteria2 matches the exact UTF-8 panel string in `Hysteria-Auth`, including short text
  IDs. TUIC uses the parsed UUID as the TLS exporter label and the original panel string
  as the password (exporter context).
- Hysteria2 congestion: unless `ignore_client_bandwidth` or both rates are 0, xray's
  `force-brutal` at `up_mbps` (Mbps = 1024*1024/8 bytes/s), whatever the client asks;
  `Hysteria-CC-RX` = `down_mbps` in bytes/s (0 without Brutal); otherwise BBR. `up_mbps` 0 with
  `down_mbps` > 0 is refused, as xray refuses `force-brutal` without `up`.
- `obfs` salamander with `obfs_password` (at least 4 bytes) wraps the UDP socket; other obfs
  types are refused.
- TUIC `congestion_control` ""/cubic, new_reno, bbr (others refused); `zero_rtt_handshake`
  accepts 0-RTT.
- Users: hot add/remove from the node's `UserTable`; the limiter is asked for every proxied TCP
  stream and every new UDP session (`isTCP` does not matter: the IP is always counted for these
  node types); payload bytes only are metered (not the Hysteria TCP response, not TUIC
  headers), at the user's speed limit; removing a user closes their QUIC connections.
- Destinations: private addresses are blocked for Hysteria2 (xray's inbound name `hysteria` is
  in freedom's list) and allowed for TUIC. Panel routes apply as for the TCP nodes.
- Hysteria2 TCP: OK is written before the limiter, the router and the dial, as xray's server
  does; a refused stream, a blocked or failed target then just closes the stream (shoes' own
  Hysteria2 server keeps the official order: OK or an error frame after the dial). An xray
  client therefore sees a normal end of stream, and holds its SOCKS side for its `UplinkOnly`
  time (1 s) as it does against xray, instead of failing at once on an error frame.
- Brutal as hysteria's: packets paced at exactly `rate / ack_rate`; loss compensation over 5
  one-second slots, at least 50 samples, ack rate floored at 0.8. The window (only an
  in-flight cap under exact pacing) is `2 * rate * (rtt + 25 ms) / ack_rate`, at least one
  packet: hysteria's `2 * rate * rtt` stalls whenever the client holds an ACK longer than the
  RTT (its delayed-ACK timer), which on loopback cut 50 Mbps to 5-11 Mbps. quinn paces at 1.25 windows per RTT and has no pacing hook
  for a controller, so quinn-proto 0.11.19 is vendored (`vendor/quinn-proto`, patched through
  `[patch.crates-io]`) with `Controller::pacing_rate()` and a rate pacer: a bucket of 2 ms of
  the rate (at least 10 datagrams), as quic-go's pacer. Other controllers return `None` and
  keep quinn's pacing unchanged.
  in freedom's list) and allowed for TUIC.
- Routes and sniffing: TCP streams and every UDP session go through the node's router, as for
  TCP nodes (see Routing). `trusted_x_forwarded_for` is accepted and ignored: it has no meaning
  over QUIC. The bytes the sniff reads after the request header (a payload sent after the
  stream opened, or the rest of a split ClientHello) are payload: billed and charged to the
  speed limit with the header's own payload once the target is connected (v1.2.1).

Differences:

- Failed Hysteria2 auth: answered 404 without a body (xray's default masquerade is
  `http.NotFoundHandler`, the same status); no masquerade file/proxy/string. The connection
  stays open until the client gives up, as in xray. A client that never authenticates is
  closed after 3 s (shoes' pre-auth timeout); xray has none.
- BBR and cubic are quinn's implementations, not quic-go's.
- Port hopping is a client feature (the server listens on one port; hopping needs a DNAT
  range in front of it, as for xray).
- The xray client in this fork cannot test TUIC: its TUIC outbound returns "not fully
  implemented yet". sing-box 1.14.9 was used as the TUIC client.

### Test results (2026-12-12, WSL2, debug build, xray 26.10.31 and sing-box 1.14.9 clients)

Hysteria2 node: Brutal up 100 / down 200 Mbps, salamander; TUIC node: bbr, 0-RTT; both
`reject_unknown_sni`. User 1 unlimited, user 2 at 10 Mbps. Target on 45.45.45.45 (WSL lo).
Hysteria2 via xray (plus one sing-box client), TUIC via sing-box. Script:
`quicagent/e2e.sh` in the session scratchpad (not committed).

| check | Hysteria2 | TUIC |
|---|---|---|
| wrong UUID | refused | refused |
| unknown SNI | handshake refused | handshake refused |
| client without salamander | no connection | - |
| 64 MiB download, `traffic` | 64 MiB exact, up 8 B (the request) | 64 MiB exact, up 8 B |
| UDP echo 50 x 1200 B, `traffic` | 50/50, up/down 60000 exact | 50/50, up/down 60000 exact |
| sing-box hy2 client 8 MiB + 20 UDP | exact | - |
| private destination 127.0.0.1 | blocked | (allowed, as xray) |
| user 2 at 10 Mbps, 16 MiB | 14.1 s (9.5 Mbps) | 13.0 s (10.3 Mbps) |
| `online` | both users | both users |
| `del_users` user 2 with a held stream | closed at once, reconnect refused | closed at once, reconnect refused |
| `del_node` | held stream closed, UDP port released | UDP port released |
| re-add at once (`ignore_client_bandwidth`: BBR) | serves, 64 MiB in 6.3 s | - |

The Brutal row of the first round (1x window, quinn's pacing: 47-59 Mbps at 100) is replaced
by the measurement below.

#### Sniffed bytes billed (v1.2.1)

An HTTP request (59 B) to a target that counts what it reads, optionally followed after 0.3 s by
1,000,000 B; "split" sends the request's first 5 B alone and the rest 0.1 s later (read by
the sniff), "late" sends it 0.5 s after the stream opened (sing-box opens it before the
payload; xray waits for the payload). `traffic` upload for the user:

| case | 44df994 hy2 (xray) | 44df994 tuic (sing-box) | v1.2.1 both |
|---|---|---|---|
| 59 B at once | 59 | 59 | 59 |
| 59 B late | 59 | 0 | 59 |
| 59 B late + 1,000,000 | 1,000,065 | 1,000,000 | 1,000,065 |
| 59 B split | 5 | 5 | 59 |
| 59 B split + 1,000,000 | 1,000,005 | 1,000,005 | 1,000,065 |
| 59 B late, split + 1,000,000 | 1,000,065 | 1,000,060 | 1,000,065 |

Unit tests: `bytes_read_while_sniffing_are_billed` in `hysteria2_server::tcp_tests` and
`tuic_server::lifecycle_tests` (a 35 B HTTP request sent after the stream opened, then 5 B:
44df994 billed 5 of 40, only what came after the sniff).

#### Brutal rate (v1.2.0, release build with thin LTO, loopback without netem)

xray hysteria2 client, no obfs, one 8-second download per run (configured rate x 8 s; BBR
256 MiB); time from the SOCKS connect to the last byte, so it includes stream setup and the
0.2 s sniff wait. Mbps as configured (1024 x 1024 bit/s), payload bytes; Brutal paces whole
QUIC packets, so header overhead (about 4-5 %) comes out of the payload rate.

| configured | runs (Mbps) | achieved / configured |
|---|---|---|
| 50 | 46.2, 46.3, 46.3 | 0.92-0.93 |
| 100 | 86.0, 86.0, 86.1 | 0.86 |
| 200 | 186.0, 186.3, 186.1 | 0.93 |
| BBR (no Brutal) | 1305, 1442, 1391 | - |

Before: quinn's own pacing with a 1x window gave 47-59 Mbps at 100. Exact pacing with
hysteria's `2 * rate * smoothed_rtt` window gave 4.9-5.5 at 50, 90-91 at 100 and 184-188 at
200 (window-bound at 50, see above). The rate is never exceeded.

#### Routes (v1.2.0, debug build; script `quicagent/e2e-route.sh`)

Routes given at `core_start` (the `add_node` bodies carried none: until the routing change for
QUIC nodes lands, `add_node` still refuses a Hysteria2/TUIC body with routes). A local SOCKS
server stands in for a `route` outbound and logs the destinations it is asked for.

| check | Hysteria2 (xray) | TUIC (sing-box) |
|---|---|---|
| `block` `domain:blocked.test` | closed | closed |
| `block_port` `34081,34054`: TCP to :34081, UDP to :34054 | closed / no echo | closed / no echo |
| default: 1 MiB from 45.45.45.45:34080, UDP echo to :34053 | served / 10 of 10 | served / 10 of 10 |
| `route` `domain:route.test` to the SOCKS outbound | 1 MiB served; SOCKS saw `route.test:34080` | same |
| `route_ip` `45.45.45.46/32` to the SOCKS outbound | 1 MiB served; SOCKS saw `45.45.45.46:34080` | same |
| `traffic` after the checks | up 7524, down 3150728 (3 MiB + UDP) | same |

Unit tests: `quic_node` (fixtures mapping, Brutal/BBR choice, `force-brutal requires up`,
obfs type and PSK length, TUIC congestion names, refusals, endpoint start/stop),
`brutal` (window, loss compensation, slots), `hysteria2_server`/`tuic_server` (table auth,
existing protocol tests).

## Known issues and what is left

- **xray AnyTLS client and server-side stream close.** When the xray client reuses an AnyTLS
  session whose previous stream the server was still draining, and the server later closes the
  new stream for idleness, the server's FIN is sent (29 bytes on the wire) but the client keeps
  its local connection open. Against the Go core the same sequence leaves the connection open
  as well (there the stream is not closed at 120 s at all). Not investigated further.
- Memory was measured on held TCP relays; the XUDP and UoT buffer changes are covered by unit
  tests and the UDP end-to-end check, not by a memory measurement under load.
- The `remote` certificate quirk of the original is kept: an existing certificate file is never
  replaced by a new one from the panel.
- **AnyTLS head-of-line blocking (as in sing-anytls and xray).** The session reads the client
  connection in order and hands each stream's data to a bounded queue; a stream whose target
  takes nothing blocks the reader once its queue is full. A client FIN (or any frame) behind
  that upload is then not seen, so a download on another stream, or on the same stream, keeps
  flowing (and is billed, the client receives it) until the target takes the upload or the
  connection ends. Seeing the FIN would require buffering the whole upload in front of it,
  without bound; not changed.
- **Very slow client-paced downloads.** A client reading below about 16 kB/s can be cut by the
  120 s write stall (AnyTLS) or the connection idle policy (VLESS): a blocked socket write only
  completes once about a third of the send buffer has drained, so a large autotuned buffer can
  take over 120 s at that rate. Counting a partial drain as progress needs the client socket
  under the TLS layer; not done.

## WebSocket peer shutdown

A peer Close is logged at debug. The stream replies once with the status code only
(or an empty payload for no status), with gorilla's one-second write deadline.
Status 1000 and no status end the read stream at EOF. Other codes report an error
after the reply. Application bytes preceding Close are delivered first. No binary
or heartbeat frames are sent after the reply.

## Routing, DNS and sniffing (`src/v2node/routing/`, `src/sniff/xray.rs`)

`core_start` ports `GetCustomConfig` (`core/custom.go`): it builds one xray DNS, one set of
outbounds and one router for all nodes. Rules apply per inbound tag, in order: the first match
wins, and traffic that matches nothing goes to `Default`.

These routes are skipped:
- unknown actions;
- a `route`, `route_ip` or `default_out` without `action_value`, or with JSON that
  `json.Unmarshal` rejects;
- a `dns` without `action_value`.

If a bad regexp, missing geosite or geoip code or file, bad CIDR or port, or empty
outbound tag breaks the shared router build, `core_start` retries in panel order.
It keeps the valid route sets and records each rejected tag's error for `add_node`.
A rejected inbound never serves traffic without its rules. A routing, outbound or DNS feature xray accepts never refuses a node: it is
served at parity, or given the closest behaviour with a warning naming the feature (listed
below).

Every connection of every node goes through its router, TCP and UDP alike: VLESS/VMess/Trojan
UDP and XUDP, Mux.Cool sub-connections, Shadowsocks UDP (`ss_udp.rs`, one routed link per
session, through `UdpRelay`), AnyTLS, Hysteria2 and TUIC streams and UDP sessions. Rule 0
(`dns_out`) and freedom's private-address block apply on all of them.

| route | behaviour |
|---|---|
| `block` / `route` | domain rule, xray syntax: a plain string is a substring; `domain:`, `full:`, `keyword:`, `regexp:` (RE2 with ASCII classes), `dotless:`, `geosite:code[@attr...]`, `ext:file:code`, `ext-domain:`, `ext-site:` |
| `block_ip` / `route_ip` | IP rule: CIDR, single IP, `!` negation, `geoip:cc`, `geoip:!cc`, `geoip:private`, `ext:file:code`, `ext-ip:`. Router strategy AsIs: it matches literal IP destinations only |
| `block_port` | port list with `a-b` ranges, parsed as `infra/conf` `PortList` does. An empty list never matches |
| `protocol` | prefix of the sniffed protocol (`http`, `tls`, `quic`, `bittorrent`) |
| `dns` | name server for the matched domains (skip fallback), or a global server when `match` is empty. Served: an IP or a name (UDP port 53), `tcp://`, `tcp+local://`, `https://`, `https+local://`, `localhost`. Not served (closest behaviour, with a warning): `h2c://`, `h2c+local://`, `quic+local://` and `fakedns` (xray fails on the last one) are kept in the server order but every query to them fails at once, so the next servers answer, as after a failing server in xray |
| `default_out` | all TCP and UDP of the node to the outbound |
| rule 0 | UDP to port 53 goes to `dns_out` and is not relayed. A/AAAA queries are answered by the core's DNS, which applies the `dns` routes. Other query types get an empty NOERROR, as does AAAA without IPv6 |

The local DNS outbound rebuilds the first question as IN and sets QR, AA, RD and RA
even when the request clears RD. System answers have a 300 s TTL. For a remote DNS
route the shortest answer TTL applies, with a 1 s minimum. A system lookup failure
(including NXDOMAIN) produces no packet. A successful lookup with no matching family
produces an empty NOERROR answer. This behavior is specific to v2node's DNS outbound.

### Outbounds

Freedom logs `target blocked by a finalrule` with the network and the blocked IP and port.
Default private blocks use `info` to match the observed Go node at warning level. The pinned
xray source sets its built-in rule to warning. Explicit block rules use their `logLevel`
(`info` by default, also `debug`, `warning`, `error` or `none`). The Rust core closes immediately,
so the message omits xray's blackhole duration.

`action_value` is an xray `OutboundDetourConfig` JSON. Outbounds are deduplicated by tag and the
first one wins; `Default`, `block` and `dns_out` already exist.

At parity:
- `freedom`: `domainStrategy`/`targetStrategy`, `redirect`, sockopt `domainStrategy`,
  `finalRules` (allow/block by network, port, IP incl. geoip; first match, then the inbound's
  default private-address rule); `ipsBlocked` only warns, as in xray
- `blackhole`
- `dns`
- `loopback`: the connection is routed again with the rules of `inboundTag` (at most 8 times)
- `socks` and `http`: user and password
- `shadowsocks`: xray's method list (others fail to build, as in xray)
- `vmess`: ids mapped by `uuid.ParseString` (UUID with or without dashes, or 1-30 bytes of text
  hashed to a version-5 UUID); `security` `aes-128-gcm` or `chacha20-poly1305`, anything else
  is `auto` (AES-128-GCM on amd64/arm64/s390x), as `VMessAccount.Build`
- `vless`: ids as VMess; `encryption` `none` or an `mlkem768x25519plus...` client setting,
  checked as xray checks it; flow empty, `xtls-rprx-vision` or `xtls-rprx-vision-udp443`
- `trojan`
- `wireguard`: one peer (`secretKey`, `address`, `publicKey`, `preSharedKey`, `endpoint`,
  `allowedIPs`, `keepAlive`, `mtu`)
- `hysteria` (version 2): `streamSettings.network` `hysteria` over `tls`
  (`hysteriaSettings.auth`, `serverName`, `allowInsecure`, `alpn`)
- `streamSettings`: network `tcp`/`raw`, `ws`, `xhttp`/`splithttp` (`path`, `host`, `mode`,
  `headers`); security `none`, `tls` (`serverName`, `allowInsecure`, `alpn`), `reality`
  (`serverName`, `publicKey`/`password`, `shortId`, `mldsa65Verify`)
- `sockopt.dialerProxy`: the outbound is dialed through the named proxy outbound (a shoes
  client chain); through a freedom outbound it is dialed directly

Each proxy outbound accepts the `servers`/`vnext` form or the flat form.

xray fails to build some outbounds (unknown protocol, bad settings, `proxySettings` which
xray removed, Trojan `flow`, an unknown VLESS flow or encryption, an id that is not a UUID and
longer than 30 bytes). Those outbounds do not exist, and the traffic of their rules is closed
("non existing outTag"), as in xray.

Closest behaviour, with a warning naming the feature (the node and its other rules keep
working):
- Ignored: `mux` (each connection is dialed on its own), `sendThrough` (the system picks the
  source address), `http` outbound `headers`, freedom `fragment`/`noise`/`noises` and
  `proxyProtocol` (no PROXY header is sent), `blackhole` `http` response (just closed), `dns`
  outbound settings (answered by the core's DNS), `tlsSettings`/`realitySettings`
  `fingerprint`, `xhttpSettings.extra`, other `sockopt` options, WireGuard `reserved`,
  `remoteDNS`, `noKernelTun`, `domainStrategy`.
- Outbound kept but its traffic closed: networks `grpc`, `httpupgrade`, `kcp`, `quic`, `h2`
  and other unknown ones, the TCP `http` header, `hysteria` without TLS or with `finalmask`,
  WireGuard with several peers, the `tuic`/`anytls`/`mtproto` outbounds, and any outbound the
  shoes client builder refuses; also an outbound whose `dialerProxy` is missing or is not a
  proxy or freedom outbound.

### Access log

`Log.Access` arrives as `access` in `core_start` (`src/v2node/access_log.rs`). `none` or empty
turns it off (xray writes to stdout for empty, which is the control channel here); a log
`level` of `none` turns it off as well; anything else is a file, opened in append mode, mode
0600, closed after a minute without lines (so a rotated file is let go). A file that cannot be
opened logs an error and leaves the access log off (xray fails to start).

Lines are xray's `AccessMessage` behind Go's `Ldate|Ltime|Lmicroseconds` local timestamp:

```text
2026/12/12 10:00:00.123456 from 1.2.3.4:5678 accepted tcp:www.example.com:443 [node -> block] email: node|uuid
2026/12/12 10:00:00.123456 from 1.2.3.4:5678 accepted udp:8.8.8.8:53 [node -> dns_out] email: node|uuid
2026/12/12 10:00:00.123456 from 1.2.3.4:5678 accepted tcp:other.com:443 [node >> Default] email: node|uuid
2026/12/12 10:00:00.123456 from 1.2.3.4:5678 rejected  failed to setup server stream: ...
```

- Accepted: one line per routed link, written when the router picked its outbound, as
  `routedDispatch`: `[inTag -> outTag]` when a rule picked it, `[inTag >> Default]` otherwise;
  no line when the rule's outbound does not exist. `To` is the requested destination (before
  the sniffed override). `From` is the client address; `udp:ip:port` for Shadowsocks UDP and
  `tcp:ip:port` for Mux.Cool sub-connections, as xray's `inbound.Source`.
- Rejected: a TCP inbound's request that fails to decode (not the client closing, not a
  limiter refusal), and a Shadowsocks UDP packet that does not open.
- Approximations: the rejection reasons are this core's error texts, not xray's; Trojan UDP
  packets are logged with the TCP address without the `tcp:` prefix; xray's DNS lines
  (`from DNS ...`, for queries its DNS sends through the dispatcher) are not written. Lines are
  dropped when 1024 are waiting (xray drops past 16).

### DNS

As xray's `app/dns`: `localhost` (the system resolver) comes first, then the `dns` routes in
panel order. For each domain:
1. The servers whose domains match go first. `localhost` matches dotless names and `local`,
   `localdomain`, `localhost`, `lan`, `home.arpa`, `example`, `invalid` and `test`.
2. Then every server that does not skip fallback.

Servers are tried one after the other, 4 s each, and the first non-empty answer wins.
Destination domains of `Default` are resolved through this DNS (sockopt `UseIPv4v6`). A custom
freedom with `AsIs` uses the system resolver.

### Sniffing

Sniffing is on unless `disable_sniffing` is set, with `destOverride` http, tls and quic and
`routeOnly` false.
- TCP: the first payload is read within 200 ms in total, in at most two rounds. Sniffed: HTTP
  Host, TLS SNI, the BitTorrent handshake.
- UDP: the first datagram only. Sniffed: QUIC Initial (v1, v2, draft-29) and uTP.

A sniffed http, tls or quic domain replaces the destination (an IP literal stays an IP), so IP
rules no longer match that connection. The sniffed protocol feeds `protocol` rules.

### Geodata

`geoip.dat` and `geosite.dat` are looked up in this order:
1. `$xray.location.asset` or `$XRAY_LOCATION_ASSET`, else the executable's directory (the v2node
   installer puts them next to the binary, in `/usr/local/v2node`)
2. `/usr/share/xray`, `/usr/local/share/xray`, `/opt/share/xray`

Only the codes a rule names are read: the file is scanned entry by entry and other entries are
skipped. Each code is compiled once (hash sets, an Aho-Corasick automaton, one regex set) and
shared by every rule that names it, as long as one of them is alive.

Memory: `geosite:cn` plus `geoip:cn` add 13 MB RSS and 0.16 s to `core_start` (debug build).
Without geodata rules there is no cost.

### Approximations

- Freedom checks the private block on the addresses it resolves. xray checks the system
  resolver's answer before dialing and the connected address after.
- The connection goes to the first address; xray's dialer may try others.
- For remote UDP questions the DNS outbound advertises 1,232 bytes with EDNS0.
  On TC it retries the same question once over TCP to the same address and port
  within the original four-second deadline. Only complete replies enter the cache.
- The DNS outbound keeps up to 1,024 remote answers, keyed by server, name and family.
  Cached TTLs count down, rounded up to whole seconds. A remote error followed by a
  system failure gives no reply.

### E2E

Script: `routeagent/e2e/run.sh` in the scratch harness. Debug build, xray client, one VLESS node.

| check | result |
|---|---|
| `block` domain `blocked.test`, request to `www.blocked.test` | closed, `-> block` |
| `block_ip` `9.9.9.0/24`, request to 9.9.9.9 | closed |
| `block_port` `9000-9100,8888`, request to `example.com:9050` | closed |
| `protocol` `bittorrent`, handshake to 1.0.0.1:6881 | closed |
| 127.0.0.1 through VLESS (freedom private block) | closed |
| `route` `domain:route.test` to a local SOCKS outbound | page served; SOCKS saw `route.test:80` |
| TLS to 8.8.4.4 with SNI `route-sni.test` | sniffed; SOCKS saw `route-sni.test:443` |
| TLS to 8.8.4.4 with SNI `www.blocked.test`; HTTP to 8.8.4.4 with Host `blocked.test` | sniffed, blocked |
| UDP DNS to 1.1.1.1:53 for `www.dnsroute.test` (`dns` route to `tcp://127.0.0.1:35053`) | answered by the core: 45.45.45.45 from the local server |
| TCP to `dnsroute.test` | resolved through the local server |
| `core_start` with a missing geosite code | `{"err": ... code not found}` |

## Hooks in shoes

- VLESS encryption: `encryption/xray.rs` (new), `Lifetime::Xray` and `Padding::from_xray` in
  `encryption/config.rs`; the server closes a 0-RTT attempt without noise when an xray-style
  lifetime is zero; ticket lifetimes are i64 and retention u64 (`handshake.rs`, `session.rs`).

- `AsyncStream::relay_guard()` and its use in `copy_bidirectional`: lets a metered stream stop
  a relay (user removed, idle policy) even while the relay is blocked on the other side.
- `tcp_server::process_stream_with_timeouts`: separate handshake and connect timeouts.
- `VlessAuth` (`Single` or `Table`) in the VLESS handler and in the Vision paths of the TLS and
  REALITY handlers.
- AnyTLS: `AnyTlsServerHandler::with_table`, per-stream admission and an optional meter inside
  `AnyTlsStream`.
- `vendor/quinn-proto` (0.11.19 plus `Controller::pacing_rate` and `Pacer::delay_at_rate`, see
  its `SHOES-PATCH.md`), for Brutal.
- Hysteria2: `Hysteria2Auth` (`Password` or `Table`) and `Hysteria2Settings` (UDP, `Hysteria-CC-RX`,
  `respond_before_connect`)
  in `process_connection`; `configure_transport` and `serve_endpoint` split out of
  `start_hysteria2_server`; per-stream / per-session admission and optional meters; a removed
  user's connection is closed.
- TUIC: `TuicAuth` (`Single` or `Table`, checked in `pre_auth::verify`) and `TuicSettings`
  (`configure`, `serve_endpoint`); the same admission, meters and removal.
- `copy_bidirectional_with_sizes` honours `relay_guard()` as `copy_bidirectional` does.
- `AsyncStream::closed_by_peer()` and `refund_read()`, and the post-FIN phase of
  `copy_bidirectional` (decision 14).
- `TlsServerHandler::with_server_name_check`: `reject_unknown_sni` by the current certificate.
- `reality_server.rs`: a target given by address is accepted.
- `ClientProxySelector::with_external_router` (`client_proxy_selector/external.rs`): a router
  outside the rule engine; TCP and UDP ingress sniff with `sniff::xray` and route through it.
- `config::lower_client`, `dns::build_resolver` exported for route outbounds and name servers.
