//! cobra's hidden `__complete` / `__completeNoDesc` command (completions.go, cobra v1.10.2):
//! what the shell scripts from `v2node completion <shell>` call on every <TAB>.

use crate::cobra::{self, Flag, Id, Key, Outcome, Piece};

const DEFAULT: u8 = 0;
const NO_FILE_COMP: u8 = 4;

/// `Short` of each command, as the completions describe it.
fn short(c: Id) -> String {
    match c {
        Id::Server => "Run v2node server".into(),
        Id::Version => "Print version info".into(),
        Id::Help => "Help about any command".into(),
        Id::Completion => "Generate the autocompletion script for the specified shell".into(),
        Id::Bash | Id::Zsh | Id::Fish | Id::Powershell => {
            format!("Generate the autocompletion script for {}", c.name())
        }
        Id::Root | Id::Complete => String::new(),
    }
}

/// `flag.Usage`; `-h/--help` is "help for <name>".
fn usage(f: &Flag, c: Id) -> String {
    match f.key {
        Key::Help => format!("help for {}", c.name()),
        Key::Config => "config file path".into(),
        Key::Watch => "watch file path change".into(),
        Key::NoDescriptions => "disable completion descriptions".into(),
    }
}

/// The flags of `c` with `-h/--help`, in pflag's `VisitAll` order (sorted by name). The server's
/// flags are persistent, but it has no children, so none is inherited anywhere.
fn flags(c: Id) -> Vec<&'static Flag> {
    let mut all: Vec<&'static Flag> = c.find_flags().iter().collect();
    all.push(&cobra::HELP_FLAG);
    all.sort_by_key(|f| f.long);
    all
}

/// cobra `findFlag`: a one-letter name is a shorthand.
fn find_flag(c: Id, name: &[u8]) -> Option<&'static Flag> {
    match name {
        [ch] => cobra::lookup_short(c.find_flags(), true, *ch),
        _ => cobra::lookup_long(c.find_flags(), true, name),
    }
}

/// cobra `isFlagArg`.
fn is_flag_arg(a: &[u8]) -> bool {
    (a.len() >= 3 && a.starts_with(b"--")) || (a.len() >= 2 && a[0] == b'-' && a[1] != b'-')
}

/// Go `%v` of a `[]string`.
fn go_slice(args: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"[".to_vec();
    out.extend_from_slice(&args.join(&b' '));
    out.push(b']');
    out
}

/// `CompletionWithDesc`.
fn with_desc(name: &str, desc: &str) -> Vec<u8> {
    format!("{name}\t{desc}").into_bytes()
}

/// cobra `getFlagNameCompletions`.
fn flag_names(f: &Flag, c: Id, to_complete: &[u8], out: &mut Vec<Vec<u8>>) {
    let long = format!("--{}", f.long);
    if long.as_bytes().starts_with(to_complete) {
        out.push(with_desc(&long, &usage(f, c)));
    }
    if let Some(s) = f.short {
        let short = format!("-{}", s as char);
        if short.as_bytes().starts_with(to_complete) {
            out.push(with_desc(&short, &usage(f, c)));
        }
    }
}

/// `c.Commands()` (sorted) that completion offers: available ones, and the root's help command.
fn sub_commands(c: Id) -> Vec<Id> {
    let mut subs: Vec<Id> = c
        .subs(false)
        .iter()
        .copied()
        .filter(|s| *s != Id::Complete)
        .collect();
    subs.sort_by_key(|s| s.name());
    subs
}

/// cobra `checkIfFlagCompletion`: the flag whose value is being completed, the arguments without
/// it, what is left to complete, and a `flagCompError`.
type FlagCheck = (
    Option<&'static Flag>,
    Vec<Vec<u8>>,
    Vec<u8>,
    Option<Vec<u8>>,
);

fn check_if_flag_completion(c: Id, args: &[Vec<u8>], last: &[u8]) -> FlagCheck {
    if c == Id::Complete {
        return (None, args.to_vec(), last.to_vec(), None);
    }
    let mut name: &[u8] = b"";
    let mut trimmed = args.to_vec();
    let mut with_equal = false;
    let mut last_arg = last;
    if last.first() == Some(&b'-') {
        let Some(i) = last.iter().position(|&b| b == b'=') else {
            return (None, args.to_vec(), last.to_vec(), None);
        };
        name = if last[..i].starts_with(b"--") {
            &last[2..i]
        } else {
            &last[i - 1..i]
        };
        last_arg = &last[i + 1..];
        with_equal = true;
    }
    if name.is_empty()
        && let Some(prev) = args.last()
        && is_flag_arg(prev)
        && !prev.contains(&b'=')
    {
        name = if prev.starts_with(b"--") {
            &prev[2..]
        } else {
            &prev[prev.len() - 1..]
        };
        trimmed.pop();
    }
    if name.is_empty() {
        return (None, trimmed, last_arg.to_vec(), None);
    }
    let Some(flag) = find_flag(c, name) else {
        let mut e = format!("Subcommand '{}' does not support flag '", c.name()).into_bytes();
        e.extend_from_slice(name);
        e.push(b'\'');
        return (None, args.to_vec(), last.to_vec(), Some(e));
    };
    if !with_equal && flag.boolean {
        return (None, args.to_vec(), last_arg.to_vec(), None);
    }
    (Some(flag), trimmed, last_arg.to_vec(), None)
}

/// The default help command's `ValidArgsFunction`.
fn help_args(args: &[Vec<u8>], to_complete: &[u8]) -> Vec<Vec<u8>> {
    let (c, _, err) = cobra::find(args, true);
    if err.is_some() {
        return Vec::new();
    }
    sub_commands(c)
        .into_iter()
        .filter(|s| s.name().as_bytes().starts_with(to_complete))
        .map(|s| with_desc(s.name(), &short(s)))
        .collect()
}

/// cobra `getCompletions`: completions, directive, and the error it reports.
fn get_completions(args: &[Vec<u8>]) -> (Vec<Vec<u8>>, u8, Option<Vec<u8>>) {
    let (to_complete, trimmed) = args
        .split_last()
        .map_or((&[][..], &[][..]), |(l, t)| (&l[..], t));
    let (c, found_args, err) = cobra::find(trimmed, true);
    if err.is_some() {
        let mut e = b"unable to find a command for arguments: ".to_vec();
        e.extend_from_slice(&go_slice(trimmed));
        return (Vec::new(), DEFAULT, Some(e));
    }
    // `__complete` itself disables flag parsing.
    let disabled = c == Id::Complete;
    let (flag, mut final_args, to_complete, flag_err) =
        check_if_flag_completion(c, &found_args, to_complete);

    let mut flag_completion = true;
    let mut changed: Vec<Key> = Vec::new();
    if !disabled {
        let mut with_dash = final_args.clone();
        with_dash.push(b"--".to_vec());
        let new_count = cobra::parse_flags(c, &with_dash).map_or(0, |(_, p)| p.len());
        match cobra::parse_flags(c, &final_args) {
            Err(e) => {
                let mut m = b"Error while parsing flags from args ".to_vec();
                m.extend_from_slice(&go_slice(&final_args));
                m.extend_from_slice(b": ");
                m.extend_from_slice(&e);
                return (Vec::new(), DEFAULT, Some(m));
            }
            Ok((values, positional)) => {
                if new_count > positional.len() {
                    flag_completion = false;
                }
                changed = values.changed;
                final_args = positional;
            }
        }
    }
    // Every flagErr is a flagCompError: ignored only when flag completion is off.
    if let Some(e) = flag_err
        && flag_completion
    {
        return (Vec::new(), DEFAULT, Some(e));
    }
    if changed.contains(&Key::Help) {
        return (Vec::new(), NO_FILE_COMP, None);
    }

    let mut completions = Vec::new();
    let mut directive;
    if flag.is_none()
        && to_complete.first() == Some(&b'-')
        && !to_complete.contains(&b'=')
        && flag_completion
    {
        for f in flags(c) {
            if !changed.contains(&f.key) {
                flag_names(f, c, &to_complete, &mut completions);
            }
        }
        directive = NO_FILE_COMP;
        if !disabled {
            return (completions, directive, None);
        }
    } else {
        directive = DEFAULT;
        if flag.is_none() {
            // Local, non-persistent flags: the server's are persistent.
            let local = changed
                .iter()
                .any(|k| matches!(k, Key::Help | Key::NoDescriptions));
            if final_args.is_empty() && !local {
                for s in sub_commands(c) {
                    if s.name().as_bytes().starts_with(&to_complete) {
                        completions.push(with_desc(s.name(), &short(s)));
                    }
                    directive = NO_FILE_COMP;
                }
            }
        }
    }

    // No flag has a completion function; the help, completion and shell commands have a
    // ValidArgsFunction.
    if flag.is_none() || !flag_completion {
        match c {
            Id::Help => {
                completions.extend(help_args(&final_args, &to_complete));
                directive = NO_FILE_COMP;
            }
            Id::Completion | Id::Bash | Id::Zsh | Id::Fish | Id::Powershell => {
                directive = NO_FILE_COMP;
            }
            Id::Root | Id::Server | Id::Version | Id::Complete => {}
        }
    }
    (completions, directive, None)
}

fn directive_name(d: u8) -> &'static str {
    match d {
        NO_FILE_COMP => "ShellCompDirectiveNoFileComp",
        _ => "ShellCompDirectiveDefault",
    }
}

/// cobra `getEnvConfig(cmd, "COMPLETION_DESCRIPTIONS")`.
fn descriptions_env() -> Option<bool> {
    let mut v = std::env::var_os("V2NODE_COMPLETION_DESCRIPTIONS").unwrap_or_default();
    if v.is_empty() {
        v = std::env::var_os("COBRA_COMPLETION_DESCRIPTIONS").unwrap_or_default();
    }
    match v.to_str()? {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// `CompDebug(msg, true)`: appended to `$BASH_COMP_DEBUG_FILE` when set, and printed.
fn comp_debug(msg: &[u8]) -> Vec<u8> {
    let mut line = b"[Debug] ".to_vec();
    line.extend_from_slice(msg);
    if let Some(path) = std::env::var_os("BASH_COMP_DEBUG_FILE").filter(|p| !p.is_empty()) {
        let mut o = std::fs::OpenOptions::new();
        o.append(true).create(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o644);
        if let Ok(mut f) = o.open(path) {
            let _ = std::io::Write::write_all(&mut f, &line);
        }
    }
    line
}

/// The `__complete` command's Run.
pub fn run(args: &[Vec<u8>], called_no_desc: bool) -> Outcome {
    let (completions, directive, err) = get_completions(args);
    let mut pieces = Vec::new();
    if let Some(e) = err {
        let mut msg = b"[Error] ".to_vec();
        msg.extend_from_slice(&e);
        msg.push(b'\n');
        pieces.push(Piece::Stderr(comp_debug(&msg)));
    }
    let no_desc = called_no_desc || descriptions_env() == Some(false);
    let mut out = Vec::new();
    for comp in completions {
        let mut c: &[u8] = &comp;
        if no_desc {
            c = c.split(|&b| b == b'\t').next().unwrap_or_default();
        }
        c = c.split(|&b| b == b'\n').next().unwrap_or_default();
        out.extend_from_slice(c.trim_ascii());
        out.push(b'\n');
    }
    out.extend_from_slice(format!(":{directive}\n").as_bytes());
    pieces.push(Piece::Stdout(out));
    pieces.push(Piece::Stderr(
        format!(
            "Completion ended with directive: {}\n",
            directive_name(directive)
        )
        .into_bytes(),
    ));
    Outcome::Done(pieces)
}
