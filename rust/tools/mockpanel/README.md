# mockpanel: fake V2board panel (ADR-003)

Build with `go build -o mockpanel .` on Linux, or `go build -o mockpanel.exe .` on Windows. This independent Go module is only used by optional test harnesses.

Run: `mockpanel.exe -fixtures fixtures -scenario basic -log run/requests.jsonl`
- Serves `/api/v2/server/config`, `/api/v1/server/UniProxy/{user,alivelist,push,alive}` from `fixtures/<scenario>/{node.json|node_<id>.json, users.json, alive.json}`.
- ETag / If-None-Match → 304; msgpack when `X-Response-Format: msgpack`.
- Logs every request (method, path, query, compared headers, canonical JSON body, status) as JSONL.
- Control: `POST /_mock/scenario?name=`, `POST /_mock/fail?path=&status=&delay_ms=&count=`, `POST /_mock/reset`.

Traffic for push/alive: `../xray-client.exe run -c run2/client.json` (SOCKS 127.0.0.1:21080 → VLESS user 2), then
`curl --socks5-hostname 127.0.0.1:21080 https://www.example.com/`. Private destinations (127.0.0.1) are blocked by the node's routing.

## Baselines recorded from the Go original (build_assets/v2node.exe, wyx2685 main 2026-12-09)
- `run1/`: startup + poll every 5 s + switch to `users-changed` → `1 user deleted, 1 user added, 1 user modified`.
- `run2/`: traffic through user 2 → `push {"2":[up,down]}`, `alive {"2":["127.0.0.1"]}`.

Facts observed (the Rust port must match):
- Every request carries query `node_id`, `node_type=v2node`, `token`; header `User-Agent: v2node go-resty/2.17.2 (https://github.com/go-resty/resty)`, `Accept-Encoding: gzip`.
- First config/user GET sends an empty `If-None-Match:` header; later ones send the stored ETag. `alivelist` sends none.
- Order per pull tick: config → user (with `X-Response-Format: msgpack`) → alivelist. First tick is one interval after start.
- Push tick: `push` only when some user has traffic; `alive` only when devices are online. POST bodies `Content-Type: application/json`.
- logrus lines go to stderr (`level=… msg=… tag=…`, no timestamp, no quotes); xray's own lines go to stdout.
- Traffic byte counts are noise (normalize); key set and shape are compared.

## Failure cases (`../record-cases.ps1 -Binary <exe> -Out <dir>`, Go results in `../cases-linux-go/F*`)
Historical Go behavior (see ADR-032 for intentional retry changes in v1.2.1):
- F1: panel answers 500 with empty body → not an HTTP error for resty; body is parsed → `Get node info failed err=decode node params error: unexpected end of JSON input`; process returns, **exit code 0**. No retry on 500.
- F2: empty user list at start → `Run nodes failed err=start node controller [<ApiHost>-<NodeID>] error: add users error: not have any user`, exit 0.
- F4: request slower than `Timeout` → resty retries (RetryCount 1 = 2 attempts, ~100 ms backoff), prints `YYYY/MM/DD HH:MM:SS.micro WARN RESTY … Attempt N` then `ERROR RESTY …` (resty logger, stderr) plus `level=error msg=<err>` from the OnError hook — and **no** `Get user list failed` line. The tick stops there (no alivelist). Next tick starts one interval after the failed one finished.
- F5: alivelist 500 → silently empty alive map.
- F6: push 500 → still logs `Report 1 users traffic` (status not checked); traffic of that tick is not re-sent. Push and pull ticks run concurrently.
- F7: new node config → `level=error msg=Got new node info, reload`, Chinese reload messages, tasks stop (`level=warning msg=Task … stopped`), full restart: config fetched again with empty `If-None-Match`.
- F8: config 500 on a tick → `Get node info failed err=decode node params error: … tag=…`; tick ends there.

## Inbound / routing build (`go test ./core -run TestDumpInbounds`, results in `../cases-linux-go/inbounds/`)
In the historical Go checkout, `core/zz_dump_inbound_test.go` serves each `fixtures-nodes/*.json` as the panel config, parses it with the real client and records `NodeInfo`, `buildInbound` and `GetCustomConfig` (protojson). Noise: shadowsocks random default-user password; `GetCustomConfig` DNS query strategy depends on the machine having public IPv6; Windows paths for default cert files.

## CLI (`rust-anything app record`, cases in `rust/app-cases/`, inputs `../cli-inputs.jsonl`)
Every failure path exits 0. Help/usage text is cobra's. viper errors are mapstructure's multi-line text. `server` with `Nodes: []` never exits (idle) — not a CLI case.
