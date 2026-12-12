# App replay

Build: `v2node v1.2.1 (Linux x86_64)`

Passed: 413/446

Fallback rate: 0.0% (0/446 cases answered by the original)

See [ADR-032](../DECISIONS.md#adr-032-accepted-replay-differences-for-v121-user-approved-2026-12-12) for accepted differences.

## Distinct differences

| Cases | Id | Where | Kind |
| ---: | --- | --- | --- |
| 33 | `4892d381` | `stdout` | text |
| 6 | `faf9a293` | `status` | 0→timeout |
| 5 | `a5209fc3` | `stderr` | text |
| 1 | `6d0cd4fa` | `file v2node.log` | text |

## Failing cases

### cli-flag-before-sub

Arguments: `-c nope.json server`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### cli-version-extra

Arguments: `version extra -- x`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### cli-version-help-false

Arguments: `version --help=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### example-001-version

Arguments: `version`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### server-bad-type

Arguments: `server -c c.json -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### server-empty-json

Arguments: `server -c empty.json -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### server-log-to-file

Arguments: `server -c c.json -w=false`

at status (0→timeout)

status:

```diff
expected exit code 0, got timed out
```

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

at file v2node.log, line 2, column 17, char 164: expected "level=error msg=⟨G⟩et node info fai…", got "level=error msg=⟨S⟩tart node contro…"

file v2node.log:

```diff
  level=error msg=Get "http://127.0.0.1:9/api/v2/server/config?node_id=3&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused
- level=error msg=Get node info failed err=Get "http://127.0.0.1:9/api/v2/server/config?node_id=3&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused
+ level=error msg=Start node controller failed err=get node info error: Get "http://127.0.0.1:9/api/v2/server/config?node_id=3&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused host=http://127.0.0.1:9 node_id=3
+ level=info msg=Got nodes info from server
+ level=info msg=Nodes started
+ level=error msg=Start node controller failed err=no node information host=http://127.0.0.1:9 node_id=3
```

### server-lowercase-keys

Arguments: `server -c c.json -w=false`

at status (0→timeout)

status:

```diff
expected exit code 0, got timed out
```

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

at stderr, line 2, column 17, char 164: expected "level=error msg=⟨G⟩et node info fai…", got "level=error msg=⟨S⟩tart node contro…"

stderr:

```diff
  level=error msg=Get "http://127.0.0.1:9/api/v2/server/config?node_id=7&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused
- level=error msg=Get node info failed err=Get "http://127.0.0.1:9/api/v2/server/config?node_id=7&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused
+ level=error msg=Start node controller failed err=get node info error: Get "http://127.0.0.1:9/api/v2/server/config?node_id=7&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused host=http://127.0.0.1:9 node_id=7
+ level=error msg=Start node controller failed err=no node information host=http://127.0.0.1:9 node_id=7
```

### server-malformed-json

Arguments: `server -c bad.json -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### server-missing-config

Arguments: `server -c nope.json -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### server-no-ext

Arguments: `server -c config -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### server-panel-unreachable

Arguments: `server -c c.json -w=false`

at status (0→timeout)

status:

```diff
expected exit code 0, got timed out
```

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

at stderr, line 2, column 17, char 164: expected "level=error msg=⟨G⟩et node info fai…", got "level=error msg=⟨S⟩tart node contro…"

stderr:

```diff
  level=error msg=Get "http://127.0.0.1:9/api/v2/server/config?node_id=7&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused
- level=error msg=Get node info failed err=Get "http://127.0.0.1:9/api/v2/server/config?node_id=7&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused
+ level=error msg=Start node controller failed err=get node info error: Get "http://127.0.0.1:9/api/v2/server/config?node_id=7&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused host=http://127.0.0.1:9 node_id=7
+ level=info msg=Got nodes info from server
+ level=info msg=Nodes started
+ level=error msg=Start node controller failed err=no node information host=http://127.0.0.1:9 node_id=7
```

### server-string-number

Arguments: `server -c c.json -w=false`

at status (0→timeout)

status:

```diff
expected exit code 0, got timed out
```

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

at stderr, line 2, column 17, char 165: expected "level=error msg=⟨G⟩et node info fai…", got "level=error msg=⟨S⟩tart node contro…"

stderr:

```diff
  level=error msg=Get "http://127.0.0.1:9/api/v2/server/config?node_id=12&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused
- level=error msg=Get node info failed err=Get "http://127.0.0.1:9/api/v2/server/config?node_id=12&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused
+ level=error msg=Start node controller failed err=get node info error: Get "http://127.0.0.1:9/api/v2/server/config?node_id=12&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused host=http://127.0.0.1:9 node_id=12
+ level=info msg=Got nodes info from server
+ level=info msg=Nodes started
+ level=error msg=Start node controller failed err=no node information host=http://127.0.0.1:9 node_id=12
```

### server-toml

Arguments: `server -c c.toml -w=false`

at status (0→timeout)

status:

```diff
expected exit code 0, got timed out
```

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

at stderr, line 2, column 17, char 164: expected "level=error msg=⟨G⟩et node info fai…", got "level=error msg=⟨S⟩tart node contro…"

stderr:

```diff
  level=error msg=Get "http://127.0.0.1:9/api/v2/server/config?node_id=9&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused
- level=error msg=Get node info failed err=Get "http://127.0.0.1:9/api/v2/server/config?node_id=9&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused
+ level=error msg=Start node controller failed err=get node info error: Get "http://127.0.0.1:9/api/v2/server/config?node_id=9&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused host=http://127.0.0.1:9 node_id=9
+ level=info msg=Got nodes info from server
+ level=info msg=Nodes started
+ level=error msg=Start node controller failed err=no node information host=http://127.0.0.1:9 node_id=9
```

### server-yaml

Arguments: `server -c c.yaml -w=false`

at status (0→timeout)

status:

```diff
expected exit code 0, got timed out
```

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

at stderr, line 2, column 17, char 164: expected "level=error msg=⟨G⟩et node info fai…", got "level=error msg=⟨S⟩tart node contro…"

stderr:

```diff
  level=error msg=Get "http://127.0.0.1:9/api/v2/server/config?node_id=8&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused
- level=error msg=Get node info failed err=Get "http://127.0.0.1:9/api/v2/server/config?node_id=8&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused
+ level=error msg=Start node controller failed err=get node info error: Get "http://127.0.0.1:9/api/v2/server/config?node_id=8&node_type=v2node&token=k": dial tcp 127.0.0.1:9: connect: connection refused host=http://127.0.0.1:9 node_id=8
+ level=error msg=Start node controller failed err=no node information host=http://127.0.0.1:9 node_id=8
```

### trap-003-server

Arguments: `server -c 'héllo wörld' -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-004-server

Arguments: `server -c missing-input.txt -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-005-server

Arguments: `server -c missing-input.txt -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-006-server

Arguments: `server -c missing-input.txt -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-007-server

Arguments: `server -c missing-input.txt -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-008-server

Arguments: `server -c missing-input.txt -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-009-server

Arguments: `server -c missing-input.txt -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-010-server

Arguments: `server -c missing-input.txt -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-011-server

Arguments: `server -c missing-input.txt -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-012-server

Arguments: `server -c missing-input.txt -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-013-server

Arguments: `server -c missing-input.txt -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-028-c

Arguments: `-c 'héllo wörld' server`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-033-version

Arguments: `version 'héllo wörld' -- x`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-118-server

Arguments: `server -c '👍🏽 thumbs' -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-133-version

Arguments: `version extra -- 'héllo wörld'`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-216-server

Arguments: `server -c 日本語 -w=false`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-226-c

Arguments: `-c '👍🏽 thumbs' server`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```

### trap-231-version

Arguments: `version '👍🏽 thumbs' -- x`

at stdout, line 1, column 8, char 7: expected "v2node ⟨T⟩empVersion (A V2…", got "v2node ⟨v⟩1.2.1 (A V2board…"

stdout:

```diff
- v2node TempVersion (A V2board backend based on modified xray-core)
+ v2node v1.2.1 (A V2board backend based on modified xray-core)
```
