mod cli;
mod cobra;
mod complete;
mod conf;
mod core;
mod gofmt;
mod gojson;
mod logrus;
mod original;
mod panel;
mod server;
mod units;
mod watch;

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

/// cmd/version.go: `version` is set at release time (`-X ...cmd.version=`), here from the build env.
const VERSION: &str = match option_env!("V2NODE_VERSION") {
    Some(v) => v,
    None => "TempVersion",
};

/// `showVersion()`: the space before the newline is in the original's format string.
pub fn version_line() -> String {
    format!("v2node {VERSION} (A V2board backend based on modified xray-core) \n")
}

#[cfg(unix)]
fn bytes(arg: &OsString) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    arg.as_bytes().to_vec()
}

#[cfg(not(unix))]
fn bytes(arg: &OsString) -> Vec<u8> {
    arg.to_string_lossy().into_owned().into_bytes()
}

/// The command line in Rust (cobra/pflag semantics). `None`: not ported yet, the original answers.
fn command_line(args: &[Vec<u8>]) -> Option<ExitCode> {
    match cobra::execute(args) {
        cobra::Outcome::Done(pieces) => {
            for piece in pieces {
                match piece {
                    cobra::Piece::Stdout(b) => {
                        let _ = std::io::stdout().write_all(&b);
                        let _ = std::io::stdout().flush();
                    }
                    cobra::Piece::Stderr(b) => {
                        let _ = std::io::stderr().write_all(&b);
                    }
                    cobra::Piece::ExecuteFailed(err) => logrus::log(
                        logrus::Level::Error,
                        b"Execute command failed",
                        &[("err", &err)],
                    ),
                }
            }
            Some(ExitCode::SUCCESS)
        }
        cobra::Outcome::Version => {
            let _ = std::io::stdout().write_all(version_line().as_bytes());
            let _ = std::io::stdout().flush();
            Some(ExitCode::SUCCESS)
        }
        cobra::Outcome::Server { config, watch } => server(&config, watch),
    }
}

/// `serverHandle`. `RUST_ANYTHING_UNIT_SERVER=original`: the original runs the server.
fn server(config: &[u8], watch: bool) -> Option<ExitCode> {
    if std::env::var_os("RUST_ANYTHING_UNIT_SERVER").is_some_and(|v| v == "original") {
        return None;
    }
    let _ = std::io::stdout().write_all(version_line().as_bytes());
    let _ = std::io::stdout().flush();
    let mut c = conf::Conf::new();
    let loaded = conf::load_from_path(&mut c, config);
    logrus::set_style(logrus::Style::Server);
    let Err(err) = loaded else {
        return Some(server::run(config.to_vec(), watch, c));
    };
    logrus::log(
        logrus::Level::Error,
        b"Load config file failed",
        &[("err", err.as_bytes())],
    );
    Some(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    logrus::init();
    original::report_fallbacks();
    let argv: Vec<OsString> = std::env::args_os().collect();
    let mode_old = std::env::var_os("RUST_ANYTHING_MODE").is_some_and(|mode| mode == "old");
    // Kill switch for the Rust command line.
    let cli_original = std::env::var_os("RUST_ANYTHING_UNIT_CMD").is_some_and(|v| v == "original");
    if !mode_old && !cli_original {
        let args: Vec<Vec<u8>> = argv[1..].iter().map(bytes).collect();
        if let Some(code) = command_line(&args) {
            return code;
        }
    }
    if !mode_old && let Ok(matches) = cli::command().try_get_matches_from(&argv) {
        let (command, sub) = matches.subcommand().unwrap_or((cli::ROOT, &matches));
        if let Some(code) = units::dispatch(command, sub) {
            return code;
        }
    }
    original::run(&argv[1..])
}
