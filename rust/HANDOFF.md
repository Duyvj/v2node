# v1.2.1 maintenance notes

The service starts one Rust control plane (`rust/app`) and one Rust data plane
(`core-rs`, exported from shoes fork revision `294e356`). The latter listens on
a private Unix socket. `V2NODE_CORE_RS` overrides its path. The former Go service
and wrapper are available in Git history through v1.0.1.

See [the build and upgrade instructions](../README.md), [the core contract](../core-rs/V2NODE.md)
and [the protocol inventory](research/v120-inventory.md). [ADR-026 through ADR-032](DECISIONS.md)
cover ACME, the single core, retries, periodic deadlines, cancellation and replay results.
The older migration map and original Go research are historical.

## Local checks

- `cargo test --locked` in `rust/app` uses recorded Cobra output, configuration and
  panel fixtures. These tests need no Go compiler, running panel or production config.
- `app-cases/` and `tools/cases-linux-go/` preserve the CLI and mock panel baselines.
  The [recorded v1.2.1 replay](app-cases/replay-report.md) includes differences in the
  version banner and retries when the panel is unavailable.
- To exercise controller isolation, build both binaries, set `V2NODE_APP` and
  `V2NODE_CORE_RS` to their absolute paths, then run from the repository root.

```sh
export PYTHONPATH="$PWD/core-rs/tests/v2node-e2e"
python3 core-rs/tests/v2node-e2e/isolation.py
python3 rust/app/tests/lifecycle.py
```

The optional `tools/record-cases.sh` harness uses the independent test server in
`tools/mockpanel` and an external Xray client. Its Go module is isolated from both
release builds. Run the larger network and load-test scripts only in a disposable
test environment. They manage processes by name and configure loopback addresses.
