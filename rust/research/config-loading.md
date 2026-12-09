# v2node config loading: viper v1.21.0 behaviour to reproduce in Rust

Scope: `conf/conf.go` (`New`, `LoadFromPath`) and `conf/watch.go` (`Watch`).
Library sources read from `%USERPROFILE%\go\pkg\mod`. Short names used below:
`V/` = `github.com/spf13/viper@v1.21.0/`, `MS/` = `github.com/go-viper/mapstructure/v2@v2.5.0/`,
`FN/` = `github.com/fsnotify/fsnotify@v1.10.1/`. Module versions picked by MVS in v2node/go.mod:
viper 1.21.0, mapstructure/v2 2.5.0, go.yaml.in/yaml/v3 3.0.5, pelletier/go-toml/v2 2.2.4,
subosito/gotenv 1.6.0, cast 1.10.0. v2node's go.mod says `go 1.27.3`; with Go 1.27, `GOEXPERIMENT=jsonv2`
is on by default (`GOROOT/src/internal/buildcfg/exp.go:87`), so `encoding/json` is the v2-backed v1
implementation. **The JSON error texts below depend on that.**

Verification: harness at `<scratch dir>` (`main.go` copies
conf.go exactly; `watchtest/main.go` probes fsnotify). Built with go1.27.4 windows/amd64, same module
versions. Every "Go result" in the tables was printed by that harness. Error strings are shown as Go
`%q` (so `\n` is a real newline, `\"` a real quote).

## 0. The pipeline in conf.go (conf.go:43-63)

1. `os.Open(path)`. On failure: `open config file error: <os.PathError>`. The file is opened only to check
   it, and closed again. Observed on Windows:
   `open config file error: open C:\...\missing.json: The system cannot find the file specified.`;
   `""` gives `open config file error: open : The system cannot find the file specified.`
   (Linux gives the Go errno text, e.g. `no such file or directory`, all lower case.)
   A **directory** opens fine. Its type then comes from the extension: `<dir>` gives
   `read config file error: Unsupported Config Type ""`, and `sub.json\` (a directory) gives
   `read config file error: read C:\...\sub.json: Incorrect function.`
2. `viper.New()` then `SetConfigFile(path)` (V/viper.go:395-399, stores the path as given) then `ReadInConfig()`. Errors get the
   prefix `read config file error: `.
3. `v.Unmarshal(p)` into the `*Conf` that `New()` pre-filled. Errors get the prefix `unmarshal config error: `.
4. Only on success, every node with `RetryCount == nil` gets `1`. **`Timeout` is never defaulted**:
   `DefaultNodeTimeout = 15` is declared but unused here, so a missing Timeout stays `0`.

## 1. File type selection and parse errors

`ReadInConfig` (V/viper.go:1518-1544) works like this:
- `getConfigType()` (V/viper.go:2032-2049) returns `filepath.Ext(path)` without the dot, **not lower-cased**.
- `filepath.Ext` (GOROOT/src/internal/filepathlite/path.go:215-222) looks backwards for the last `.` before
  a path separator. On Windows both `\` and `/` count. So `.json` (a dotfile) gives `json`, `a.tar.json` gives `json`, `dot.` gives
  `""` (V/viper.go:2044 needs `len(ext) > 1`), and `C:\x.d\config` gives `""`.
- The type is checked with `slices.Contains(SupportedExts, type)`, which is **case-sensitive**
  (V/viper.go:1525). `SupportedExts` = `json toml yaml yml properties props prop hcl tfvars dotenv env ini`
  (V/viper.go:304). If the check fails: `Unsupported Config Type %q` (V/viper.go:68-70).
- The file is read again through afero (V/viper.go:1530). A read error is returned as-is, with no "While parsing" text.
- `unmarshalReader` (V/viper.go:1701-1732) lower-cases the format before the registry lookup. The registry
  (V/encoding.go:153-181) knows only `yaml|yml`, `json`, `toml` and `dotenv|env`. Any other supported extension
  fails with `ConfigParseError{"decoder not found for this format"}` (V/encoding.go:147). A decoder error
  is wrapped as `While parsing config: <err>` (V/util.go:31-33). After a successful decode,
  `insensitiviseMap` is applied (V/viper.go:1730).

| path | Go result |
|---|---|
| `a.json` / `a.yml` / `a.yaml` / `a.toml` | parsed |
| `a.JSON` | `read config file error: Unsupported Config Type "JSON"` |
| `a.Json` | `read config file error: Unsupported Config Type "Json"` |
| `noext`, `dot.`, a directory | `read config file error: Unsupported Config Type ""` |
| `a.txt` | `read config file error: Unsupported Config Type "txt"` |
| `a.ini` `a.hcl` `a.properties` (also props/prop/tfvars) | `read config file error: While parsing config: decoder not found for this format` |
| `a.env` / `a.dotenv` | parsed as dotenv (gotenv.StrictParse, V/internal/encoding/dotenv/codec.go:47-63). Values are flat strings, e.g. `PPROFPORT=6060` sets PprofPort=6060, and `LOG=x` gives `'Log' expected a map or struct, got "string"` |

The decoders (V/internal/encoding/*/codec.go) produce `map[string]any`:
- **JSON** uses `json.Unmarshal(b, &map)`. All numbers become `float64`. Duplicate keys: the last one wins.
- **YAML** uses go.yaml.in/yaml/v3. Ints become `int`, big positive ints become `uint64`. It also accepts `0x..`, `0o..`, legacy `012` octal
  and `_` separators. Timestamps become `time.Time`. Duplicate key is an error.
- **TOML** uses go-toml/v2. Ints become `int64`, floats `float64`, dates `toml.LocalDate`/`LocalDateTime`/`LocalTime`/`time.Time`.

| file content | Go error (after `read config file error: While parsing config: `) |
|---|---|
| empty `.json`, or whitespace only | `unexpected end of JSON input` |
| `{"a":1` | `unexpected end of JSON input` |
| `{"a":1,}` | `invalid character '}' looking for beginning of object key string` |
| `{a:1}` | `invalid character 'a' looking for beginning of object key string` |
| `{"a":1} x` | `invalid character 'x' after top-level value` |
| `{"a":1}{}` | `invalid character '{' after top-level value` |
| `{"a": tru}` | `invalid character '}' in literal true (expecting 'e')` |
| `"x<LF>y"` inside a string | `invalid character '\n' in string` |
| `{"a":01}` | `invalid character '1' after object key:value pair` |
| `{"a":"\x"}` | ``invalid escape sequence `\x` in string`` |
| `// c` comment | `invalid character '/' looking for beginning of value` |
| UTF-8 BOM + `{}` | `invalid character '\ufeff' looking for beginning of value` |
| `[]` / `"x"` / `1` | `json: cannot unmarshal array\|string\|number into Go value of type map[string]interface {}` |
| `{"Nodes":[{"NodeID":1e400}]}` | `json: cannot unmarshal number 1e400 into Go struct field .Nodes.0.NodeID of type float64` |
| `null` (.json) | **no error**, all defaults |
| empty `.yaml`, `~`, empty `.toml` | **no error**, all defaults |
| YAML with BOM | no error (BOM accepted) |
| `abc` (.yaml) | ``yaml: unmarshal errors:\n  line 1: cannot unmarshal !!str `abc` into map[string]interface {}`` |
| `- a` (.yaml) | `yaml: unmarshal errors:\n  line 1: cannot unmarshal !!seq into map[string]interface {}` |
| `a: [1` | `yaml: line 1: did not find expected ',' or ']'` |
| `a: 1\na: 2` | `yaml: unmarshal errors:\n  line 2: mapping key "a" already defined at line 1` |
| tab indentation | `yaml: line 2: found character that cannot start any token` |
| bad list indentation | `yaml: line 1: did not find expected '-' indicator` |
| `a = ` (toml) | `toml: incomplete number` |
| `a=1\na=2` | `toml: key a is already defined` |
| `[x` | `toml: expected character ]` |
| `a = 99999999999999999999` | `toml: couldn't parse decimal number: strconv.ParseInt: parsing "99999999999999999999": value out of range` |

## 2. Keys: case, nesting, duplicates, unknown keys

- **Case-insensitivity has two layers.** (a) `insensitiviseMap` (V/util.go:89-106) lower-cases every map
  key recursively, including maps inside arrays (`insensitiveArray`, V/util.go:102-106). (b) mapstructure
  matches struct tags with `strings.EqualFold` (MS/mapstructure.go:510-512, 1673-1699). The exact lookup
  `MapIndex("NodeID")` always misses after step (a), so the fold match is always the one used.
- **Duplicate keys that differ only in case.** `insensitiviseMap` ranges over a Go map, deletes each
  non-lower key and writes `m[lower]=val`. Go map order is random.
  - Two keys, one of them already lower-case (`PprofPort` and `pprofport`): the **non-lower-case one always
    wins**, in either file order. Observed 40/40 runs. Reason: if the lower key is visited first, it is overwritten later;
    if it is visited second, its value has already been replaced.
  - Two or more keys that are not lower-case (`Log` and `LOG`, or `PPROFPORT` + `PprofPort` + `pprofport`): **random**.
    Observed 37/3 and 34/6 splits over 40 runs.
  - Nested maps are **replaced, not merged**: `[Log] Level="debug"` + `[log] Access="x"` (TOML) gives Level=debug,
    Access=`none` (the default). The `[log]` table is dropped entirely.
  - Exact duplicates are a JSON last-wins (`{"PprofPort":1,"PprofPort":2}` gives 2). In YAML and TOML they are a parse error.
- **Rebuild through AllKeys/Get.** `Unmarshal` (V/viper.go:939-954) does not decode the raw map. It does
  `decode(getSettings(AllKeys()))`:
  - `AllKeys` flattens nested **maps** into dotted leaf keys (V/viper.go:1914-1943). Arrays are leaves.
    An **empty map has no leaves**, so the key disappears.
  - `getSettings` (V/viper.go:1974-1991) calls `Get(k)` for each key. It **drops nil values** (line 1979-1983)
    and rebuilds the nested maps with `deepSearch`.
  - `Get` goes through `find` (V/viper.go:1149-1275) and `searchIndexableWithPathPrefixes` (V/viper.go:517-540),
    which tries the **longest dotted prefix first**. Literal dotted keys are therefore treated as paths:
    `{"Log.Level":"dotted"}` gives Level=`dotted`. With `{"Log":{"Level":"nested"},"Log.Level":"dotted"}` the
    dotted key always wins (40/40).
  - `{"Nodes.0.NodeID":5,"Nodes":[{"NodeID":1}]}` is **random** (33x ID=1, 7x ID=0), because the order of
    the `AllKeys` iteration decides whether `deepSearch` replaces the array with a map.
  - Inside array elements (Nodes[i]) nothing is flattened. Nil values stay in place, and dotted keys there are just unknown keys.
- **Unknown keys** are silently ignored at every level (`ErrorUnused` is false, MS/mapstructure.go:1745).
  `Api_Host` and `api-host` do **not** match `ApiHost`: EqualFold does no separator folding.
- Struct tags used for matching and in error paths: `Log{Level,Output,Access}`, `Nodes[i]{ApiHost,NodeID,ApiKey,Timeout,RetryCount}`, `PprofPort`.
  The Go field names `APIHost` and `Key` are **not** accepted as keys and never appear in messages.

## 3. Unmarshal decoder: weak typing, hooks, errors

`defaultDecoderConfig` (V/viper.go:976-1000) sets `WeaklyTypedInput: true` and
`DecodeHook = Compose(StringToTimeDurationHookFunc, stringToWeakSliceHookFunc(","))`. Everything else is left
at its default: ZeroFields=false, ErrorUnused=false, ErrorUnset=false, Squash=false, TagName `mapstructure`. The
duration hook only fires for `time.Duration` targets, so it does nothing here. The slice hook (V/viper.go:1005-1022) turns
**any string into a slice target** with `strings.Split(s, ",")`, and `""` into `[]string{}`. `BindStruct` is
false unless the binary is built with tag `viper_bind_struct` (V/internal/features/bind_struct_default.go); v2node does not use that tag.

Conversion rules (MS/mapstructure.go):
- **int** (`decodeInt` 782-834). int/uint/float are converted **unconditionally**: float is truncated toward 0 and
  uint is cast to int64 with wraparound. bool gives 1/0. A string goes through `strconv.ParseInt(s, 0, 64)` with base
  prefixes, `_` allowed, a sign allowed, no trimming, and `""` meaning 0. Anything else is an UnconvertibleTypeError.
  Out-of-range floats use Go's `int64(float64)`, which **depends on the platform**: amd64 gives
  `-9223372036854775808` for ±1e20 and ±Inf, while arm64 saturates.
- **string** (`decodeString` 729-780). bool gives `"1"`/`"0"`. int and uint go through FormatInt/FormatUint. float goes through
  `FormatFloat(f,'f',-1,64)`, which is plain decimal and never an exponent. A []byte becomes a string. A slice or map is an error.
- ***int** (`decodePtr` 1306-1351). A present non-nil value is decoded into a new int, with the same rules as int.
  An explicit `null` returns early in `decode` (554-577), so the pointer stays nil and conf.go then sets 1.
- **[]NodeConfig** (`decodeSlice` 1367-1439). An array decodes per element under the name `Nodes[i]`. A **map is
  wrapped as a 1-element slice**. An empty map never arrives, because viper drops it. A scalar is wrapped too, and a string is split on `,` first.
  A nil element is skipped and stays a zero NodeConfig.
- **struct** (`decodeStruct` 1502-1544). Anything that is not a map gives `expected a map or struct, got "<kind>"`, where the kind is
  `string`, `slice`, `float64`, `int` and so on.

Error format (MS/errors.go:45-100):
`'<path>' <msg>`, where `<msg>` is one of
`cannot parse value as 'int': strconv.ParseInt: invalid syntax|value out of range` (the input value is **not**
quoted, see strconvNumError at line 98-100),
`expected type '<T>', got unconvertible type '<GoType>'`, or `expected a map or struct, got "<kind>"`.
Paths: the root is `""`, fields are joined with `.`, and slice elements get `[i]` (MS/mapstructure.go:1429, 1717-1719).
Errors are collected with `errors.Join`, which uses a `\n` separator, at each struct and slice level (1438, 1777). The order follows **struct field
declaration order** (Log, Nodes, PprofPort; within a node: ApiHost, NodeID, ApiKey, Timeout, RetryCount), not
file order. Nested joins flatten visually into one list. Because the top level is always a join, `Decoder.Decode`
always adds `decoding failed due to the following error(s):\n\n` (MS/mapstructure.go:532-542).
Example (m1), with all errors in a single message:
```
unmarshal config error: decoding failed due to the following error(s):

'Log.Level' expected type 'string', got unconvertible type '[]interface {}'
'Nodes[0].NodeID' cannot parse value as 'int': strconv.ParseInt: invalid syntax
'Nodes[0].ApiKey' expected type 'string', got unconvertible type '[]interface {}'
'Nodes[0].Timeout' cannot parse value as 'int': strconv.ParseInt: invalid syntax
'Nodes[0].RetryCount' cannot parse value as 'int': strconv.ParseInt: invalid syntax
'Nodes[1].NodeID' cannot parse value as 'int': strconv.ParseInt: invalid syntax
'PprofPort' cannot parse value as 'int': strconv.ParseInt: invalid syntax
```
(The input had `"Access":{}`. It produced no error because the empty map was dropped.)

### int fields (NodeID shown; Timeout, PprofPort and RetryCount use the same rules). JSON input unless marked.
| value | Go result |
|---|---|
| `"12"` | 12 |
| `"abc"`, `" 12"`, `"12 "`, `"1.5"`, `"1e3"`, `"_1"`, `"١٢"`, `"15s"` | `'Nodes[0].NodeID' cannot parse value as 'int': strconv.ParseInt: invalid syntax` |
| `""` | 0 (OK) |
| `"0x1F"`, `"0X1f"` / `"0o17"` / `"017"` / `"0b101"` / `"1_000"` / `"+5"` / `"-5"` | 31 / 15 / 15 / 5 / 1000 / 5 / -5 |
| `"99999999999999999999"` | `... strconv.ParseInt: value out of range` |
| `"9223372036854775807"` | 9223372036854775807 |
| `true` / `false` | 1 / 0 |
| `1.9` / `-1.9` / `2.7` (RetryCount) | 1 / -1 / 2 (truncated) |
| `1e20`, `-1e20` | -9223372036854775808 (amd64) |
| `9007199254740993` | 9007199254740992 (float64 precision loss) |
| `-7`, RetryCount `0`, `-3` | -7, 0, -3 (no range check) |
| `null` | field untouched: 0, or RetryCount nil and then 1 |
| `{"a":1}` / `{}` | `'Nodes[0].NodeID' expected type 'int', got unconvertible type 'map[string]interface {}'` (`{}` is **not** dropped inside arrays) |
| `[1]` / `[]` | `... expected type 'int', got unconvertible type '[]interface {}'` |
| YAML `0x1F` / `017` / `1_000` / `1.9` / `true` | 31 / 15 / 1000 / 1 / 1 |
| YAML `yes` | ParseInt invalid syntax (a string in yaml v3) |
| YAML `18446744073709551615` / `9223372036854775808` / `.inf` | -1 / -9223372036854775808 / -9223372036854775808 |
| TOML `"12"` / `1.9` | 12 / 1 |

### string fields (ApiKey shown; ApiHost and Log.* use the same rules)
| value | Go result |
|---|---|
| `123` / `1.5` / `1e21` / `-0.0` / `1e-7` / `12345678901234567890` | `"123"` / `"1.5"` / `"1000000000000000000000"` / `"-0"` / `"0.0000001"` / `"12345678901234567000"` |
| `true` / `false` | `"1"` / `"0"` |
| `"  spaced  "` | kept verbatim (no trimming anywhere) |
| `["a"]` / `{"a":1}` | `'Nodes[0].ApiKey' expected type 'string', got unconvertible type '[]interface {}'` / `'map[string]interface {}'` |
| `null` | untouched ("" or the default) |
| YAML `2024-01-01` | `... got unconvertible type 'time.Time'` |
| YAML `012` / `0o17` / `1e3` / `on` | `"10"` / `"15"` / `"1000"` / `"on"` |
| TOML `1979-05-27` / `1979-05-27T07:32:00Z` / `0x1F` | `'toml.LocalDate'` error / `'time.Time'` error / `"31"` |

### Nodes / Log shapes
| input | Go result |
|---|---|
| `"Nodes": null`, `"Nodes": {}`, Nodes absent | NodeConfigs = nil |
| `"Nodes": []`, `"Nodes": ""` | empty non-nil slice |
| `"Nodes": [null]`, `[{}]` | one zero node, RetryCount=1 |
| `"Nodes": {"NodeID":4}` | **one node, ID=4** (map lifted to a slice) |
| `"Nodes": "abc"` / `"a,b"` / `5` / `[1,2]` / `[[]]` | `'Nodes[0]' expected a map or struct, got "string"` / two errors `[0]`,`[1]` / `got "float64"` / `[0]` and `[1]` `"float64"` / `got "slice"` |
| `"Log": "debug"` / `[]` / `5` | `'Log' expected a map or struct, got "string"` / `"slice"` / `"float64"` |
| `{"Log":{"Level":5,"Output":true,"Access":[]}}` | error on `'Log.Access'`; the partial struct holds Level="5", Output="1" |

## 4. Defaults from New() and Unmarshal
Unmarshal decodes **into** the pre-filled struct and only touches keys that are present and non-nil
(decodeStructFromMap skips missing keys at line 1691-1697; `decode` returns early on nil at line 564-576).
| input | Log result |
|---|---|
| `{}`, `{"Log":null}`, `{"Log":{}}`, `{"Log":{"Level":null,...}}` | `info`, `""`, `none` |
| `{"Log":{"Level":"","Access":""}}` | `""`, `""`, `""` (empty strings **override** the defaults) |
| `{"PprofPort":null}` | 0 |
Node fields start at Go zero values. `RetryCount` is nil when it is absent or null, and conf.go then sets 1 on success only.
`0` and negative values are kept. On an Unmarshal error, conf.go returns before the RetryCount loop, so
**the partial struct keeps nil RetryCounts**. Fields and elements decoded before the error remain set.

## 5. Implicit sources
None in this usage. `AutomaticEnv` is never called (`automaticEnvApplied` is false, V/viper.go:166 and 1227), and there is
no `BindEnv`, `SetEnvPrefix`, `SetDefault`, `BindPFlag`, remote provider or `Set`. The `v.env`, `pflags`, `override`, `kvstore` and `defaults` maps
stay empty (V/viper.go:194-220). `SetConfigFile` does no `$HOME`/env expansion (only `AddConfigPath` uses
`absPathify`). The env/defaults branches in `find` are therefore dead code here. The only source is the file.

## 6. watch.go and fsnotify
Code (watch.go:11-52):
- `fsnotify.NewWatcher()`. On failure: `new watcher error: %s`. A goroutine is started **before** `watcher.Add(filePath)`.
  If Add fails, the function returns `watch file error: %s`, but the goroutine and the watcher leak and are never closed.
  Observed Windows texts: `GetFileAttributes: The system cannot find the file specified.` (missing file) and
  `... The system cannot find the path specified.` (missing dir). Linux: `no such file or directory`.
- **The file path itself is watched.** On Windows, fsnotify watches the parent directory with a per-name filter
  (FN/backend_windows.go:276-288, 369-373). On Linux, inotify watches the file inode (FN/backend_inotify.go:201-230). The default
  ops are Create|Write|Remove|Rename|Chmod (FN/fsnotify.go:453).
- Loop: any event that `Has(Chmod)` is skipped. Every other event (Write, Create, Remove, Rename) goes through this
  **debounce**: if `pre+10s > now`, the event is dropped. Otherwise `pre = now`, and a goroutine sleeps **5 s**, then logs
  `config file changed, reloading...`, does `*p = *New()`, calls `p.LoadFromPath(filePath)`, logs
  `reload config error: %s` on error, **calls `reload()` anyway**, and **always** logs `reload config success`
  (even after an error). Events inside the 10 s window are lost, not deferred: an edit made 6 s after the first one is
  never re-read by this goroutine.
- Errors channel: `File watcher error: %s`, only if `err != nil`.
- Logging uses the **stdlib `log`** package (watch.go:5), not logrus: stderr with the `LstdFlags` prefix
  `YYYY/MM/DD HH:MM:SS `. cmd/server.go's logrus `SetOutput` does not redirect these lines.
- The callback in cmd/server.go:109-114 only queues a signal. `reload()` (server.go:141+) re-reads the file
  into a fresh `conf.New()`; on error it does logrus `Panic("重启失败")`. The watcher's own LoadFromPath
  result is only used for logging, but it **mutates the shared `*Conf`** (`c`, the one passed to `core.New(c)`),
  including partial state.
- Observed Windows event behaviour (watchtest):

| action | events delivered |
|---|---|
| `os.WriteFile` in place | WRITE, WRITE (2 events) |
| append + close | WRITE |
| chmod read-only / back | none (the Windows backend never emits Chmod, FN/backend_windows.go:212-227) |
| `Chtimes` (mtime) | WRITE |
| write to a sibling file | none (name filter) |
| write tmp + rename over target | REMOVE, then **the watch is dead** (`WatchList()` empty) |
| later writes / remove / recreate | **no events ever again** |

  Reason: FILE_ACTION_REMOVED deletes the name from the filter (FN/backend_windows.go:631-637). On Linux,
  IN_DELETE_SELF and IN_MOVE_SELF remove the inode watch (FN/backend_inotify.go:453-476), and IN_ATTRIB is delivered as Chmod
  (FN/backend_inotify.go:558-559, then skipped). So on both OSes, editors that save atomically (vim, many tools) trigger exactly one
  reload, and later changes are not seen until the process restarts.

## 7. Rust approach

Pipeline: read the file, then ext dispatch, then format parser into a `Value` tree (Null/Bool/Int(i64)/Uint(u64)/Float(f64)/Str/
Seq/Map plus a `Foreign(&'static str)` variant for date types), then lower-case keys the viper way, then viper flatten/rebuild,
then a hand-written weak decoder into `Conf`, then the RetryCount default.

1. **Ext/type**: implement Go `filepath.Ext` yourself (scan back to `\`/`/`). Do **not** use
   `Path::extension()`, which returns None for `.json` dotfiles. Match the 12 SupportedExts case-sensitively, and format with
   Go `%q` (`strconv.Quote` rules, not Rust `{:?}`, for non-ASCII and control characters). Return
   `While parsing config: decoder not found for this format` for ini/hcl/tfvars/prop(s)/properties.
2. **JSON**: parse numbers as f64 (or keep the lexeme and convert to f64) to reproduce precision loss. Accept
   `null` at the top level as an empty map. Error texts need a **custom tokenizer that copies Go's json scanner messages**
   (table §1). serde_json messages ("trailing comma at line 1 column 9") differ completely. Last duplicate wins.
   A BOM is an error.
3. **YAML**: serde_yaml/yaml-rust resolve scalars per YAML 1.2. go-yaml v3 also accepts `012` as octal, `_`
   in numbers, and timestamps as time.Time. Use an event-level parser (`saphyr`/`yaml-rust2`) that keeps the raw
   scalar and plain/quoted style, and port go-yaml v3 `resolve.go`. Duplicate keys are an error. Exact error texts
   (`yaml: line N: ...`) are only feasible on a best-effort basis; pin the common ones from §1.
4. **TOML**: the `toml` crate is fine for values. Ints are i64, and dates map to Foreign("toml.LocalDate"/"toml.LocalDateTime"/
   "toml.LocalTime"/"time.Time"). Error texts differ from go-toml v2 ("toml: ..."), so map the common ones.
5. **dotenv**: flat `KEY=VALUE` strings, keys lower-cased. Low priority, but `.env` is a supported extension.
6. **Key normalisation**: port `insensitiviseMap` with its collision rule. When non-lower-case and lower-case keys collide, the
   non-lower-case key wins. If several non-lower-case keys collide, Go's choice is random: pick one deterministic rule (for example, the last in
   file order) and document it. Use Go's `strings.ToLower` (per-rune simple mapping, so `İ` becomes `i`), not Rust
   `str::to_lowercase` (which gives `i̇`). Replace nested maps, do not merge them.
7. **Flatten/rebuild**: drop null leaves and empty maps at the map level only, not inside arrays. Treat literal dotted keys as
   paths, longest prefix first.
8. **Weak decoder**: follow §3 exactly. That covers ParseInt base 0 (prefixes, `_`, sign, no trim, `""`=0), float truncation,
   amd64 wrap for out-of-range values (decide and document what to do on arm64), bool to 1/0 and "1"/"0", float formatting as `'f',-1`,
   a map lifted to a 1-element Nodes slice, a string split on `,` for slices, and a nil element giving a zero node. Collect
   errors in declaration order, join them with `\n`, and use the fixed header. Go type names go in messages: `map[string]interface {}`,
   `[]interface {}`, `time.Time`, kinds `"string"|"slice"|"float64"|"int"|"bool"|"uint64"`. Keep partial results on error.
9. **OS error texts**: Go prints `open <path>: <msg>` with Windows FormatMessage text, or lower-case errno text on
   Linux. Rust `io::Error` Display appends ` (os error N)` and capitalises it, so map the errors yourself.
10. **Watcher**: `notify` crate. Watch the parent dir and filter by file name, which is more robust, but if you need
   byte-for-byte parity, make the watch stop after a Remove/Rename of the target. Ignore pure attribute events. Use a 10 s
   leading-edge drop window plus a 5 s delayed load. Use the same three log lines (stderr, Go stdlib date prefix), including the
   unconditional "reload config success".

Remaining unverified: exact go-yaml/go-toml texts beyond the samples above; behaviour on 32-bit or arm64
targets (int is 32-bit there, so ParseInt bitSize and the float→int conversion change).
