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
Decision: Project at `<repo>`; all port work in `rust/`. Tooling: rust-anything CLI, Rust 1.100 (`%USERPROFILE%\.cargo\bin`).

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
Context: The user's live node runs `Duyvj/v2node` v0.4.5 (a fork; extra files `instance-secret`, `terminal.env` in /etc/v2node).
Decision: Port wyx2685/v2node main as downloaded 2026-12-09. Fork-only behaviour is out of scope.
Consequences: Features only the fork has may be missing on the trial node; the rollback in ADR-015 covers that.

## ADR-015: Trial on the live trial node with rollback
Status: accepted (2026-12-09)
Context: The only test VPS is a live node (a production node) with paying users; 1 CPU, 973 MB RAM.
Decision: Until checkpoint 4 the VPS is read-only. At checkpoint 4, back up the running binary, config and unit file, install the Rust build, and verify (service active, panel config fetched, users synced, ports listening, traffic pushed). If any check fails, restore the backup at once so users keep working; fix the Rust build offline and retry until it works.
Consequences: `rust/cutover.sh` must take the backup and offer the one-command way back before it changes anything.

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
