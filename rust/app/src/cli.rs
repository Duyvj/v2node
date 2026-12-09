use std::ffi::OsString;

use clap::{Arg, ArgAction, Command, value_parser};

/// The command `units::dispatch` gets when argv names no subcommand.
pub const ROOT: &str = "v2node";

fn rest() -> Arg {
    Arg::new("args")
        .num_args(0..)
        .trailing_var_arg(true)
        .allow_hyphen_values(true)
        .value_parser(value_parser!(OsString))
}

/// Routes argv to a command. Anything this parser rejects runs the original, so it never
/// has to match every way the original accepts its arguments.
pub fn command() -> Command {
    Command::new(ROOT)
        .disable_help_flag(true)
        .disable_version_flag(true)
        .disable_help_subcommand(true)
        .args_conflicts_with_subcommands(true)
        .arg(Arg::new("help").long("help").action(ArgAction::Count))
        .arg(Arg::new("short-h").short('h').action(ArgAction::Count))
        .arg(rest())
        .subcommand(
            Command::new("server")
                .disable_help_flag(true)
                .arg(Arg::new("help").long("help").action(ArgAction::Count))
                .arg(Arg::new("port").long("port").action(ArgAction::Count))
                .arg(Arg::new("short-c").short('c').action(ArgAction::Count))
                .arg(rest()),
        )
        .subcommand(Command::new("start").disable_help_flag(true).arg(rest()))
        .subcommand(Command::new("version").disable_help_flag(true).arg(rest()))
}
