# Decisions: v2node → Rust

Original: https://github.com/wyx2685/v2node (branch main, downloaded 2026-12-09), kept in the repo root as reference.

## ADR-001: Split into a Rust control plane and a Go data plane
Status: accepted (2026-12-09)
Context: v2node embeds a modified xray-core (`wyx2685/xray-core`, `wyx2685/REALITY` via go.mod `replace`). Per-user speed limit and device limit are enforced inside xray's dispatcher (`core/app/dispatcher/default.go:183`, `limiter/limiter.go:143`), wrapping each connection's writer with a token bucket. Stock xray's gRPC API can add/remove users and read traffic stats, but cannot limit speed or devices. No Rust implementation of VLESS + REALITY/XTLS-Vision exists.
Decision: The Rust app (`v2node`) owns everything except the data path: CLI, config, panel API client, user sync, traffic/online reporting, certificates, building the inbound config. A small Go program (`v2node-core`) keeps the modified xray-core, the custom dispatcher, `limiter/`, `common/rate` and `common/counter`, and exposes a local control API that the Rust app drives (users and limits in, traffic and online IPs out).
Consequences: Proxy throughput is unchanged (still Go). Two binaries per node. The control API between them is new code and needs its own ADR (round 2). Option "drop limits" and "limit by firewall" were rejected.

## ADR-002: Drop-in compatibility with the running system
Status: accepted (2026-12-09)
Context: Nodes already run v2node with the modified V2board panel (wyx2685/v2board).
Decision: Keep byte-compatible: config file (`Log`, `Nodes[] ApiHost/NodeID/ApiKey/Timeout/RetryCount`, `PprofPort`; same formats viper reads), the CLI (`v2node server -c ...`, `version`), `script/v2node.sh` and `script/install.sh` behaviour, and every panel request: paths (`/api/v2/server/config`, `/api/v1/server/UniProxy/{user,alivelist,push,alive}`), query params (`node_type=v2node`, `node_id`, `token`), headers (`If-None-Match`/ETag, `X-Response-Format: msgpack`), body formats (JSON and msgpack).
Consequences: The panel needs no change. Open detail: the User-Agent string contains "go-resty/<version>"; see round 2.

## ADR-003: Equivalence is proved against a mock V2board panel
Status: accepted (2026-12-09)
Context: v2node is a daemon; its observable behaviour is the requests it sends the panel and the xray config/user set it produces, not stdout.
Decision: Build a mock V2board panel that serves fixed node configs and user lists (JSON and msgpack, with ETag) and records every request. Run the Go original and the Rust app against the same fixtures and compare recorded requests and the generated inbound config / user set. Pure units (config parsing, user diff, inbound building, limit computation) are additionally recorded with `rust-anything record`.
Consequences: Timestamps and traffic numbers in reports are noise to normalize; order of users in pushes must be settled per case.

## ADR-004: Targets
Status: accepted (2026-12-09)
Decision: Linux only, x86_64 and aarch64, statically linked (musl). Developed and unit-tested on Windows; integration tests run on a Linux VPS.

## ADR-005: Location and tooling
Status: accepted (2026-12-09)
Decision: The control plane lives in `rust/`. Tooling: rust-anything CLI, Rust 1.100 (`%USERPROFILE%\.cargo\bin`).

## ADR-007: Equivalence bar is 100% of features and configuration
Status: accepted (2026-12-09)
Context: User: "mọi chức năng, cấu hình đều giống bản gốc 100%".
Decision: No feature, config key, config format, CLI command/flag, panel request (incl. the exact User-Agent `v2node go-resty/<ver> (https://github.com/go-resty/resty)`), cert mode or DNS provider is dropped or changed. Where a Rust crate cannot reproduce a Go dependency exactly, that piece stays in Go inside `v2node-core` instead of being approximated in Rust.
Consequences: Supersedes the "Cloudflare only" proposal for DNS (see ADR-008). Log lines keep logrus' text format and levels. `PprofPort` keeps working (served by `v2node-core`, which is where the Go runtime lives).

## ADR-008: ACME certificates stay in Go (lego)
Status: accepted (2026-12-09)
Context: `node/lego.go` uses `dns.NewDNSChallengeProviderByName(Provider)`, i.e. every DNS provider lego supports (~150), configured by provider-specific env vars. No Rust crate covers that set; reimplementing it is not 100%.
Decision: `v2node-core` keeps lego and exposes "obtain/renew certificate" on the control API. Rust decides when (cert modes `none/file/self/remote/http/dns`, renewal schedule from `node/task.go`) and calls it.
Consequences: Every lego provider and its env vars keep working unchanged.

## ADR-009: One service; the Rust app supervises v2node-core
Status: accepted (2026-12-09)
Context: ADR-001 splits the node into two programs; ADR-002/007 require the same systemd unit, `v2node.sh` and install flow.
Decision: `v2node` (Rust) starts `v2node-core` as a child process, restarts it if it exits, and stops it on shutdown. Operators see one service, as today.
Consequences: Supervision (restart backoff, forwarding signals and logs) is Rust code to write and test.

## ADR-010: Dev toolchain on Windows
Status: accepted (2026-12-09)
Decision: Rust stable x86_64-pc-windows-gnu with MinGW-w64 (WinLibs, via winget) for dlltool/gcc/cgo, and Go (via winget) to build and record the original and `v2node-core`.

## ADR-011: Control API is gRPC over a Unix socket
Status: accepted (2026-12-09)
Decision: `v2node-core` serves gRPC (protobuf) on a Unix socket; the Rust app is the client (tonic). Users and limits go in; traffic counters, online IPs and cert results come out.
Consequences: The .proto file is the contract between the two programs and is versioned with them.

## ADR-012: Rust crates
Status: accepted (2026-12-09)
Decision: tokio, reqwest (rustls), serde + serde_json + rmp-serde, clap, tracing, tonic/prost. No ACME crate (ADR-008).

## ADR-013: Checkpoints
Status: accepted (2026-12-09)
Decision: Stop for the user's go-ahead after: (1) mock panel + recording the Go original, (2) config, CLI, panel API, (3) user sync + `v2node-core`, (4) certificates + trial run on a Linux VPS.

## ADR-014: Port source is wyx2685/v2node
Status: accepted (2026-12-09)
Context: Older installations may use a fork of the original service.
Decision: Port wyx2685/v2node main as downloaded 2026-12-09. Fork-only behaviour is out of scope.
Consequences: Features only the fork has may be missing on the trial node; the rollback in ADR-015 covers that.

## ADR-015: Trial on the live node with rollback
Status: accepted (2026-12-09)
Context: The trial service carried live traffic.
Decision: Until checkpoint 4 the VPS is read-only. At checkpoint 4, back up the running binary, config and unit file, install the Rust build, and verify (service active, panel config fetched, users synced, ports listening, traffic pushed). If any check fails, restore the backup at once so users keep working; fix the Rust build offline and retry until it works.
Consequences: The upgrade script must take the backup and offer the one-command way back before it changes anything.

## ADR-016: xray config building stays in Go (refines ADR-001 under ADR-007)
Status: accepted (2026-12-09)
Context: `core/inbound.go` (`buildInbound`), `core/custom.go` (`GetCustomConfig`), `core/outbound.go` and `core/user.go` (`build*Users`) fill xray's own typed config structs (`infra/conf`) and call their `Build()`, unmarshalling panel `network_settings` and route `action_value` straight into xray types. Their errors and silently-skipped cases depend on xray's Go JSON types; a Rust rebuild could not be shown 100% equal (ADR-007).
Decision: These files move into `v2node-core` unchanged. The Rust app sends the parsed panel `NodeInfo` (same fields as `api/v2board/node.go`) and user lists over the control API; Go builds inbounds, routing, outbounds and accounts exactly as today.
Consequences: Rust owns: CLI, config loading, logging, panel API client and `NodeInfo` parsing, node controller (tasks, intervals, user diff, traffic/online reporting, reload), cert scheduling, supervising `v2node-core`. Equivalence of `NodeInfo` parsing is checked by feeding the Rust-parsed `NodeInfo` to Go and comparing against `rust/tools/cases-go/inbounds/*.json`.

## ADR-017: Linux is the reference platform for recordings
Status: accepted (2026-12-09), environment: WSL2
Context: Error texts reach the logs and differ per OS (Go on Windows: `connectex: No connection could be made…`, `The system cannot find the file specified`; on Linux `connect: connection refused`, `no such file or directory`; `filepath.Join` gives `\etc\v2node\…` on Windows). Nodes run Linux (ADR-004).
Decision: Recordings made on Windows are working baselines; the authoritative baseline is re-recorded on Linux and the Rust build is compared there. Environment: pending the user's choice (WSL2 recommended).

## ADR-018: Dead code is not ported
Status: accepted (2026-12-09)
Context: `common/crypt` (AesEncrypt, AesDecrypt, GenX25519Private), `common/exec` (RunCommandStd, RunCommandByShell) and `common/systime` (SetSystemTime ×3) are called nowhere in the original.
Decision: Not ported and not kept; no observable behaviour changes (ADR-007 holds). Their obligations are presented to the user for waiver at the end.

## ADR-019: Equivalence bar refined: behaviour exact, malformed-input error wording best-effort
Status: accepted (2026-12-09), refines ADR-007 (user chose option C)
Context: research (rust/research/config-loading.md, panel-http.md, cli-logging.md) shows some Go error texts come from go-yaml/go-toml/json-v2 internals, and some are random even in Go (json/v2 "cannot"/"unable to").
Decision: Exact: every feature, config key and format (JSON/YAML/TOML/env…), CLI texts, exit codes, log format, every panel request byte, timings, retries, and the original's bugs (ETag cleared by a 500, lost traffic on failed push, panic on bad intervals, watcher dying after atomic save). Best-effort: the wording inside error messages produced by a parser for malformed config files or malformed panel bodies (the log line, its level, fields and consequence stay the same). Replay cases whose only difference is such wording are listed per case and need the user's approval before being accepted.
Consequences: Rust uses its own parsers (serde_json/yaml/toml) wrapped with Go-compatible semantics (weak typing, key folding) and Go-style messages where they are known.

## ADR-006: Cutover
Status: accepted (2026-12-09)
Decision: Run the Rust build on one test node beside the Go nodes first; switch the rest gradually. The Go v2node stays installable as the way back at every step.

## ADR-020: How the control API and the supervisor are built (refines ADR-009, ADR-011, ADR-012)
Status: accepted (2026-12-09)
Context: ADR-011 named gRPC with protobuf/tonic, ADR-009 said the Rust app restarts a dead core, ADR-012 listed reqwest/tracing/tonic. Under ADR-007 (behave exactly like the original), some of that had to change.
Decision:
- Still gRPC on a Unix socket, but one unary method `/v2node.Core/Call` carrying JSON messages (Go: grpc-go with a JSON codec and a hand-written ServiceDesc; Rust: a ~60-line client on hyper's HTTP/2). No .proto and no code generation; the contract is `rust/core/main.go` (`Req`/`Resp`) and `rust/app/src/core.rs`.
- The core rebuilds the original's `NodeInfo` from the panel's response body (`panel.BuildNodeInfo`, split out of `GetNodeInfo` without changing it), so inbounds, users and certificates are built by the original code.
- When the core dies (a panic in the original's code), the Rust app exits with the core's exit status instead of restarting it: the original is one process that dies on a panic, and systemd restarts the whole service. The core exits when the Rust app's pipe to its stdin closes and ignores SIGINT/SIGTERM (the Rust app handles them, as the original does).
- `defer v2core.Close()` on serverHandle's error returns: the core closes and exits at once (`close_exit`), so xray's last log line races the exit as it does in the original.
- Crates actually used: tokio, hyper (+rustls), serde_json, inotify, flate2, sha2, yaml-rust2, toml, clap; no reqwest, tracing, tonic or rmp-serde (the originals' exact behaviour needed hand-written HTTP, msgpack and logging).
Consequences: `v2node-core` must be installed next to `v2node` (or named by `$V2NODE_CORE`). Equivalence is checked by `rust/tools/record-cases.sh` (19 mock-panel scenarios) and `rust/tools/compare-cases.sh`.

## ADR-021: Additions beyond the original (v1.0.1+)
Status: accepted (2026-12-11, user request)
Decision: `DisableSniffing` per node (default false = original behaviour). Additions never change behaviour when their key is absent.

## ADR-022: Second data plane on shoes, opt-in per node (hybrid)
Status: accepted (2026-12-11, user asked to rewrite the core in Rust on github.com/cfal/shoes; design reviewed by Fable 5.2: scratchpad fable/design.md)
Context: shoes (Rust, MIT) has most protocols v2node serves (VLESS/Reality/Vision, XHTTP, SS2022, Trojan, VMess, Hy2, TUIC, AnyTLS) but is single-user and has no per-user accounting, limiter, PROXY protocol or panel mapping. Phase-0 bench (SS2022, 2000 conns): RSS 139 vs 213 MB, idle 18 vs 57 MB, ~30% less CPU, before adding those features.
Decision: a shoes fork (now in `core-rs/`, branch `v2node`) builds `v2node-core-rs`, speaking the same ops as `v2node-core`. A node opts in with `"Core": "shoes"`; `rust/app/src/core.rs` routes that node's ops by tag to the Rust core (spawned on first use, `$V2NODE_CORE_RS` or next to `v2node`). The Go core still gets every node at core_start (routing/DNS), all cert ops, and every node the Rust core refuses (add_node error → warning, limiter replayed on the Go core). Done = behaves like v2node on the live nodes and passes a 5-hour watch (checked every 30 min) on the trial VPS.

## ADR-023: Each core starts when first needed (refines ADR-022)
Status: accepted (2026-12-11, user asked for "100% Rust": the trial node ran all nodes on shoes while the idle Go core still took 11-50 MB of a 1 GB box)
Decision:
- When every configured node has `"Core": "shoes"`, `Core::spawn` starts only `v2node-core-rs`; otherwise it starts the Go core at once, as before, so a config without `"Core"` behaves byte-identically (same process start, same log/core_start sequence, recordings unchanged). Each core is started once and runs until exit; a reload that no longer needs a started core leaves it running.
- The Go core starts later on the first thing that needs it: a node without `"Core": "shoes"` at core_start (e.g. after a reload), a node the Rust core refuses (core_start or add_node), or a certificate operation the Rust core cannot do. A late Go core first gets the latest `log` op (as a first one: formatter, pprof, `limiter.Init`) and the latest `core_start` with every node (its routing/DNS/outbounds), inside the same once-only initialisation, so concurrent callers cannot reach it before that; then the limiter is replayed and `add_node` follows. A failed late `core_start` is returned as that operation's error.
- Certificates: `request_cert` of a node on the Rust core goes to the Rust core for `cert_mode` none/""/file/self/remote (it implements them; `self` writes ECDSA P-256, not RSA); `dns`, `http` and unknown modes, and every `renew_cert` (only ACME modes renew), go to the Go core, started for it if needed. Nodes on the Go core keep all cert ops on the Go core.
- `close` and `close_and_exit` act on the cores that run: with only the Rust core, `close_and_exit` sends it `close_exit` and this process exits with its status (0). Ops for a tag go to the Rust core when the Go core never started.
Consequences: an all-shoes node runs two processes (`v2node`, `v2node-core-rs`); a refused node or an ACME certificate brings the Go core back automatically (with a `shoes core refused ...` warning). Checked with `rust/app` tests and the e2e stack (`func.sh` with CORE_KEY=shoes and without, process list, forced fallback).

## ADR-024: Fallback and failure rules of the hybrid (refines ADR-023, v1.1.2)
Status: accepted (2026-12-11, after two reviews of v1.1.1)
Decision:
- `request_cert` falls back like `add_node`: when the Rust core cannot start or fails the request, a warning is logged and the Go core does it (and its answer is the result). Before, a refused node or an unstartable Rust core ended in "Run nodes failed".
- `v2node-core-rs` refuses TLS nodes with `cert_mode` `dns`/`http`: the Go core renews those certificates and the Rust core reads a certificate only once, so it would keep serving the old one. Such nodes run on the Go core (the usual refusal warning).
- The error of the Go core's latest `core_start` is kept: while it stands every use of the Go core returns it, until a later `core_start` succeeds (before, only the call that started the core saw it).
- Once the Rust core has been started, a core that exits is logged (`<name> exited, exiting`, with its status) before this process exits with its status. Without `"Core"` nothing changes (the original printed nothing of its own there).

## ADR-025: A Rust core that fails before serving hands over to Go; AnyTLS leniency (v1.1.3)
Status: accepted (2026-12-11, after a code review and a Fable re-review of v1.1.2)
Decision:
- Until `v2node-core-rs` has served a node (its first successful `add_node`), its failure is not fatal: if it cannot be started, exits before opening its socket, or exits later before serving, a warning is logged (`shoes core did not start, using xray core: ...` or `v2node-core-rs exited before serving any node (...), using xray core`), it is not started again, every call to it answers with an error (after its exit has been seen, at most 5 s), and its nodes go to the Go core through the usual fallback (core_start/add_node/request_cert, limiter replayed). When every node has `"Core": "shoes"` the Go core is then started in `Core::spawn` itself. After the Rust core has served a node, its death ends this process as before (ADR-024); the Go core's death always does. Without `"Core"` nothing changes (the Rust core is never started).
- In the Rust core, AnyTLS sessions are kept alive while writes to the client make progress, and only protocol v2 clients are sent heartbeat requests. xray probes after 120 s without reads from the client, which closes v1 clients (no heartbeat in v1) and slow readers during long downloads; this core is deliberately more lenient. Dead clients are still found by the 120 s write stall, the heartbeat (v2) and TCP keepalive. Details in shoes `V2NODE.md` decision 14.
- The Rust core re-reads the certificate files of its TLS nodes every 60 s and uses a changed, valid pair for new handshakes (the Go core reloads hourly), so a certificate replaced on disk for a `file` or `remote` node is picked up without a restart. `dns`/`http` stay refused (ACME issuance and renewal are the Go core's).
Consequences: a broken or crashing `v2node-core-rs` binary on an all-shoes node degrades to the Go core instead of a restart loop. Checked with a `v2node-core-rs` that exits at once and one killed shortly after start (e2e stack).

## ADR-026: ACME (cert_mode http and dns) in the Rust core (v1.2.0)
Status: accepted (2026-12-12, user: "move SSL issuance to Rust too")
Decision:
- `v2node-core-rs` ports `node/lego.go` (shoes `src/v2node/acme.rs`, instant-acme): same directory (Let's Encrypt production), same account file `<dir of cert_file>/user/user-<email>.json` in lego's JSON format (an existing lego account is reused), RSA-2048 certificate key (PKCS#1 PEM) and full chain written to `cert_file`/`key_file` (certificate 0644; key and account file 0600, also over an existing file, where the original writes 0644; directories created), same error texts. `{domain}`/`{email}` are replaced once when the node is read (modes `http`/`dns`), and that path is used for the existence check, the account directory, writing, renewal and serving; the original replaced them only when writing, so with a placeholder it ordered again at every start and xray loaded the literal path (v1.2.1). `request_cert` with existing files does nothing (as the original). HTTP-01: one :80 listener per order answers every challenge of the order with lego's responses (matchDomain Host check, `TEST`, 404) and closes when the order ends; lego listens once per authorization, in turn (before v1.2.1 a multi-name order failed with EADDRINUSE).
- Renewal: `renew_cert` every 24 h from the control plane (unchanged); a certificate with more than 30 days left (whole days, truncated) is kept; otherwise a certificate for the CN and SANs is ordered again. An unreadable/unparsable certificate is a no-op, as in Go. A written certificate is reloaded at once by every TLS node that serves those files (new handshakes; open connections are untouched), besides the 60 s file check of ADR-025. `request_cert`/`renew_cert` run outside the core's op lock, so an ACME order (up to minutes) does not block traffic or user ops.
- DNS-01 providers (lego names, same environment variables from `DNSEnv`, lego's defaults for TTL/propagation/polling, lego's dns01 propagation check incl. CNAME following): `cloudflare`, `alidns`, `dnspod`, `tencentcloud`, `httpreq`, `exec`. The upstream docs and scripts name no provider; these are the ones used with V2board-family nodes, plus the two generic ones (`httpreq`, `exec`) that can bridge any other DNS API. Any other name fails `request_cert` with `create dns challenge provider error: unrecognized DNS provider: <name>` (lego's text) and an error log line naming it and the supported list; the control plane handles that error exactly as it did with the Go core.
- Additions for testing only (unset in production): `V2NODE_ACME_DIRECTORY` (ACME directory URL) and `V2NODE_DNS_RESOLVERS` (resolvers used for the propagation check). lego's `LEGO_CA_CERTIFICATES`, `LEGO_CA_SYSTEM_CERT_POOL`, `LEGO_CA_SERVER_NAME`, `LEGO_DISABLE_CNAME_SUPPORT`, `LEGO_EXPERIMENTAL_DNS_TCP_ONLY` are honoured.
Consequences: TLS nodes with `cert_mode` `http`/`dns` run on the Rust core (and, since ADR-027, every node does). Checked against pebble + pebble-challtestsrv: HTTP-01 and DNS-01 (exec provider) issuance, second request a no-op, served certificate, renewal with 20-day validity (new serial served at once) and no renewal with 90-day validity; provider requests compared byte-for-byte with lego v4.35.2 against a mock API for all six providers. v1.2.1: checked against pebble with `{domain}` paths (no new order on the second start, renewal written to and served from the substituted path at once), a 2-SAN renewal over HTTP-01, and file modes 644/600/600.

## ADR-027: One data plane: v2node-core-rs only, the Go core removed (v1.2.0; supersedes ADR-022..025, revises ADR-001/008/009/012)
Status: accepted (2026-12-12, user: "once stable, go 100% Rust ... delete whatever is no longer used"; inventory in `rust/research/v120-inventory.md`)
Decision:
- `v2node` starts exactly one child, `v2node-core-rs` (next to the executable, or `$V2NODE_CORE_RS`), and sends it every op: `log`, `core_start` (routing, DNS, outbounds of every node), `add_node`/`del_node`, users, traffic, limiter, online, `request_cert` (every `cert_mode`, ACME included, ADR-026) and `renew_cert`. There is no routing by node, no fallback, no lazy start and no Go-only op any more; `rust/core` (the Go `v2node-core`), `node/core_export.go` and their build steps are deleted. The recorded Go results remain as a behaviour reference. The public v1.2.1 tree omits the Go service.
- A node the core cannot serve is answered with the error the original gives for that node where there is one, otherwise `v2node-core-rs does not support ...`; the control plane handles it exactly as the original handles a failed node (logged, the node is not started, the others run). What is still refused, and every difference from the Go core, is listed in `v120-inventory.md` ("v1.2.0 status") and shoes `V2NODE.md`.
- Exit: when the core exits, `v2node` exits with its status (an abnormal exit is logged `v2node-core-rs exited, exiting` with the status). `close_and_exit` sends `close_exit`; the core exits 0 at once and so does `v2node` (no 10 s wait unless the core hangs).
- A log `Output` file that cannot be opened fails `core_start` and the core exits 2, as xray's `core.New` failure panics the original (case F12). When the core dies, `v2node` removes the core's socket file before exiting.
- `"Core"` in a node's config (v1.1.0 addition) is still accepted so that existing configs load, and is ignored: `"Core": "shoes"`, `"Core": ""` and any other value all mean the Rust core. It is no longer sent to the core.
- Package: `v2node`, `v2node-core-rs`, `geoip.dat`, `geosite.dat` (the Rust core reads the geo files for `geoip:`/`geosite:` panel routes, from the executable's directory as xray's asset path), plus the original's README/LICENSE. `script/install-rust.sh` installs `v2node` + `v2node-core-rs`, removes an old `v2node-core` (kept in its backup) and restores either layout on rollback; `script/install.sh` marks `v2node-core-rs` executable when present.
Consequences: one process fewer and no Go runtime on the node; behaviour that only the Go runtime had (`PprofPort`'s net/http/pprof) is approximated as listed in the inventory.

## ADR-028 — Certificate retries (v1.2.1)

Only serialized HTTP-01 and DNS-01 orders wait a day before retrying unchanged
settings. Every other certificate failure retries on the next panel pull, including
an unchanged response. Panel corrections still bypass the ACME delay.

## ADR-029 — Periodic deadlines (v1.2.1)

At five intervals the periodic task cancels outstanding work and requests reload.
A simultaneous short RPC timeout returns an operation error. Only a call stalled
for the full 300 seconds triggers the timeout exit. Reload RPCs retain that
watchdog. Broken channels and child exits retain their separate exit handling.

## ADR-030 — Cancellable startup and reload (v1.2.1)

Stop competes with controller startup, including panel I/O, the ACME lock and
the request itself. Only an acknowledged add owns a tag. Clean up that tag on
failure or cancellation, then close the shared core before the next generation.
Signal handling covers the whole service future so a reload cannot hide TERM
or INT. Process exit closes the pipe watched by the child.

## ADR-031 — Retire periodic workers on controller replacement (v1.2.1)

When a controller closes, abort its monitor, reporting and renewal workers and
join them before deleting the limiter or node. A poll still waiting on the old
panel must not ask the replacement to reload when the old deadline expires.
A traffic batch already returned by the core has drained its counters. Its
panel POST can finish under the original deadline with only the client and
batch, without access to the core or reload channel.


## ADR-032: Accepted replay differences for v1.2.1 (user approved 2026-12-12)

- 27 recorded CLI cases differ only in the version banner (`v1.2.1` instead of the recorded `TempVersion`). Accepted.
- 6 cases where the panel is unreachable or rejects node info: Go logs and exits 0; Rust logs the controller failure and keeps retrying (60 s without node info, pull interval otherwise). Accepted as intended per-controller isolation (see ADR on node isolation).
- The 59 open rust-anything obligations (31 exports, 22 error paths, 6 unattested families) reflect that the control plane and core were written by hand rather than bridged per unit; they are left open and documented, not waived via the tool.
