// SPDX-License-Identifier: Apache-2.0
//! `wident` — the command line tool of the workload identification layer.
//!
//! * `lint` checks rule packs.
//! * `record` observes the system as the daemon does and writes a trace.
//! * `replay` feeds a trace to the core, measures it, or serves it.
//! * `scenarios` prints the scenes the rule packs declare.
//! * `show`, `stats`, `resolve` and `reload` talk to the daemon over D-Bus.
//!
//! The exit code is 0 when what was asked succeeded, 1 when it was done and
//! what it found does not hold — a refused pack, a replay that misses its
//! labels, a daemon that refused — and 2 when the arguments cannot be used.

mod args;
mod client;
mod lint;
mod record;
mod replay_cmd;
mod scenarios;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use args::Parsed;
use widentd::options::{existing_rule_dirs, DEFAULT_RULES_DIRS};

/// How the program is used.
const USAGE: &str = "usage: wident COMMAND [OPTION]...\n\
                     \n\
                     \x20 lint      check rule packs without a running system\n\
                     \x20 scenarios print the scenes the rule packs declare\n\
                     \x20 record    observe the system and write a trace\n\
                     \x20 replay    feed a trace to the core, measure it or serve it\n\
                     \x20 show      print the profiles the daemon publishes\n\
                     \x20 stats     print what the daemon did and what it cost\n\
                     \x20 resolve   print the profile an identity would have\n\
                     \x20 reload    make the daemon read the rule packs again\n\
                     \n\
                     \x20 wident COMMAND --help says how COMMAND is written.";

/// Why a command ended without doing what was asked, or having found that
/// it does not hold.
#[derive(Debug)]
pub enum Failure {
    /// The arguments cannot be used as they are.
    Usage(String),
    /// What was asked was done and did not hold, or could not be done;
    /// what the command had to say about it, it said already.
    Check(String),
}

fn main() -> ExitCode {
    // A tool that is piped into a reader which stops early — `wident show |
    // head` — is to end when the pipe closes, as every tool does, instead
    // of reporting the closed pipe as a failure to write.
    // SAFETY: `signal` only sets the disposition of one signal; the default
    // disposition for `SIGPIPE` ends the process, which is what is wanted.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, rest)) = arguments.split_first() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if matches!(command.as_str(), "--help" | "-h" | "help") {
        // Asked for the usage itself.
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let mut out = std::io::stdout().lock();
    let outcome = dispatch(command, rest, &mut out);
    drop(out);
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Usage(text)) => {
            eprintln!("wident: {text}\n\n{USAGE}");
            ExitCode::from(2)
        }
        Err(Failure::Check(text)) => {
            eprintln!("wident: {text}");
            ExitCode::from(1)
        }
    }
}

/// Runs one command.
fn dispatch(command: &str, rest: &[String], out: &mut dyn Write) -> Result<(), Failure> {
    let usage = match command {
        "lint" => lint::USAGE,
        "scenarios" => scenarios::SCENARIOS,
        "record" => record::USAGE,
        "replay" => replay_cmd::USAGE,
        "show" => client::SHOW,
        "stats" => client::STATS,
        "resolve" => client::RESOLVE,
        "reload" => client::RELOAD,
        "--help" | "-h" | "help" => USAGE,
        other => return Err(Failure::Usage(format!("{other:?} is not a command"))),
    };
    if rest.iter().any(|argument| argument == "--help" || argument == "-h") {
        return writeln!(out, "{usage}").map_err(|error| Failure::Usage(format!("nothing can be written: {error}")));
    }
    match command {
        "lint" => {
            let parsed = read(rest, &["--rules-dir", "--pack"], &["--json"])?;
            let (dirs, default) = rule_dirs(&parsed);
            lint::run(&parsed, &existing_rule_dirs(&dirs, default), out)
        }
        "record" => {
            let parsed = read(
                rest,
                &["--out", "--seconds", "--rules-dir", "--bus-address", "--subject"],
                &["--anonymize", "--debug"],
            )?;
            // The recording is a daemon: it looks for a default directory
            // again whenever it would read the packs.
            let (dirs, default) = rule_dirs(&parsed);
            record::run(&parsed, &dirs, default)
        }
        "replay" => {
            let parsed = read(
                rest,
                &["--labels", "--capture-expected", "--expected", "--rules-dir", "--serve"],
                &["--metrics", "--json", "--debug"],
            )?;
            let (dirs, default) = rule_dirs(&parsed);
            replay_cmd::run(&parsed, &existing_rule_dirs(&dirs, default), default, out)
        }
        "scenarios" => {
            let parsed = read(rest, &["--rules-dir"], &["--json"])?;
            let (dirs, default) = rule_dirs(&parsed);
            scenarios::run(&parsed, &existing_rule_dirs(&dirs, default), out)
        }
        "show" => client::show(&read(rest, &["--bus-address"], &["--json"])?, out),
        "stats" => client::stats(&read(rest, &["--bus-address"], &["--json"])?, out),
        "resolve" => client::resolve(&read(rest, &["--bus-address"], &[])?, out),
        "reload" => client::reload(&read(rest, &["--bus-address"], &[])?, out),
        _ => Err(Failure::Usage(format!("{command:?} is not a command"))),
    }
}

/// Reads the arguments of one command; an argument that cannot be used is
/// reported together with how the command is written.
fn read(rest: &[String], valued: &[&str], flags: &[&str]) -> Result<Parsed, Failure> {
    Parsed::read(rest, valued, flags).map_err(Failure::Usage)
}

/// The rule pack directories the command names, and whether it named none
/// and these are the default ones.
fn rule_dirs(parsed: &Parsed) -> (Vec<PathBuf>, bool) {
    let dirs: Vec<PathBuf> = parsed.values("--rules-dir").into_iter().map(PathBuf::from).collect();
    let default = dirs.is_empty();
    let dirs = if default { DEFAULT_RULES_DIRS.iter().map(PathBuf::from).collect() } else { dirs };
    (dirs, default)
}
