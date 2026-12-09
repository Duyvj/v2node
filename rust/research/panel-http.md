# Panel HTTP client: exact behaviour of the Go original (v2node -> V2board)

Sources: `api/v2board/{panel,node,user}.go`, `node/{task,user,controller}.go`, `common/task/task.go`,
resty v2.17.2 (`$MOD/github.com/go-resty/resty/v2@v2.17.2`), msgpack v5.4.1, Go 1.27.4 `src/`.
The release build uses `GOEXPERIMENT=jsonv2` (`.github/workflows/release.yml:124`, `Dockerfile:7`), so
**`encoding/json` (v1 API) is the v2-backed implementation** (`encoding/json/v2_*.go`, build tag
`goexperiment.jsonv2`); the classic `decode.go` is NOT compiled in.
Experiments: `<scratch dir>` (`r.exe decode|capture|retry|refused|ctx|bodytimeout|seq`),
built with `GOEXPERIMENT=jsonv2`, raw-TCP capture server. Recorded Go runs: `rust/tools/cases-go/F*`.

## 1. resty client as configured by `panel.New`

| Setting | Code | Effect |
|---|---|---|
| `resty.New()` | resty.go:20-25 | `http.Client{Jar: cookiejar}`: **cookie jar enabled** (Set-Cookie from panel is replayed on every later request, verified below) |
| transport | transport.go:17-35 | `Proxy: http.ProxyFromEnvironment`, dial timeout 30s, keepalive 30s, `ForceAttemptHTTP2`, idle 90s, TLS handshake 10s |
| `SetRetryCount(n)` | client.go:708-711 | n from `RetryCount` (default `conf.DefaultNodeRetryCount = 1`, conf.go:10) |
| `SetTimeout(t)` | client.go:662-664 | sets `http.Client.Timeout` = **per attempt** (one `httpClient.Do`, client.go:1251) incl. body read; default 15 s (conf.go:11) when `Timeout<=0` |
| User-Agent | panel.go | `v2node go-resty/2.17.2 (https://github.com/go-resty/resty)` (Version, resty.go:17) |
| Query params | client.go:322-327 | `node_type`, `node_id`, `token` on every request |
| OnError | client.go:1392-1405 | see below |
| Redirects | net/http default | followed, max 10 (resty sets no policy) |

### Retry (request.go:1013-1083, retry.go)
- `RetryCount == 0`: one attempt, **no RESTY log line at all**; OnError still fires (request.go:1047-1053).
- `RetryCount > 0`: `Backoff` loop `for attempt := 0; attempt <= maxRetries` (retry.go:114) -> **n+1 attempts**.
- `RetryCount < 0`: loop body never runs, `Execute` returns `(nil, nil)` - **no request is sent** (verified:
  `RESULT retry=-1 resp=nil err=<nil> elapsed=0ms`). Then GetNodeInfo -> `received nil response`,
  GetUserList -> `received nil response or raw response`, GetUserAlive -> empty map, Report* -> success (logs `Report N users traffic`).
- Retry condition (retry.go:124-125): retry **only when `err != nil` and the error is not `noRetryErr`**. Errors from
  `httpClient.Do` (dial, timeout, reset), from `gzip.NewReader` and from reading the body (client.go:1276-1290) are retryable.
  Middleware errors are wrapped `noRetryErr` (client.go:1206-1237, 1300, 1309). No retry conditions are registered, so
  **HTTP status is never a reason to retry** (500/503 -> 1 attempt, err=nil; verified).
- Before deciding, `if ctx.Err() != nil { return err }` (retry.go:120-122): a cancelled/expired caller context stops retries.
- Wait (retry.go:157-169, 209-237): `ri = min(2000ms, 100ms*2^attempt)/2`; `wait = ri + rand[0,ri)`, clamped `>= 100ms`.
  attempt0 -> always exactly 100 ms; attempt1 -> [100,200) ms; attempt2 -> [200,400); attempt3 -> [400,800); >=4 -> [1000,2000).
  No wait after the last attempt (retry.go:153-155). Waiting aborts on ctx done -> returns `ctx.Err()` (retry.go:167-168).
- Measured: retry=1, timeout 1000ms, server 1500ms: 2 attempts, second request at +1102 ms, total 2102 ms.
  retry=3, timeout 500: requests at 1, 602, 1210, 1949 ms (waits 100, 108, 239). F4: 5 s + 100 ms + 5 s.

### Log lines (stderr, resty's default logger)
`createLogger`: `log.New(os.Stderr, "", log.Ldate|log.Lmicroseconds)` (util.go:36-39); prefixes `"WARN RESTY "`,
`"ERROR RESTY "` (util.go:47-53). `log.formatHeader` (log/log.go:114-144): `YYYY/MM/DD HH:MM:SS.uuuuuu ` in **local time**
(Lmicroseconds implies time; 6-digit zero padded).
- After every failed attempt (any err, even non-retryable): `Warnf("%v, Attempt %v", err, r.Attempt)` (request.go:1063).
- After Backoff returns non-nil err: `Errorf("%v", err)` (request.go:1077) - **without** `Attempt`.
- Then OnError: `onErrorHooks` wraps err in `*ResponseError{Response, Err}` iff resp != nil (client.go:1394-1396).
  `execute` always returns a non-nil `*Response` once `Do` was called (client.go:1253-1266), so the hook logs
  `logrus.Error(v.Err)` = the same `*url.Error` text. If `executeBefore` failed (resp nil) nothing is logged by the hook.
- 4xx/5xx: `err == nil` -> no WARN/ERROR/OnError line (successHooks instead).

Exact texts (Go `*url.Error`, Op = `Get`/`Post`, net/http/client.go:546-551; URL = full URL incl. token):

| Situation | err.Error() |
|---|---|
| no headers within Timeout | `Get "<url>": context deadline exceeded (Client.Timeout exceeded while awaiting headers)` (client.go:749) |
| caller ctx deadline | `Get "<url>": context deadline exceeded` |
| body read > Timeout (DoNotParseResponse path) | `... context deadline exceeded (Client.Timeout or context cancellation while reading body)` (client.go:1006) |
| refused (Windows) | `Get "<url>": dial tcp 127.0.0.1:1: connectex: No connection could be made because the target machine actively refused it.` |
| refused (Linux) | `... dial tcp 127.0.0.1:1: connect: connection refused` |

`timeoutError.Is(context.DeadlineExceeded) == true` (net/http/transport.go:2956), so callers' `errors.Is(err, DeadlineExceeded)`
treat **Client.Timeout as a context error**: `nodeInfoMonitor` returns it silently, `Task.ExecuteWithTimeout` swallows it
(task.go: `if errors.Is(...) return nil`) - this is why F4 has no `Get user list failed` and the tick ends.
Verified output (retry=1):
```
2026/12/09 09:48:58.045025 WARN RESTY Get "http://127.0.0.1:49177/api/v2/server/config?node_id=50&node_type=v2node&token=...": context deadline exceeded (Client.Timeout exceeded while awaiting headers), Attempt 1
2026/12/09 09:48:59.146343 WARN RESTY Get "...": context deadline exceeded (Client.Timeout exceeded while awaiting headers), Attempt 2
2026/12/09 09:48:59.146343 ERROR RESTY Get "...": context deadline exceeded (Client.Timeout exceeded while awaiting headers)
level=error msg=Get "...": context deadline exceeded (Client.Timeout exceeded while awaiting headers)     <- OnError (logrus)
```

## 2. Exact request bytes (raw TCP capture, `r.exe capture`)
```
GET /api/v2/server/config?node_id=50&node_type=v2node&token=t+ok%26%3D%2F%2B%C3%A9 HTTP/1.1\r\n
Host: 127.0.0.1:50881\r\n
User-Agent: v2node go-resty/2.17.2 (https://github.com/go-resty/resty)\r\n
If-None-Match: \r\n
Accept-Encoding: gzip\r\n\r\n
--- 2nd config (after Set-Cookie: sess=abc and ETag "e1")
...User-Agent: ...\r\nCookie: sess=abc\r\nIf-None-Match: "e1"\r\nAccept-Encoding: gzip\r\n\r\n
--- user
...User-Agent\r\nCookie\r\nIf-None-Match: \r\nX-Response-Format: msgpack\r\nAccept-Encoding: gzip\r\n\r\n
--- alivelist: User-Agent, [Cookie], Accept-Encoding (no If-None-Match)
--- push
POST /api/v1/server/UniProxy/push?node_id=50&node_type=v2node&token=... HTTP/1.1\r\nHost: ...\r\nUser-Agent: ...\r\n
Content-Length: 37\r\nContent-Type: application/json\r\n[Cookie: ...\r\n]Accept-Encoding: gzip\r\n\r\n{"1":[0,0],"10":[1,2],"2":[667,5810]}
--- alive (SetBody(&map[int][]string)): same header layout, body {"10":["\u003ca\u0026b\u003e"],"2":["127.0.0.1","::1"]}
```
Header order rule (HTTP/1.1, net/http/request.go): `Host` (689) -> `User-Agent` (700-706) -> `Content-Length` from transferWriter
(720; only POST) -> all other headers **sorted by canonical name** (725, header.go:179) -> transport extra headers (730):
`Accept-Encoding: gzip` added because no Accept-Encoding/Range set and DisableCompression=false (transport.go:3022-3039).
Names are Canonical-Case. No `Accept` header: resty copies Content-Type into Accept only if Content-Type is already set
when `parseRequestHeader` runs (middleware.go:183), which is before `parseRequestBody` sets it. No `Connection` header.
- Empty header value is written as `If-None-Match: \r\n` (name, colon, space, CRLF). Sent on config/user while the stored ETag is "".
- Query: client params copied into request (middleware.go:134-143) and `url.Values.Encode()` -> **keys sorted** (net/url/url.go:1015-1028),
  `QueryEscape`: space->`+`, unreserved `A-Za-z0-9-_.~` kept, everything else `%XX` uppercase (verified `a~b*c` -> `a~b%2Ac`).
- POST body: `SetBody(map)` -> `DetectContentType` (util.go:87-104; pointer is indirected by `kindOf`, util.go:252-266) ->
  `application/json`; `jsonMarshal` -> `json.Marshal` with HTML escaping (client.go:1463,1470; util.go:148-161).
  Map keys sorted **as strings**: `{"-3":..,"1":..,"10":..,"100":..,"2":..}`; ints plain decimal; `<>&` -> `\u003c\u003e\u0026`;
  nil slice -> `null`; empty map -> `{}` (Content-Length: 2). No trailing newline. Body re-sent identically on retry
  (createHTTPRequest re-runs per attempt, middleware.go:233-236).
- Content-Length is set by net/http (bytes.Buffer body); resty's own `setContentLength` is false (middleware.go:213).
- HTTPS: ForceAttemptHTTP2 -> h2 via ALPN when the panel supports it (then HPACK, lowercase, order irrelevant).

## 3. Response handling

| Item | Behaviour |
|---|---|
| `ForceContentType("application/json")` | only consulted in `parseResponseBody` (middleware.go:408-433), which unmarshals only into `Result`/`Error` - none set -> **no effect** |
| body read | non-DoNotParse: whole body read into memory, unlimited (client.go:1286, 1316-1318) |
| gzip | transport requested gzip itself -> transparently decompressed, `Content-Encoding` and `Content-Length` removed (transport.go:2601-2604); resty's own gzip branch (client.go:1274) then not taken. Verified for config and msgpack user list |
| `SetDoNotParseResponse(true)` (user) | `execute` returns right after `Do` (client.go:1258-1267); body streamed to the decoder; Timeout still covers body read (error goes through `decode user list error: ...`, not retried) |
| 4xx/5xx | **not an error** for resty (`err == nil`), status available, body parsed by caller |
| `Response.Body()` | `[]byte{}` if RawResponse nil (response.go:34-39) |

Per endpoint:

| Endpoint | 304 | other non-200 (e.g. 500 empty) | transport error |
|---|---|---|---|
| GET config | `return nil,nil` (before hash) | body hashed + decoded: `decode node params error: unexpected end of JSON input` (F1/F8); HTML body: `...: invalid character '<' looking for beginning of value` | returned as is |
| GET user | `nil,nil` | decoded per Content-Type: empty -> `decode user list error: EOF` | returned |
| GET alivelist | n/a (no INM) | `StatusCode() >= 399` -> empty map (no log); 300-398 -> decoded | ctx/timeout err -> returned; other err -> empty map |
| POST push/alive | - | ignored (status never checked, F6) | returned -> `Report user traffic failed` / `Report online users failed` (Info) |

**GetNodeInfo state machine** (node.go): `304 -> nil`; `hash = sha256(body)`; `if hash == responseBodyHash -> nil` (no change);
then `responseBodyHash = hash; nodeEtag = Header("ETag")` (**overwritten even with ""**) - all **before** JSON decode.
Consequences (verified `r.exe seq`, plan 200/500/200/200):
```
INM=""     -> 200  NEW NODE INFO           etag "e1"
INM="e1"   -> 500  ERR decode node params error: unexpected end of JSON input (etag now "")
INM=""     -> 200  NEW NODE INFO (reload!)  <- one transient 500 forces a full node reload on recovery
INM="e1"   -> 304  no change
```
Two identical failing bodies in a row: 2nd returns `nil,nil` -> `Node info no change` and the tick continues to users.
A 200 with an undecodable body stores its ETag, so the next tick gets 304 and the error is never repeated.
User ETag: stored only after a successful decode (`c.userEtag = Header("ETag")`, may become ""); `W/"x"` kept verbatim.

## 4. CommonNode with encoding/json v1 (jsonv2-backed) - `r.exe decode`
Real type names are `panel.*` (my test printed `main.*`). Prefix in log: `decode node params error: `.

| Input body | Result |
|---|---|
| `` / ` ` / `{` / `{"protocol":"vless"` | `unexpected end of JSON input` (v2_scanner.go:54) |
| `{"protocol":"vless"}x` | `invalid character 'x' after top-level value` |
| `<html>500</html>` | `invalid character '<' looking for beginning of value` |
| `[]` / `"x"` | `json: cannot unmarshal array into Go value of type panel.CommonNode` / `... string ...` |
| `null`, `{}` | OK, all zero -> then `unsupport protocol: ` |
| `{"Protocol":"VLESS","PROTOCOL":"trojan","Server_Port":443}` | case-insensitive; **last match wins** -> protocol `trojan`, port 443 |
| `{"protocol":"vless","protocol":"vmess"}` | duplicates allowed, last wins (`vmess`) |
| unknown keys | ignored |
| `{"server_port":"443"}` | `json: cannot unmarshal string into Go struct field CommonNode.server_port of type int` |
| `{"server_port":443.0}` / `443.5` / `1e2` / `99999999999999999999` | `json: cannot unmarshal number 443.0 into Go struct field CommonNode.server_port of type int` (literal echoed) |
| `{"protocol":1}` | `json: cannot unmarshal number into Go struct field CommonNode.protocol of type string` (no literal for kind mismatch) |
| `{"tls":true}` / `{"zero_rtt_handshake":1}` | `... bool into ... CommonNode.tls of type int` / `... number into ... CommonNode.zero_rtt_handshake of type bool` |
| `{"routes":{}}` | `... object into Go struct field CommonNode.routes of type []panel.Route` |
| `{"routes":[{"id":"1"}]}` | `... string into Go struct field CommonNode.routes.0.id of type int` |
| `{"routes":[{"match":[1]}]}` | `json: cannot unmarshal number into CommonNode.routes.0.match.0 of type string` (**no "Go struct field "** when last path token is numeric, v2_decode.go:143-147) |
| several type errors | the **first** is reported (v2_decode.go:97) |
| null for any scalar/slice field | leaves zero value, no error |
| `"\ud800"`, invalid UTF-8 | accepted, replaced by U+FFFD |

`tls_settings.xver` (`uint64`, `,string`): `"1"`->1; `null`->0; `"null"`->0;
`1` -> `json: cannot unmarshal number into Go struct field CommonNode.tls_settings.xver of type uint64`;
`""` -> `json: cannot unmarshal number  into Go struct field CommonNode.tls_settings.xver of type uint64` (two spaces);
`"abc"`/`"-1"`/`" 1"` -> `json: cannot unmarshal number abc into ...` / `number -1` / `number  1`.
`tls_settings.server_port` is a string: `443` -> `... number into Go struct field CommonNode.tls_settings.server_port of type string`.

`network_settings` (`json.RawMessage`): absent -> `nil`; `null` -> bytes `null` (non-nil!); `{}` -> `{}`; inner whitespace
preserved verbatim (`{ "a" : 1 }`); any JSON kind accepted (`"str"`, `[1]`).

`base_config` / intervals (`any` -> JSON number = `float64`, string, bool, map, slice, nil):

| base_config | push/pull result |
|---|---|
| absent, `null` | `cm.BaseConfig` nil -> **panic: runtime error: invalid memory address or nil pointer dereference** (node.go: `cm.BaseConfig.PushInterval`) |
| `{}` / interval missing or `null` | `reflect.TypeOf(nil).Kind()` -> **same nil-pointer panic** |
| `60` / `60.9` / `-1.5` / `1e3` | 60s / 60s (trunc toward 0) / -1s / 16m40s |
| `1e300`, `9.3e9` | float->int64 overflow: amd64 gives 0s / huge negative (platform-dependent; arm64 saturates) |
| `"60"` / `"+60"` / `"-5"` | 60s / 60s / -5s (`strconv.Atoi`, error ignored) |
| `" 60"`, `"60.0"`, `"1e3"`, `"0x10"`, `""` | 0s |
| `"99999999999999999999"` | Atoi returns MaxInt64 + ErrRange (ignored) -> `*time.Second` wraps -> -1s |
| `true` / `{}` / `[]` | **panic** `reflect: call of reflect.Value.Int on bool Value` / `map Value` / `slice Value` |

Panics only happen for supported protocols (protocol switch runs first). `reflect.Int` branch is dead for JSON.

## 5. User list (`GET /api/v1/server/UniProxy/user`)
Branch: `strings.Contains(Content-Type, "application/x-msgpack")` - **case-sensitive substring**; anything else -> JSON path.
### msgpack (decode_map.go:291-356, decode_number.go:132-163, decode_string.go:10-31)
| Input | Result |
|---|---|
| empty body / truncated | `decode user list error: EOF` |
| `c0` (nil), `{}`, `{"users":nil}`, `{"Users":[...]}` | OK, empty list (keys are **exact, case-sensitive**; `ID` ignored) |
| ints | any msgpack int width incl. negative fixint; uint64 > MaxInt64 wraps (`0xffff..` -> -1); nil -> 0 |
| float / string / bool for int | `decode user list error: msgpack: invalid code=cb decoding int64` (`a1`, `c3`...) |
| uuid as str or **bin** | accepted; nil -> ""; int -> `msgpack: invalid code=5 decoding string/bytes length` |
| unknown keys | skipped (DisallowUnknownFields off) |
| user as array `[1,"a",0,0]` | accepted positionally if len == 4 (array-encoded struct) |
| `users` as map | `msgpack: invalid code=81 decoding array length` |
| top-level array / int keys | `invalid code=1 decoding array length` / `... string/bytes length` |
| trailing bytes | ignored |
### JSON (jsontext token scan, then `json/v2.Unmarshal` per element)
Scans tokens until the **first string token equal to `users` anywhere** (key or value, any depth, escapes decoded).

| Body | Result |
|---|---|
| `` / `  ` / `{}` / `{"Users":[...]}` | `decode user list error: EOF` |
| `{"users":[]}` | OK, nil list |
| `{"data":{"users":[{"id":7}]}}` | OK id 7 (nested) |
| `["users",[{"id":5}]]` | OK id 5 (value match) |
| `{"msg":"users","x":[..]}` | `decode user list error: expected "users" array` (next token is `"x"`) |
| `{"users":null}` / `{"users":{}}` / `{"users":"x"}` | `decode user list error: expected "users" array` |
| `{"us\u0065rs":[{"id":3}]}` | OK |
| `<html>x</html>` | `decode user list error: jsontext: invalid character '<' at start of value` |
| `{"a":1,"a":2,"users":[]}` | `decode user list error: jsontext: duplicate object member name "a"` |
| `{"users":[{"id":1,"id":2}]}` | `decode user list error: read user object: jsontext: duplicate object member name "id" within "/users/0"` |
| `{"users":[{"id":1}` | `... read user object: jsontext: unexpected EOF within "/users" after offset 18` |
| `{"users":[{"id":1},]}` | `... read user object: jsontext: invalid character ',' at start of value within "/users" after offset 18` |
| `{"users":[{"id":1}]` / `... trailing garbage` / `...,"x":}` | **OK** (nothing after `]` is read) |
| `{"users":[{"ID":1}]}` | OK, Id 0 (v2 is case-sensitive) |
| `{"users":[{"id":"1"}]}` | `... unmarshal user error: json: <V> unmarshal JSON string into Go int within "/id"` |
| `1.5`, `1.0`, `1e0`, `1e2` for int | `... json: <V> unmarshal JSON number 1.5 into Go int within "/id": invalid syntax` |
| `99999999999999999999` | `... within "/id": value out of range` |
| `true` for int | `... json: <V> unmarshal JSON boolean into Go int within "/device_limit"` |
| `[1]` | `... json: <V> unmarshal JSON number into Go panel.UserInfo` |
| `\ud800` / invalid UTF-8 in string | `... read user object: jsontext: invalid surrogate pair `\ud800"}]}` in string within "/users/0/uuid" after offset 19` / `jsontext: invalid UTF-8 within ...` (even before `users`: `jsontext: invalid surrogate pair ... within "/a" after offset 6`) |
| null fields, unknown fields | zero / ignored |

**`<V>` is `cannot` or `unable to`, chosen randomly once per process** (json/v2/errors.go:328-338, map-iteration
randomisation) - observed both in two runs. jsontext messages (`jsontext: `, errors.go:19,120-138) are deterministic.
JSON pointers in unmarshal errors are relative to the user object (`/id`), in read errors absolute (`/users/0`).
Caller semantics: empty list (incl. 200 + `[]`) == "no change" in the monitor (`User list no change`); at startup
`add users error: not have any user` (F2). Timeout while streaming the body: `decode user list error: read user object:
jsontext: read error: context deadline exceeded (Client.Timeout or context cancellation while reading body)` - `%w` keeps
`errors.Is(DeadlineExceeded)` true -> silent in the monitor.

## 6. Alive list (`GET .../alivelist`)
`c.AliveMap = &AliveMap{}` then `json.Unmarshal(body, c.AliveMap)` (v1). On error:
`fmt.Printf("unmarshal user alive list error: %s", err)` to **stdout, no newline** (next stdout output continues on the
same line), and `Alive = make(map[int]int)` (non-nil, empty).

| Body | Returned map |
|---|---|
| `{"alive":{"1":2,"3":4}}` | {1:2,3:4} |
| `{}` / `{"alive":null}` | **nil** -> caller `if newA != nil` keeps the OLD limiter alive list |
| `{"ALIVE":{"1":2}}` | {1:2} (case-insensitive) |
| `{"alive":{"01":2}}` | {1:2} |
| duplicate `alive` keys | merged into the same map: {1:2,3:4} |
| `` | prints `unmarshal user alive list error: unexpected end of JSON input`, empty map |
| `{"alive":{"x":1}}` | `json: cannot unmarshal number x into Go struct field AliveMap.alive.x of type int` |
| `{"alive":{" 1":2}}` | `json: cannot unmarshal number  1 into Go struct field AliveMap.alive. 1 of type int` |
| `{"alive":{"1":"2"}}` | `json: cannot unmarshal string into AliveMap.alive.1 of type int` (numeric last token -> no "Go struct field") |
| `{"alive":{"1":2.5}}` | `json: cannot unmarshal number 2.5 into AliveMap.alive.1 of type int` |
| `{"alive":[]}` / `[1]` | `... array into Go struct field AliveMap.alive of type map[int]int` / `... array into Go value of type panel.AliveMap` |
| status >= 399 or non-ctx transport error | empty map, nothing printed |

## 7. Rust replication plan
1. **HTTP layer.** Byte-exact header order, Title-Case names and empty `If-None-Match:` are hard to guarantee with
   reqwest/hyper (hyper lowercases HTTP/1 names unless `http1_title_case_headers()`, reqwest adds `accept: */*` by default,
   Host placement is hyper's choice). Options: (a) reqwest with `http1_title_case_headers()`, explicit `HeaderMap` built in
   Go order (`User-Agent`, `Content-Length`, `Content-Type`, `Cookie`, `If-None-Match`, `X-Response-Format`,
   `Accept-Encoding: gzip`), `.no_proxy()` + own env-proxy logic, `gzip(true)`, `cookie_store(true)`, redirect limit 10,
   then **verify against the raw capture server** (`research-resty/http.go rawServer`); (b) for exactness, a tiny
   hand-written HTTP/1.1 request writer over hyper's `client::conn` (full control of bytes), h2 via ALPN only for https.
   Panels compare only headers they care about, so (a) is probably enough if the mockpanel compare passes.
2. **Query**: build the string yourself: `node_id=..&node_type=v2node&token=..` sorted, Go `QueryEscape`
   (`url`/`form_urlencoded` differs: keeps `*`, escapes `~`).
3. **Retry loop** (own code): `attempts = if n == 0 {1} else if n < 0 {0} else {n+1}`; per-attempt
   `tokio::time::timeout(Timeout, send+read_body)` (reqwest `.timeout()` also covers body - ok for non-streaming; for the
   user list apply the remaining budget to streaming reads); retry only on transport/timeout/body-read/gzip errors, never on
   status; check caller cancellation before deciding; wait `100ms` for attempt 0, otherwise jitter formula above.
   Log `WARN RESTY <err>, Attempt N` after each failed attempt and `ERROR RESTY <err>` at the end only when n != 0; local
   time `%Y/%m/%d %H:%M:%S%.6f`; then the OnError logrus `level=error msg=<err>` for every failed request (also n == 0).
   n < 0: send nothing, return "nil response".
4. **Error texts**: synthesize Go's `<Op> "<full url>": <cause>` (`Get`/`Post`), causes: `context deadline exceeded
   (Client.Timeout exceeded while awaiting headers)`, `... (Client.Timeout or context cancellation while reading body)`,
   `context deadline exceeded`, `dial tcp <ip:port>: connect: connection refused` (Linux) / `connectex: ...` (Windows).
   Keep an `is_deadline()` flag equivalent to `errors.Is(err, DeadlineExceeded)` for the silent paths.
5. **Node JSON**: do not use derive(Deserialize) directly. Parse to a `serde_json::Value`-like tree with a custom parser
   that keeps duplicate keys (last wins), raw slices (for `network_settings` RawMessage), literal number text, and does
   lossy UTF-8; then a hand-written Go-v1-compatible binder: case-insensitive field match (exact match first, else
   last case-folded match), null -> keep zero, type-error collection (first wins) with path `CommonNode.a.b.0.c`, the
   "Go struct field " omission rule, `,string` xver rule, and v1 syntax error texts (`unexpected end of JSON input`,
   `invalid character 'x' after top-level value`, `... looking for beginning of value`). Intervals: keep the raw value
   kind and reproduce `intervalToTime` incl. Atoi saturation, trunc-toward-zero, and the panics (decide: abort like Go,
   or emulate the crash message).
6. **Users JSON**: a streaming tokenizer that rejects duplicate keys per object, validates UTF-8/surrogates, finds first
   string token `users`, then decodes elements with case-sensitive exact names; error texts per Â§5 (normalise
   `cannot|unable to` in tests). **msgpack**: `rmp`-level manual decoding reproducing int widening/wrap, str|bin for
   uuid, nil->zero, array-form struct, skip unknown, trailing bytes ignored, msgpack error texts.
7. **Bodies**: serialize maps yourself: keys sorted by decimal string, `\u003c\u003e\u0026` (and `\u2028/\u2029`)
   escaping, no whitespace/newline.

### Trap list (naive reqwest/serde would differ)
1. Status 4xx/5xx are not errors and are decoded/hashed; push/alive status never checked.
2. One 500 on config wipes the ETag and sets the body hash -> recovery = full reload. Same failure twice = "no change".
3. ETag overwritten with "" when the header is missing; empty `If-None-Match: ` header still sent.
4. Retry count semantics (0 => 1 attempt & no RESTY lines; <0 => no request; n => n+1), only on transport errors, 100 ms then jitter.
5. Timeout is per attempt and counts as `DeadlineExceeded` -> silent in monitor/alive.
6. Cookie jar on; Go env-only proxy (reqwest also reads Windows/macOS system proxy).
7. Query keys sorted; `~`/`*` escaping differs from `form_urlencoded`; full URL with token appears in logs.
8. JSON body map keys sorted as strings (`"10"` < `"2"`) and HTML-escaped; serde_json/BTreeMap<i64> gives numeric order.
9. v1 decode: case-insensitive keys, last duplicate wins, U+FFFD for bad UTF-8, `network_settings: null` is `Some("null")`.
10. `base_config` missing/null/{} or bool/object interval => Go panics; `"60 "`-style strings => 0 s; `60.9` => 60 s.
11. Users JSON: "users" found anywhere (even as a value), trailing junk ignored, duplicate keys rejected, case-sensitive
    names, error verb randomly `cannot`/`unable to`.
12. msgpack Content-Type check is case-sensitive substring; uuid may be bin; uint64 wraps.
13. Alive `{}`/`null` -> nil (old list kept) vs error -> empty map (list reset); error printed to stdout without newline.
14. Go type names in error texts are `panel.CommonNode`, `[]panel.Route`, `panel.UserInfo`, `panel.AliveMap`.

