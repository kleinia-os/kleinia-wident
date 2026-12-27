// SPDX-License-Identifier: Apache-2.0
//! The on-disk shape of a rule pack, one structure per JSON object.
//!
//! Every structure refuses unknown fields, so a misspelt key is an error
//! instead of a rule that silently never fires.

use std::collections::BTreeMap;

use serde::Deserialize;
use wident_model::{CpuNeed, IoNeed, MemNeed};

/// The values an attribute is compared with: one specification or
/// alternatives.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub(crate) enum ValueSpec {
    /// One specification.
    One(String),
    /// Alternatives; any of them matching is a match.
    Any(Vec<String>),
}

impl ValueSpec {
    /// A single specification.
    #[cfg(test)]
    pub(crate) fn one(spec: &str) -> Self {
        Self::One(spec.to_owned())
    }

    /// The specifications, in file order.
    pub(crate) fn specs(&self) -> &[String] {
        match self {
            Self::One(spec) => std::slice::from_ref(spec),
            Self::Any(specs) => specs,
        }
    }
}

/// The conditions of one rule object: attribute name to value specification.
pub(crate) type Conditions = BTreeMap<String, ValueSpec>;

/// The needs a rule or a profile declares. A need that is absent is left to
/// the next layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NeedsFile {
    /// CPU need.
    #[serde(default, rename = "cpu")]
    pub cpu: Option<CpuNeed>,
    /// IO need.
    #[serde(default, rename = "io")]
    pub io: Option<IoNeed>,
    /// Page-cache need.
    #[serde(default, rename = "mem")]
    pub mem: Option<MemNeed>,
}

/// One rule of the `apps` and `fallbacks` sections.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuleFile {
    /// Rule id.
    pub id: String,
    /// Conditions that must all hold.
    #[serde(default, rename = "match")]
    pub all: Option<Conditions>,
    /// Alternatives.
    #[serde(default, rename = "match_any")]
    pub any: Option<Vec<Conditions>>,
    /// Scenario to conclude.
    #[serde(default)]
    pub scenario: Option<String>,
    /// Named combination of needs to take.
    #[serde(default)]
    pub profile: Option<String>,
    /// Needs given directly.
    #[serde(flatten)]
    pub needs: NeedsFile,
    /// Confidence of the conclusion.
    #[serde(default)]
    pub confidence: Option<f64>,
    /// Time the conditions must hold first.
    #[serde(default)]
    pub dwell_ms: Option<u64>,
}

impl RuleFile {
    /// Whether the rule declares at least one effect.
    pub(crate) fn has_effect(&self) -> bool {
        self.scenario.is_some() || self.profile.is_some() || self.needs != NeedsFile::default()
    }

    /// Whether the rule has conditions.
    pub(crate) fn has_conditions(&self) -> bool {
        self.all.as_ref().is_some_and(|all| !all.is_empty())
            || self.any.as_ref().is_some_and(|any| !any.is_empty())
    }
}

/// One entry of the `profiles` section.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProfileFile {
    /// Profile id.
    pub id: String,
    /// Profile whose needs this one starts from.
    #[serde(default)]
    pub extends: Option<String>,
    /// Needs given directly.
    #[serde(flatten)]
    pub needs: NeedsFile,
}

/// Every threshold; all optional so that a pack can override a few.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ThresholdsFile {
    /// Average busy cores below which `cpu.cores` is `none`.
    #[serde(default)] pub cpu_idle_cores: Option<f64>,
    /// Average busy cores from which `cpu.cores` is `multi`.
    #[serde(default)] pub cpu_multi_cores: Option<f64>,
    /// Megabytes per second moved to and from storage from which `io.rate` is `light`.
    #[serde(default)] pub io_light_mb_s: Option<f64>,
    /// Megabytes per second from which `io.rate` is `heavy`.
    #[serde(default)] pub io_heavy_mb_s: Option<f64>,
    /// Share of bytes read (or written) above which `io.direction` is `read` (or `write`).
    #[serde(default)] pub io_direction_share: Option<f64>,
    /// Average storage request size in KiB from which `io.pattern` is `sequential`.
    #[serde(default)] pub io_sequential_kib: Option<f64>,
    /// Growth of memory use in megabytes per second from which `mem.growth` is `fast`.
    #[serde(default)] pub mem_grow_mb_s: Option<f64>,
    /// Share of a GPU engine class's capacity from which its level is `active`.
    #[serde(default)] pub gpu_active: Option<f64>,
    /// Share of a GPU engine class's capacity from which its level is `busy`.
    #[serde(default)] pub gpu_busy: Option<f64>,
    /// Share of the interval spent stalled from which a `pressure.*` level is `some`.
    #[serde(default)] pub psi_some_pct: Option<f64>,
    /// Share of the interval spent stalled from which a `pressure.*` level is `high`.
    #[serde(default)] pub psi_high_pct: Option<f64>,
}

impl ThresholdsFile {
    /// Whether the pack sets no threshold at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.cpu_idle_cores.is_none()
            && self.cpu_multi_cores.is_none()
            && self.io_light_mb_s.is_none()
            && self.io_heavy_mb_s.is_none()
            && self.io_direction_share.is_none()
            && self.io_sequential_kib.is_none()
            && self.mem_grow_mb_s.is_none()
            && self.gpu_active.is_none()
            && self.gpu_busy.is_none()
            && self.psi_some_pct.is_none()
            && self.psi_high_pct.is_none()
    }
}

/// Every timing value; all optional so that a pack can override a few.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TimingFile {
    /// First sampling interval of a subject that just appeared or woke up.
    #[serde(default)] pub new_unit_step_ms: Option<u64>,
    /// Ceiling of the doubling sampling interval of a new subject.
    #[serde(default)] pub new_unit_max_ms: Option<u64>,
    /// Sampling interval of an active subject whose conclusions are still settling.
    #[serde(default)] pub undecided_ms: Option<u64>,
    /// Sampling interval of an active subject whose conclusions are stable.
    #[serde(default)] pub heartbeat_ms: Option<u64>,
    /// Minimum age of a task's DRM descriptor set before it is scanned again.
    #[serde(default)] pub gpu_refresh_ms: Option<u64>,
    /// Dwell of behaviour rules and scenario definitions that give none.
    #[serde(default)] pub fallback_dwell_ms: Option<u64>,
    /// Minimum time a published value stays before a less urgent one may replace it.
    #[serde(default)] pub cooldown_ms: Option<u64>,
    /// How long a less urgent or lateral proposal must persist before it is published.
    #[serde(default)] pub quiet_ms: Option<u64>,
    /// How long the focused subject and its scenario must be unchanged before the scenario becomes the system-wide one.
    #[serde(default)] pub system_dwell_ms: Option<u64>,
    /// Window of the pressure triggers; must be a multiple of 2000.
    #[serde(default)] pub psi_window_ms: Option<u64>,
    /// Stall time within the pressure window that arms a trigger.
    #[serde(default)] pub psi_threshold_us: Option<u64>,
}

impl TimingFile {
    /// Whether the pack sets no timing value at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.new_unit_step_ms.is_none()
            && self.new_unit_max_ms.is_none()
            && self.undecided_ms.is_none()
            && self.heartbeat_ms.is_none()
            && self.gpu_refresh_ms.is_none()
            && self.fallback_dwell_ms.is_none()
            && self.cooldown_ms.is_none()
            && self.quiet_ms.is_none()
            && self.system_dwell_ms.is_none()
            && self.psi_window_ms.is_none()
            && self.psi_threshold_us.is_none()
    }
}

/// A whole rule pack file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PackFile {
    /// Format version.
    pub schema: u32,
    /// Pack id.
    pub id: String,
    /// Thresholds.
    #[serde(default)]
    pub thresholds: ThresholdsFile,
    /// Timing.
    #[serde(default)]
    pub timing: TimingFile,
    /// Name rules.
    #[serde(default)]
    pub apps: Vec<RuleFile>,
    /// Behaviour rules.
    #[serde(default)]
    pub fallbacks: Vec<RuleFile>,
    /// Scenario entries.
    #[serde(default)]
    pub scenarios: Vec<ScenarioFile>,
    /// Profiles.
    #[serde(default)]
    pub profiles: Vec<ProfileFile>,
    /// Replaces the accumulated name rules.
    #[serde(default, rename = "override.apps")]
    pub override_apps: Option<Vec<RuleFile>>,
    /// Replaces the accumulated behaviour rules.
    #[serde(default, rename = "override.fallbacks")]
    pub override_fallbacks: Option<Vec<RuleFile>>,
    /// Replaces the accumulated scenario entries.
    #[serde(default, rename = "override.scenarios")]
    pub override_scenarios: Option<Vec<ScenarioFile>>,
    /// Replaces the accumulated profiles.
    #[serde(default, rename = "override.profiles")]
    pub override_profiles: Option<Vec<ProfileFile>>,
}

/// One entry of the `scenarios` section: a declaration, or a definition
/// when it has conditions.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScenarioFile {
    /// Scenario name.
    pub id: String,
    /// Conditions that must all hold.
    #[serde(default, rename = "match")]
    pub all: Option<Conditions>,
    /// Alternatives.
    #[serde(default, rename = "match_any")]
    pub any: Option<Vec<Conditions>>,
    /// Named combination of needs to take.
    #[serde(default)]
    pub profile: Option<String>,
    /// Needs given directly.
    #[serde(flatten)]
    pub needs: NeedsFile,
    /// Confidence of the definition.
    #[serde(default)]
    pub confidence: Option<f64>,
    /// Time the conditions must hold first.
    #[serde(default)]
    pub dwell_ms: Option<u64>,
}

impl ScenarioFile {
    /// Whether the entry has conditions.
    pub(crate) fn has_conditions(&self) -> bool {
        self.all.as_ref().is_some_and(|all| !all.is_empty())
            || self.any.as_ref().is_some_and(|any| !any.is_empty())
    }
}
