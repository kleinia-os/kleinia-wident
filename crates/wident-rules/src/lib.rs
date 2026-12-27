// SPDX-License-Identifier: Apache-2.0
//! wident-rules — rule packs: loading, merging, matching and evaluation.
//!
//! A rule pack is data: JSON described by `rules.d/schema/rulepack.schema.json`.
//! New scenarios, new applications and new thresholds are added by dropping a
//! file into a rules directory, never by changing the daemon. This crate is
//! the single reader of that format; the JSON Schema mirrors its structural
//! rules for the benefit of independent validators.
//!
//! # Sections and layers
//!
//! * `apps` — name rules. They match a subject's identity, and of two that
//!   match, the one using the more specific attribute wins
//!   ([`wident_model::key::IDENTITY`] lists the attributes from most to least
//!   specific). A tie is reported as a conflict and the later-loaded rule is
//!   used.
//! * `scenarios` — declarations of scenario names, optionally with
//!   conditions. An entry with conditions is a definition: evidence from
//!   devices and attention that the subject is in that scenario right now.
//! * `fallbacks` — behaviour rules over quantised levels (`cpu.cores`,
//!   `io.rate`, …). For one lane the matching rule with the highest
//!   confidence wins; ties go to the rule with more matched conditions, then
//!   to the smaller reference.
//! * `profiles` — named needs a rule refers to by name, optionally extending
//!   another profile.
//!
//! The core combines the layers per lane: name rule, then definitions, then
//! behaviour rules.
//!
//! # Scopes
//!
//! A pack read from a system directory has no scope: what it declares holds
//! for every subject. A pack read from a user's own rules directory is
//! scoped to that user, and every name rule, behaviour rule and scenario
//! definition it carries applies only to subjects of that user, whose
//! identifier is `user-<uid>/<unit name>`. The scope is a property of the
//! directory the pack was found in, never of the pack's content, and the
//! filter is applied where candidates are collected, so no evaluation code
//! needs to know about it.
//!
//! A scoped pack can only add entries: a pack that would replace a pack that
//! is already in effect, that declares thresholds or timing, or that
//! replaces a whole section is refused, because those would reach beyond the
//! subjects of the user whose directory it is.
//!
//! # Loading
//!
//! The built-in core pack is always loaded first, so thresholds and timing
//! always exist. Then every `*.json` file of every directory is loaded, the
//! directories in the order given and the files in byte order of their
//! names. A pack that is invalid is refused as a whole and reported; the
//! packs around it are not affected. A pack with the id of an earlier pack
//! replaces that earlier pack whole, and the replacement takes effect only
//! when the whole load sequence still passes validation with it in place:
//! a replacement that leaves the merged rule set incomplete or breaks a
//! pack after it is rolled back, and the earlier pack stays in effect.
//! Inside an array, an entry with the id of an earlier entry replaces it
//! (later-loaded wins), except for an entry that only declares a name. The
//! keys `override.<section>` replace a whole array. Thresholds and timing
//! merge key by key, and a merged set that is left without a threshold or
//! a timing key is refused; [`RuleSet::complete`] reports that invariant
//! to a caller about to put the set into service.

pub mod file;
mod load;
pub mod predicate;
mod regex_ffi;
pub mod view;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Serialize;
use wident_model::{key, CpuNeed, IoNeed, MemNeed, RejectedPack};

use load::{Builder, TimingGiven};

pub use predicate::{Condition, Predicate};
pub use view::View;


/// The core rule pack, compiled into the daemon. It is parsed like any
/// other pack; it is the first one loaded and defines every threshold and
/// timing value.
pub const BUILTIN_CORE: &str = include_str!("../../../rules.d/00-core.json");

/// The numbers behaviour is quantised with. `mb` counts 10^6 bytes, `kib`
/// 1024 bytes, and the pressure percentages are shares of the sampling
/// interval.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Thresholds {
    /// Average busy cores below which `cpu.cores` is `none`.
    pub cpu_idle_cores: f64,
    /// Average busy cores from which `cpu.cores` is `multi`.
    pub cpu_multi_cores: f64,
    /// Megabytes per second moved to and from storage from which `io.rate`
    /// is `light`.
    pub io_light_mb_s: f64,
    /// Megabytes per second from which `io.rate` is `heavy`.
    pub io_heavy_mb_s: f64,
    /// Share of bytes read (or written) above which `io.direction` is `read`
    /// (or `write`); otherwise it is `mixed`.
    pub io_direction_share: f64,
    /// Average storage request size in KiB from which `io.pattern` is
    /// `sequential`.
    pub io_sequential_kib: f64,
    /// Growth of memory use in megabytes per second from which `mem.growth`
    /// is `fast`.
    pub mem_grow_mb_s: f64,
    /// Share of a GPU engine class's capacity from which its level is
    /// `active`.
    pub gpu_active: f64,
    /// Share of a GPU engine class's capacity from which its level is
    /// `busy`.
    pub gpu_busy: f64,
    /// Share of the interval spent stalled from which a `pressure.*` level
    /// is `some`.
    pub psi_some_pct: f64,
    /// Share of the interval spent stalled from which a `pressure.*` level
    /// is `high`.
    pub psi_high_pct: f64,
}

/// Sampling cadence and anti-flapping durations, in milliseconds unless the
/// name says otherwise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Timing {
    /// First sampling interval of a subject that just appeared or woke up;
    /// the interval doubles until `new_unit_max_ms`.
    pub new_unit_step_ms: u64,
    /// Ceiling of the doubling sampling interval of a new subject.
    pub new_unit_max_ms: u64,
    /// Sampling interval of an active subject whose conclusions are still
    /// settling.
    pub undecided_ms: u64,
    /// Sampling interval of an active subject whose conclusions are stable.
    pub heartbeat_ms: u64,
    /// Minimum age of a task's DRM descriptor set before it is scanned again.
    pub gpu_refresh_ms: u64,
    /// Dwell of behaviour rules and scenario definitions that give none.
    pub fallback_dwell_ms: u64,
    /// Minimum time a published value stays before a less urgent one may
    /// replace it.
    pub cooldown_ms: u64,
    /// How long a less urgent or lateral proposal must persist before it is
    /// published.
    pub quiet_ms: u64,
    /// How long the focused subject and its scenario must be unchanged before
    /// the scenario becomes the system-wide one.
    pub system_dwell_ms: u64,
    /// Window of the pressure triggers. It must be a multiple of 2000,
    /// which is the only window length an unprivileged process may register.
    pub psi_window_ms: u64,
    /// Stall time within the pressure window that arms a trigger.
    pub psi_threshold_us: u64,
}

/// The needs one rule or profile declares. A need that is `None` is left to
/// the next layer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Needs {
    /// CPU need.
    pub cpu: Option<CpuNeed>,
    /// IO need.
    pub io: Option<IoNeed>,
    /// Page-cache need.
    pub mem: Option<MemNeed>,
}

impl Needs {
    /// Whether no need is declared.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// `self` with every need that `other` declares replaced.
    pub fn overridden_by(self, other: Self) -> Self {
        Self {
            cpu: other.cpu.or(self.cpu),
            io: other.io.or(self.io),
            mem: other.mem.or(self.mem),
        }
    }
}

/// A rule whose conditions hold.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// `<pack id>/<rule id>`.
    pub reference: String,
    /// Needs the rule declares, with its profile expanded.
    pub needs: Needs,
    /// Scenario the rule concludes.
    pub scenario: Option<String>,
    /// Confidence the rule declared.
    pub confidence: f64,
    /// Time the conditions had to hold first; `None` for a name rule, whose
    /// conclusion is immediate.
    pub dwell_ms: Option<u64>,
    /// Specificity of the most specific attribute tested, `0` being the
    /// most specific; `None` for a behaviour rule or a scenario definition.
    pub specificity: Option<usize>,
    /// Number of conditions of the matched rule object.
    pub conditions: usize,
}

/// The outcome of matching the name rules against one view.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NameMatch {
    /// The rule to use, when one matched.
    pub winner: Option<Hit>,
    /// References of rules of the same specificity that also matched and
    /// lost.
    pub lost: Vec<String>,
}

/// One loaded pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackInfo {
    /// Pack id.
    pub id: String,
    /// File the pack was read from; `<builtin>` for the built-in core pack.
    pub path: String,
    /// Whether this is the built-in core pack.
    pub builtin: bool,
}

/// Two name rules of equal specificity that can match one subject at once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Conflict {
    /// Reference of the earlier-loaded rule.
    pub first: String,
    /// Reference of the later-loaded rule.
    pub second: String,
    /// Attribute both rules test with that specificity.
    pub key: String,
    /// A value of that attribute that makes both match.
    pub value: String,
}

/// Why a lookup without runtime evidence cannot be evaluated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// The lookup named an attribute that is not an identity attribute.
    UnknownAttribute(String),
    /// The lookup named no identity attribute at all.
    NoIdentity,
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownAttribute(attribute) => write!(
                f,
                "unknown identity attribute {attribute:?}; the identity attributes are {}",
                key::IDENTITY.join(", ")
            ),
            Self::NoIdentity => write!(f, "at least one identity attribute is required"),
        }
    }
}

impl std::error::Error for ResolveError {}

/// What a rule or a scenario definition concludes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Effects {
    scenario: Option<String>,
    profile: Option<String>,
    needs: Needs,
}

/// A name rule.
#[derive(Debug, Clone)]
struct NameRule {
    id: String,
    reference: String,
    specificity: usize,
    predicate: Predicate,
    effects: Effects,
    confidence: f64,
    /// The user whose rules directory the rule was read from; `None` for a
    /// pack of a system directory.
    scope: Option<u32>,
}

/// A behaviour rule or a scenario definition.
#[derive(Debug, Clone)]
struct Detector {
    id: String,
    reference: String,
    predicate: Predicate,
    effects: Effects,
    confidence: f64,
    dwell_ms: Option<u64>,
    /// The user whose rules directory the rule was read from; `None` for a
    /// pack of a system directory.
    scope: Option<u32>,
}

/// A scenario name with its definitions.
#[derive(Debug, Clone)]
struct ScenarioDef {
    id: String,
    /// Ids of the packs that declared the name, in load order, one entry per
    /// pack.
    packs: Vec<String>,
    detectors: Vec<Detector>,
}

/// A named combination of needs.
#[derive(Debug, Clone)]
struct ProfileDef {
    id: String,
    extends: Option<String>,
    needs: Needs,
}

/// The complete rule set in effect.
#[derive(Debug, Clone)]
pub struct RuleSet {
    packs: Vec<PackInfo>,
    thresholds: Thresholds,
    timing: Timing,
    /// Which timing keys the packs in effect have defined, needed because
    /// the four dwell keys may legitimately be zero.
    timing_given: TimingGiven,
    profiles: Vec<ProfileDef>,
    scenarios: Vec<ScenarioDef>,
    apps: Vec<NameRule>,
    fallbacks: Vec<Detector>,
}

impl RuleSet {
    /// The rule set consisting of the built-in core pack only. A refusal
    /// here means the daemon binary itself is broken.
    pub fn builtin() -> (Self, Vec<RejectedPack>) {
        Builder::start().finish()
    }

    /// The built-in core pack followed by every rule pack of the
    /// directories, in the order given.
    pub fn load(dirs: &[PathBuf]) -> (Self, Vec<RejectedPack>) {
        let builder = Builder::start();
        let builder = dirs.iter().fold(builder, |builder, dir| builder.add_directory(dir));
        builder.finish()
    }

    /// The built-in core pack, every rule pack of the system directories and
    /// every rule pack of a user's own rules directory.
    ///
    /// `users` pairs a user id with that user's rules directory. What a pack
    /// of such a directory declares is applied only to that user's subjects,
    /// and only added: it can neither replace a pack in effect, set
    /// thresholds or timing, nor replace a whole section. A directory that
    /// does not exist is a user without rules, which is not an error and
    /// produces no refusal.
    pub fn load_scoped(dirs: &[PathBuf], users: &[(u32, PathBuf)]) -> (Self, Vec<RejectedPack>) {
        let builder = Builder::start();
        let builder = dirs.iter().fold(builder, |builder, dir| builder.add_directory(dir));
        let builder = users
            .iter()
            .fold(builder, |builder, (uid, dir)| builder.add_user_directory(*uid, dir));
        builder.finish()
    }

    /// The built-in core pack followed by the one pack of a file, as it is
    /// when nothing else is installed: what a check of that pack alone wants.
    pub fn load_file(path: &Path) -> (Self, Vec<RejectedPack>) {
        Builder::start().add_file(path).finish()
    }

    /// The packs in effect, in load order.
    pub fn packs(&self) -> &[PackInfo] {
        &self.packs
    }

    /// Whether only the built-in core pack is in effect because no pack was
    /// found on disk.
    pub fn builtin_only(&self) -> bool {
        self.packs.len() == 1 && self.packs[0].builtin
    }

    /// Thresholds in effect.
    pub fn thresholds(&self) -> &Thresholds {
        &self.thresholds
    }

    /// Timing in effect.
    pub fn timing(&self) -> &Timing {
        &self.timing
    }

    /// Whether the rule set satisfies every invariant the loader enforces
    /// on a merged set: every threshold a finite positive number, every
    /// cadence timing defined and positive, the five sampling intervals at
    /// least 100 ms, the four dwell keys defined (an explicit zero is
    /// legal and means "no dwell"), and the pressure window relations
    /// intact. The engine derives its timers from these numbers, and a
    /// zero heartbeat would arm one at now+0 in a busy loop, so a caller
    /// that is about to put a rule set into service refuses an incomplete
    /// one outright.
    pub fn complete(&self) -> bool {
        load::completeness_reasons(self).is_empty()
    }

    /// Why the rule set fails the completeness invariant; empty when it is
    /// complete. See [`RuleSet::complete`].
    pub fn completeness_reasons(&self) -> Vec<String> {
        load::completeness_reasons(self)
    }

    /// Every declared scenario name, in declaration order.
    pub fn scenarios(&self) -> impl Iterator<Item = &str> {
        self.scenarios.iter().map(|scenario| scenario.id.as_str())
    }

    /// Every declaration of a scenario: the scenario name and the id of the
    /// pack that declared it, in load order and, within one scenario, in the
    /// order the packs were loaded. A scenario declared by several packs has
    /// one entry per pack.
    pub fn scenario_declarations(&self) -> Vec<(String, String)> {
        let mut declarations = Vec::new();
        for scenario in &self.scenarios {
            for pack in &scenario.packs {
                declarations.push((scenario.id.clone(), pack.clone()));
            }
        }
        declarations
    }

    /// Whether a scenario of that name is declared.
    pub fn has_scenario(&self, name: &str) -> bool {
        self.scenarios.iter().any(|scenario| scenario.id == name)
    }

    /// Expands the needs of a profile: those of its ancestors, each nearer
    /// one overriding the one it extends. `None` when no profile of that
    /// name exists or when the chain leads in a circle.
    pub fn profile_needs(&self, id: &str) -> Option<Needs> {
        let mut needs = Needs::default();
        let mut current = Some(id);
        let mut seen = 0;
        while let Some(id) = current {
            let profile = self.profiles.iter().find(|profile| profile.id == id)?;
            seen += 1;
            if seen > self.profiles.len() {
                return None;
            }
            needs = profile.needs.overridden_by(needs);
            current = profile.extends.as_deref();
        }
        Some(needs)
    }

    /// Evaluates the name rules against `view`.
    ///
    /// Rules from a user's rules directory take part only when the subject
    /// the view describes belongs to that user.
    pub fn match_name(&self, view: &View) -> NameMatch {
        let mut best: Option<(&NameRule, usize)> = None;
        let mut lost = Vec::new();
        for rule in self.apps.iter().filter(|rule| in_scope(rule.scope, view)) {
            let Some(conditions) = rule.predicate.matches(view) else {
                continue;
            };
            match best {
                // A more specific rule keeps the lead over a later one.
                Some((current, _)) if current.specificity < rule.specificity => {}
                // Of two equally specific rules the later-loaded one wins.
                Some((current, _)) if current.specificity == rule.specificity => {
                    lost.push(current.reference.clone());
                    best = Some((rule, conditions));
                }
                _ => best = Some((rule, conditions)),
            }
        }
        NameMatch {
            winner: best.map(|(rule, conditions)| rule.hit(self, conditions)),
            lost,
        }
    }

    /// Every behaviour rule whose conditions hold, best first. Rules from a
    /// user's rules directory take part only for that user's subjects.
    pub fn fallback_hits(&self, view: &View) -> Vec<Hit> {
        self.hits(&self.fallbacks, view)
    }

    /// For every scenario definition whose conditions hold, its best
    /// matching definition. A definition from a user's rules directory takes
    /// part only for that user's subjects.
    pub fn scenario_hits(&self, view: &View) -> Vec<Hit> {
        let mut hits: Vec<Hit> = self
            .scenarios
            .iter()
            .filter_map(|scenario| self.hits(&scenario.detectors, view).into_iter().next())
            .collect();
        hits.sort_by(|a, b| {
            b.confidence
                .total_cmp(&a.confidence)
                .then_with(|| b.conditions.cmp(&a.conditions))
                .then_with(|| a.reference.cmp(&b.reference))
        });
        hits
    }

    /// The hits of `detectors` whose conditions hold and whose scope admits
    /// `view`, best first.
    fn hits(&self, detectors: &[Detector], view: &View) -> Vec<Hit> {
        let mut hits: Vec<(&Detector, usize)> = detectors
            .iter()
            .filter(|detector| in_scope(detector.scope, view))
            .filter_map(|detector| Some((detector, detector.predicate.matches(view)?)))
            .collect();
        hits.sort_by(|(a, a_conditions), (b, b_conditions)| {
            b.confidence
                .total_cmp(&a.confidence)
                .then_with(|| b_conditions.cmp(a_conditions))
                .then_with(|| a.reference.cmp(&b.reference))
        });
        hits.into_iter()
            .map(|(detector, conditions)| detector.hit(self, conditions))
            .collect()
    }

    /// Name-rule conflicts that can be decided without a subject: two rules
    /// of equal specificity, both comparing their most specific attribute
    /// with a literal, where one literal satisfies the other rule too. Rules
    /// of different scopes never apply to one subject at once, so they are
    /// not compared.
    pub fn conflicts(&self) -> Vec<Conflict> {
        let mut conflicts = Vec::new();
        for (index, first) in self.apps.iter().enumerate() {
            for second in &self.apps[index + 1..] {
                if first.specificity != second.specificity || first.scope != second.scope {
                    continue;
                }
                let key = key::IDENTITY[first.specificity];
                // One witness per pair of rules is enough to report it.
                let first_witness = first
                    .predicate
                    .conditions_on(key)
                    .flat_map(Condition::literals)
                    .chain(
                        second
                            .predicate
                            .conditions_on(key)
                            .flat_map(Condition::literals),
                    )
                    .find(|literal| {
                        let admits = |rule: &NameRule| {
                            rule.predicate
                                .conditions_on(key)
                                .any(|condition| condition.admits(literal))
                        };
                        admits(first) && admits(second)
                    });
                if let Some(value) = first_witness {
                    conflicts.push(Conflict {
                        first: first.reference.clone(),
                        second: second.reference.clone(),
                        key: key.to_owned(),
                        value: value.to_owned(),
                    });
                }
            }
        }
        conflicts.sort_by(|a, b| (&a.first, &a.second).cmp(&(&b.first, &b.second)));
        conflicts
    }
}

impl Effects {
    /// The needs declared directly, with the referenced profile expanded
    /// underneath; `Err` names a profile that does not exist.
    fn resolve(&self, rules: &RuleSet) -> Result<Needs, String> {
        let needs = match &self.profile {
            Some(profile) => rules
                .profile_needs(profile)
                .ok_or_else(|| format!("profile {profile:?} is not declared"))?,
            None => Needs::default(),
        };
        Ok(needs.overridden_by(self.needs))
    }
}

impl RuleSet {
    /// An empty rule set: nothing declared, thresholds and timing zero, no
    /// timing key defined. Only the built-in core pack is ever merged into
    /// it.
    fn empty() -> Self {
        Self {
            packs: Vec::new(),
            thresholds: Thresholds::default(),
            timing: Timing::default(),
            timing_given: TimingGiven::default(),
            profiles: Vec::new(),
            scenarios: Vec::new(),
            apps: Vec::new(),
            fallbacks: Vec::new(),
        }
    }

}

impl NameRule {
    fn hit(&self, rules: &RuleSet, conditions: usize) -> Hit {
        Hit {
            reference: self.reference.clone(),
            needs: self.effects.resolve(rules).unwrap_or_default(),
            scenario: self.effects.scenario.clone(),
            confidence: self.confidence,
            dwell_ms: None,
            specificity: Some(self.specificity),
            conditions,
        }
    }
}

impl Detector {
    fn hit(&self, rules: &RuleSet, conditions: usize) -> Hit {
        Hit {
            reference: self.reference.clone(),
            needs: self.effects.resolve(rules).unwrap_or_default(),
            scenario: self.effects.scenario.clone(),
            confidence: self.confidence,
            dwell_ms: Some(self.dwell_ms.unwrap_or(rules.timing.fallback_dwell_ms)),
            specificity: None,
            conditions,
        }
    }
}

/// Whether a rule of `scope` may be applied to the subject `view` describes.
///
/// A rule of a system pack applies to everything. A rule of a user's rules
/// directory applies only to a subject of that user: one whose identifier is
/// `user-<uid>/<unit name>`. The identifier itself is not an attribute of a
/// view, so the user is taken from what the view says about the subject: the
/// cgroup of a user's unit lies below `/user.slice/user-<uid>.slice`, and a
/// lookup may name the subject identifier as the unit. A view that says
/// neither — a lookup by identity alone — is nobody's subject, and no
/// scoped rule applies to it.
fn in_scope(scope: Option<u32>, view: &View) -> bool {
    match scope {
        None => true,
        Some(uid) => subject_user(view) == Some(uid),
    }
}

/// The user whose session the subject `view` describes belongs to: the user
/// of its cgroup, or the user a unit that is a subject identifier names.
fn subject_user(view: &View) -> Option<u32> {
    view.get(key::UNIT)
        .iter()
        .find_map(|unit| {
            let rest = unit.strip_prefix("user-")?;
            let (uid, _) = rest.split_once('/')?;
            uid.parse().ok()
        })
        .or_else(|| {
            view.get(key::CGROUP).iter().find_map(|cgroup| {
                cgroup.split('/').find_map(|part| {
                    let slice = part.strip_suffix(".slice")?;
                    slice.strip_prefix("user-")?.parse().ok()
                })
            })
        })
}

/// Builds the view for a lookup without runtime evidence from single-valued
/// keys. Every key must be an identity attribute, and an empty value means
/// the attribute is absent.
pub fn identity_view(keys: &BTreeMap<String, String>) -> Result<View, ResolveError> {
    let mut view = View::new();
    for (attribute, value) in keys {
        if key::specificity(attribute).is_none() {
            return Err(ResolveError::UnknownAttribute(attribute.clone()));
        }
        if !value.is_empty() {
            view.set(attribute, [value]);
        }
    }
    if view.is_empty() {
        return Err(ResolveError::NoIdentity);
    }
    Ok(view)
}

#[cfg(test)]
mod tests;
