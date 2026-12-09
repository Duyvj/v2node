# v2node CLI and logging: exact terminal output (research for the Rust port)

Sources: v2node `main.go`, `cmd/cmd.go`, `cmd/server.go`, `cmd/version.go`, `common/task/task.go`, all logrus call
sites; module cache `%USERPROFILE%\go\pkg\mod` (cobra v1.10.2 = `C/`, pflag v1.0.10 = `P/`, logrus v1.10.2 = `L/`,
xray = `wyx2685/xray-core@v0.0.0-20261105071511-0061c59f331a` = `X/`, resty v2.17.2 = `R/`); recorded cases
`rust/app-cases/*` (57/57 replay pass) and `rust/tools/cases-go/*/stderr.txt|stdout.txt`. Things marked **[verified]**
were re-run against `build_assets\v2node.exe` or a throwaway logrus program
(`%TEMP%\claude\research-cli\lr\`, same logrus v1.10.2, x/sys v0.49.0).

Notation: `\n` = LF, `\t` = TAB, `\e` = ESC (0x1b). Unless stated, every line ends with a single LF (never CRLF, even on
Windows), except xray's own lines (section 5).

---------------------------------------------------------------------------------------------------------------------

## 1. Command tree (cobra)

| command | defined at | Use / Short | Args | Run |
|---|---|---|---|---|
| root | cmd/cmd.go:9 | `v2node` / none | nil (legacyArgs) | none, so not Runnable, so prints help |
| server | cmd/server.go:25-30 | `server` / `Run v2node server` | `cobra.NoArgs` | serverHandle |
| version | cmd/version.go:15-21 | `version` / `Print version info` | nil (accepts anything) | showVersion |
| help | added by cobra, C/command.go:1263-1313 | `help [command]` / `Help about any command` | nil | |
| completion | added by cobra, C/completions.go:745-930 | `completion` / `Generate the autocompletion script for the specified shell` | NoArgs (never reached: not Runnable) | parent of bash/zsh/fish/powershell |
| __complete | hidden, C/completions.go:230-240 | `__complete [command-line]`, alias `__completeNoDesc` | MinimumNArgs(1) | prints completions |

Flags (`server` persistent flags, cmd/server.go:33-38): `-c/--config string` default `/etc/v2node/config.json`;
`-w/--watch bool` default `true`. Cobra adds `-h/--help` to every command at execution time (C/command.go:1219-1232,
usage text `help for <name>`). No `--version` flag (root `Version` is empty, C/command.go:1238-1241).

`main` -> `cmd.Run()` (cmd/cmd.go:13-18): `err := command.Execute(); if err != nil { log.WithField("err", err).Error("Execute command failed") }`.
It **never calls os.Exit**, so the **exit code is 0 for every cobra error** (unknown command, unknown flag, bad value,
extra args). All 57 recorded cases have `status.code = 0`.

### 1.1 Streams (C/command.go)
* Help (`-h`, `--help`, `help X`, root with no args, any non-runnable command) goes to **stdout** (HelpFunc ->
  `c.OutOrStdout()`, :484-501; :1152-1154 returns `nil` after printing help, so no log line).
* Errors: `c.PrintErrln("Error:", err)` goes to **stderr** (:1160). Usage after an error: `c.Println(cmd.UsageString())`
  goes to **stderr** too, because `Print*` uses `OutOrStderr` (:1435-1447). `UsageString()` already ends with `\n` and
  `Println` adds another, which gives the **blank line** between the usage text and the logrus line.
* Find-phase errors (unknown root command, :1125-1135) print `Error: ...` + `Run 'v2node --help' for usage.` with **no
  usage block**.
* After every returned error, the logrus line from cmd.go:16 (section 4.3, *default* formatter, with timestamp) goes to stderr.

### 1.2 Exact help texts [verified, byte-identical to help.stdout / server-help.stdout]
Root (`v2node`, `v2node -h`, `v2node --help`, `v2node help`, `v2node -- server`, `v2node ""`), 330 bytes, stdout:
```
Usage:
  v2node [command]

Available Commands:
  completion  Generate the autocompletion script for the specified shell
  help        Help about any command
  server      Run v2node server
  version     Print version info

Flags:
  -h, --help   help for v2node

Use "v2node [command] --help" for more information about a command.
```
Root has no Short/Long, so the help starts directly with `Usage:` (defaultHelpFunc, C/command.go:2047-2062). Commands are
sorted by name (C/command.go:1332-1338). The name is padded to `max(11, longest name)` = 11, then 1 space (`rpad`,
C/cobra.go:174; `NamePadding`, C/command.go:583-588).

`server --help`, `server -h`, `help server`, `server -hc x`, `server -h extra` (237 bytes, stdout):
```
Run v2node server

Usage:
  v2node server [flags]

Flags:
  -c, --config string   config file path (default "/etc/v2node/config.json")
  -h, --help            help for server
  -w, --watch           watch file path change (default true)
```
Flag lines come from pflag `FlagUsagesWrapped(0)` (P/flag.go:707-776). The line is `"  -X, --name"` + `" "+type`, where a
bool has no type name (P/flag.go:612-613). Then `maxlen` = longest prefix + 1, and `Fprintln(prefix, spaces(maxlen-len(prefix)),
usage)`, so the usage column is at `maxlen+2` (here col 24). A string default is printed with Go `%q`
(`(default "/etc/v2node/config.json")`). A bool default is shown only when not zero (`(default true)`, :754-759). Flags are
sorted by name. The whole block is right-trimmed (C/cobra.go:159).

`version --help` (stdout):
```
Print version info

Usage:
  v2node version [flags]

Flags:
  -h, --help   help for version
```
`completion`, `completion --help`, `help completion`, `completion nosh` (no error, because completion is not Runnable,
so ErrHelp comes before NoArgs, C/command.go:955-957) (stdout):
```
Generate the autocompletion script for v2node for the specified shell.
See each sub-command's help for details on how to use the generated script.

Usage:
  v2node completion [command]

Available Commands:
  bash        Generate the autocompletion script for bash
  fish        Generate the autocompletion script for fish
  powershell  Generate the autocompletion script for powershell
  zsh         Generate the autocompletion script for zsh

Flags:
  -h, --help   help for completion

Use "v2node completion [command] --help" for more information about a command.
```
`completion bash --help` has a long text with tab-indented examples. Its usage line is `v2node completion bash` with **no
`[flags]`** (`DisableFlagsInUseLine: true`, C/completions.go:826). zsh, fish and powershell print `v2node completion zsh [flags]`
and so on. Each has the flags `-h, --help              help for bash` and `      --no-descriptions   disable completion descriptions`.
Capture these four help texts from the Go binary as fixtures; don't retype them.

`help -h` / `help help` (stdout): `Help provides help for any command in the application.\nSimply type v2node help [path to command] for full details.\n\nUsage:\n  v2node help [command] [flags]\n\nFlags:\n  -h, --help   help for help\n`
(Long from C/command.go:1272-1273) [verified].

`help foo` / `help foo bar` goes to **stderr**, exit 0, no log line (C/command.go:1295-1297: `c.Printf("Unknown help topic %#q\n", args)`
+ root `Usage()`). Root's `-h` flag is not initialised in this path, so the usage has **no Flags section**:
```
Unknown help topic [`foo` `bar`]
Usage:
  v2node [command]

Available Commands:
  completion  Generate the autocompletion script for the specified shell
  help        Help about any command
  server      Run v2node server
  version     Print version info

Use "v2node [command] --help" for more information about a command.
```
(`%#q` on `[]string`: Go back-quotes each element when `strconv.CanBackquote`, otherwise it uses a `"..."` Go quote.)

### 1.3 Error outputs [verified]
Unknown root command (`v2node start`), stderr, exit 0:
```
Error: unknown command "start" for "v2node"
Run 'v2node --help' for usage.
time="2026-12-09T09:46:42+07:00" level=error msg="Execute command failed" err="unknown command \"start\" for \"v2node\""
```
With a suggestion (`v2node serve`). The suggestion text is **part of the error string** (C/args.go:36, C/command.go:781-796), so
it also ends up in the log line:
```
Error: unknown command "serve" for "v2node"

Did you mean this?
\tserver

Run 'v2node --help' for usage.
time="..." level=error msg="Execute command failed" err="unknown command \"serve\" for \"v2node\"\n\nDid you mean this?\n\tserver\n"
```
The suggestion algorithm is `SuggestionsFor` (C/command.go:863-881). It loops over `c.commands` in **registration order**
(server, version, help, __complete, completion; not sorted). Commands that are not `IsAvailableCommand` are skipped, and that
excludes `help` and the hidden `__complete` (:1607-1621). A name is suggested if `ld(lower(typed), lower(name)) <= 2` or if
`lower(name)` starts with `lower(typed)`. `ld` is a **byte-wise** Levenshtein after Go `strings.ToLower`
(C/cobra.go:192-223). Min distance 2 (:785-787). Observed: `serve`, `Server`, `s`, `sever` -> server; `vers`, `versio` -> version;
`c`, `compl` -> completion; `hel` and `x` -> no suggestion. When there are no suggestions, nothing is appended.
Prefix matching and case-insensitive matching are off (C/cobra.go:55-62), so `Server` is unknown.

Errors after the command is found print `Error: <msg>\n` + usage + `\n` + log line (all on stderr). Example `server --port 1`:
```
Error: unknown flag: --port
Usage:
  v2node server [flags]

Flags:
  -c, --config string   config file path (default "/etc/v2node/config.json")
  -h, --help            help for server
  -w, --watch           watch file path change (default true)

time="..." level=error msg="Execute command failed" err="unknown flag: --port"
```
Message catalogue (P/errors.go, C/args.go; all [verified]):
| input | `Error:` text |
|---|---|
| `server extra` (NoArgs, C/args.go:42-47) | `unknown command "extra" for "v2node server"` (**no** "Did you mean") |
| `server -w false` | `unknown command "false" for "v2node server"`, because a bool never consumes the next arg |
| `server --port 1` | `unknown flag: --port` (P/errors.go:40) |
| `server -x`, `version -x`, `-v` | `unknown shorthand flag: 'x' in -x` (P/errors.go:44; `%q` of a rune) |
| `server -c` | `flag needs an argument: 'c' in -c` (P/errors.go:75) |
| `server --config` | `flag needs an argument: --config` (:78) |
| `server -w=maybe` | `invalid argument "maybe" for "-w, --watch" flag: strconv.ParseBool: parsing "maybe": invalid syntax` (:116) |
| `server ---x`, `server --=x` | `bad flag syntax: ---x` (:142; P/flag.go:983) |
| `server -` / `server ""` | `unknown command "-" for ...` / `unknown command "" for ...` (single `-` and empty strings are positional) |
| `server -- foo` | `unknown command "foo" for "v2node server"` (`--` ends flags, P/flag.go:1146-1150; then NoArgs) |
| `--version` (root) | `unknown flag: --version`, followed by the full **root usage** (with Flags section) |
| `completion bash extra` | `unknown command "extra" for "v2node completion bash"`, usage `v2node completion bash` + its flags |
| `__complete` (no args) | `requires at least 1 arg(s), only received 0` + usage with `Aliases:` block |

The order of the flag errors matters: pflag parses left to right and stops at the first error. `server --bogus --help` and
`server --help --bogus` **both** give `unknown flag: --bogus` (parsing finishes before the help check, C/command.go:919-936).

### 1.4 Parsing rules (pflag) that the Rust port must reproduce
* Bool `-w`/`--watch` has `NoOptDefVal="true"` (P/bool.go:56,68). So `-w` sets it to true and **never** takes the next
  arg. To set false you must use `-w=false` / `--watch=false`. Values go through Go `strconv.ParseBool`: `1 t T TRUE true True 0 f F FALSE false False`
  (verified: `--watch=0`, `-w=False`, `-w=T`, `-w=f` are accepted).
* String `-c`: `-c x`, `-cx`, `-c=x`, `--config x`, `--config=x`, `--config=` (empty) are all valid (P/flag.go:1013-1031,
  1079-1103). The last occurrence wins. `-c ""` gives path `""`, which leads to `open : The system cannot find...` (trap-022).
* Short flags combine: `-wc nope.json` = watch=true, config=nope.json. `-hc x` = help.
* Flags and positionals can be mixed in any order (interspersed). Flags may come **before** the subcommand: `v2node -c x server`
  works (root `stripFlags` treats `-c` as "flag with value" and skips `x`, C/command.go:674-710).
* Trap: `v2node -h server` and `v2node --help version` print **root** help, not server help. At Find time root has no `-h`
  defined yet, so `-h` is treated as taking a value and swallows `server` (C/command.go:691-703, verified).
* Long flag names are case-sensitive (`--CONFIG` gives unknown flag). `-h`/`--help` are special-cased even when undefined
  (P/flag.go:994-996, 1053-1056).
* `version` accepts arbitrary extra args and `--` (`version extra` prints the version, exit 0). `version -x` is a flag error.
* Arguments are reported with Go `%q` (strconv.Quote): printable Unicode stays raw (`"héllo wörld"`, `"日本語"`,
  `"👍🏽 thumbs"`, `"İstanbul"`), non-printables are escaped: U+200D -> `\u200d` (trap-035), U+00A0 -> `\u00a0`
  (trap-037), control chars -> `\t`, `\n`, `\x01`, invalid UTF-8 bytes -> `\xff`. "Printable" means Go `unicode.IsPrint`
  (L, M, N, P, S categories + ASCII space only), using the Unicode tables of the Go toolchain that built the binary.
  Rust's `{:?}` / `escape_debug` is **not** the same (it differs on U+00A0, ZWJ, etc.). Use `std::env::args_os()` (invalid
  UTF-8 must not panic).
* Windows only: if the binary is started from Explorer, cobra prints `This is a command line tool.\n\nYou need to open
  cmd.exe and run it from there.\n` to stderr, sleeps 5 s and exits 1 (C/command_win.go:29-40, C/cobra.go:72-81).

## 2. `completion bash|zsh|fish|powershell`
Writes a generated script to **stdout**, exit 0, nothing on stderr. The text is built from cobra templates
(C/bash_completionsV2.go, zsh_completions.go, fish_completions.go, powershell_completions.go) with the root name `v2node`
(from `Use`, not from argv[0], so the output does not depend on the binary's file name). Sizes from the Windows build
[verified]: bash 16153 B, zsh 7748 B, fish 9693 B, powershell 10820 B. `--no-descriptions` is 6 bytes longer each
(it uses `__completeNoDesc`). Output is LF-only. The scripts call back into `v2node __complete ...`. Output of that command, verified:
```
$ v2node __complete server -        (stdout)
--config\tconfig file path
-c\tconfig file path
--help\thelp for server
-h\thelp for server
--watch\twatch file path change
-w\twatch file path change
:4
(stderr) Completion ended with directive: ShellCompDirectiveNoFileComp
```
**Recommendation:** don't regenerate these. Capture `completion <sh>` and `completion <sh> --no-descriptions` from the
release Go binary (built on Linux) as fixtures, embed them with `include_str!`, and add replay cases. The scripts
only work if the Rust binary also implements `__complete` / `__completeNoDesc` (cobra protocol: candidate lines
`name\tdesc`, then `:<directive int>`, plus the stderr line). If shell completion is out of scope, it is still worth keeping the
fixtures, because `completion` appears in every root help text and any user who sources the script will call `__complete`.

## 3. Version line
`showVersion()` (cmd/version.go:27-29) is `fmt.Printf("%s %s (%s) \n", codename, version, intro)`. The **space before `\n` is
literally in the format string**. It is not padding or a formatter quirk. Bytes (68):
`v2node TempVersion (A V2board backend based on modified xray-core) \n`, written to **stdout** with no buffering.
* `version` (and `version anything`) prints it and exits 0.
* `server` prints it **first** (server.go:43), before the config is read. So it appears even when the config is missing
  (every server case has the 68-byte stdout).
* Variables (cmd/version.go:9-13): `version = "TempVersion"` (replaced by ldflags), `codename = "v2node"`, `intro = "A V2board
  backend based on modified xray-core"`.
* Release build (.github/workflows/release.yml:112-124): `version` = tag name (`$GITHUB_REF` field 3, e.g. `v1.2.3`) on
  a `release` event, otherwise the full 40-character commit SHA (`${{ github.sha }}`). Build command:
  `go build -trimpath -ldflags "-X 'github.com/wyx2685/v2node/cmd.version=$version' -s -w -buildid="`, CGO_ENABLED=0 (:93).
  Rust equivalent: `const VERSION: &str = match option_env!("V2NODE_VERSION") { Some(v) => v, None => "TempVersion" };`
  and set `V2NODE_VERSION=$version` in the same workflow steps. Only `version` is ever overridden. The codename stays `v2node`.

## 4. logrus output

### 4.1 Formatter configuration timeline
1. From process start until `serverHandle` calls `SetFormatter` (server.go:46-50): the **default** `TextFormatter{}`
   (L/logger.go:98-102: Out=os.Stderr, Level=Info). The only line logged in that window is cmd.go:16 "Execute command failed".
2. After server.go:46: `TextFormatter{DisableTimestamp:true, DisableQuote:true, PadLevelText:false}`. This is set **after**
   `LoadFromPath`, but before its error is logged, so "Load config file failed" uses the new format.
3. Level: default Info. Set from `Log.Level` (`debug|info|warn|warning|error`; anything else keeps the previous level),
   at server.go:55-64 and on reload at :161-170. Config default Level is `"info"` (conf/conf.go:36).

### 4.2 Plain (non-TTY) server format [verified]
`printPlain` (L/text_formatter.go:174-247): `level=<lvl>`, then ` msg=<message>` (**omitted when the message is empty**,
:183), then the fields **sorted by key** with `slices.Sort` (byte order, :207-212), each as ` key=value`, then `\n`.
Level names come from `Level.String()` (L/logrus.go:18-37): `trace debug info warning error fatal panic`. That is
**`warning`, not `warn`**.
With `DisableQuote` nothing is ever quoted or escaped (:382-386), so spaces, `"`, `=`, tabs and **raw newlines** pass through verbatim.
A multi-line error therefore breaks the line (see server-bad-type.stderr, where the err contains `\n\n`). Keys are written verbatim.
Field values: string/error/Stringer as text; bool `true`; ints decimal; floats `'g'`; nil -> `<nil>` (:319-380).
Field names `msg`, `level`, `time` in Data are renamed to `fields.msg` etc. (`prefixFieldClashes`).
```
level=error msg=Load config file failed err=open config file error: open nope.json: The system cannot find the file specified.
level=error msg=Get node info failed err=decode node params error: unexpected end of JSON input tag=[http://127.0.0.1:18080]-vless:50
level=info msg=Added 3 new users tag=[http://127.0.0.1:18080]-vless:50
level=warning msg=Task nodeInfoMonitor stopped
level=info tag=                 <- WithField("tag","").Info("")
```
`err` sorts before `tag` (byte order), whatever the order in `log.Fields{"tag":..,"err":..}`.
Message construction: `Info(args...)` uses logrus `sprint` = Go `fmt.Sprint` (L/entry.go:557+). Spaces are added only between
two non-string operands: `Info("Xray Core Version: ", "26.10.31")` -> `Xray Core Version: 26.10.31`, and
`Info("a",1,2,"b")` -> `a1 2b`. `Infof`/`Errorf`/`Warningf` use Go `fmt.Sprintf` (`%v` of an error = `err.Error()`, `%d`).
`Error(v.Err)` (api/v2board/panel.go:47) uses the error text as the message, with no fields.

### 4.3 Default formatter (only the cmd.go:16 line) [verified]
`time="2026-12-09T09:46:42+07:00" level=error msg="Execute command failed" err="unknown flag: --port"`
* `time` = local time in RFC3339 (`2006-01-02T15:04:05Z07:00`, L/formatter.go:9), so a UTC host prints `...T09:46:42Z`.
  It always contains `:`, so it is always quoted.
* Quoting rule: a value is quoted with Go `strconv.Quote` if it contains **any** byte outside `[A-Za-z0-9-._/@^+]`
  (L/text_formatter.go:444-483). `msg=simple err=simple` stays unquoted. Empty string -> nothing after `=`.
* The error is quoted twice: cobra already `%q`-ed the argument, and logrus quotes the whole string again:
  `err="unknown command \"a\\u00a0b\" for \"v2node server\""` (trap-037), `"...\n\nDid you mean this?\n\tserver\n"`.
  Non-ASCII printable stays raw inside the quotes (`"héllo wörld"`).
* The replay harness redacts the time as `time="[..]"`.

### 4.4 TTY colour mode (output changes when stderr is a terminal)
`isColored = ForceColors || isTerminal(Out)` (L/text_formatter.go:128-144). The check is done **once per formatter
instance, on its first log call**, against the logger's Out at that moment (`terminalInitOnce`, :109-126). Unix uses
`ioctl TCGETS` (L/terminal_check_unix.go). Windows uses `GetConsoleMode` and also **enables VT processing**
(L/terminal_check_windows.go:12-26). Under systemd (journal socket), Docker without `-t`, pipes or files, Out is not a
terminal and the output is plain. On an interactive terminal it is coloured (`printColored`, :249-306). Verified bytes with ForceColors:
```
\e[31mERRO\e[0m Get node info failed                          \e[31merr\e[0m=x = y "q"<LF>line2\ttab \e[31mtag\e[0m=[http://h]-vless:1
\e[33mWARN\e[0m Task nodeInfoMonitor stopped                 ␠      (no fields: message padded to 44 + 1 trailing space)
\e[2;36mDEBU\e[0m Node info no change                           \e[2;36mtag\e[0m=t
```
Format: `LEVEL4` (truncated upper-case: `PANI FATA ERRO WARN INFO DEBU TRAC`; colours red 31 for error/fatal/panic, yellow
33 for warn, cyan 36 for info, `2;36` for debug, `2;37` for trace, L/level.go:8-37), then `" %-44s "` of the message (Go pads by
**runes**; a longer message gets no padding), then for each sorted key `" " + colour(key) + "=" + value`. Since there is no `level=`/`msg=`
key, the message has one trailing `\n` trimmed. In colour mode values are still quoted per the `DisableQuote` setting (server:
raw). Default formatter on a TTY (the Execute-failed line):
`\e[31mERRO\e[0m[0000] Execute command failed                        \e[31merr\e[0m="unknown flag: --port"` where `[0000]` is
whole seconds since logrus package init (`%04d`, :280).
Port recommendation: implement plain mode exactly. Implement colour mode exactly too (it is small), gated on `isatty(stderr)`
**evaluated once at the first log line after the formatter is installed**. Two quirks follow: (a) the server formatter's
TTY flag is decided by whatever Out is at the first server log line (the log file if `Output` opened, otherwise stderr);
(b) if a reload later switches Output to a file, the cached "terminal" flag stays, so **ANSI codes get written into the
log file**.

### 4.5 Output destination and the SetOutput(nil) bug
Default is **stderr**. If `Log.Output != ""`, the file is opened with `O_CREATE|O_WRONLY|O_APPEND, 0644` (server.go:66-71).
On success, logrus lines go only to the file (server-log-to-file: stderr empty, file holds the lines). The xray core also gets
`ErrorLog = Output` (core/core.go:82-86), so xray writes to the same file through its own handle.
**Bug at startup** (server.go:67-70): on open failure it logs
`level=error msg=Open log file failed, using stdout instead err=open <path>: <os error>` to stderr, then still calls
`log.SetOutput(f)` with `f == (*os.File)(nil)`. Every later logrus line is then replaced by
`Failed to write to log: invalid argument\n` **on stderr** (L/entry.go:394-397; `(*os.File)(nil).Write` returns
`os.ErrInvalid`) [verified]. Nothing goes to stdout, despite the message. The reload path (server.go:172-181) has an `else`
and keeps the old output. Note: on the original's first start xray probably also fails to open that file log, which would lead to the
`failed to create instance` Panic (not verified; it only happens after the panel answers).

### 4.6 Panic level [verified]
`Panic(...)` writes the entry (`level=panic msg=重启失败 err=boom`), then `panic(*Entry)` (L/entry.go:351-354). Panic
is always enabled. The Go runtime then prints to stderr:
`panic: (*logrus.Entry) 0x236ffbde28c0\n\ngoroutine 1 [running]:\n...stack...` and the process **exits with code 2**. `*Entry`
has `String() (string, error)`, which is not a Stringer, so only the pointer is printed. Deferred functions in the panicking
goroutine run (server.go:99 `defer v2core.Close()`). Panic sites: server.go:134 reload failure (`err` field, message
`重启失败`), core/core.go:91 `failed to build custom config`, :126 `failed to create instance` (both with `err`),
common/task/task.go:77 and node/task.go:74 `Reload failed` (no fields; only when ReloadCh is nil). Rust: write the line,
then print something like `panic: (*logrus.Entry) 0x...` + `\n\ngoroutine ...` and `exit(2)`. The pointer and stack cannot be
matched, so tests should only match the first line and the exit code.

### 4.7 Complete list of log lines (v2node code; L=logrus std logger unless noted)
| file:line | level | message | fields |
|---|---|---|---|
| cmd/cmd.go:16 | error | `Execute command failed` (default fmt) | err |
| cmd/server.go:52 | error | `Load config file failed` | err |
| server.go:68, :174 | error | `Open log file failed, using stdout instead` | err |
| server.go:75 | info | `Starting pprof server on :%d` | |
| server.go:77 | error | `pprof server failed` | err |
| server.go:86 | error | `Get node info failed` | err |
| server.go:89 | info | `Got nodes info from server` | |
| server.go:96 / :103 | error | `Start core failed` / `Run nodes failed` | err |
| server.go:106 | info | `Nodes started` | |
| server.go:116 | error | `start watch failed` | err |
| server.go:129 | info | `收到退出信号，正在关闭程序...`, then `os.Exit(0)` (SIGINT/SIGTERM) | |
| server.go:132 / :136 | info | `收到重启信号，正在重新加载配置...` / `重启成功` | |
| server.go:134 | **panic** | `重启失败` | err |
| core/core.go:91 / :126 | **panic** | `failed to build custom config` / `failed to create instance` | err |
| core/core.go:128 | info | `Xray Core Version: ` + core.Version() (e.g. `26.10.31`, X/core/core.go:21-23,62-63) | |
| api/v2board/panel.go:47 | error | `<resty error text>` (OnError hook) | |
| common/task/task.go:50 | error | `Task %s execution error: %v` | |
| task.go:70 | error | `Task %s execution timed out, reloading` | |
| task.go:77, node/task.go:74 | **panic** | `Reload failed` | |
| task.go:99 | warning | `Task %s stopped` (names: nodeInfoMonitor, reportUserTrafficTask, ...) | |
| node/node.go:55 | error | `close controller failed: %v` | |
| node/controller.go:90 | info | `Added %d new users` | tag |
| node/cert.go:22 / :27 | info | `new lego error: ` + err / `renew cert error: ` + err (Sprint) | tag |
| node/task.go:29 / :32 / :44 | info | `Start monitor node status` / `Start report node status` / `Start renew cert` | tag |
| node/task.go:61 / :88 / :100 | error | `Get node info failed` / `Get user list failed` / `Get alive list failed` | err, tag |
| node/task.go:67 | **error** | `Got new node info, reload` | tag |
| node/task.go:77 / :110 | debug | `Node info no change` / `User list no change` | tag |
| node/task.go:121 / :136 | error | `Delete users failed` / `Add users failed` | err, tag |
| node/task.go:145 | info | `%d user deleted, %d user added, %d user modified` | tag |
| node/user.go:25 / :39 / :65 | info (!) | `Report user traffic failed` / `Get online device failed` / `Report online users failed` | err, tag |
| node/user.go:30 | info | `Report %d users traffic` | tag |
| node/user.go:71 | info | `Total %d online users, %d Reported` | tag |

**Not logrus**. These ignore `Log.Level` and `Log.Output` and always go to **stderr**:
* conf/watch.go:31,35,38,42 use the Go std `log` package: `2026/12/09 09:35:04 config file changed, reloading...`,
  `... reload config error: %s`, `... reload config success`, `... File watcher error: %s` (`LstdFlags`, local time). These are
  only emitted with `-w` true (the default). Note `reload config success` is printed even after an error.
* resty's logger (R/util.go:36-57: `log.New(os.Stderr, "", Ldate|Lmicroseconds)`):
  `2026/12/09 09:35:04.367645 WARN RESTY <err>, Attempt 1` and `... ERROR RESTY <err>` (cases-go/F4-user-timeout).
  These appear when RetryCount >= 1 (the default is 1, conf/conf.go:10). The recorded app-cases use `RetryCount: 0`, so they don't show them.
* Go runtime panic traces; cobra texts (section 1).

OS error text is part of many messages and is **Go's** wording, not Rust's: `open nope.json: The system cannot find the
file specified.` (Windows) / `open nope.json: no such file or directory` (Linux), `dial tcp 127.0.0.1:9: connect:
connection refused` (Linux) / `connectex: No connection could be made...` (Windows). Format Go `*PathError` as
`op + " " + path + ": " + strerror_go`. Rust's `io::Error` Display (`... (os error 2)`) must not leak.

## 5. Interleaving with xray output
* **stdout** gets the version line and xray's console error log. **stderr** gets logrus, std-log, resty, cobra errors and panics.
* xray lines (`[Debug] app/log: Logger started`, `[Info] app/dns: DNS: created localhost client`,
  `[Warning] core: Xray 26.10.31 started` from X/core/xray.go:400, `[Info] transport/internet/tcp: listening tcp on ...`)
  are produced by xray's app/log. v2node passes `LogLevel=Log.Level, ErrorLog=Log.Output, AccessLog=Log.Access` (default
  `none`) (core/core.go:82-86, X/infra/conf/log.go). An empty ErrorLog means console type, which goes to
  `log.New(os.Stdout, "", 0)` (X/common/log/logger.go:149-152): no timestamp, `[Severity] content` (X/common/log/log.go:26-27),
  line separator `platform.LineSeparator()` = **`\r\n` on Windows** (X/common/platform/windows.go:8-9), `\n` elsewhere
  (others.go:11-12) (logger.go:93). That is why cases-go stdout.txt lines end in `\r\n` while logrus lines end in `\n`.
* xray writes from its own goroutine through a buffered channel, so the order relative to stderr is **not deterministic**.
  Compare the two streams separately and don't assert the relative order of xray lines.
* In the Rust design these lines come from the embedded Go core process/library. The Rust side must not reformat them. It must
  pass the child's stdout through byte-for-byte (keep the CRLF on Windows) and must not prefix it. When `Log.Output` is set, xray
  writes to the file itself.
* With `Log.Level=debug`, xray also logs `[Debug] app/log: Logger closing` on each core close (reload, shutdown).

## 6. Recommended Rust approach
1. **Hand-written cobra-compatible parser** (≈300 lines) instead of clap. clap cannot reproduce: the `Error:` / usage /
   blank-line layout, stderr usage vs stdout help, exit code 0 on errors, `-h server` = root help, `Unknown help topic`
   without a Flags section, the suggestion rules, pflag's message strings, `-w false` turning into a positional, `ParseBool`
   spellings, combined shorts `-wc x`, `-cx`, `--config=`, last-wins. Model it as: (a) a Find phase emulating `stripFlags`
   with each command's *known* flags (root knows none at Find time), (b) a pflag-style parse of the remainder, (c) help check,
   (d) `Runnable` check -> help, (e) Args validation. Generate help/usage text with the same algorithm (padding 11,
   flag column = longest prefix + 3), or embed the fixed strings from section 1.2 and test them byte-for-byte.
2. **Go-compatible quoting helper**: `go_quote(&[u8])` = strconv.Quote, using Go's `IsPrint` table (generate it from the Go
   toolchain's `unicode` tables, or from Rust `unicode-general-category` with Go's Unicode version). Use it for cobra `%q`,
   for `%#q`, and for the default-formatter value quoting.
3. **Tiny logrus formatter** (no `tracing` default format): a global `Logger { out: Box<dyn Write>, level, formatter:
   Default|Server, tty_once: OnceCell<bool> }` with `entry(fields: BTreeMap<&str, String>)`. Use byte-sorted keys (a BTreeMap
   gives this), omit `msg=` when the message is empty, write each line as **one write() call** under a mutex (logrus holds the lock per
   entry). Implement `Sprint` semantics for multi-arg Info and a Go `%v` for errors. Panic: write, print the panic header,
   `std::process::exit(2)`. Reproduce the SetOutput(nil) bug (an "Out = Invalid" state that prints `Failed to write to log: invalid
   argument\n` to stderr), or document the deliberate deviation in the replay report.
4. Print the version line with an explicit `"{} {} ({}) \n"`, written directly to stdout and flushed before anything else (Go's
   stdout is unbuffered; Rust's `LineWriter` is fine because the line ends in `\n`).
5. Fixtures: capture from the **Linux** release binary (`v2node.exe` gives Windows OS strings and CRLF xray lines):
   `completion {bash,zsh,fish,powershell}[ --no-descriptions]`, the four `completion <sh> --help`, `help help`,
   `__complete` outputs, plus all section 1.3 error cases. Add replay cases for `-h server`, `help foo bar`, `serve`,
   `-w false`, `-w=maybe`, `-c`, `--config`, `---x`, `version extra`, `completion nosh`.

## 7. Trap list
1. Exit code is 0 for every CLI error. Only a panic (2), Explorer mousetrap (1, Windows) and the signal path (0 via os.Exit) differ.
2. Version line has a trailing space: `... xray-core) \n` (format literal).
3. Two logrus formats exist: the Execute-failed line uses the **default** formatter (time, quoting). Server lines use no time
   and no quoting.
4. `level=warning`, not `warn`. Colour mode uses 4-letter `WARN`/`ERRO`/`DEBU`.
5. Fields are byte-sorted (`err` before `tag`). `msg=` is omitted for an empty message. `fields.` prefix on clashes.
6. DisableQuote passes raw newlines and quotes through, so multi-line error values span several lines (server-bad-type).
7. Colour output on a TTY (ANSI, `%-44s` padding, trailing space), decided once per formatter. A later reload to a file keeps the colour codes.
8. `SetOutput(nil)` after a failed open: all later logs become `Failed to write to log: invalid argument` on stderr.
9. Cobra error text includes "Did you mean this?" with tabs/newlines, and it is repeated inside the quoted `err=` value.
10. Usage after an error goes to **stderr**, plus an extra blank line. Help goes to stdout. `help foo` goes to stderr, without Flags.
11. `v2node -h server` / `--help version` show root help. Flags before the subcommand are accepted.
12. Bool `-w` never consumes the next arg: `-w false` gives `unknown command "false" for "v2node server"`.
13. `server extra` reports "unknown command", not "accepts 0 arg(s)" (NoArgs message), and never gives suggestions.
14. `version` ignores extra args. `completion <bad>` prints help, not an error.
15. Go `%q` escaping (U+00A0 -> `\u00a0`, ZWJ -> `\u200d`, printable non-ASCII raw), double-escaped in `err="..."`.
16. Go OS error strings (`open X: no such file or directory`) are embedded in log lines. Don't use Rust io::Error Display.
17. std `log` (watcher) and resty lines bypass logrus level/output and carry local timestamps (`2006/01/02 15:04:05[.000000]`).
18. xray console lines go to **stdout**, end in CRLF on Windows, and are asynchronous. With `Output` set they go to the file.
19. `Report user traffic failed` and similar are logged at **info**. `Got new node info, reload` is logged at **error**.
20. Trap cases 004-013 in app-cases pass `-c missing-input.txt`, so they only exercise "file not found". The prepared
    `.in` configs are never read (generator bug). Don't count them as config-format coverage.
