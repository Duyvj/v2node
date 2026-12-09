# Rust migration plan: v2node (Go)

1 package, 44 source files (4305 lines), 0 test files, 0 UI files, grouped into 17 units.

| Ready | Caution | Blocked | Keep in source language |
| ---: | ---: | ---: | ---: |
| 6 | 11 | 0 | 0 |

## Start here

Best first ports: safe to port (readiness) and worth porting (loops and string work, tests, size).

| # | Unit | Lines | Priority | Readiness | Tests | Bridge | Main risks |
| ---: | --- | ---: | ---: | ---: | ---: | --- | --- |
| 1 | `common/exec/` | 22 | 52 | 99 | 0 | cgo | - |
| 2 | `common/crypt/` | 38 | 50 | 90 | 0 | cgo | String offsets and slicing (1); Null references (5) |

### `common/exec/`

22 lines in 1 file, wave 0, priority 52, readiness 99, bridge **cgo**.

- Leaf: imports no other unit.
- No tests found: write characterization tests against the original code first.

### `common/crypt/`

38 lines in 2 files, wave 0, priority 50, readiness 90, bridge **cgo**.

- Leaf: imports no other unit.
- No tests found: write characterization tests against the original code first.
- String offsets and slicing x1: `common/crypt/x25519.go:12`
- Null references x5: `common/crypt/aes.go:10`, `common/crypt/aes.go:15`, `common/crypt/aes.go:20`

## Order by package

Packages come after the workspace packages they use. Inside a package, port by wave: a unit's imports are in earlier waves.

### 1. github.com/wyx2685/v2node (`.`, portable, 0 test files)

| Wave | Unit | Status | Lines | Readiness | Bridge | Main risks |
| ---: | --- | --- | ---: | ---: | --- | --- |
| 0 | `common/exec/` | ready | 22 | 99 | cgo | - |
| 0 | `common/format/` | ready | 7 | 97 | cgo | - |
| 0 | `common/file/` | ready | 6 | 96 | cgo | Null references (1) |
| 0 | `common/crypt/` | ready | 38 | 90 | cgo | String offsets and slicing (1); Null references (5) |
| 0 | `common/systime/` | caution | 42 | 79 | cgo | Pointers and manual memory (3); Null references (2) |
| 0 | `common/task/` | ready | 87 | 67 | cgo | Pointers and manual memory (4); Concurrency (12) |
| 0 | `conf/` | caution | 107 | 57 | cgo | Pointers and manual memory (7); Null references (10) |
| 0 | `common/rate/` | caution | 67 | 56 | cgo | Pointers and manual memory (17); Integer width and overflow (3) |
| 0 | `common/counter/` | caution | 80 | 54 | cgo | Pointers and manual memory (22); Dynamic typing (7) |
| 0 | `core/distro/all/` | caution | 43 | 0 | cgo | - |
| 1 | `api/v2board/` | caution | 425 | 28 | cgo | Pointers and manual memory (28); String offsets and slicing (1) |
| 2 | `limiter/` | caution | 240 | 43 | cgo | Pointers and manual memory (25); Dynamic typing (14) |
| 3 | `core/app/dispatcher/` | caution | 959 | 0 | cgo | Pointers and manual memory (102); Hash iteration order (1) |
| 4 | `core/` | caution | 1200 | 0 | cgo | Pointers and manual memory (206); String offsets and slicing (1) |
| 5 | `node/` | caution | 761 | 0 | cgo | Pointers and manual memory (71); Hash iteration order (1) |
| 6 | `cmd/` | caution | 214 | 54 | cgo | Pointers and manual memory (15); Null references (19) |
| 7 | `main.go` | ready | 7 | 100 | cgo | - |

## Go modules dependencies

| Package | Units | Rust | Fit | Note |
| --- | ---: | --- | --- | --- |
| `github.com/xtls/xray-core/app/dispatcher` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/app/dns` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/app/router` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/app/stats` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/common` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/common/buf` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/common/net` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/common/protocol` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/core` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/features/outbound` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/features/routing` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/features/stats` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/anytls` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/shadowsocks` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/shadowsocks_2022` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/trojan` | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/tuic` | 2 | ? | unknown |  |
| `github.com/fsnotify/fsnotify` | 1 | ? | unknown |  |
| `github.com/go-acme/lego/v4/certcrypto` | 1 | ? | unknown |  |
| `github.com/go-acme/lego/v4/certificate` | 1 | ? | unknown |  |
| `github.com/go-acme/lego/v4/challenge/http01` | 1 | ? | unknown |  |
| `github.com/go-acme/lego/v4/lego` | 1 | ? | unknown |  |
| `github.com/go-acme/lego/v4/providers/dns` | 1 | ? | unknown |  |
| `github.com/go-acme/lego/v4/registration` | 1 | ? | unknown |  |
| `github.com/go-resty/resty/v2` | 1 | ? | unknown |  |
| `github.com/juju/ratelimit` | 1 | ? | unknown |  |
| `github.com/vmihailenco/msgpack/v5` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/dns/fakedns` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/log` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/metrics` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/policy` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/proxyman` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/proxyman/inbound` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/proxyman/outbound` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/reverse` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/errors` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/log` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/protocol/bittorrent` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/protocol/http` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/protocol/quic` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/protocol/tls` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/serial` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/session` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/features/dns` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/features/inbound` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/features/policy` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/features/routing/session` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/infra/conf` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/blackhole` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/dns` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/dokodemo` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/freedom` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/http` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/hysteria` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/hysteria/account` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/loopback` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/socks` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/vless` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/vless/inbound` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/vless/outbound` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/vmess/inbound` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/vmess/outbound` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/grpc` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/headers/http` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/headers/noop` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/kcp` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/reality` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/splithttp` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/tagged/taggedimpl` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/tcp` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/tls` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/tuic` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/udp` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/websocket` | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/pipe` | 1 | ? | unknown |  |
| `golang.org/x/sys/unix` | 1 | ? | unknown |  |
| `golang.org/x/sys/windows` | 1 | ? | unknown |  |
| `github.com/spf13/viper` | 1 | config, figment | partial |  |
| `github.com/sirupsen/logrus` | 5 | tracing | good |  |
| `github.com/spf13/cobra` | 1 | clap | good |  |
| `google.golang.org/protobuf/proto` | 1 | prost | good |  |
| `google.golang.org/protobuf/reflect/protoreflect` | 1 | prost | good |  |
| `google.golang.org/protobuf/runtime/protoimpl` | 1 | prost | good |  |

## Risk guide

- **String offsets and slicing** (High): Rust slices strings at UTF-8 byte offsets that fall on character boundaries. Convert offsets from the source's indexing units as needed and test with non-ASCII text.
- **Dynamic typing** (Medium): Values whose shape is checked at runtime need an explicit Rust enum or `serde_json::Value`.
- **Exceptions** (Low): Represent source exceptions with `Result`. Preserve the original exception type and message when errors cross the bridge.
- **Reflection and prototypes** (Medium): Proxy, Reflect, Symbol and prototype tricks need a redesign, not a translation.
- **Callback-shaped APIs** (Medium): Function-typed parameters and methods cross the bridge on every call. Keep boundaries coarse: pass data in, get data out.
- **JSON round-trips** (Low): JSON.stringify key order and number formatting must match `serde_json` output if the result is user-visible.
- **Integer width and overflow** (Medium): Python ints never overflow; C, Go and Java ints wrap or are undefined on overflow. Pick i64, i128 or a bignum crate deliberately, and use wrapping_* where the source wraps.
- **Division and modulo** (Medium): Go integer `/` and `%` truncate toward zero and the remainder takes the sign of the dividend, like Rust: do not add a floor correction or switch to `div_euclid`, each changes some results when an operand is negative. An integer zero divisor panics in Go: return `Err`, since `wrapping_div` panics on it too. The most negative value divided by -1 wraps to itself and its remainder is 0, where Rust panics: use `wrapping_div` and `wrapping_rem` at the source's width (`i8` for `int8`, `i32` for `int32`, and `i64` for `int`, or `i32` on a 32-bit target). Float division by zero gives an infinity or NaN, as in Rust.
- **Hash iteration order** (High): Set and map iteration order comes from the source language's hash function. A port cannot reproduce it: sort before output, or make the order part of the contract.
- **Pointers and manual memory** (High): Pointer arithmetic and manual memory become slices, indices and owned types. Code that exposes pointers across the boundary needs `unsafe`, isolated and explained.
- **Concurrency** (Medium): Threads, goroutines and locks need a design in Rust (channels, Send/Sync), not a line-by-line translation; keep concurrency in the caller where possible.
- **Null references** (Medium): Any reference may be null in the source: decide per parameter whether it is `Option` and what null means, instead of mapping every value to `Option`.
- **Clock and random numbers** (Low): Results that depend on the time or on random numbers differ on every run, so a recording cannot pin them down, and `record` cannot fix the clock or the seed of a Go original. `bridge` keeps a function that takes nothing and reads the clock or randomness in Go, since its one recorded case is one moment. For the others, pass the time and the seed in as parameters, so the same arguments give the same result in the original and in the port.

## Whole app

Shape: **cli**.

| Entry point | Kind | Found from |
| --- | --- | --- |
| `main.go` | cli | `func main()` at main.go:7 |

### Every dependency

| Dependency | Declared | Used by | Rust | Fit | Note |
| --- | --- | --- | --- | --- | --- |
| `github.com/xtls/xray-core/app/dispatcher` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/app/dns` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/app/router` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/app/stats` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/common` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/common/buf` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/common/net` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/common/protocol` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/core` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/features/outbound` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/features/routing` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/features/stats` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/anytls` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/shadowsocks` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/shadowsocks_2022` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/trojan` | no | 2 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/tuic` | no | 2 | ? | unknown |  |
| `github.com/fsnotify/fsnotify` | yes | 1 | ? | unknown |  |
| `github.com/go-acme/lego/v4/certcrypto` | no | 1 | ? | unknown |  |
| `github.com/go-acme/lego/v4/certificate` | no | 1 | ? | unknown |  |
| `github.com/go-acme/lego/v4/challenge/http01` | no | 1 | ? | unknown |  |
| `github.com/go-acme/lego/v4/lego` | no | 1 | ? | unknown |  |
| `github.com/go-acme/lego/v4/providers/dns` | no | 1 | ? | unknown |  |
| `github.com/go-acme/lego/v4/registration` | no | 1 | ? | unknown |  |
| `github.com/go-resty/resty/v2` | yes | 1 | ? | unknown |  |
| `github.com/juju/ratelimit` | yes | 1 | ? | unknown |  |
| `github.com/vmihailenco/msgpack/v5` | yes | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/dns/fakedns` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/log` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/metrics` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/policy` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/proxyman` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/proxyman/inbound` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/proxyman/outbound` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/app/reverse` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/errors` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/log` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/protocol/bittorrent` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/protocol/http` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/protocol/quic` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/protocol/tls` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/serial` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/common/session` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/features/dns` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/features/inbound` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/features/policy` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/features/routing/session` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/infra/conf` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/blackhole` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/dns` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/dokodemo` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/freedom` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/http` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/hysteria` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/hysteria/account` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/loopback` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/socks` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/vless` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/vless/inbound` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/vless/outbound` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/vmess/inbound` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/proxy/vmess/outbound` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/grpc` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/headers/http` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/headers/noop` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/kcp` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/reality` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/splithttp` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/tagged/taggedimpl` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/tcp` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/tls` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/tuic` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/udp` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/internet/websocket` | no | 1 | ? | unknown |  |
| `github.com/xtls/xray-core/transport/pipe` | no | 1 | ? | unknown |  |
| `golang.org/x/sys/unix` | no | 1 | ? | unknown |  |
| `golang.org/x/sys/windows` | no | 1 | ? | unknown |  |
| `github.com/go-acme/lego/v4` | yes | 0 | ? | unknown |  |
| `github.com/xtls/xray-core` | yes | 0 | ? | unknown |  |
| `golang.org/x/sys` | yes | 0 | ? | unknown |  |
| `github.com/spf13/viper` | yes | 1 | config, figment | partial |  |
| `github.com/sirupsen/logrus` | yes | 5 | tracing | good |  |
| `google.golang.org/protobuf` (also `google.golang.org/protobuf/proto`, `google.golang.org/protobuf/reflect/protoreflect`, `google.golang.org/protobuf/runtime/protoimpl`) | yes | 2 | prost | good |  |
| `github.com/spf13/cobra` | yes | 1 | clap | good |  |

### Pieces, in port order

- wave 0: `common/counter/` (80 lines)
- wave 0: `common/crypt/` (38 lines)
- wave 0: `common/exec/` (22 lines)
- wave 0: `common/file/` (6 lines)
- wave 0: `common/format/` (7 lines)
- wave 0: `common/rate/` (67 lines)
- wave 0: `common/systime/` (42 lines)
- wave 0: `common/task/` (87 lines)
- wave 0: `conf/` (107 lines)
- wave 0: `core/distro/all/` (43 lines)
- wave 1: `api/v2board/` (425 lines)
- wave 2: `limiter/` (240 lines)
- wave 3: `core/app/dispatcher/` (959 lines)
- wave 4: `core/` (1200 lines)
- wave 5: `node/` (761 lines)
- wave 6: `cmd/` (214 lines)
- wave 7: `main.go` (7 lines)

### Decisions for the user

**D1** (shape): The app is a cli, entered through main.go. Port every entry point, in that shape?

> Yes: a clap front door (`app front-door`) takes every command over first

**D2** (dependency github.com/xtls/xray-core/app/dispatcher): Which crate replaces github.com/xtls/xray-core/app/dispatcher (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-app-dispatcher.md before porting what uses it

**D3** (dependency github.com/xtls/xray-core/app/dns): Which crate replaces github.com/xtls/xray-core/app/dns (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-app-dns.md before porting what uses it

**D4** (dependency github.com/xtls/xray-core/app/router): Which crate replaces github.com/xtls/xray-core/app/router (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-app-router.md before porting what uses it

**D5** (dependency github.com/xtls/xray-core/app/stats): Which crate replaces github.com/xtls/xray-core/app/stats (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-app-stats.md before porting what uses it

**D6** (dependency github.com/xtls/xray-core/common): Which crate replaces github.com/xtls/xray-core/common (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-common.md before porting what uses it

**D7** (dependency github.com/xtls/xray-core/common/buf): Which crate replaces github.com/xtls/xray-core/common/buf (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-common-buf.md before porting what uses it

**D8** (dependency github.com/xtls/xray-core/common/net): Which crate replaces github.com/xtls/xray-core/common/net (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-common-net.md before porting what uses it

**D9** (dependency github.com/xtls/xray-core/common/protocol): Which crate replaces github.com/xtls/xray-core/common/protocol (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-common-protocol.md before porting what uses it

**D10** (dependency github.com/xtls/xray-core/core): Which crate replaces github.com/xtls/xray-core/core (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-core.md before porting what uses it

**D11** (dependency github.com/xtls/xray-core/features/outbound): Which crate replaces github.com/xtls/xray-core/features/outbound (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-features-outbound.md before porting what uses it

**D12** (dependency github.com/xtls/xray-core/features/routing): Which crate replaces github.com/xtls/xray-core/features/routing (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-features-routing.md before porting what uses it

**D13** (dependency github.com/xtls/xray-core/features/stats): Which crate replaces github.com/xtls/xray-core/features/stats (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-features-stats.md before porting what uses it

**D14** (dependency github.com/xtls/xray-core/proxy/anytls): Which crate replaces github.com/xtls/xray-core/proxy/anytls (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-anytls.md before porting what uses it

**D15** (dependency github.com/xtls/xray-core/proxy/shadowsocks): Which crate replaces github.com/xtls/xray-core/proxy/shadowsocks (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-shadowsocks.md before porting what uses it

**D16** (dependency github.com/xtls/xray-core/proxy/shadowsocks_2022): Which crate replaces github.com/xtls/xray-core/proxy/shadowsocks_2022 (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-shadowsocks_2022.md before porting what uses it

**D17** (dependency github.com/xtls/xray-core/proxy/trojan): Which crate replaces github.com/xtls/xray-core/proxy/trojan (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-trojan.md before porting what uses it

**D18** (dependency github.com/xtls/xray-core/proxy/tuic): Which crate replaces github.com/xtls/xray-core/proxy/tuic (used by 2 units)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-tuic.md before porting what uses it

**D19** (dependency github.com/fsnotify/fsnotify): Which crate replaces github.com/fsnotify/fsnotify (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-fsnotify-fsnotify.md before porting what uses it

**D20** (dependency github.com/go-acme/lego/v4/certcrypto): Which crate replaces github.com/go-acme/lego/v4/certcrypto (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-go-acme-lego-v4-certcrypto.md before porting what uses it

**D21** (dependency github.com/go-acme/lego/v4/certificate): Which crate replaces github.com/go-acme/lego/v4/certificate (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-go-acme-lego-v4-certificate.md before porting what uses it

**D22** (dependency github.com/go-acme/lego/v4/challenge/http01): Which crate replaces github.com/go-acme/lego/v4/challenge/http01 (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-go-acme-lego-v4-challenge-http01.md before porting what uses it

**D23** (dependency github.com/go-acme/lego/v4/lego): Which crate replaces github.com/go-acme/lego/v4/lego (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-go-acme-lego-v4-lego.md before porting what uses it

**D24** (dependency github.com/go-acme/lego/v4/providers/dns): Which crate replaces github.com/go-acme/lego/v4/providers/dns (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-go-acme-lego-v4-providers-dns.md before porting what uses it

**D25** (dependency github.com/go-acme/lego/v4/registration): Which crate replaces github.com/go-acme/lego/v4/registration (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-go-acme-lego-v4-registration.md before porting what uses it

**D26** (dependency github.com/go-resty/resty/v2): Which crate replaces github.com/go-resty/resty/v2 (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-go-resty-resty-v2.md before porting what uses it

**D27** (dependency github.com/juju/ratelimit): Which crate replaces github.com/juju/ratelimit (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-juju-ratelimit.md before porting what uses it

**D28** (dependency github.com/vmihailenco/msgpack/v5): Which crate replaces github.com/vmihailenco/msgpack/v5 (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-vmihailenco-msgpack-v5.md before porting what uses it

**D29** (dependency github.com/xtls/xray-core/app/dns/fakedns): Which crate replaces github.com/xtls/xray-core/app/dns/fakedns (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-app-dns-fakedns.md before porting what uses it

**D30** (dependency github.com/xtls/xray-core/app/log): Which crate replaces github.com/xtls/xray-core/app/log (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-app-log.md before porting what uses it

**D31** (dependency github.com/xtls/xray-core/app/metrics): Which crate replaces github.com/xtls/xray-core/app/metrics (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-app-metrics.md before porting what uses it

**D32** (dependency github.com/xtls/xray-core/app/policy): Which crate replaces github.com/xtls/xray-core/app/policy (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-app-policy.md before porting what uses it

**D33** (dependency github.com/xtls/xray-core/app/proxyman): Which crate replaces github.com/xtls/xray-core/app/proxyman (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-app-proxyman.md before porting what uses it

**D34** (dependency github.com/xtls/xray-core/app/proxyman/inbound): Which crate replaces github.com/xtls/xray-core/app/proxyman/inbound (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-app-proxyman-inbound.md before porting what uses it

**D35** (dependency github.com/xtls/xray-core/app/proxyman/outbound): Which crate replaces github.com/xtls/xray-core/app/proxyman/outbound (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-app-proxyman-outbound.md before porting what uses it

**D36** (dependency github.com/xtls/xray-core/app/reverse): Which crate replaces github.com/xtls/xray-core/app/reverse (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-app-reverse.md before porting what uses it

**D37** (dependency github.com/xtls/xray-core/common/errors): Which crate replaces github.com/xtls/xray-core/common/errors (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-common-errors.md before porting what uses it

**D38** (dependency github.com/xtls/xray-core/common/log): Which crate replaces github.com/xtls/xray-core/common/log (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-common-log.md before porting what uses it

**D39** (dependency github.com/xtls/xray-core/common/protocol/bittorrent): Which crate replaces github.com/xtls/xray-core/common/protocol/bittorrent (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-common-protocol-bittorrent.md before porting what uses it

**D40** (dependency github.com/xtls/xray-core/common/protocol/http): Which crate replaces github.com/xtls/xray-core/common/protocol/http (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-common-protocol-http.md before porting what uses it

**D41** (dependency github.com/xtls/xray-core/common/protocol/quic): Which crate replaces github.com/xtls/xray-core/common/protocol/quic (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-common-protocol-quic.md before porting what uses it

**D42** (dependency github.com/xtls/xray-core/common/protocol/tls): Which crate replaces github.com/xtls/xray-core/common/protocol/tls (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-common-protocol-tls.md before porting what uses it

**D43** (dependency github.com/xtls/xray-core/common/serial): Which crate replaces github.com/xtls/xray-core/common/serial (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-common-serial.md before porting what uses it

**D44** (dependency github.com/xtls/xray-core/common/session): Which crate replaces github.com/xtls/xray-core/common/session (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-common-session.md before porting what uses it

**D45** (dependency github.com/xtls/xray-core/features/dns): Which crate replaces github.com/xtls/xray-core/features/dns (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-features-dns.md before porting what uses it

**D46** (dependency github.com/xtls/xray-core/features/inbound): Which crate replaces github.com/xtls/xray-core/features/inbound (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-features-inbound.md before porting what uses it

**D47** (dependency github.com/xtls/xray-core/features/policy): Which crate replaces github.com/xtls/xray-core/features/policy (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-features-policy.md before porting what uses it

**D48** (dependency github.com/xtls/xray-core/features/routing/session): Which crate replaces github.com/xtls/xray-core/features/routing/session (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-features-routing-session.md before porting what uses it

**D49** (dependency github.com/xtls/xray-core/infra/conf): Which crate replaces github.com/xtls/xray-core/infra/conf (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-infra-conf.md before porting what uses it

**D50** (dependency github.com/xtls/xray-core/proxy): Which crate replaces github.com/xtls/xray-core/proxy (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy.md before porting what uses it

**D51** (dependency github.com/xtls/xray-core/proxy/blackhole): Which crate replaces github.com/xtls/xray-core/proxy/blackhole (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-blackhole.md before porting what uses it

**D52** (dependency github.com/xtls/xray-core/proxy/dns): Which crate replaces github.com/xtls/xray-core/proxy/dns (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-dns.md before porting what uses it

**D53** (dependency github.com/xtls/xray-core/proxy/dokodemo): Which crate replaces github.com/xtls/xray-core/proxy/dokodemo (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-dokodemo.md before porting what uses it

**D54** (dependency github.com/xtls/xray-core/proxy/freedom): Which crate replaces github.com/xtls/xray-core/proxy/freedom (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-freedom.md before porting what uses it

**D55** (dependency github.com/xtls/xray-core/proxy/http): Which crate replaces github.com/xtls/xray-core/proxy/http (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-http.md before porting what uses it

**D56** (dependency github.com/xtls/xray-core/proxy/hysteria): Which crate replaces github.com/xtls/xray-core/proxy/hysteria (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-hysteria.md before porting what uses it

**D57** (dependency github.com/xtls/xray-core/proxy/hysteria/account): Which crate replaces github.com/xtls/xray-core/proxy/hysteria/account (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-hysteria-account.md before porting what uses it

**D58** (dependency github.com/xtls/xray-core/proxy/loopback): Which crate replaces github.com/xtls/xray-core/proxy/loopback (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-loopback.md before porting what uses it

**D59** (dependency github.com/xtls/xray-core/proxy/socks): Which crate replaces github.com/xtls/xray-core/proxy/socks (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-socks.md before porting what uses it

**D60** (dependency github.com/xtls/xray-core/proxy/vless): Which crate replaces github.com/xtls/xray-core/proxy/vless (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-vless.md before porting what uses it

**D61** (dependency github.com/xtls/xray-core/proxy/vless/inbound): Which crate replaces github.com/xtls/xray-core/proxy/vless/inbound (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-vless-inbound.md before porting what uses it

**D62** (dependency github.com/xtls/xray-core/proxy/vless/outbound): Which crate replaces github.com/xtls/xray-core/proxy/vless/outbound (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-vless-outbound.md before porting what uses it

**D63** (dependency github.com/xtls/xray-core/proxy/vmess/inbound): Which crate replaces github.com/xtls/xray-core/proxy/vmess/inbound (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-vmess-inbound.md before porting what uses it

**D64** (dependency github.com/xtls/xray-core/proxy/vmess/outbound): Which crate replaces github.com/xtls/xray-core/proxy/vmess/outbound (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-proxy-vmess-outbound.md before porting what uses it

**D65** (dependency github.com/xtls/xray-core/transport): Which crate replaces github.com/xtls/xray-core/transport (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-transport.md before porting what uses it

**D66** (dependency github.com/xtls/xray-core/transport/internet/grpc): Which crate replaces github.com/xtls/xray-core/transport/internet/grpc (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-transport-internet-grpc.md before porting what uses it

**D67** (dependency github.com/xtls/xray-core/transport/internet/headers/http): Which crate replaces github.com/xtls/xray-core/transport/internet/headers/http (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-transport-internet-headers-http.md before porting what uses it

**D68** (dependency github.com/xtls/xray-core/transport/internet/headers/noop): Which crate replaces github.com/xtls/xray-core/transport/internet/headers/noop (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-transport-internet-headers-noop.md before porting what uses it

**D69** (dependency github.com/xtls/xray-core/transport/internet/kcp): Which crate replaces github.com/xtls/xray-core/transport/internet/kcp (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-transport-internet-kcp.md before porting what uses it

**D70** (dependency github.com/xtls/xray-core/transport/internet/reality): Which crate replaces github.com/xtls/xray-core/transport/internet/reality (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-transport-internet-reality.md before porting what uses it

**D71** (dependency github.com/xtls/xray-core/transport/internet/splithttp): Which crate replaces github.com/xtls/xray-core/transport/internet/splithttp (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-transport-internet-splithttp.md before porting what uses it

**D72** (dependency github.com/xtls/xray-core/transport/internet/tagged/taggedimpl): Which crate replaces github.com/xtls/xray-core/transport/internet/tagged/taggedimpl (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-transport-internet-tagged-taggedimpl.md before porting what uses it

**D73** (dependency github.com/xtls/xray-core/transport/internet/tcp): Which crate replaces github.com/xtls/xray-core/transport/internet/tcp (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-transport-internet-tcp.md before porting what uses it

**D74** (dependency github.com/xtls/xray-core/transport/internet/tls): Which crate replaces github.com/xtls/xray-core/transport/internet/tls (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-transport-internet-tls.md before porting what uses it

**D75** (dependency github.com/xtls/xray-core/transport/internet/tuic): Which crate replaces github.com/xtls/xray-core/transport/internet/tuic (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-transport-internet-tuic.md before porting what uses it

**D76** (dependency github.com/xtls/xray-core/transport/internet/udp): Which crate replaces github.com/xtls/xray-core/transport/internet/udp (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-transport-internet-udp.md before porting what uses it

**D77** (dependency github.com/xtls/xray-core/transport/internet/websocket): Which crate replaces github.com/xtls/xray-core/transport/internet/websocket (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-transport-internet-websocket.md before porting what uses it

**D78** (dependency github.com/xtls/xray-core/transport/pipe): Which crate replaces github.com/xtls/xray-core/transport/pipe (used by 1 unit)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core-transport-pipe.md before porting what uses it

**D79** (dependency golang.org/x/sys/unix): Which crate replaces golang.org/x/sys/unix (used by 1 unit)?

> Research it against primary sources into rust/research/golang.org-x-sys-unix.md before porting what uses it

**D80** (dependency golang.org/x/sys/windows): Which crate replaces golang.org/x/sys/windows (used by 1 unit)?

> Research it against primary sources into rust/research/golang.org-x-sys-windows.md before porting what uses it

**D81** (dependency github.com/go-acme/lego/v4): Which crate replaces github.com/go-acme/lego/v4 (declared, no unit imports it)?

> Research it against primary sources into rust/research/github.com-go-acme-lego-v4.md before porting what uses it

**D82** (dependency github.com/xtls/xray-core): Which crate replaces github.com/xtls/xray-core (declared, no unit imports it)?

> Research it against primary sources into rust/research/github.com-xtls-xray-core.md before porting what uses it

**D83** (dependency golang.org/x/sys): Which crate replaces golang.org/x/sys (declared, no unit imports it)?

> Research it against primary sources into rust/research/golang.org-x-sys.md before porting what uses it

**D84** (dependency github.com/spf13/viper): github.com/spf13/viper maps to config, figment only in part (used by 1 unit). Use it?

> Use config, figment, and record cases for the behavior it does not cover

