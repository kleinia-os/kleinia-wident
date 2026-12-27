// SPDX-License-Identifier: Apache-2.0
//! The `scenarios` command: every scene the rule packs declare, and the pack
//! that declares it.
//!
//! The packs are read from disk, exactly as the daemon reads them: the
//! system directories (or those `--rules-dir` names) followed by the calling
//! user's own rules directory. Nothing is asked of a running daemon.

use std::io::Write;
use std::path::PathBuf;

use wident_rules::RuleSet;

use crate::args::Parsed;
use crate::Failure;

/// How `scenarios` is written.
pub const SCENARIOS: &str =
    "wident scenarios [--rules-dir DIR]... [--json]";

/// Prints every declared scenario and the pack that declares it.
pub fn run(parsed: &Parsed, dirs: &[PathBuf], out: &mut dyn Write) -> Result<(), Failure> {
    let uid = unsafe { libc::getuid() };
    let users: Vec<(u32, PathBuf)> = widentd::options::user_rule_dir(uid)
        .map(|dir| vec![(uid, dir)])
        .unwrap_or_default();
    let (rules, rejected) = RuleSet::load_scoped(dirs, &users);
    let declared = rules.scenario_declarations();
    if parsed.flag("--json") {
        let listed: Vec<serde_json::Value> = declared
            .iter()
            .map(|(scenario, pack)| serde_json::json!({ "scenario": scenario, "pack": pack }))
            .collect();
        writeln!(out, "{}", serde_json::to_string_pretty(&listed).expect("the list is plain data"))
            .map_err(|error| Failure::Usage(format!("nothing can be written: {error}")))?;
    } else {
        writeln!(out, "{:<24} {}", "scenario", "pack")
            .map_err(|error| Failure::Usage(format!("nothing can be written: {error}")))?;
        for (scenario, pack) in &declared {
            writeln!(out, "{scenario:<24} {pack}")
                .map_err(|error| Failure::Usage(format!("nothing can be written: {error}")))?;
        }
    }
    for pack in &rejected {
        eprintln!("wident: rule pack {} ({}) is refused: {}", pack.pack, pack.path, pack.reason);
    }
    match rejected.is_empty() {
        true => Ok(()),
        false => Err(Failure::Check(format!("{} rule pack(s) are refused", rejected.len()))),
    }
}
