//! The original's command line: cobra v1.10.2 + pflag v1.0.10 as cmd/*.go configures them,
//! reproduced byte for byte (research: rust/research/cli-logging.md section 1).
//! Every function here follows the Go function of the same name; Go strings are bytes.

use crate::gofmt;

const ROOT_HELP: &str = include_str!("../fixtures/cobra/root-help.txt");
const SERVER_HELP: &str = include_str!("../fixtures/cobra/server-help.txt");
const VERSION_HELP: &str = include_str!("../fixtures/cobra/version-help.txt");
const HELP_HELP: &str = include_str!("../fixtures/cobra/help-help.txt");
const COMPLETION_HELP: &str = include_str!("../fixtures/cobra/completion-help.txt");
const BASH_HELP: &str = include_str!("../fixtures/cobra/completion-bash-help.txt");
const ZSH_HELP: &str = include_str!("../fixtures/cobra/completion-zsh-help.txt");
const FISH_HELP: &str = include_str!("../fixtures/cobra/completion-fish-help.txt");
const POWERSHELL_HELP: &str = include_str!("../fixtures/cobra/completion-powershell-help.txt");
const ROOT_USAGE_NOFLAGS: &str = include_str!("../fixtures/cobra/root-usage-noflags.txt");
const COMPLETE_USAGE: &str = "Usage:\n  v2node __complete [command-line]\n\nAliases:\n  __complete, __completeNoDesc\n\nFlags:\n  -h, --help   help for __complete\n";

const SCRIPTS: [(&str, &str); 8] = [
    (
        "bash",
        include_str!("../fixtures/cobra/completion-bash.txt"),
    ),
    (
        "bash-nodesc",
        include_str!("../fixtures/cobra/completion-bash-nodesc.txt"),
    ),
    ("zsh", include_str!("../fixtures/cobra/completion-zsh.txt")),
    (
        "zsh-nodesc",
        include_str!("../fixtures/cobra/completion-zsh-nodesc.txt"),
    ),
    (
        "fish",
        include_str!("../fixtures/cobra/completion-fish.txt"),
    ),
    (
        "fish-nodesc",
        include_str!("../fixtures/cobra/completion-fish-nodesc.txt"),
    ),
    (
        "powershell",
        include_str!("../fixtures/cobra/completion-powershell.txt"),
    ),
    (
        "powershell-nodesc",
        include_str!("../fixtures/cobra/completion-powershell-nodesc.txt"),
    ),
];

pub const DEFAULT_CONFIG: &str = "/etc/v2node/config.json";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Id {
    Root,
    Server,
    Version,
    Help,
    Completion,
    Bash,
    Zsh,
    Fish,
    Powershell,
    Complete,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArgsRule {
    /// `Args == nil`: `legacyArgs` at Find time, anything at run time.
    Legacy,
    NoArgs,
    MinOne,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Key {
    Help,
    Config,
    Watch,
    NoDescriptions,
}

pub(crate) struct Flag {
    pub(crate) key: Key,
    pub(crate) long: &'static str,
    pub(crate) short: Option<u8>,
    pub(crate) boolean: bool,
}

pub(crate) const HELP_FLAG: Flag = Flag {
    key: Key::Help,
    long: "help",
    short: Some(b'h'),
    boolean: true,
};
pub(crate) const SERVER_FLAGS: [Flag; 2] = [
    Flag {
        key: Key::Config,
        long: "config",
        short: Some(b'c'),
        boolean: false,
    },
    Flag {
        key: Key::Watch,
        long: "watch",
        short: Some(b'w'),
        boolean: true,
    },
];
pub(crate) const SHELL_FLAGS: [Flag; 1] = [Flag {
    key: Key::NoDescriptions,
    long: "no-descriptions",
    short: None,
    boolean: true,
}];

impl Id {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Id::Root => "v2node",
            Id::Server => "server",
            Id::Version => "version",
            Id::Help => "help",
            Id::Completion => "completion",
            Id::Bash => "bash",
            Id::Zsh => "zsh",
            Id::Fish => "fish",
            Id::Powershell => "powershell",
            Id::Complete => "__complete",
        }
    }

    fn path(self) -> String {
        match self {
            Id::Root => "v2node".into(),
            Id::Bash | Id::Zsh | Id::Fish | Id::Powershell => {
                format!("v2node completion {}", self.name())
            }
            other => format!("v2node {}", other.name()),
        }
    }

    /// `c.commands`, in registration order (server.go, version.go init; then help, completion).
    pub(crate) fn subs(self, with_complete: bool) -> &'static [Id] {
        match self {
            Id::Root if with_complete => &[
                Id::Server,
                Id::Version,
                Id::Help,
                Id::Completion,
                Id::Complete,
            ],
            Id::Root => &[Id::Server, Id::Version, Id::Help, Id::Completion],
            Id::Completion => &[Id::Bash, Id::Zsh, Id::Fish, Id::Powershell],
            _ => &[],
        }
    }

    fn matches(self, word: &[u8]) -> bool {
        word == self.name().as_bytes() || (self == Id::Complete && word == b"__completeNoDesc")
    }

    /// The flags known before `execute` adds `-h/--help`.
    pub(crate) fn find_flags(self) -> &'static [Flag] {
        match self {
            Id::Server => &SERVER_FLAGS,
            Id::Bash | Id::Zsh | Id::Fish | Id::Powershell => &SHELL_FLAGS,
            _ => &[],
        }
    }

    fn args_rule(self) -> ArgsRule {
        match self {
            Id::Root | Id::Version | Id::Help => ArgsRule::Legacy,
            Id::Complete => ArgsRule::MinOne,
            _ => ArgsRule::NoArgs,
        }
    }

    fn runnable(self) -> bool {
        !matches!(self, Id::Root | Id::Completion)
    }

    fn help(self) -> &'static str {
        match self {
            Id::Root => ROOT_HELP,
            Id::Server => SERVER_HELP,
            Id::Version => VERSION_HELP,
            Id::Help => HELP_HELP,
            Id::Completion => COMPLETION_HELP,
            Id::Bash => BASH_HELP,
            Id::Zsh => ZSH_HELP,
            Id::Fish => FISH_HELP,
            Id::Powershell => POWERSHELL_HELP,
            Id::Complete => COMPLETE_USAGE,
        }
    }

    /// `UsageString()`: the help text from its `Usage:` line on.
    fn usage(self) -> &'static str {
        let help = self.help();
        if help.starts_with("Usage:\n") {
            return help;
        }
        help.find("\nUsage:\n").map_or(help, |i| &help[i + 1..])
    }
}

fn is_bool(flag: &Flag) -> bool {
    flag.boolean
}

pub(crate) fn lookup_long<'a>(flags: &'a [Flag], help: bool, name: &[u8]) -> Option<&'a Flag> {
    flags
        .iter()
        .chain(help.then_some(&HELP_FLAG))
        .find(|f| f.long.as_bytes() == name)
}

pub(crate) fn lookup_short(flags: &[Flag], help: bool, c: u8) -> Option<&Flag> {
    flags
        .iter()
        .chain(help.then_some(&HELP_FLAG))
        .find(|f| f.short == Some(c))
}

fn has_no_opt_def_val(name: &[u8], flags: &[Flag]) -> bool {
    lookup_long(flags, false, name).is_some_and(is_bool)
}

fn short_has_no_opt_def_val(name: &[u8], flags: &[Flag]) -> bool {
    name.first()
        .and_then(|&c| lookup_short(flags, false, c))
        .is_some_and(is_bool)
}

/// cobra `stripFlags`.
pub(crate) fn strip_flags(args: &[Vec<u8>], c: Id) -> Vec<Vec<u8>> {
    let flags = c.find_flags();
    let mut commands = Vec::new();
    let mut args = args;
    while let Some((s, rest)) = args.split_first() {
        args = rest;
        let takes_value =
            (s.starts_with(b"--") && !s.contains(&b'=') && !has_no_opt_def_val(&s[2..], flags))
                || (s.starts_with(b"-")
                    && !s.contains(&b'=')
                    && s.len() == 2
                    && !short_has_no_opt_def_val(&s[1..], flags));
        if s.as_slice() == b"--" {
            break;
        } else if takes_value {
            if args.len() <= 1 {
                break;
            }
            args = &args[1..];
        } else if !s.is_empty() && !s.starts_with(b"-") {
            commands.push(s.clone());
        }
    }
    commands
}

/// cobra `argsMinusFirstX`, with the flags of `c`.
fn args_minus_first_x(args: &[Vec<u8>], x: &[u8], c: Id) -> Vec<Vec<u8>> {
    let flags = c.find_flags();
    let mut pos = 0;
    while pos < args.len() {
        let s = &args[pos];
        if s.as_slice() == b"--" {
            break;
        }
        let takes_value =
            (s.starts_with(b"--") && !s.contains(&b'=') && !has_no_opt_def_val(&s[2..], flags))
                || (s.starts_with(b"-")
                    && !s.contains(&b'=')
                    && s.len() == 2
                    && !short_has_no_opt_def_val(&s[1..], flags));
        if takes_value {
            pos += 2;
            continue;
        }
        if !s.starts_with(b"-") && s.as_slice() == x {
            let mut out = args[..pos].to_vec();
            out.extend_from_slice(&args[pos + 1..]);
            return out;
        }
        pos += 1;
    }
    args.to_vec()
}

fn inner_find(c: Id, args: Vec<Vec<u8>>, with_complete: bool) -> (Id, Vec<Vec<u8>>) {
    let stripped = strip_flags(&args, c);
    let Some(next) = stripped.first() else {
        return (c, args);
    };
    match c.subs(with_complete).iter().find(|s| s.matches(next)) {
        Some(&sub) => {
            let rest = args_minus_first_x(&args, next, c);
            inner_find(sub, rest, with_complete)
        }
        None => (c, args),
    }
}

/// cobra `Command.Find` from the root. `with_complete`: whether `__complete` is a command
/// (only while it is the command being run, `initCompleteCmd`).
pub(crate) fn find(args: &[Vec<u8>], with_complete: bool) -> (Id, Vec<Vec<u8>>, Option<Vec<u8>>) {
    let (cmd, rest) = inner_find(Id::Root, args.to_vec(), with_complete);
    let mut err = None;
    if cmd.args_rule() == ArgsRule::Legacy && !cmd.subs(false).is_empty() && cmd == Id::Root {
        let stripped = strip_flags(&rest, cmd);
        if let Some(first) = stripped.first() {
            let mut e = b"unknown command ".to_vec();
            e.extend_from_slice(&gofmt::quote(first));
            e.extend_from_slice(b" for \"v2node\"");
            e.extend_from_slice(&find_suggestions(first));
            err = Some(e);
        }
    }
    (cmd, rest, err)
}

/// cobra `ld` with `ignoreCase`: byte-wise Levenshtein distance.
fn ld(s: &[u8], t: &[u8]) -> usize {
    let (s, t) = (gofmt::to_lower(s), gofmt::to_lower(t));
    let mut prev: Vec<usize> = (0..=t.len()).collect();
    for i in 1..=s.len() {
        let mut cur = vec![i; t.len() + 1];
        for j in 1..=t.len() {
            cur[j] = if s[i - 1] == t[j - 1] {
                prev[j - 1]
            } else {
                prev[j].min(cur[j - 1]).min(prev[j - 1]) + 1
            };
        }
        prev = cur;
    }
    prev[t.len()]
}

/// cobra `findSuggestions` on the root (`SuggestionsMinimumDistance` 2). `help` is not an
/// available command; `__complete` is hidden.
fn find_suggestions(arg: &[u8]) -> Vec<u8> {
    let lower = gofmt::to_lower(arg);
    let suggestions: Vec<&str> = [Id::Server, Id::Version, Id::Completion]
        .iter()
        .map(|c| c.name())
        .filter(|name| {
            ld(arg, name.as_bytes()) <= 2 || gofmt::to_lower(name.as_bytes()).starts_with(&lower)
        })
        .collect();
    let mut out = Vec::new();
    if !suggestions.is_empty() {
        out.extend_from_slice(b"\n\nDid you mean this?\n");
        for s in suggestions {
            out.push(b'\t');
            out.extend_from_slice(s.as_bytes());
            out.push(b'\n');
        }
    }
    out
}

#[derive(Default)]
pub(crate) struct Values {
    help: bool,
    config: Option<Vec<u8>>,
    watch: Option<bool>,
    no_descriptions: bool,
    /// pflag `Changed`, in the order set.
    pub(crate) changed: Vec<Key>,
}

/// Go `strconv.ParseBool`.
fn parse_bool(v: &[u8]) -> Option<bool> {
    match v {
        b"1" | b"t" | b"T" | b"TRUE" | b"true" | b"True" => Some(true),
        b"0" | b"f" | b"F" | b"FALSE" | b"false" | b"False" => Some(false),
        _ => None,
    }
}

fn set(values: &mut Values, flag: &Flag, value: &[u8]) -> Result<(), Vec<u8>> {
    if is_bool(flag) {
        let Some(b) = parse_bool(value) else {
            let name = match flag.short {
                Some(c) => format!("-{}, --{}", c as char, flag.long),
                None => format!("--{}", flag.long),
            };
            let mut e = b"invalid argument ".to_vec();
            e.extend_from_slice(&gofmt::quote(value));
            e.extend_from_slice(b" for ");
            e.extend_from_slice(&gofmt::quote(name.as_bytes()));
            e.extend_from_slice(b" flag: strconv.ParseBool: parsing ");
            e.extend_from_slice(&gofmt::quote(value));
            e.extend_from_slice(b": invalid syntax");
            return Err(e);
        };
        match flag.key {
            Key::Help => values.help = b,
            Key::Watch => values.watch = Some(b),
            Key::NoDescriptions => values.no_descriptions = b,
            Key::Config => {}
        }
    } else if flag.key == Key::Config {
        values.config = Some(value.to_vec());
    }
    values.changed.push(flag.key);
    Ok(())
}

/// The rune pflag prints for a shorthand byte: `string(c)` of a byte, then its first byte.
fn shorthand_rune(c: u8) -> char {
    match c {
        0..=0x7F => c as char,
        0x80..=0xBF => '\u{c2}',
        _ => '\u{c3}',
    }
}

fn shorthand_error(prefix: &[u8], c: u8, shorthands: &[u8]) -> Vec<u8> {
    let mut e = prefix.to_vec();
    e.extend_from_slice(&gofmt::quote_rune(shorthand_rune(c)));
    e.extend_from_slice(b" in -");
    e.extend_from_slice(shorthands);
    e
}

/// pflag `FlagSet.Parse` (interspersed, ContinueOnError) with the flags of `c` plus `-h/--help`.
pub(crate) fn parse_flags(c: Id, args: &[Vec<u8>]) -> Result<(Values, Vec<Vec<u8>>), Vec<u8>> {
    let flags = c.find_flags();
    let mut values = Values::default();
    let mut positional = Vec::new();
    let mut args = args;
    while let Some((s, rest)) = args.split_first() {
        args = rest;
        if s.is_empty() || s[0] != b'-' || s.len() == 1 {
            positional.push(s.clone());
            continue;
        }
        if s[1] == b'-' {
            if s.len() == 2 {
                positional.extend_from_slice(args);
                break;
            }
            let name = &s[2..];
            if name[0] == b'-' || name[0] == b'=' {
                let mut e = b"bad flag syntax: ".to_vec();
                e.extend_from_slice(s);
                return Err(e);
            }
            let (name, inline) = match name.iter().position(|&b| b == b'=') {
                Some(i) => (&name[..i], Some(&name[i + 1..])),
                None => (name, None),
            };
            let Some(flag) = lookup_long(flags, true, name) else {
                let mut e = b"unknown flag: --".to_vec();
                e.extend_from_slice(name);
                return Err(e);
            };
            let value: Vec<u8> = if let Some(v) = inline {
                v.to_vec()
            } else if is_bool(flag) {
                b"true".to_vec()
            } else if let Some((v, rest)) = args.split_first() {
                args = rest;
                v.clone()
            } else {
                let mut e = b"flag needs an argument: --".to_vec();
                e.extend_from_slice(name);
                return Err(e);
            };
            set(&mut values, flag, &value)?;
        } else {
            // parseShortArg: every shorthand is parsed against the same remaining args.
            let original = args;
            let mut shorthands = &s[1..];
            while !shorthands.is_empty() {
                if shorthands.starts_with(b"test.") {
                    break;
                }
                let ch = shorthands[0];
                let Some(flag) = lookup_short(flags, true, ch) else {
                    return Err(shorthand_error(b"unknown shorthand flag: ", ch, shorthands));
                };
                let value: Vec<u8>;
                let mut next: &[u8] = &shorthands[1..];
                if shorthands.len() > 2 && shorthands[1] == b'=' {
                    value = shorthands[2..].to_vec();
                    next = b"";
                } else if is_bool(flag) {
                    value = b"true".to_vec();
                } else if shorthands.len() > 1 {
                    value = shorthands[1..].to_vec();
                    next = b"";
                } else if let Some((v, rest)) = original.split_first() {
                    value = v.clone();
                    args = rest;
                } else {
                    return Err(shorthand_error(b"flag needs an argument: ", ch, shorthands));
                }
                set(&mut values, flag, &value)?;
                shorthands = next;
            }
        }
    }
    Ok((values, positional))
}

/// One piece of what the original prints, in order.
pub enum Piece {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    /// `log.WithField("err", err).Error("Execute command failed")` (cmd/cmd.go:16).
    ExecuteFailed(Vec<u8>),
}

pub enum Outcome {
    /// Everything the original prints; it exits 0.
    Done(Vec<Piece>),
    /// `serverHandle` with these flags.
    Server { config: Vec<u8>, watch: bool },
    /// `version`: `showVersion()`.
    Version,
}

fn failed(c: Id, err: Vec<u8>) -> Outcome {
    let mut line = b"Error: ".to_vec();
    line.extend_from_slice(&err);
    line.push(b'\n');
    let mut usage = c.usage().as_bytes().to_vec();
    usage.push(b'\n');
    Outcome::Done(vec![
        Piece::Stderr(line),
        Piece::Stderr(usage),
        Piece::ExecuteFailed(err),
    ])
}

fn help(c: Id) -> Outcome {
    Outcome::Done(vec![Piece::Stdout(c.help().as_bytes().to_vec())])
}

/// cobra `ExecuteC` on `os.Args[1:]`.
pub fn execute(args: &[Vec<u8>]) -> Outcome {
    let (cmd, rest, err) = find(args, true);
    if let Some(err) = err {
        let mut line = b"Error: ".to_vec();
        line.extend_from_slice(&err);
        line.push(b'\n');
        let run = format!("Run '{} --help' for usage.\n", cmd.path()).into_bytes();
        return Outcome::Done(vec![
            Piece::Stderr(line),
            Piece::Stderr(run),
            Piece::ExecuteFailed(err),
        ]);
    }
    if cmd == Id::Complete {
        // DisableFlagParsing: every argument is the command line to complete.
        if rest.is_empty() {
            return failed(cmd, b"requires at least 1 arg(s), only received 0".to_vec());
        }
        let no_desc = strip_flags(args, Id::Root)
            .first()
            .is_some_and(|w| w.as_slice() == b"__completeNoDesc");
        return crate::complete::run(&rest, no_desc);
    }
    let (values, positional) = match parse_flags(cmd, &rest) {
        Ok(parsed) => parsed,
        Err(e) => return failed(cmd, e),
    };
    if values.help || !cmd.runnable() {
        return help(cmd);
    }
    if cmd.args_rule() == ArgsRule::NoArgs
        && let Some(first) = positional.first()
    {
        let mut e = b"unknown command ".to_vec();
        e.extend_from_slice(&gofmt::quote(first));
        e.extend_from_slice(format!(" for \"{}\"", cmd.path()).as_bytes());
        return failed(cmd, e);
    }
    match cmd {
        Id::Server => Outcome::Server {
            config: values
                .config
                .unwrap_or_else(|| DEFAULT_CONFIG.as_bytes().to_vec()),
            watch: values.watch.unwrap_or(true),
        },
        Id::Version => Outcome::Version,
        Id::Help => help_topic(&positional),
        Id::Bash | Id::Zsh | Id::Fish | Id::Powershell => {
            let key = if values.no_descriptions {
                format!("{}-nodesc", cmd.name())
            } else {
                cmd.name().to_string()
            };
            let script = SCRIPTS
                .iter()
                .find(|(k, _)| *k == key)
                .map_or("", |(_, s)| s);
            Outcome::Done(vec![Piece::Stdout(script.as_bytes().to_vec())])
        }
        Id::Root | Id::Completion | Id::Complete => help(cmd),
    }
}

/// The `help` command's Run: `__complete` is not a command here.
fn help_topic(args: &[Vec<u8>]) -> Outcome {
    let (cmd, _, err) = find(args, false);
    if err.is_some() {
        let mut line = b"Unknown help topic ".to_vec();
        line.extend_from_slice(&gofmt::quote_slice_sharp(args));
        line.push(b'\n');
        let usage = ROOT_USAGE_NOFLAGS
            .split_once('\n')
            .map_or("", |(_, rest)| rest);
        return Outcome::Done(vec![
            Piece::Stderr(line),
            Piece::Stderr(usage.as_bytes().to_vec()),
        ]);
    }
    help(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<Vec<u8>> {
        words.iter().map(|w| w.as_bytes().to_vec()).collect()
    }

    fn err_of(words: &[&str]) -> String {
        match execute(&argv(words)) {
            Outcome::Done(pieces) => pieces
                .into_iter()
                .find_map(|p| match p {
                    Piece::ExecuteFailed(e) => Some(String::from_utf8_lossy(&e).into_owned()),
                    _ => None,
                })
                .unwrap_or_default(),
            _ => String::new(),
        }
    }

    #[test]
    fn routes_server() {
        for words in [
            &["server"][..],
            &["-c", "x", "server"],
            &["server", "-wc", "x"],
            &["server", "--config=x"],
            &["server", "-cx"],
        ] {
            assert!(
                matches!(execute(&argv(words)), Outcome::Server { .. }),
                "{words:?}"
            );
        }
        match execute(&argv(&["server", "-c", "a", "--config", "b", "-w=false"])) {
            Outcome::Server { config, watch } => {
                assert_eq!(config, b"b");
                assert!(!watch);
            }
            _ => panic!("not server"),
        }
    }

    #[test]
    fn error_texts() {
        assert_eq!(err_of(&["server", "--port", "1"]), "unknown flag: --port");
        assert_eq!(
            err_of(&["server", "-x"]),
            "unknown shorthand flag: 'x' in -x"
        );
        assert_eq!(
            err_of(&["server", "-wx"]),
            "unknown shorthand flag: 'x' in -x"
        );
        assert_eq!(
            err_of(&["server", "-c"]),
            "flag needs an argument: 'c' in -c"
        );
        assert_eq!(
            err_of(&["server", "--config"]),
            "flag needs an argument: --config"
        );
        assert_eq!(err_of(&["server", "---x"]), "bad flag syntax: ---x");
        assert_eq!(
            err_of(&["server", "-w", "false"]),
            "unknown command \"false\" for \"v2node server\""
        );
        assert_eq!(
            err_of(&["server", "-w="]),
            "unknown shorthand flag: '=' in -="
        );
        assert_eq!(
            err_of(&["serve"]),
            "unknown command \"serve\" for \"v2node\"\n\nDid you mean this?\n\tserver\n"
        );
        assert_eq!(err_of(&["x"]), "unknown command \"x\" for \"v2node\"");
        assert_eq!(
            err_of(&["c"]),
            "unknown command \"c\" for \"v2node\"\n\nDid you mean this?\n\tcompletion\n"
        );
        assert_eq!(
            err_of(&["server", "-w=maybe"]),
            "invalid argument \"maybe\" for \"-w, --watch\" flag: strconv.ParseBool: parsing \"maybe\": invalid syntax"
        );
        assert_eq!(
            err_of(&["__complete"]),
            "requires at least 1 arg(s), only received 0"
        );
    }

    #[test]
    fn help_routes() {
        for (words, want) in [
            (&["-h", "server"][..], ROOT_HELP),
            (&["server", "-h"], SERVER_HELP),
            (&["help", "server"], SERVER_HELP),
            (&["completion", "nosh"], COMPLETION_HELP),
            (&["--", "server"], ROOT_HELP),
            (&[""], ROOT_HELP),
        ] {
            match execute(&argv(words)) {
                Outcome::Done(p) => match &p[..] {
                    [Piece::Stdout(out)] => assert_eq!(out, want.as_bytes(), "{words:?}"),
                    _ => panic!("{words:?}"),
                },
                _ => panic!("{words:?}"),
            }
        }
        assert!(
            Id::Server
                .usage()
                .starts_with("Usage:\n  v2node server [flags]")
        );
    }
}
