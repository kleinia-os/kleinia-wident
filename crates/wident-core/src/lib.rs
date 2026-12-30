// SPDX-License-Identifier: Apache-2.0
//! wident-core — the pure decision core of wident.
//!
//! The core turns events into profiles. It owns the subject registry, the
//! task table, identity resolution, the sampling cadence, the state machine
//! that decides what gets published and when, and the system-wide dominant
//! scenario. It performs no I/O of its own: it is driven by time-stamped
//! [`Event`]s, it asks for data only through [`Command`]s, and its only
//! notion of time is the microsecond value every call receives. The one
//! table handed in beside the events is [`Applications`], the applications
//! of executables; a core that is given none looks nothing up. That makes
//! it deterministic: the same event stream and the same rule set always
//! produce the same outputs, whether the stream arrives live or from a
//! trace.
//!
//! # Subjects and tasks
//!
//! A subject is a systemd unit that owns a cgroup. It appears with
//! [`Event::UnitAppeared`] and ends with [`Event::UnitRemoved`] or with the
//! loss of its manager. A task is a thread-group leader identified by its
//! pid and start time; it belongs to the subject whose cgroup path is the
//! longest prefix of the task's cgroup path, so tasks that systemd placed
//! in a nested cgroup still count towards their unit.
//!
//! # How a profile is formed
//!
//! On every event the core rebuilds the attribute view of each affected
//! subject and evaluates the rule set in three layers. For each lane —
//! `cpu`, `io`, `mem` and `scenario` — the first layer that provides a value
//! wins: the matching name rule, then the active scenario definitions, then
//! the matching behaviour rules. Behaviour rules and scenario definitions
//! only count once their conditions have held for their dwell time.
//!
//! # What gets published
//!
//! A proposed value does not become the published one at once. A value
//! sourced from a name rule, and any move to a more urgent value, is
//! published when it is due; a less urgent or lateral value has to persist
//! for the quiet period and may not replace a value younger than the
//! cooldown. The core reports a change only when a published value changes
//! — never for the numbers in `devices`, the volatile identity lists, or
//! the `stable_ms` fields.
//!
//! # Time
//!
//! All `now_us` arguments are microseconds of `CLOCK_MONOTONIC`. The driver
//! calls [`Engine::due_timers`] whenever [`Engine::next_deadline_us`] has
//! been reached; a returned `None` means the core needs no timer, which is
//! the state of an idle system.

use std::collections::BTreeMap;
use std::path::PathBuf;

use wident_model::{
    key, AgentClass, Attention, AttentionState, AxisState, Axes, Command, Devices, Event, Evidence,
    EvidenceKind, Identity, Launch, Profile, SCHEMA_VERSION, SourceStatus, SystemState,
};
use wident_rules::{Hit, RuleSet, View};

mod engine;
pub use engine::{Application, Applications};

pub mod identity;
pub mod sampler;
pub mod state;
pub mod tasks;


/// What the core produced while handling one input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    /// A request to the signal sources.
    Command(Command),
    /// A published value of the subject's profile changed.
    ProfileChanged {
        /// Subject identifier.
        unit: String,
    },
    /// The subject ended; its profile is no longer available.
    SubjectRemoved {
        /// Subject identifier.
        unit: String,
    },
    /// The system-wide state changed.
    SystemChanged,
}

/// Number of subjects and tasks currently tracked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    /// Tracked subjects.
    pub subjects: usize,
    /// Tracked thread-group leaders.
    pub tasks: usize,
}

/// What matching the rule set has cost the core so far. The core only ever
/// adds to these: a later reading is never smaller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tallies {
    /// Re-evaluations of a subject. Each rebuilds the subject's attribute
    /// view and matches the rule set against it.
    pub evaluations: u64,
    /// Passes of the name layer over a rebuilt view.
    pub name_match_runs: u64,
    /// Passes of the behaviour layers — the scenario definitions and the
    /// fallback rules, which a re-evaluation runs together. A subject that
    /// aggregates its descendants matches no behaviour layer, so its runs
    /// count here neither.
    pub behaviour_match_runs: u64,
}

/// The decision core.
#[derive(Debug)]
pub struct Engine {
    /// Rule set in effect.
    rules: RuleSet,
    /// Everything the core remembers between two inputs.
    inner: engine::Inner,
}

impl Engine {
    /// Creates an engine driven by `rules`. The engine starts with no
    /// manager, subject or task.
    pub fn new(rules: RuleSet) -> Self {
        Self {
            rules,
            inner: engine::Inner::new(),
        }
    }

    /// Hands the core the applications of executables, which name a subject
    /// whose unit name carries no desktop-entry id. The table is built by the
    /// driver from the AppStream catalogs of the machine; a core that is
    /// given none, which is what a replay does, looks nothing up.
    pub fn set_applications(&mut self, applications: Applications) {
        self.inner.set_applications(applications);
    }

    /// Tells the core where the cgroup v2 filesystem is mounted. Every
    /// profile it publishes carries the subject's cgroup with that mount
    /// point as its prefix; see [`Profile::cgroup`]. The driver reads it
    /// from the mount table of the running system, and a core that is never
    /// told, which is what a replay of a trace is, reports the path every
    /// distribution mounts cgroup2 on.
    pub fn set_cgroup_root(&mut self, root: PathBuf) {
        self.inner.set_cgroup_root(root);
    }

    /// The rule set in effect.
    pub fn rules(&self) -> &RuleSet {
        &self.rules
    }

    /// Replaces the rule set. Subjects, tasks and published values are kept,
    /// thresholds and timing switch at once, and every subject is
    /// re-evaluated so that the outputs describe what the new rules change.
    pub fn replace_rules(&mut self, now_us: u64, rules: RuleSet) -> Vec<Output> {
        self.rules = rules;
        self.inner.replace_rules(&self.rules, now_us)
    }

    /// Handles one event observed at `now_us`.
    pub fn handle(&mut self, now_us: u64, event: Event) -> Vec<Output> {
        self.inner.handle(&self.rules, now_us, event)
    }

    /// Fires every timer due at `now_us`, in deadline order, and returns how
    /// many fired together with what they produced. The driver calls this
    /// once `now_us` has reached [`Engine::next_deadline_us`]; an earlier
    /// time fires nothing.
    pub fn due_timers(&mut self, now_us: u64) -> (usize, Vec<Output>) {
        self.inner.due_timers(&self.rules, now_us)
    }

    /// Deadline of the earliest pending timer, or `None` when the core has
    /// none.
    pub fn next_deadline_us(&self) -> Option<u64> {
        self.inner.next_deadline_us()
    }

    /// Identifiers of every tracked subject, sorted.
    pub fn subjects(&self) -> Vec<String> {
        self.inner.subjects()
    }

    /// The current profile of a subject, or `None` when it is not tracked.
    pub fn profile(&self, unit: &str) -> Option<Profile> {
        self.inner.profile(unit)
    }

    /// The system-wide state as of `now_us`.
    pub fn system_state(&self, now_us: u64) -> SystemState {
        self.inner.system_state(&self.rules, now_us)
    }

    /// Numbers of tracked subjects and tasks.
    pub fn counts(&self) -> Counts {
        self.inner.counts()
    }

    /// What matching the rule set has cost so far; see [`Tallies`].
    pub fn tallies(&self) -> Tallies {
        self.inner.tallies()
    }

    /// Evaluates the name rules against a view built by the caller, without
    /// runtime evidence: every lane comes from the name rule that matches,
    /// or stays unknown. Used by the `Resolve` method. The profile it
    /// returns names no subject and therefore no cgroup, and carries the
    /// change counter as it stands, which is that of the last change the
    /// core published.
    pub fn resolve(&self, view: &View) -> Profile {
        /// One axis of a lookup: the need the name rule declares, or unknown.
        fn resolved<T: Copy>(need: Option<T>, source: Option<&Hit>) -> AxisState<T> {
            match (need, source) {
                (Some(value), Some(hit)) => AxisState {
                    value: Some(value),
                    confidence: hit.confidence,
                    source: Some(hit.reference.clone()),
                    stable_ms: 0,
                },
                _ => AxisState::unknown(),
            }
        }

        /// The one value of a single-valued attribute.
        fn single(view: &View, attribute: &str) -> Option<String> {
            view.get(attribute).first().cloned()
        }

        /// A list attribute in sorted order, cut to the model's cap.
        fn list(view: &View, attribute: &str) -> (Vec<String>, usize) {
            let values = view.get(attribute);
            (
                values.iter().take(Identity::LIST_CAP).cloned().collect(),
                values.len(),
            )
        }

        let matched = self.rules.match_name(view);
        let source = matched.winner.as_ref();
        let needs = source.map(|hit| hit.needs).unwrap_or_default();
        let (exe, exe_count) = list(view, key::EXE);
        let (names, names_count) = list(view, key::COMM);
        let evidence = match source {
            Some(hit) if !needs.is_empty() => vec![Evidence {
                kind: EvidenceKind::Name,
                rule: hit.reference.clone(),
                confidence: hit.confidence,
                lanes: [
                    (needs.cpu.is_some(), "cpu"),
                    (needs.io.is_some(), "io"),
                    (needs.mem.is_some(), "mem"),
                ]
                .into_iter()
                .filter(|(declared, _)| *declared)
                .map(|(_, lane)| lane.to_owned())
                .collect(),
            }],
            _ => Vec::new(),
        };
        Profile {
            schema: SCHEMA_VERSION,
            unit: String::new(),
            identity: Identity {
                // A launch value that is not a launch class is not one.
                launch: single(view, key::LAUNCH).and_then(|launch| Launch::parse(&launch)),
                desktop_id: single(view, key::DESKTOP_ID),
                desktop_categories: view.get(key::DESKTOP_CATEGORY).iter().cloned().collect(),
                flatpak_id: single(view, key::FLATPAK_ID),
                steam_appid: single(view, key::STEAM_APPID),
                rpm: single(view, key::RPM),
                exe,
                exe_count,
                names,
                names_count,
                agent_class: single(view, key::AGENT_CLASS)
                    .and_then(|class| AgentClass::parse(&class)),
            },
            attention: AttentionState {
                state: Attention::Unknown,
                fullscreen: false,
            },
            axes: Axes {
                cpu: resolved(needs.cpu, source),
                io: resolved(needs.io, source),
                mem: resolved(needs.mem, source),
            },
            devices: Devices {
                gpu: None,
                audio: None,
            },
            scenario: source.and_then(|hit| hit.scenario.clone()),
            stable_ms: 0,
            evidence,
            revision: self.inner.revision(),
            cgroup: None,
        }
    }

    /// The state of every signal source, by name, as of the last
    /// [`Event::SourceStatus`] events.
    pub fn source_status(&self) -> &BTreeMap<String, SourceStatus> {
        self.inner.source_status()
    }
}
