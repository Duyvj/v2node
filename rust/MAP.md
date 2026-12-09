# MAP: v2node → Rust

Goal: Rust control plane + minimal Go data plane (`v2node-core`), drop-in for existing nodes. See [DECISIONS.md](DECISIONS.md).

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
- ADR-015 Trial on live trial node, backup + rollback
- ADR-016 xray config building (inbound/custom/outbound/users) stays in Go
- ADR-017 (proposed) Linux is the reference platform for recordings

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

## Open questions (round 2)
See the latest round in the conversation; answers become ADR-007+.

## Skill check 2026-12-09 (`doctor`, `app replay`, `obligations --check`, `map --write`)
- replay 57/57 on the original. PORT_MAP: 0/17 units ported (expected).
- obligations: 56 block `app lift` (50 without case + 6 families). Split: Rust-owned (conf.New, cmd.Run, panel.New, node.New, NewController, file.IsExist, format.UserTag + their error paths) → cases come with checkpoints 2–4; stays in Go by ADR-001/008/016 (counter, rate, limiter, dispatcher, core.New, GetCustomConfig, lego ×3) → never lifted, user decides waivers at the end; dead code, used nowhere (common/crypt ×3, common/exec ×2, common/systime ×3) → open question.
- doctor: skill file differs from CLI 5.2.0 and no MCP server registered in Claude Code (`rust-anything setup --agent claude` fixes both; awaiting user OK).

## Out of scope
- Rewriting xray-core / proxy protocols in Rust.
