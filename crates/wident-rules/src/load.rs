// SPDX-License-Identifier: Apache-2.0
//! Loading rule packs from disk and merging them into one rule set.
//!
//! A pack is merged into a copy of the rule set. The copy replaces the rule
//! set only when every check passes, so a pack that is refused leaves no
//! trace: the entries it would have replaced are still there. Every refusal
//! carries the pack, its path and all the reasons found, because a rule that
//! silently does not fire is worse than a file that is loudly rejected. A
//! file that is named like a pack and is a symbolic link, is not a regular
//! file, or is above the size limit is refused through the same path, with
//! the reason that names it.
//!
//! A pack with the id of an earlier pack replaces it, but the replacement
//! takes effect only when the whole load sequence still passes validation
//! with it in place. A replacement that is itself refused, that leaves the
//! merged rule set incomplete, or that breaks a pack loaded after it, is
//! rolled back: the pack it meant to replace stays in effect, and the
//! replacement is reported with every reason its inclusion produced.
//!
//! A pack read from a user's rules directory carries the scope of that
//! directory; every rule and definition it declares is used for that user's
//! subjects only, which the rule set enforces where it collects candidates.
//! A scoped pack may only add declarations: it cannot replace a pack that is
//! already in effect, set thresholds or timing, or replace a whole section,
//! because each of those reaches beyond the subjects of the user whose
//! directory it is. Such a pack is refused whole and reported.
//!
//! The merged rule set carries an invariant of its own, checked on every
//! merge: every threshold must be a finite positive number, every cadence
//! timing must be defined and positive, the five sampling intervals must be
//! at least 100 ms — the sampler cannot measure a rate across a shorter
//! interval than that, so a shorter cadence would never produce a level —
//! the four dwell keys must be declared, an explicit zero being legal there
//! and meaning "no dwell", and the pressure window relations must hold. The
//! engine derives its timers from these numbers, and a zero heartbeat would
//! arm one at now+0 in a busy loop, so a set that fails any of this must
//! never enter service.

use std::collections::BTreeSet;
use std::fmt;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use wident_model::{key, RejectedPack};

use crate::file::{PackFile, ProfileFile, RuleFile, ScenarioFile, ThresholdsFile, TimingFile};
use crate::{
    BUILTIN_CORE, Detector, Effects, NameRule, PackInfo, Predicate, ProfileDef, RuleSet,
    ScenarioDef,
};

/// The largest rule pack file that is read. A pack is a few kilobytes; a
/// rules directory below a user's data directory is written by that user, so
/// what is read there is bounded the same way as what is installed with the
/// daemon, and a file above the bound is refused rather than read.
const PACK_LIMIT: u64 = 1 << 20;

/// A pack file the builder has accepted to consider, kept so that the rule
/// set can be rebuilt when a later pack replaces an earlier one.
struct Attempt {
    id: String,
    path: String,
    bytes: Vec<u8>,
    builtin: bool,
    /// The user whose rules directory the pack was read from; `None` for a
    /// pack of a system directory.
    scope: Option<u32>,
}

/// Which timing keys the packs in effect have defined, one bit per key. The
/// four dwell keys may legitimately be zero — zero means "no dwell" — so
/// for them presence is tracked apart from the value: a key that no pack
/// has ever set is not the same as a key a pack has set to zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TimingGiven(u16);

impl TimingGiven {
    const NEW_UNIT_STEP_MS: Self = Self(1 << 0);
    const NEW_UNIT_MAX_MS: Self = Self(1 << 1);
    const UNDECIDED_MS: Self = Self(1 << 2);
    const HEARTBEAT_MS: Self = Self(1 << 3);
    const GPU_REFRESH_MS: Self = Self(1 << 4);
    const FALLBACK_DWELL_MS: Self = Self(1 << 5);
    const COOLDOWN_MS: Self = Self(1 << 6);
    const QUIET_MS: Self = Self(1 << 7);
    const SYSTEM_DWELL_MS: Self = Self(1 << 8);
    const PSI_WINDOW_MS: Self = Self(1 << 9);
    const PSI_THRESHOLD_US: Self = Self(1 << 10);

    /// Whether every key of `keys` has been defined by a pack in effect.
    fn given(self, keys: Self) -> bool {
        self.0 & keys.0 == keys.0
    }

    /// `self` with every key `other` defines added.
    fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// Accumulates packs into a rule set.
///
/// A pack whose id is the id of an earlier pack takes that pack's place
/// entirely, and the rule set is then merged again from the beginning:
/// thresholds, timing and every section end up exactly as if the replaced
/// pack had never existed.
pub(crate) struct Builder {
    attempts: Vec<Attempt>,
    set: RuleSet,
    /// Refusals of the last merge, in load order.
    rejected: Vec<RejectedPack>,
    /// Refusals of replacements that were rolled back. These are kept
    /// apart from `rejected` because a rollback takes the replacement out
    /// of `attempts`, and every later merge recomputes `rejected` from
    /// `attempts` alone: a refusal that is not carried here would be
    /// forgotten by the next pack the builder considers.
    rolled_back: Vec<RejectedPack>,
    /// Files that could not be read and packs that could not be considered
    /// at all.
    refused: Vec<RejectedPack>,
}

impl Builder {
    /// A builder holding the built-in core pack.
    pub(crate) fn start() -> Self {
        let mut builder = Self {
            attempts: Vec::new(),
            set: RuleSet::empty(),
            rejected: Vec::new(),
            rolled_back: Vec::new(),
            refused: Vec::new(),
        };
        builder.add("<builtin>", BUILTIN_CORE.as_bytes(), true, None);
        builder
    }

    /// Adds every rule pack of one directory.
    pub(crate) fn add_directory(self, dir: &Path) -> Self {
        self.add_directory_scoped(dir, None)
    }

    /// Adds every rule pack of one user's rules directory. Everything the
    /// packs declare applies to that user's subjects only. A directory that
    /// does not exist means the user has no rules, which is not an error.
    pub(crate) fn add_user_directory(self, uid: u32, dir: &Path) -> Self {
        if !dir.is_dir() {
            return self;
        }
        self.add_directory_scoped(dir, Some(uid))
    }

    /// Adds every rule pack of one directory, with the scope the packs carry.
    fn add_directory_scoped(mut self, dir: &Path, scope: Option<u32>) -> Self {
        match json_files(dir) {
            Ok(files) => {
                for path in files {
                    match read_pack(&path) {
                        Ok(bytes) => self.add(&path.display().to_string(), &bytes, false, scope),
                        Err(error) => self.refused.push(RejectedPack {
                            pack: "<unreadable>".to_owned(),
                            path: path.display().to_string(),
                            reason: format!("cannot read the file: {error}"),
                        }),
                    }
                }
            }
            Err(error) => self.refused.push(RejectedPack {
                pack: "<directory>".to_owned(),
                path: dir.display().to_string(),
                reason: format!("cannot list the directory: {error}"),
            }),
        }
        self
    }

    /// Adds the pack of one file.
    pub(crate) fn add_file(mut self, path: &Path) -> Self {
        match read_pack(path) {
            Ok(bytes) => self.add(&path.display().to_string(), &bytes, false, None),
            Err(error) => self.refused.push(RejectedPack {
                pack: "<unreadable>".to_owned(),
                path: path.display().to_string(),
                reason: format!("cannot read the file: {error}"),
            }),
        }
        self
    }

    /// Adds one pack. `path` is how it is reported, `builtin` marks the
    /// pack compiled into the daemon and `scope` the user whose rules
    /// directory it came from.
    ///
    /// A pack with the id of an earlier one takes that one's place, but the
    /// replacement takes effect only when the whole load sequence still
    /// passes validation with it in place. When the rebuilt sequence gains
    /// a refusal the earlier sequence did not have — the replacement being
    /// refused itself, the merged rule set left incomplete, or a pack after
    /// it losing a declaration it still refers to — the replacement is
    /// undone: the displaced pack, the built-in core included, stays in
    /// effect, and the replacement is reported with every reason its
    /// inclusion produced. A pack that replaces nothing keeps the plain
    /// behaviour: refused and reported, the packs around it unaffected.
    ///
    /// A pack of a user's rules directory never replaces an attempt: it is
    /// refused when its id is already taken, since what it would displace
    /// applies beyond that user's subjects.
    fn add(&mut self, path: &str, bytes: &[u8], builtin: bool, scope: Option<u32>) {
        let value: serde_json::Value = match serde_json::from_slice(bytes) {
            Ok(value) => value,
            Err(error) => {
                self.refused.push(RejectedPack {
                    pack: "<unparsed>".to_owned(),
                    path: path.to_owned(),
                    reason: format!("not a rule pack: {error}"),
                });
                return;
            }
        };
        // The id is taken from the raw value so that a pack whose rules are
        // malformed is still reported under its name.
        let id = value
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if scope.is_some() && !id.is_empty() {
            if let Some(existing) = self.attempts.iter().find(|attempt| attempt.id == id) {
                self.refused.push(RejectedPack {
                    pack: id,
                    path: path.to_owned(),
                    reason: format!(
                        "a pack of a user's rules directory cannot replace the pack read from {}",
                        existing.path
                    ),
                });
                return;
            }
        }
        // Whatever this pack displaces is kept, so that a replacement that
        // does not hold up can be undone exactly.
        let displaced = if id.is_empty() {
            None
        } else {
            self.attempts
                .iter()
                .position(|attempt| attempt.id == id)
                .map(|position| (position, self.attempts.remove(position)))
        };
        self.attempts.push(Attempt {
            id: id.clone(),
            path: path.to_owned(),
            bytes: bytes.to_owned(),
            builtin,
            scope,
        });
        let settled = self.rejected.clone();
        self.rebuild();
        if let Some((position, displaced)) = displaced {
            // The refusals the replacement added on top of the sequence it
            // interrupted. A refusal the earlier sequence already had, and
            // still has unchanged, is no business of the replacement: it
            // stays, and the replacement stays too.
            let caused: Vec<String> = self
                .rejected
                .iter()
                .filter(|refused| !settled.contains(refused))
                .map(|refused| refused.reason.clone())
                .collect();
            if !caused.is_empty() {
                let replacement = self.attempts.pop().expect("the replacement is the last attempt");
                self.attempts.insert(position, displaced);
                self.rebuild();
                self.rolled_back.push(RejectedPack {
                    pack: id,
                    path: replacement.path,
                    reason: caused.join("; "),
                });
            }
        }
    }

    /// Merges every considered pack again, in load order.
    fn rebuild(&mut self) {
        let mut set = RuleSet::empty();
        let mut rejected = Vec::new();
        for attempt in &self.attempts {
            let file: PackFile = match serde_json::from_slice(&attempt.bytes) {
                Ok(file) => file,
                Err(error) => {
                    rejected.push(RejectedPack {
                        pack: if attempt.id.is_empty() {
                            "<unparsed>".to_owned()
                        } else {
                            attempt.id.clone()
                        },
                        path: attempt.path.clone(),
                        reason: format!("not a rule pack: {error}"),
                    });
                    continue;
                }
            };
            match apply(&set, &file, attempt.scope) {
                Ok(next) => {
                    set = next;
                    set.packs.push(PackInfo {
                        id: attempt.id.clone(),
                        path: attempt.path.clone(),
                        builtin: attempt.builtin,
                    });
                }
                Err(reasons) => rejected.push(RejectedPack {
                    pack: attempt.id.clone(),
                    path: attempt.path.clone(),
                    reason: reasons.join("; "),
                }),
            }
        }
        self.set = set;
        self.rejected = rejected;
    }

    /// Hands over the rule set and the packs that were refused on the way:
    /// the files that could not even be read, the packs the last merge
    /// refused, and the replacements that were rolled back.
    pub(crate) fn finish(mut self) -> (RuleSet, Vec<RejectedPack>) {
        let mut rejected = std::mem::take(&mut self.refused);
        rejected.extend(std::mem::take(&mut self.rejected));
        rejected.extend(std::mem::take(&mut self.rolled_back));
        (self.set, rejected)
    }
}

/// Everything that can go wrong with one pack, applied to a copy. `scope` is
/// the user whose rules directory the pack was read from, if it was.
fn apply(current: &RuleSet, file: &PackFile, scope: Option<u32>) -> Result<RuleSet, Vec<String>> {
    let mut next = current.clone();
    let mut reasons = Vec::new();

    if file.schema != 1 {
        reasons.push(format!("schema is {}, only 1 is known", file.schema));
    }
    if !is_valid_name(&file.id) {
        reasons.push(format!(
            "id {:?} is not a name: lower-case letters, digits, dots, underscores and hyphens, \
             starting with a letter or digit, at most 64 characters",
            file.id
        ));
    }
    // What a pack of a user's rules directory may not do: everything here
    // would reach subjects of other users, or the set as a whole.
    if scope.is_some() {
        if !file.thresholds.is_empty() {
            reasons.push("a pack of a user's rules directory cannot set thresholds".to_owned());
        }
        if !file.timing.is_empty() {
            reasons.push("a pack of a user's rules directory cannot set timing".to_owned());
        }
        for (section, given) in [
            ("profiles", file.override_profiles.is_some()),
            ("scenarios", file.override_scenarios.is_some()),
            ("apps", file.override_apps.is_some()),
            ("fallbacks", file.override_fallbacks.is_some()),
        ] {
            if given {
                reasons.push(format!(
                    "a pack of a user's rules directory cannot replace the {section} section"
                ));
            }
        }
    }
    reasons.extend(apply_thresholds(&mut next.thresholds, &file.thresholds));
    let (timing_reasons, given) = apply_timing(&mut next.timing, &file.timing);
    reasons.extend(timing_reasons);
    next.timing_given = next.timing_given.union(given);

    // Whole-array replacements come first, then the pack's own entries, so a
    // pack may replace a section and add to it at once.
    if let Some(list) = &file.override_profiles {
        next.profiles = compile_profiles(list, &mut reasons);
    }
    if let Some(list) = &file.override_scenarios {
        next.scenarios = compile_scenarios(list, &file.id, scope, &mut reasons);
    }
    for profile in compile_profiles(&file.profiles, &mut reasons) {
        let id = profile.id.clone();
        place(&mut next.profiles, &id, |entry: &ProfileDef| &entry.id, profile, scope, "profile", &mut reasons);
    }
    for scenario in compile_scenarios(&file.scenarios, &file.id, scope, &mut reasons) {
        let declared = next.scenarios.iter().any(|entry| entry.id == scenario.id);
        // A declaration of a name that exists already changes nothing but
        // the list of packs that declared it.
        if declared && scenario.detectors.is_empty() {
            let existing = next
                .scenarios
                .iter_mut()
                .find(|entry| entry.id == scenario.id)
                .expect("the scenario was just found");
            for pack in scenario.packs {
                if !existing.packs.contains(&pack) {
                    existing.packs.push(pack);
                }
            }
            continue;
        }
        let id = scenario.id.clone();
        // The packs that declared the name stay named whichever pack declares
        // the definition last.
        let mut scenario = scenario;
        if let Some(existing) = next.scenarios.iter().find(|entry| entry.id == id) {
            let mut packs = existing.packs.clone();
            for pack in scenario.packs.drain(..) {
                if !packs.contains(&pack) {
                    packs.push(pack);
                }
            }
            scenario.packs = packs;
        }
        place(&mut next.scenarios, &id, |entry: &ScenarioDef| &entry.id, scenario, scope, "scenario", &mut reasons);
    }

    if let Some(list) = &file.override_apps {
        next.apps = compile_name_rules(list, &file.id, "override.apps", scope, &next, &mut reasons);
    }
    if let Some(list) = &file.override_fallbacks {
        next.fallbacks =
            compile_detectors(list, &file.id, "override.fallbacks", false, scope, &next, &mut reasons);
    }
    for rule in compile_name_rules(&file.apps, &file.id, "apps", scope, &next, &mut reasons) {
        let id = rule.id.clone();
        place(&mut next.apps, &id, |entry: &NameRule| &entry.id, rule, scope, "name rule", &mut reasons);
    }
    for rule in compile_detectors(&file.fallbacks, &file.id, "fallbacks", false, scope, &next, &mut reasons) {
        let id = rule.id.clone();
        place(&mut next.fallbacks, &id, |entry: &Detector| &entry.id, rule, scope, "behaviour rule", &mut reasons);
    }

    reasons.extend(validate(&next));
    if reasons.is_empty() {
        Ok(next)
    } else {
        Err(reasons)
    }
}

/// The `*.json` entries of a directory, in byte order of their names.
///
/// Every entry whose name ends in `.json` is returned, whatever its type.
/// What the type rules out is refused when the file is read, with the reason
/// reported as a refusal; dropping such an entry while the directory is
/// listed would leave a user whose rules directory holds a link or a pipe
/// without any word about why that pack is not in force.
fn json_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.as_encoded_bytes().ends_with(b".json") {
            files.push(dir.join(name));
        }
    }
    files.sort();
    Ok(files)
}

/// Why a file named like a rule pack was not read.
enum PackRefusal {
    /// The path is a symbolic link. A directory below a user's data
    /// directory is written by that user while the daemon reads as root, so
    /// a link placed there must not lead the read outside it.
    SymbolicLink,
    /// The path is not a regular file: a directory, a pipe, a socket or a
    /// device. A pipe would hold the reading thread until a writer appears,
    /// and none of the others can hold a pack.
    NotRegular,
    /// The file is above [`PACK_LIMIT`]; reading it would take memory of the
    /// writer's choosing.
    TooLarge,
    /// It could not be opened, inspected or read.
    Unreadable(std::io::Error),
}

impl fmt::Display for PackRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SymbolicLink => f.write_str("it is a symbolic link, which a rule pack may not be"),
            Self::NotRegular => {
                f.write_str("it is a directory, a pipe, a socket or a device, not a regular file")
            }
            Self::TooLarge => {
                write!(f, "it is larger than the {PACK_LIMIT} bytes a rule pack may have")
            }
            Self::Unreadable(error) => write!(f, "{error}"),
        }
    }
}

/// Reads one rule pack. Only a regular file is read, and the open neither
/// follows a symbolic link nor waits for a writer: a directory below a user's
/// data directory is written by that user while the daemon reads as root, so
/// a link placed there must not lead the read outside it and a pipe placed
/// there must not hold the reading thread. A file above [`PACK_LIMIT`] is
/// refused rather than read. Each of those is a [`PackRefusal`] of its own,
/// so that a pack that is passed over is reported with the reason it was.
fn read_pack(path: &Path) -> Result<Vec<u8>, PackRefusal> {
    // The type is read through the link itself, so that a link and a pipe
    // are named as such instead of being reported through whatever the open
    // makes of them.
    let kind = std::fs::symlink_metadata(path).map_err(PackRefusal::Unreadable)?.file_type();
    if kind.is_symlink() {
        return Err(PackRefusal::SymbolicLink);
    }
    if !kind.is_file() {
        return Err(PackRefusal::NotRegular);
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(PackRefusal::Unreadable)?;
    // The type is checked again on what was opened: a path swapped for a
    // pipe or a device between the two calls is refused here, and the open
    // neither followed a link nor waited for a writer.
    if !file.metadata().map_err(PackRefusal::Unreadable)?.is_file() {
        return Err(PackRefusal::NotRegular);
    }
    // One byte past the limit is read and no more, so that a file of any
    // size costs the same to refuse.
    let mut bytes = Vec::new();
    (&file).take(PACK_LIMIT + 1).read_to_end(&mut bytes).map_err(PackRefusal::Unreadable)?;
    if bytes.len() as u64 > PACK_LIMIT {
        return Err(PackRefusal::TooLarge);
    }
    Ok(bytes)
}

/// Whether `name` is a valid pack id, rule id, scenario or profile name.
fn is_valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    match bytes.first() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    bytes.len() <= 64
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(byte))
}

/// Replaces the entry with the same id, moving the replacement to the end so
/// that the later-loaded entry wins, or appends. The check is by id alone,
/// so a rule of a later pack overrides a rule of an earlier pack that has
/// the same id.
fn replace_or_push<T>(list: &mut Vec<T>, id: &str, id_of: impl Fn(&T) -> &str, entry: T) {
    if let Some(position) = list.iter().position(|entry| id_of(entry) == id) {
        list.remove(position);
    }
    list.push(entry);
}

/// Adds `entry` the way `replace_or_push` does, except for a pack of a user's
/// rules directory: such a pack may only add, so an id that is already
/// declared is a reason to refuse the pack, not a replacement. `section`
/// names the collection in the reason.
fn place<T>(
    list: &mut Vec<T>,
    id: &str,
    id_of: impl Fn(&T) -> &str,
    entry: T,
    scope: Option<u32>,
    section: &str,
    reasons: &mut Vec<String>,
) {
    if scope.is_some() && list.iter().any(|existing| id_of(existing) == id) {
        reasons.push(format!(
            "a pack of a user's rules directory cannot replace the {section} {id:?}, which is declared already"
        ));
        return;
    }
    replace_or_push(list, id, id_of, entry);
}

/// Reads the confidence of an entry that has an effect.
fn confidence_of(value: Option<f64>, context: &dyn Fn(String) -> String) -> Result<f64, String> {
    match value {
        Some(value) if value.is_finite() && (0.0..=1.0).contains(&value) => Ok(value),
        Some(_) => Err(context("confidence must be a number from 0 to 1".to_owned())),
        None => Err(context("declares an effect but no confidence".to_owned())),
    }
}

/// Compiles the conditions of an entry and returns them with the position of
/// the most specific attribute they test.
fn compile_conditions(
    all: Option<&crate::file::Conditions>,
    any: Option<&[crate::file::Conditions]>,
    identity_only: bool,
    context: &dyn Fn(String) -> String,
) -> Result<(Predicate, usize), Vec<String>> {
    let mut reasons = Vec::new();
    let predicate = match Predicate::compile(all, any) {
        Ok(predicate) => Some(predicate),
        Err(reason) => {
            reasons.push(context(reason));
            None
        }
    };
    let mut specificity = key::IDENTITY.len();
    for attribute in predicate.iter().flat_map(Predicate::keys) {
        if !key::is_known(attribute) {
            reasons.push(context(format!("unknown attribute {attribute:?}")));
        } else if let Some(position) = key::specificity(attribute) {
            specificity = specificity.min(position);
        } else if identity_only {
            reasons.push(context(format!("attribute {attribute:?} is not an identity attribute")));
        }
    }
    match predicate {
        Some(predicate) if reasons.is_empty() => Ok((predicate, specificity)),
        _ => Err(reasons),
    }
}

/// The needs an entry declares directly.
fn declared_needs(needs: &crate::file::NeedsFile) -> crate::Needs {
    crate::Needs {
        cpu: needs.cpu,
        io: needs.io,
        mem: needs.mem,
    }
}

fn compile_name_rules(
    rules: &[RuleFile],
    pack: &str,
    section: &str,
    scope: Option<u32>,
    registry: &RuleSet,
    reasons: &mut Vec<String>,
) -> Vec<NameRule> {
    let mut compiled = Vec::new();
    for (index, rule) in rules.iter().enumerate() {
        let context = |reason: String| format!("{section}[{index}] rule {:?}: {reason}", rule.id);
        match compile_rule(rule, pack, true, registry, &context) {
            Ok((id, reference, specificity, predicate, effects, confidence)) => compiled.push(NameRule {
                id,
                reference,
                specificity,
                predicate,
                effects,
                confidence,
                scope,
            }),
            Err(rule_reasons) => reasons.extend(rule_reasons),
        }
    }
    compiled
}

fn compile_detectors(
    rules: &[RuleFile],
    pack: &str,
    section: &str,
    identity_only: bool,
    scope: Option<u32>,
    registry: &RuleSet,
    reasons: &mut Vec<String>,
) -> Vec<Detector> {
    let mut compiled = Vec::new();
    for (index, rule) in rules.iter().enumerate() {
        let context = |reason: String| format!("{section}[{index}] rule {:?}: {reason}", rule.id);
        match compile_rule(rule, pack, identity_only, registry, &context) {
            Ok((id, reference, _, predicate, effects, confidence)) => compiled.push(Detector {
                id,
                reference,
                predicate,
                effects,
                confidence,
                dwell_ms: rule.dwell_ms,
                scope,
            }),
            Err(rule_reasons) => reasons.extend(rule_reasons),
        }
    }
    compiled
}

fn compile_rule(
    rule: &RuleFile,
    pack: &str,
    identity_only: bool,
    registry: &RuleSet,
    context: &dyn Fn(String) -> String,
) -> Result<(String, String, usize, Predicate, Effects, f64), Vec<String>> {
    let mut reasons = Vec::new();
    if !is_valid_name(&rule.id) {
        reasons.push(context("the id is not a valid name".to_owned()));
    }
    if !rule.has_conditions() {
        reasons.push(context(
            "needs a non-empty match object or at least one match_any alternative".to_owned(),
        ));
    }
    if !rule.has_effect() {
        reasons.push(context("declares no scenario, profile or need".to_owned()));
    }
    let confidence = match confidence_of(rule.confidence, context) {
        Ok(confidence) => Some(confidence),
        Err(reason) => {
            reasons.push(reason);
            None
        }
    };
    let predicate = match compile_conditions(rule.all.as_ref(), rule.any.as_deref(), identity_only, context) {
        Ok(compiled) => Some(compiled),
        Err(predicate_reasons) => {
            reasons.extend(predicate_reasons);
            None
        }
    };
    if let Some(scenario) = &rule.scenario {
        if !is_valid_name(scenario) {
            reasons.push(context(format!("scenario {scenario:?} is not a valid name")));
        } else if !registry.has_scenario(scenario) {
            reasons.push(context(format!(
                "scenario {scenario:?} is not declared by an earlier pack or by this one"
            )));
        }
    }
    if let Some(profile) = &rule.profile {
        if !is_valid_name(profile) {
            reasons.push(context(format!("profile {profile:?} is not a valid name")));
        } else if registry.profile_needs(profile).is_none() {
            reasons.push(context(format!(
                "profile {profile:?} is not declared by an earlier pack or by this one"
            )));
        }
    }
    match (reasons.is_empty(), confidence, predicate) {
        (true, Some(confidence), Some((predicate, specificity))) => Ok((
            rule.id.clone(),
            format!("{pack}/{}", rule.id),
            specificity,
            predicate,
            Effects {
                scenario: rule.scenario.clone(),
                profile: rule.profile.clone(),
                needs: declared_needs(&rule.needs),
            },
            confidence,
        )),
        _ => Err(reasons),
    }
}

fn compile_scenarios(
    scenarios: &[ScenarioFile],
    pack: &str,
    scope: Option<u32>,
    reasons: &mut Vec<String>,
) -> Vec<ScenarioDef> {
    let mut compiled = Vec::new();
    for (index, scenario) in scenarios.iter().enumerate() {
        let context = |reason: String| format!("scenarios[{index}] {:?}: {reason}", scenario.id);
        match compile_scenario(scenario, pack, scope, &context) {
            Ok(scenario) => compiled.push(scenario),
            Err(scenario_reasons) => reasons.extend(scenario_reasons),
        }
    }
    compiled
}

fn compile_scenario(
    scenario: &ScenarioFile,
    pack: &str,
    scope: Option<u32>,
    context: &dyn Fn(String) -> String,
) -> Result<ScenarioDef, Vec<String>> {
    let mut reasons = Vec::new();
    if !is_valid_name(&scenario.id) {
        reasons.push(context("the id is not a valid name".to_owned()));
    }
    if !scenario.has_conditions() {
        if scenario.profile.is_some() || !declared_needs(&scenario.needs).is_empty() {
            reasons.push(context(
                "declares needs or a profile but has no conditions".to_owned(),
            ));
        }
        if scenario.confidence.is_some() || scenario.dwell_ms.is_some() {
            reasons.push(context(
                "gives a confidence or a dwell time but has no conditions".to_owned(),
            ));
        }
        return match reasons.is_empty() {
            true => Ok(ScenarioDef {
                id: scenario.id.clone(),
                packs: vec![pack.to_owned()],
                detectors: Vec::new(),
            }),
            false => Err(reasons),
        };
    }
    let confidence = match confidence_of(scenario.confidence, context) {
        Ok(confidence) => Some(confidence),
        Err(reason) => {
            reasons.push(reason);
            None
        }
    };
    let predicate = match compile_conditions(
        scenario.all.as_ref(),
        scenario.any.as_deref(),
        false,
        context,
    ) {
        Ok((predicate, _)) => Some(predicate),
        Err(predicate_reasons) => {
            reasons.extend(predicate_reasons);
            None
        }
    };
    match (reasons.is_empty(), confidence, predicate) {
        (true, Some(confidence), Some(predicate)) => Ok(ScenarioDef {
            id: scenario.id.clone(),
            packs: vec![pack.to_owned()],
            detectors: vec![Detector {
                id: scenario.id.clone(),
                reference: format!("{pack}/{}", scenario.id),
                predicate,
                effects: Effects {
                    scenario: Some(scenario.id.clone()),
                    profile: scenario.profile.clone(),
                    needs: declared_needs(&scenario.needs),
                },
                confidence,
                dwell_ms: scenario.dwell_ms,
                scope,
            }],
        }),
        _ => Err(reasons),
    }
}

fn compile_profiles(profiles: &[ProfileFile], reasons: &mut Vec<String>) -> Vec<ProfileDef> {
    let mut compiled = Vec::new();
    for (index, profile) in profiles.iter().enumerate() {
        let context = |reason: String| format!("profiles[{index}] {:?}: {reason}", profile.id);
        let needs = declared_needs(&profile.needs);
        let mut profile_reasons = Vec::new();
        if !is_valid_name(&profile.id) {
            profile_reasons.push(context("the id is not a valid name".to_owned()));
        }
        if profile.extends.is_none() && needs.is_empty() {
            profile_reasons.push(context(
                "neither extends a profile nor declares a need".to_owned(),
            ));
        }
        if let Some(parent) = &profile.extends {
            if !is_valid_name(parent) {
                profile_reasons.push(context(format!("extends {parent:?}, which is not a valid name")));
            }
        }
        match profile_reasons.is_empty() {
            true => compiled.push(ProfileDef {
                id: profile.id.clone(),
                extends: profile.extends.clone(),
                needs,
            }),
            false => reasons.extend(profile_reasons),
        }
    }
    compiled
}

/// Reads the thresholds a pack overrides into `target`. Each value must be a
/// positive number, and paired thresholds must keep their order.
fn apply_thresholds(target: &mut crate::Thresholds, file: &ThresholdsFile) -> Vec<String> {
    let mut reasons = Vec::new();
    macro_rules! take {
        ($($field:ident),* $(,)?) => {$(
            if let Some(value) = file.$field {
                if value.is_finite() && value > 0.0 {
                    target.$field = value;
                } else {
                    reasons.push(format!("threshold {} must be a positive number", stringify!($field)));
                }
            }
        )*};
    }
    take!(
        cpu_idle_cores,
        cpu_multi_cores,
        io_light_mb_s,
        io_heavy_mb_s,
        io_direction_share,
        io_sequential_kib,
        mem_grow_mb_s,
        gpu_active,
        gpu_busy,
        psi_some_pct,
        psi_high_pct,
    );
    for (name, value) in [
        ("io_direction_share", target.io_direction_share),
        ("gpu_active", target.gpu_active),
        ("gpu_busy", target.gpu_busy),
    ] {
        if value > 1.0 {
            reasons.push(format!("threshold {name} must not exceed 1"));
        }
    }
    for (lower, low, high) in [
        ("cpu_idle_cores", target.cpu_idle_cores, target.cpu_multi_cores),
        ("io_light_mb_s", target.io_light_mb_s, target.io_heavy_mb_s),
        ("gpu_active", target.gpu_active, target.gpu_busy),
        ("psi_some_pct", target.psi_some_pct, target.psi_high_pct),
    ] {
        if low >= high {
            reasons.push(format!("threshold {lower} must be below the threshold above it"));
        }
    }
    reasons
}

/// Reads the timing values a pack overrides into `target`, and reports
/// which keys the pack defined. The dwell keys may be zero, so presence
/// cannot be read back from the merged values and is carried separately.
/// The relations between the pressure window and the stall threshold are
/// checked on the merged values, together with the rest of the
/// completeness invariant, by `completeness_reasons`.
fn apply_timing(target: &mut crate::Timing, file: &TimingFile) -> (Vec<String>, TimingGiven) {
    let mut reasons = Vec::new();
    let mut given = TimingGiven::default();
    macro_rules! take {
        ($($field:ident => $key:expr),* $(,)?) => {$(
            if let Some(value) = file.$field {
                if value > 0 {
                    target.$field = value;
                    given = given.union($key);
                } else {
                    reasons.push(format!("timing {} must be at least 1", stringify!($field)));
                }
            }
        )*};
    }
    take!(
        new_unit_step_ms => TimingGiven::NEW_UNIT_STEP_MS,
        new_unit_max_ms => TimingGiven::NEW_UNIT_MAX_MS,
        undecided_ms => TimingGiven::UNDECIDED_MS,
        heartbeat_ms => TimingGiven::HEARTBEAT_MS,
        gpu_refresh_ms => TimingGiven::GPU_REFRESH_MS,
        psi_window_ms => TimingGiven::PSI_WINDOW_MS,
        psi_threshold_us => TimingGiven::PSI_THRESHOLD_US,
    );
    macro_rules! take_or_zero {
        ($($field:ident => $key:expr),* $(,)?) => {$(
            if let Some(value) = file.$field {
                target.$field = value;
                given = given.union($key);
            }
        )*};
    }
    take_or_zero!(
        fallback_dwell_ms => TimingGiven::FALLBACK_DWELL_MS,
        cooldown_ms => TimingGiven::COOLDOWN_MS,
        quiet_ms => TimingGiven::QUIET_MS,
        system_dwell_ms => TimingGiven::SYSTEM_DWELL_MS,
    );
    if target.new_unit_step_ms > target.new_unit_max_ms {
        reasons.push("timing new_unit_step_ms must not exceed new_unit_max_ms".to_owned());
    }
    (reasons, given)
}

/// The completeness invariant of a merged rule set, as reasons. Every
/// threshold must be a finite positive number, every cadence timing must
/// be defined and positive, the five sampling intervals must be at least
/// 100 ms — `MIN_INTERVAL_US` in the sampler is 100 ms, and it refuses to
/// quantise two readings closer together than that, so a shorter cadence
/// would never produce a level — the four dwell keys must be defined, an
/// explicit zero being legal and meaning "no dwell", and the relations
/// between the pressure window and the stall threshold must hold. The
/// engine derives its timers from these numbers, and a zero heartbeat
/// would arm one at now+0 in a busy loop, so a set that fails any of this
/// must never enter service.
pub(crate) fn completeness_reasons(set: &RuleSet) -> Vec<String> {
    let mut reasons = Vec::new();
    let thresholds = &set.thresholds;
    for (name, value) in [
        ("cpu_idle_cores", thresholds.cpu_idle_cores),
        ("cpu_multi_cores", thresholds.cpu_multi_cores),
        ("io_light_mb_s", thresholds.io_light_mb_s),
        ("io_heavy_mb_s", thresholds.io_heavy_mb_s),
        ("io_direction_share", thresholds.io_direction_share),
        ("io_sequential_kib", thresholds.io_sequential_kib),
        ("mem_grow_mb_s", thresholds.mem_grow_mb_s),
        ("gpu_active", thresholds.gpu_active),
        ("gpu_busy", thresholds.gpu_busy),
        ("psi_some_pct", thresholds.psi_some_pct),
        ("psi_high_pct", thresholds.psi_high_pct),
    ] {
        if !value.is_finite() || value <= 0.0 {
            reasons.push(format!("threshold {name} is not defined by any pack in effect"));
        }
    }
    let timing = &set.timing;
    for (name, value, floor) in [
        ("new_unit_step_ms", timing.new_unit_step_ms, 100),
        ("new_unit_max_ms", timing.new_unit_max_ms, 100),
        ("undecided_ms", timing.undecided_ms, 100),
        ("heartbeat_ms", timing.heartbeat_ms, 100),
        ("gpu_refresh_ms", timing.gpu_refresh_ms, 100),
        ("psi_window_ms", timing.psi_window_ms, 1),
        ("psi_threshold_us", timing.psi_threshold_us, 1),
    ] {
        if value == 0 {
            reasons.push(format!("timing {name} is not defined by any pack in effect"));
        } else if value < floor {
            reasons.push(format!("timing {name} must be at least {floor}"));
        }
    }
    for (keys, name) in [
        (TimingGiven::FALLBACK_DWELL_MS, "fallback_dwell_ms"),
        (TimingGiven::COOLDOWN_MS, "cooldown_ms"),
        (TimingGiven::QUIET_MS, "quiet_ms"),
        (TimingGiven::SYSTEM_DWELL_MS, "system_dwell_ms"),
    ] {
        if !set.timing_given.given(keys) {
            reasons.push(format!("timing {name} is not defined by any pack in effect"));
        }
    }
    if timing.psi_window_ms > 10_000 {
        reasons.push("timing psi_window_ms must not exceed 10000".to_owned());
    }
    if timing.psi_window_ms % 2000 != 0 {
        reasons.push("timing psi_window_ms must be a multiple of 2000".to_owned());
    }
    if timing.psi_threshold_us > timing.psi_window_ms * 1000 {
        reasons.push("timing psi_threshold_us must not exceed the pressure window".to_owned());
    }
    reasons
}

/// Checks the merged rule set as a whole: unique ids, profiles that resolve
/// without a cycle, references that still exist, and the completeness
/// invariant of the thresholds and timing every pack builds on.
fn validate(set: &RuleSet) -> Vec<String> {
    let mut reasons = completeness_reasons(set);

    let mut ids = BTreeSet::new();
    for id in set.apps.iter().map(|rule| &rule.id) {
        if !ids.insert(id) {
            reasons.push(format!("two name rules share the id {id:?}"));
        }
    }
    let mut ids = BTreeSet::new();
    for id in set.fallbacks.iter().map(|rule| &rule.id) {
        if !ids.insert(id) {
            reasons.push(format!("two behaviour rules share the id {id:?}"));
        }
    }
    for (name, ids) in [
        ("scenario", set.scenarios.iter().map(|entry| &entry.id).collect::<Vec<_>>()),
        ("profile", set.profiles.iter().map(|entry| &entry.id).collect::<Vec<_>>()),
    ] {
        let mut seen = BTreeSet::new();
        for id in ids {
            if !seen.insert(id) {
                reasons.push(format!("two {name} entries share the id {id:?}"));
            }
        }
    }

    for profile in &set.profiles {
        if let Some(parent) = &profile.extends {
            if !set.profiles.iter().any(|entry| &entry.id == parent) {
                reasons.push(format!(
                    "profile {:?} extends {parent:?}, which is not declared",
                    profile.id
                ));
            } else if set.profile_needs(&profile.id).is_none() {
                reasons.push(format!(
                    "profile {:?} is part of a cycle of extends",
                    profile.id
                ));
            }
        }
    }
    let every = set
        .apps
        .iter()
        .map(|rule| (&rule.reference, &rule.effects))
        .chain(set.fallbacks.iter().map(|rule| (&rule.reference, &rule.effects)));
    for (reference, effects) in every {
        if let Some(scenario) = &effects.scenario {
            if !set.has_scenario(scenario) {
                reasons.push(format!("{reference}: scenario {scenario:?} is no longer declared"));
            }
        }
        if let Some(profile) = &effects.profile {
            if set.profile_needs(profile).is_none() {
                reasons.push(format!("{reference}: profile {profile:?} is no longer declared"));
            }
        }
    }
    reasons
}
