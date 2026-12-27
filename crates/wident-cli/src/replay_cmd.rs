// SPDX-License-Identifier: Apache-2.0
//! `wident replay`: what the core makes of a trace.
//!
//! A trace is what the sources observed, stamped with when. Replaying it is
//! feeding it to a fresh core: the clock is the trace's time, nothing waits,
//! and the result depends on nothing but the trace and the rule packs.
//!
//! * `--metrics` measures the replay against labels: how right, how fast
//!   and how steady it was.
//! * `--capture-expected FILE` freezes into FILE the profile of the middle
//!   of every labelled interval.
//! * `--expected FILE` compares the replay with a frozen file.
//!
//! Without any of these the replay is served on a bus the way the live
//! daemon serves, so that it can be looked at from outside.

use std::io::Write;
use std::path::{Path, PathBuf};

use wident_rules::RuleSet;
use wident_testkit::expected::{differences, Expected};
use wident_testkit::labels::Labels;
use wident_testkit::metrics::evaluate;
use wident_testkit::replay::replay_file;
use wident_testkit::trace;
use widentd::options::{Options, Serving, Source};

use crate::args::Parsed;
use crate::Failure;

/// How the command is written.
pub const USAGE: &str = "wident replay TRACE [--metrics] [--labels FILE] [--capture-expected FILE] [--expected FILE] [--rules-dir DIR]... [--json]\n\
                         wident replay TRACE [--serve=ADDRESS]";

/// Replays `TRACE`; `Ok(())` when nothing was measured, or everything that
/// was measured holds.
pub fn run(parsed: &Parsed, dirs: &[PathBuf], dirs_are_default: bool, out: &mut dyn Write) -> Result<(), Failure> {
    let [trace] = parsed.operands() else {
        return Err(Failure::Usage("replay takes exactly one trace".to_owned()));
    };
    let trace = PathBuf::from(trace);
    let measuring = ["--metrics", "--capture-expected", "--expected"]
        .iter()
        .any(|option| parsed.flag(option));
    if !measuring {
        return serve(parsed, &trace, dirs, dirs_are_default);
    }
    measure(parsed, &trace, &RuleSet::load(dirs), out)
}

/// Serves the replay on a bus, until a termination signal arrives.
fn serve(parsed: &Parsed, trace: &Path, dirs: &[PathBuf], dirs_are_default: bool) -> Result<(), Failure> {
    let serving = match parsed.value("--serve") {
        None | Some("none") => Serving::None,
        Some(address) => Serving::Address(address.to_owned()),
    };
    let records = trace::read(trace).map_err(|error| Failure::Check(error.to_string()))?;
    let options = Options {
        rules_dirs: dirs.to_vec(),
        appstream_dirs: Vec::new(),
        rules_dirs_are_default: dirs_are_default,
        source: Source::Replay(trace.to_path_buf()),
        serving,
        record: None,
        debug: parsed.flag("--debug"),
    };
    widentd::run_replay(options, records).map_err(|error| Failure::Check(format!("the replay could not run: {error}")))
}

/// Replays the trace against its labels and says what it amounts to.
fn measure(parsed: &Parsed, trace: &Path, loaded: &(RuleSet, Vec<wident_model::RejectedPack>), out: &mut dyn Write) -> Result<(), Failure> {
    let (rules, refused) = loaded;
    let mut failed = false;
    let name = trace.file_name().map_or_else(|| trace.display().to_string(), |name| name.to_string_lossy().into_owned());
    // The refusals go to the error stream, so that what is written to
    // the output is the report and nothing else.
    for pack in refused {
        eprintln!("refused  {} ({}): {}", pack.pack, pack.path, pack.reason);
        failed = true;
    }
    let replay = replay_file(trace, rules).map_err(|error| Failure::Check(error.to_string()))?;
    let labels_path = parsed
        .value("--labels")
        .ok_or_else(|| Failure::Usage("--labels FILE is required: a replay is measured against its labels".to_owned()))?;
    let labels = Labels::load(Path::new(labels_path)).map_err(|error| Failure::Check(error.to_string()))?;
    if labels.trace != name {
        return Err(Failure::Usage(format!(
            "the labels in {labels_path} belong to {}, not to {name}",
            labels.trace
        )));
    }
    let frozen = Expected::capture(&name, &labels, &replay);
    if let Some(path) = parsed.value("--capture-expected") {
        frozen.save(Path::new(path)).map_err(|error| Failure::Check(error.to_string()))?;
        writeln!(out, "captured {} profile(s) into {path}", frozen.profiles.len())
            .map_err(|error| Failure::Usage(format!("the report cannot be written: {error}")))?;
    }
    if parsed.flag("--metrics") {
        let metrics = evaluate(&replay.timeline, &labels);
        let rendered = rendered(&metrics, parsed.flag("--json")).map_err(|error| Failure::Check(format!("the metrics cannot be written: {error}")))?;
        write!(out, "{rendered}")
            .map_err(|error| Failure::Usage(format!("the report cannot be written: {error}")))?;
        failed |= !metrics.passed();
    }
    if let Some(path) = parsed.value("--expected") {
        let expected = Expected::load(Path::new(path)).map_err(|error| Failure::Check(error.to_string()))?;
        let found = differences(&expected, &frozen);
        if parsed.flag("--json") {
            write!(out, "{}", serde_json::to_string_pretty(&found).expect("a list of texts is plain data"))
                .map_err(|error| Failure::Usage(format!("the report cannot be written: {error}")))?;
        } else {
            if found.is_empty() {
                writeln!(out, "as {path} expects, at {} profile(s)", frozen.profiles.len())
                    .map_err(|error| Failure::Usage(format!("the report cannot be written: {error}")))?;
            }
            for line in &found {
                writeln!(out, "{line}").map_err(|error| Failure::Usage(format!("the report cannot be written: {error}")))?;
            }
        }
        failed |= !found.is_empty();
    }
    if failed {
        Err(Failure::Check("the replay does not meet what is expected of it".to_owned()))
    } else {
        Ok(())
    }
}

/// The metrics as text, or as JSON.
fn rendered(metrics: &wident_testkit::Metrics, as_json: bool) -> serde_json::Result<String> {
    if as_json {
        serde_json::to_string_pretty(metrics)
    } else {
        Ok(metrics.to_string())
    }
}
