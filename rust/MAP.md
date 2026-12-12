# MAP: v2node → Rust

Original migration plan, retained for historical context. See [DECISIONS.md](DECISIONS.md).

**Since v1.2.0 the data plane is Rust only (`v2node-core-rs`, ADR-027) and ACME is in Rust
(ADR-026); the Go core is deleted. The table and index below are the original plan, kept as
history: ADR-001/008/009/011/016 are superseded where they put work in Go.**

## ADR index
- ADR-001 Rust control plane, Go data plane
- ADR-002 Drop-in compatibility (config, CLI, scripts, panel API)
- ADR-003 Equivalence via mock V2board panel
- ADR-004 Linux x86_64/aarch64 musl
- ADR-005 Location and tooling
- ADR-006 Cutover on one test node first
- ADR-007 100% features and config identical
- ADR-008 ACME (lego, all DNS providers) stays in Go core
- ADR-009 One service; Rust supervises v2node-core
- ADR-010 Windows dev toolchain (MinGW + Go)
- ADR-011 gRPC over Unix socket between Rust and Go
- ADR-012 Rust crates
- ADR-013 Checkpoints
- ADR-014 Port source: wyx2685/v2node
- ADR-015 Trial on live node, backup + rollback
- ADR-016 xray config building (inbound/custom/outbound/users) stays in Go
- ADR-017 (proposed) Linux is the reference platform for recordings
- ADR-018..025 v1.0-v1.1 (Rust core v2node-core-rs, hybrid routing, see DECISIONS.md)
- ADR-026 ACME in Rust (http-01, dns-01 providers)
- ADR-027 Single Rust core, Go core removed; `Core` key ignored

- ADR-028..032 Certificate retries, deadlines, controller replacement and replay results (v1.2.1)

## Units (draft, refined after `rust-anything analyze --whole-app`)
| Unit | Go source | Goes to | State |
|---|---|---|---|
| conf | conf/ | Rust | open |
| cmd | cmd/, main.go | Rust | open |
| panel-api | api/v2board/ | Rust | open |
| node-controller | node/controller.go, node/task.go, node/user.go, node/node.go | Rust | open |
| cert | node/cert.go (modes, schedule) → Rust; node/lego.go → stays Go (ADR-008) | split | open |
| inbound-builder | core/inbound.go, core/outbound.go, core/custom.go, core/user.go | stays Go (ADR-016) | n/a |
| core-control-api | new | Go side + Rust client | open |
| data-plane | core/app/dispatcher, limiter/, common/rate, common/counter, core/core.go, core/user.go | stays Go (`v2node-core`) | n/a |
| mock-panel + Go baselines | rust/tools/ | test tool | done on Windows 2026-12-09: runs F1–F8 (`cases-go/`), 15 node configs (`cases-go/inbounds/`), 57 CLI cases (`rust/app-cases/`, replay 57/57). Linux reference recorded 2026-12-09 in WSL2 (`rust/tools/wsl-record.sh`): `cases-linux-go/` F1–F9 (+ SIGTERM), `cases-linux-go/inbounds/` 15, `rust/app-cases/` 57 (replay 57/57). Windows `cases-go/` kept only as reference. |
