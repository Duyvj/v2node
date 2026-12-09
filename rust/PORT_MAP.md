# Port map: v2node

0 of 17 units have a Rust port.

## Ports

None yet: `rust-anything bridge` starts one.

## Not ported yet

In the order `analyze` suggests.

| Unit | Status | Lines | Exports | Readiness |
| --- | --- | ---: | ---: | ---: |
| `common/exec/` | ready | 22 | 2 | 100 |
| `common/crypt/` | ready | 38 | 3 | 94 |
| `conf/` | caution | 107 | 1 | 67 |
| `common/file/` | ready | 6 | 1 | 100 |
| `common/format/` | ready | 7 | 1 | 100 |
| `main.go` | ready | 7 | 0 | 100 |
| `common/task/` | ready | 87 | 0 | 71 |
| `common/systime/` | caution | 42 | 3 | 83 |
| `cmd/` | caution | 214 | 1 | 58 |
| `api/v2board/` | caution | 425 | 1 | 38 |
| `common/counter/` | caution | 80 | 1 | 58 |
| `limiter/` | caution | 240 | 4 | 47 |
| `common/rate/` | caution | 67 | 3 | 60 |
| `node/` | caution | 761 | 5 | 0 |
| `core/` | caution | 1200 | 2 | 0 |
| `core/app/dispatcher/` | caution | 959 | 2 | 0 |
| `core/distro/all/` | caution | 43 | 0 | 0 |

Regenerate with `rust-anything map --write`. Commit this file: when the original changes upstream, the next map marks every port whose recording it outdated.
