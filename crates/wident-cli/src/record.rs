// SPDX-License-Identifier: Apache-2.0
//! `wident record`: observing the system as the daemon does, and writing
//! what is observed to a trace.
//!
//! The recording is a daemon of its own that serves on no bus unless asked
//! to: two daemons cannot hold the daemon's bus name, and the one that
//! serves is the system's. What it writes is what its core is given, before
//! any judgement, so that the trace can be replayed against other rules.

use std::path::PathBuf;
use std::time::Duration;

use widentd::options::{Options, Record, Serving, Source};

use crate::args::Parsed;
use crate::Failure;

/// How the command is written.
pub const USAGE: &str =
    "wident record --out FILE [--anonymize] [--subject ID]... [--seconds N] [--rules-dir DIR]... [--bus-address=ADDRESS] [--debug]";

/// Records until the daemon is stopped by a signal, or after `--seconds`.
///
/// With `--subject` the trace holds what is about those subjects and what
/// belongs to no subject, and nothing about anybody else's.
pub fn run(parsed: &Parsed, dirs: &[PathBuf], dirs_are_default: bool) -> Result<(), Failure> {
    let out = parsed.value("--out").ok_or_else(|| Failure::Usage("--out FILE is required: a recording has to go somewhere".to_owned()))?;
    let seconds = match parsed.value("--seconds") {
        Some(seconds) => Some(seconds.parse::<u64>().map_err(|_| Failure::Usage(format!("--seconds is {seconds:?}, not a number")))?),
        None => None,
    };
    let serving = match parsed.value("--bus-address") {
        Some(address) => Serving::Address(address.to_owned()),
        None => Serving::None,
    };
    let options = Options {
        rules_dirs: dirs.to_vec(),
        appstream_dirs: Vec::new(),
        rules_dirs_are_default: dirs_are_default,
        source: Source::Live,
        serving,
        record: Some(Record {
            path: PathBuf::from(out),
            anonymize: parsed.flag("--anonymize"),
            subjects: parsed.values("--subject").into_iter().map(str::to_owned).collect(),
        }),
        debug: parsed.flag("--debug"),
    };
    if let Some(seconds) = seconds {
        stop_after(seconds)?;
    }
    widentd::run(options).map_err(|error| Failure::Check(format!("the daemon could not run: {error}")))
}

/// Asks the daemon to stop once `seconds` have passed, the way an operator
/// would: by a termination signal, which the daemon takes from a descriptor
/// and answers by shutting down in order.
fn stop_after(seconds: u64) -> Result<(), Failure> {
    // The signal is blocked before the thread that will send it exists: a
    // signal that arrives before the daemon blocks it itself would end the
    // process at once, and the trace would lose its end.
    // SAFETY: a signal set is a plain structure that the calls below fill
    // in, and they touch nothing but `set` and this thread's signal mask.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        if libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
            return Err(Failure::Check(format!("the termination signals cannot be blocked: {}", std::io::Error::last_os_error())));
        }
    }
    std::thread::Builder::new()
        .name("wident-record-stop".to_owned())
        .spawn(move || {
            std::thread::sleep(Duration::from_secs(seconds));
            // SAFETY: `kill` sends a signal to this process and nothing else.
            unsafe {
                libc::kill(libc::getpid(), libc::SIGTERM);
            }
        })
        .map(|_| ())
        .map_err(|error| Failure::Check(format!("the stop cannot be scheduled: {error}")))
}
