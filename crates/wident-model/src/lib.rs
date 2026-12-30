// SPDX-License-Identifier: Apache-2.0
//! wident-model — the data vocabulary every wident crate speaks.
//!
//! wident identifies workloads; it never switches policies. What earlier
//! designs flattened into one mutually exclusive label is split here into
//! layers that answer different questions, because the policy hooks of the
//! three schedmgr domains do not line up with application archetypes:
//!
//! * **Identity** ([`Identity`]) — what a subject *is*: its launch class and
//!   its names (desktop id, Flatpak id, Steam AppID, package, executables).
//! * **Needs** ([`CpuNeed`], [`IoNeed`], [`MemNeed`]) — what a subject
//!   currently needs from each policy domain. One axis per domain, so a
//!   consumer reads exactly the axis it is responsible for.
//! * **Attention** ([`Attention`]) — whether the user is looking at it.
//! * **Devices** ([`Devices`]) — GPU engines and audio streams in use.
//! * **Scenario** — one optional label from an open vocabulary (game,
//!   video-call, build, …) that rule packs may extend without touching the
//!   daemon.
//!
//! # Contracts carried by this crate
//!
//! * A **subject** is a systemd unit that owns a cgroup (a `.service` or a
//!   `.scope`), because cgroups are where every schedmgr domain attaches its
//!   policy. Its identifier is the unit name for the system manager and
//!   `user-<uid>/<unit name>` for a user manager (see [`Manager::subject_id`]).
//! * A **task** is a thread-group leader identified by its pid *and* its
//!   start time, so a recycled pid can never be mistaken for an earlier one.
//! * The **profile** ([`Profile`]) is the only published conclusion. Its
//!   axis vocabularies are fixed and versioned by [`SCHEMA_VERSION`]; an axis
//!   with no evidence is `unknown`, which means “abstain, use the default
//!   policy”.
//! * Events ([`Event`]) are everything the signal sources observe, in the
//!   state *before* any judgement. A recorded event stream can therefore be
//!   replayed through later rule and state-machine revisions. Commands
//!   ([`Command`]) are the only way the pure core asks the outside world for
//!   more data.
//!
//! Nothing in this crate performs I/O.

pub mod command;
pub mod event;
pub mod key;
pub mod subject;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub use command::Command;
pub use event::{
    AgentInfo, AudioDirection, AudioState, CgroupStat, DesktopEntry, EngineCounters, Event,
    GpuCounters, IoStat, PressureScope, Resource, Source, TaskId, Window,
};
pub use subject::Manager;

/// Version of every JSON document this crate defines: profiles, system
/// state and the rule-pack format. It is bumped whenever an axis vocabulary,
/// a profile key or a merge rule changes in a way consumers must notice.
///
/// Version 2 added `ListScenarios` to the daemon's interface. Version 3
/// added the change counter `revision` to the profile and to the system
/// state, and the subject's `cgroup` path to the profile.
pub const SCHEMA_VERSION: u32 = 3;

/// A vocabulary whose values are part of the consumer contract.
///
/// The wire spelling is kebab-case. Parsing the wire spelling of a value that
/// is not part of the vocabulary yields `None`; there is no catch-all
/// variant, so an unknown value can never silently become a valid one.
pub trait Vocabulary: Sized + Copy + Eq + std::fmt::Debug {
    /// Every value, in declaration order.
    const ALL: &'static [&'static str];

    /// The wire spelling of this value.
    fn as_str(&self) -> &'static str;

    /// Parses a wire spelling.
    fn parse(text: &str) -> Option<Self>;

    /// Position in [`Vocabulary::ALL`]; `0` for the first declared value.
    fn rank(&self) -> usize {
        Self::ALL.iter().position(|text| *text == self.as_str()).unwrap_or(0)
    }
}

/// Declares a vocabulary: the enum, its wire spelling and the trait, plus
/// the same three operations as inherent methods, so that using them needs
/// no import of [`Vocabulary`].
macro_rules! vocabulary {
    ($(#[$doc:meta])* $ty:ident { $($(#[$vdoc:meta])* $variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(rename_all = "kebab-case")]
        pub enum $ty {
            $($(#[$vdoc])* $variant),+
        }

        impl $ty {
            /// The wire spelling of this value.
            pub fn as_str(&self) -> &'static str {
                match self {
                    $($ty::$variant => $text,)+
                }
            }

            /// Parses a wire spelling.
            pub fn parse(text: &str) -> Option<Self> {
                Some(match text {
                    $($text => $ty::$variant,)+
                    _ => return None,
                })
            }

            /// Position in [`Vocabulary::ALL`]; `0` for the first declared value.
            pub fn position(&self) -> usize {
                <Self as Vocabulary>::rank(self)
            }
        }

        impl Vocabulary for $ty {
            const ALL: &'static [&'static str] = &[$($text),+];

            fn as_str(&self) -> &'static str {
                self.as_str()
            }

            fn parse(text: &str) -> Option<Self> {
                Self::parse(text)
            }
        }
    };
}

vocabulary! {
    /// What a subject needs from the CPU scheduler, declared from the least
    /// to the most urgent value. Urgency decides how the state machine treats
    /// a change: moving to a more urgent value is published as soon as it is
    /// due, moving to a less urgent one has to persist first.
    CpuNeed {
        /// Uses no measurable CPU time.
        Idle => "idle",
        /// Uses little CPU and is not what the user is looking at; throughput
        /// does not matter.
        Background => "background",
        /// CPU-bound and wants many cores; latency of individual tasks is
        /// irrelevant.
        Throughput => "throughput",
        /// The user interacts with it; wake-up latency and input-to-response
        /// time dominate.
        Interactive => "interactive",
        /// Has hard real-time deadlines (live audio or video).
        Realtime => "realtime",
    }
}

impl CpuNeed {
    /// Urgency class used by the state machine: the position in the
    /// vocabulary, `idle` being `0`.
    pub fn rank(&self) -> usize {
        <Self as Vocabulary>::rank(self)
    }
}

vocabulary! {
    /// What a subject needs from the IO scheduler. Only `none` is ordered
    /// (below everything else); the other four describe a pattern and are
    /// lateral to each other.
    IoNeed {
        /// Produces no measurable IO.
        None => "none",
        /// Small, scattered requests whose latency the user waits for.
        Latency => "latency",
        /// Sustained reading of large runs of data; throughput matters,
        /// individual request latency does not.
        StreamRead => "stream-read",
        /// Sustained writing of large runs of data; throughput matters,
        /// individual request latency does not.
        StreamWrite => "stream-write",
        /// Heavy IO in both directions without a single dominant pattern.
        Mixed => "mixed",
    }
}

vocabulary! {
    /// What a subject needs from the page-cache policy.
    MemNeed {
        /// Memory use is steady: neither streaming through the page cache
        /// nor growing.
        Stable => "stable",
        /// Pushes far more bytes through the page cache than it keeps, so
        /// cached pages are worth evicting early.
        Streaming => "streaming",
        /// Memory use is rising continuously; reclaim is about to matter.
        Growing => "growing",
    }
}

impl IoNeed {
    /// Urgency class used by the state machine: `0` for `none`, `1` for every
    /// pattern, since no pattern is more urgent than another.
    pub fn rank(&self) -> usize {
        usize::from(!matches!(self, IoNeed::None))
    }
}

impl MemNeed {
    /// Urgency class used by the state machine: `0` for `stable`, `1` for
    /// both unstable values.
    pub fn rank(&self) -> usize {
        usize::from(!matches!(self, MemNeed::Stable))
    }
}

vocabulary! {
    /// Where a subject was started from, derived from its unit name, its
    /// cgroup path and its manager — never from behaviour.
    Launch {
        /// A service of the system manager (or a system scope that is not a
        /// session, machine or container).
        SystemService => "system-service",
        /// A service of a user manager.
        UserService => "user-service",
        /// A desktop application scope of a user session (`app-*.scope`).
        UserApp => "user-app",
        /// A Flatpak application (`app-flatpak-*.scope`).
        Flatpak => "flatpak",
        /// A container workload (`docker-*.scope`, `libpod-*.scope`, …).
        Container => "container",
        /// A virtual machine (`machine-qemu*.scope`).
        Vm => "vm",
        /// A login session (`session-<n>.scope`): a terminal, an SSH login
        /// or anything else started outside an application scope.
        Session => "session",
    }
}

vocabulary! {
    /// The class of an agent as recorded by the kernel's agent control
    /// block. A value is present only when a task of the subject is a member
    /// of a published agent.
    AgentClass {
        /// An application agent.
        App => "app",
        /// A system agent.
        Sys => "sys",
    }
}

vocabulary! {
    /// Whether the user is looking at a subject.
    Attention {
        /// The subject owns the focused window.
        Focused => "focused",
        /// The subject owns at least one shown window, but not the focused
        /// one.
        Visible => "visible",
        /// The subject owns no shown window (or none at all).
        Background => "background",
        /// No focus source is available for the subject's session, so
        /// nothing is known. This is abstention, not a claim of “background”.
        Unknown => "unknown",
    }
}

/// Serialize an absent axis value as the wire word `unknown` and parse it
/// back, so consumers never have to distinguish `null` from a missing key.
mod unknown_as_none {
    use serde::{de::IntoDeserializer, Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<T: Serialize, S: Serializer>(
        value: &Option<T>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => value.serialize(serializer),
            None => serializer.serialize_str("unknown"),
        }
    }

    pub fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<T>, D::Error> {
        let text = String::deserialize(deserializer)?;
        if text == "unknown" {
            return Ok(None);
        }
        T::deserialize(text.into_deserializer()).map(Some)
    }
}

/// The published conclusion about one need axis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound(serialize = "T: Serialize", deserialize = "T: Deserialize<'de>"))]
pub struct AxisState<T> {
    /// The value, or `None` when the evidence did not support any value
    /// (wire spelling `unknown`).
    #[serde(with = "unknown_as_none")]
    pub value: Option<T>,
    /// Confidence declared by the rule that produced the value, `0.0` when
    /// the value is unknown.
    pub confidence: f64,
    /// `<pack id>/<rule id>` of the rule that produced the value, `null`
    /// when the value is unknown.
    pub source: Option<String>,
    /// How long the value has been published, in milliseconds.
    pub stable_ms: u64,
}

impl<T> AxisState<T> {
    /// The state of an axis for which nothing is known.
    pub fn unknown() -> Self {
        Self {
            value: None,
            confidence: 0.0,
            source: None,
            stable_ms: 0,
        }
    }
}

/// The three need axes. Their order in the profile is fixed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Axes {
    /// CPU scheduling need.
    pub cpu: AxisState<CpuNeed>,
    /// IO scheduling need.
    pub io: AxisState<IoNeed>,
    /// Page-cache need.
    pub mem: AxisState<MemNeed>,
}

/// What a subject is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Identity {
    /// Launch class; `None` only for a profile resolved without a running
    /// subject when the lookup did not name one.
    pub launch: Option<Launch>,
    /// Desktop-entry id of the application, without the `.desktop` suffix.
    pub desktop_id: Option<String>,
    /// `Categories` of the desktop entry, in file order.
    pub desktop_categories: Vec<String>,
    /// Flatpak application id.
    pub flatpak_id: Option<String>,
    /// `SteamAppId` from the environment of a task of the subject.
    pub steam_appid: Option<String>,
    /// Name of the RPM that owns the subject's main executable.
    pub rpm: Option<String>,
    /// Distinct executable paths of the subject's tasks, sorted, capped at
    /// [`Identity::LIST_CAP`] entries.
    pub exe: Vec<String>,
    /// Number of distinct executable paths before the cap was applied.
    pub exe_count: usize,
    /// Distinct process names (`comm`) of the subject's tasks, sorted,
    /// capped at [`Identity::LIST_CAP`] entries.
    pub names: Vec<String>,
    /// Number of distinct process names before the cap was applied.
    pub names_count: usize,
    /// Agent class, when a task of the subject belongs to a published agent.
    pub agent_class: Option<AgentClass>,
}

impl Identity {
    /// Maximum number of entries published in [`Identity::exe`] and
    /// [`Identity::names`].
    pub const LIST_CAP: usize = 16;
}

/// Attention state of a subject.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttentionState {
    /// Whether the user is looking at the subject.
    pub state: Attention,
    /// Whether a window of the subject covers the whole screen.
    pub fullscreen: bool,
}

/// Fraction of time a GPU engine class was busy for the subject, `0.0` to
/// `1.0`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GpuUsage {
    /// 3D rendering engines.
    pub render: f64,
    /// Video decode engines.
    pub decode: f64,
    /// Compute engines.
    pub compute: f64,
}

/// Audio streams of a subject.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioUsage {
    /// At least one playback stream is running.
    pub playback: bool,
    /// At least one live capture stream is running.
    pub capturing: bool,
    /// `media.role` of every running stream, sorted and deduplicated.
    pub roles: Vec<String>,
}

/// Devices the subject is using. A device is `null` while no signal source
/// reports on it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Devices {
    /// GPU engine utilisation, present once the subject's tasks were sampled.
    pub gpu: Option<GpuUsage>,
    /// Audio streams, present when the subject has at least one stream.
    pub audio: Option<AudioUsage>,
}

/// Which layer of the rule set produced a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    /// A name rule: the conclusion follows from the subject's identity.
    Name,
    /// A fallback rule: behaviour filled in for an axis no name rule
    /// provided.
    Fallback,
    /// A scenario definition: device evidence that outranks the identity
    /// default.
    Scenario,
    /// Two rules of equal specificity matched at once; the rule named here
    /// lost against the one that produced the value.
    Conflict,
}

/// One entry of the reasoning behind a profile. Window titles are never part
/// of it: they are used for matching only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    /// Layer of the rule set.
    pub kind: EvidenceKind,
    /// `<pack id>/<rule id>`.
    pub rule: String,
    /// Confidence the rule declared.
    pub confidence: f64,
    /// Lanes the rule contributed to (`cpu`, `io`, `mem`, `scenario`); empty
    /// for a [`EvidenceKind::Conflict`] entry naming the loser.
    pub lanes: Vec<String>,
}

/// The published conclusion about one subject.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    /// Value of [`SCHEMA_VERSION`] this profile was produced with.
    pub schema: u32,
    /// Subject identifier, see [`Manager::subject_id`]; empty for a profile
    /// that was resolved without a running subject.
    pub unit: String,
    /// What the subject is.
    pub identity: Identity,
    /// Whether the user is looking at it.
    pub attention: AttentionState,
    /// What it needs from each policy domain.
    pub axes: Axes,
    /// GPU and audio usage.
    pub devices: Devices,
    /// Open-vocabulary scenario label, `null` when none is established.
    pub scenario: Option<String>,
    /// How long the published values (axes, scenario and attention state)
    /// have been unchanged, in milliseconds.
    pub stable_ms: u64,
    /// Rules behind the current values, most significant first.
    pub evidence: Vec<Evidence>,
    /// Value of the daemon's change counter when this profile was produced.
    ///
    /// The counter stands for one change of what the daemon publishes about
    /// this subject, and it only ever moves forward within one run of the
    /// daemon: the first change it publishes carries 1, the next 2, and so
    /// on. A consumer keeps the highest number it has seen per subject and
    /// drops anything below it, which is how a full snapshot read over the
    /// bus cannot overwrite a change that came after it.
    ///
    /// It counts what the daemon published, not what is true of the system,
    /// so it starts again at 1 when the daemon restarts. A consumer that
    /// tracks the owner of the bus name `io.kleinia.Wident` clears what it
    /// remembers when the name changes hands.
    pub revision: u64,
    /// Absolute path of the cgroup the subject owns, with the mount point of
    /// the cgroup v2 filesystem as its prefix, as in
    /// `/sys/fs/cgroup/user.slice/user-1000.slice/session-2.scope`. This is
    /// the form the schedmgr loaders take a cgroup in, so a consumer may
    /// hand it on without a translation of its own. It is `null` for a
    /// profile resolved without a running subject ([`Profile::unit`] is
    /// empty then).
    pub cgroup: Option<String>,
}

/// State of one signal source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceHealth {
    /// The source delivers events.
    Ok,
    /// The source works with reduced coverage; `detail` says what is missing.
    Degraded,
    /// The source cannot be used at all on this system; `detail` says why.
    Unavailable,
}

/// Reported state of one signal source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceStatus {
    /// Health of the source.
    pub health: SourceHealth,
    /// Human-readable explanation, empty when healthy.
    pub detail: String,
}

/// A rule pack that was not loaded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedPack {
    /// `<pack id>` when the file parsed far enough to contain one, else the
    /// file name.
    pub pack: String,
    /// File the pack was read from.
    pub path: String,
    /// Why it was rejected.
    pub reason: String,
}

/// Rule packs currently in effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleStatus {
    /// Ids of the loaded packs, in load order. The built-in core pack is the
    /// first entry whenever it is in effect.
    pub loaded: Vec<String>,
    /// Packs that were refused, in load order.
    pub rejected: Vec<RejectedPack>,
    /// `true` when no pack was found on disk and only the built-in core pack
    /// is in effect.
    pub builtin_only: bool,
}

/// System-wide state: the dominant scenario and the health of every part.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemState {
    /// Value of [`SCHEMA_VERSION`].
    pub schema: u32,
    /// Scenario of the focused subject once it has been stable long enough
    /// to justify a system-wide policy switch, `null` otherwise.
    pub dominant: Option<Dominant>,
    /// Subject that owns the focused window, `null` when nothing has focus
    /// or no focus source exists.
    pub focus: Option<String>,
    /// Number of tracked subjects.
    pub subjects: u32,
    /// Number of tracked tasks.
    pub tasks: u32,
    /// Signal source name to its reported state.
    pub sources: BTreeMap<String, SourceStatus>,
    /// Rule packs in effect.
    pub rules: RuleStatus,
    /// Value of the daemon's change counter when this state was computed,
    /// with the meaning it has in [`Profile::revision`]: it counts the
    /// changes the daemon has published since it started, the first of them
    /// carrying 1, and it moves forward only. A state computed on demand is
    /// stamped with the counter as it stands then, so it is never below the
    /// `revision` of a `SystemChanged` that came before it.
    pub revision: u64,
}

/// The scenario that drives system-wide policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dominant {
    /// Scenario label.
    pub scenario: String,
    /// Focused subject it was taken from.
    pub unit: String,
    /// How long the label has been published, in milliseconds.
    pub stable_ms: u64,
}

/// One stretch of time during which the system-wide scenario stayed the
/// same. Times are milliseconds since the Unix epoch, and a segment reaches
/// up to but not including its `end_ms`: the value changed there, so the
/// next segment of the same track starts there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemSegment {
    /// When the value was first published, in wall-clock milliseconds.
    pub start_ms: u64,
    /// When it was replaced, or the time of the query for the value that is
    /// still in force, in wall-clock milliseconds; always greater than
    /// `start_ms`.
    pub end_ms: u64,
    /// Dominant scenario at the time, `null` while no scenario was dominant.
    pub scenario: Option<String>,
    /// Subject the dominant scenario was taken from, `null` together with
    /// [`SystemSegment::scenario`].
    pub unit: Option<String>,
}

/// One stretch of time during which a subject's published scenario and
/// attention stayed the same. Times are wall-clock milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubjectSegment {
    /// When the values were first published, in wall-clock milliseconds.
    pub start_ms: u64,
    /// When they were replaced, or the time of the query for the values that
    /// are still in force, in wall-clock milliseconds; always greater than
    /// `start_ms`.
    pub end_ms: u64,
    /// Scenario the subject had at the time, `null` when none was
    /// established.
    pub scenario: Option<String>,
    /// Whether the subject owned the focused window at the time. A subject
    /// whose attention was unknown counts as not focused.
    pub focused: bool,
}

/// The history of one subject: what it was and how its scenario and
/// attention changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySubject {
    /// Subject identifier, see [`Manager::subject_id`].
    pub unit: String,
    /// Desktop id the subject was first known by, `null` when none is known
    /// yet. A profile published before the identity is resolved leaves it
    /// `null` until a later one carries the id; an id that is already known
    /// is not replaced, since an application does not change it and a
    /// subject that ends keeps the name it was known by.
    pub desktop_id: Option<String>,
    /// File name of the first executable the subject was first known by,
    /// `null` when none is known yet. It is filled in and kept under the
    /// same rule as [`HistorySubject::desktop_id`].
    pub exe: Option<String>,
    /// Whether the subject is still tracked. A subject that ended stays in
    /// the history for as long as it has segments inside the window.
    pub live: bool,
    /// The subject's segments, oldest first, clipped to the window.
    pub segments: Vec<SubjectSegment>,
}

/// The scenarios of the last hour, as `GetHistory` answers them.
///
/// `system` and every subject's `segments` are clipped to
/// `[now_ms - window_ms, now_ms]`, adjacent equal values are one segment,
/// and the segment in force at the time of the query ends at `now_ms`. A
/// subject without a segment inside the window is not listed, and neither
/// is a stretch that has no length at the moment of the query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct History {
    /// Value of [`SCHEMA_VERSION`].
    pub schema: u32,
    /// Length of the window that was asked for, clamped to one minute at
    /// least and one hour at most.
    pub window_ms: u64,
    /// Wall-clock time of the query, in milliseconds since the Unix epoch.
    pub now_ms: u64,
    /// `true` when the daemon dropped segments it would otherwise have
    /// kept, so the history is not the whole hour.
    pub truncated: bool,
    /// The system-wide scenario, oldest first.
    pub system: Vec<SystemSegment>,
    /// The subjects, sorted by [`HistorySubject::unit`].
    pub subjects: Vec<HistorySubject>,
}

/// Keys of the `a{sv}` dictionary returned by `GetStats`. Every key is
/// always present; counters are `t`, lists are `as`, and
/// [`Self::EVENTS_BY_SOURCE`], [`Self::EVENTS_BY_KIND`] and
/// [`Self::CONNECTOR_EVENTS_BY_KIND`] are `a{sv}` of counts, keyed by
/// signal source name, by [`crate::Event::kind`] and by the kind of the
/// connector's event.
pub mod stats_key {
    /// CPU time consumed by the daemon, user and system together.
    pub const PROCESS_CPU_TIME_US: &str = "process_cpu_time_us";
    /// CPU time consumed by the processes the daemon waited for: the
    /// package lookups are its only children.
    pub const CHILD_CPU_TIME_US: &str = "child_cpu_time_us";
    /// Voluntary context switches of the daemon's main thread.
    pub const VOLUNTARY_CTX_SWITCHES: &str = "voluntary_ctxt_switches";
    /// Timers that fired. Zero while the system is idle.
    pub const TIMERS_FIRED: &str = "timers_fired";
    /// Files read through the daemon's accounting reader.
    pub const FILE_READS: &str = "file_reads";
    /// Bytes read through the daemon's accounting reader.
    pub const FILE_READ_BYTES: &str = "file_read_bytes";
    /// Readings of a cgroup taken, for whatever reason.
    pub const SAMPLES: &str = "samples";
    /// Files read by those readings. A reading takes the same few files
    /// every time; this figure against [`Self::SAMPLES`] says whether it
    /// still does.
    pub const SAMPLE_FILE_READS: &str = "sample_file_reads";
    /// Pid file descriptors opened to keep the pid of a tracked process
    /// reserved; a process already watched opens none.
    pub const PIDFD_OPENS: &str = "pidfd_opens";
    /// Walks of a process's descriptor table that looked for DRM
    /// descriptors.
    pub const DRM_SCANS: &str = "drm_scans";
    /// Readings of the GPU engine counters of the DRM descriptors a scan
    /// found.
    pub const DRM_SAMPLES: &str = "drm_samples";
    /// Reads of what a process is: a whole `/proc/<pid>` inspection, or the
    /// start time alone that pins a process to its pid.
    pub const IDENTITY_READS: &str = "identity_reads";
    /// Files read through the accounting reader by those identity reads.
    pub const IDENTITY_FILE_READS: &str = "identity_file_reads";
    /// `/proc/<pid>/environ` files read while a process was inspected.
    pub const ENVIRON_READS: &str = "environ_reads";
    /// `/proc/<pid>/cmdline` files read while a process was inspected.
    pub const CMDLINE_READS: &str = "cmdline_reads";
    /// Events handled, all signal sources together.
    pub const EVENTS_TOTAL: &str = "events_total";
    /// Events handled per signal source name.
    pub const EVENTS_BY_SOURCE: &str = "events_by_source";
    /// Events handled per kind, keyed by [`crate::Event::kind`].
    pub const EVENTS_BY_KIND: &str = "events_by_kind";
    /// Events the process-events connector reported, per kind: `fork`,
    /// `thread`, `exec`, `exit`, `acknowledged` and `resync`. They are what
    /// the kernel announced, before the daemon did anything about them; a
    /// task the daemon came to track is counted under
    /// [`Self::EVENTS_BY_KIND`], as `task_seen` and `task_gone`.
    pub const CONNECTOR_EVENTS_BY_KIND: &str = "connector_events_by_kind";
    /// Re-evaluations the core did: each rebuilds a subject's view and
    /// matches the rule set against it.
    pub const EVALUATIONS: &str = "evaluations";
    /// Passes of the name layer of the rule set over a rebuilt view.
    pub const NAME_MATCH_RUNS: &str = "name_match_runs";
    /// Passes of the behaviour layers — the scenario definitions and the
    /// fallback rules, which run together — over a rebuilt view.
    pub const BEHAVIOUR_MATCH_RUNS: &str = "behaviour_match_runs";
    /// D-Bus signals emitted.
    pub const SIGNALS_EMITTED: &str = "signals_emitted";
    /// Times process events were lost and the task lists were read again.
    pub const PROC_CONN_GAPS: &str = "procconn_gaps";
    /// Rule packs that were refused, one `<pack>: <reason>` per entry.
    pub const REJECTED_RULEPACKS: &str = "rejected_rulepacks";
    /// Signal sources that are degraded or unavailable, one
    /// `<source>: <detail>` per entry.
    pub const DEGRADED_SOURCES: &str = "degraded_sources";
    /// Time since the daemon started, from the monotonic clock.
    pub const UPTIME_US: &str = "uptime_us";
    /// Value of [`crate::SCHEMA_VERSION`].
    pub const SCHEMA_VERSION: &str = "schema_version";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vocabularies_round_trip_and_reject_foreign_values() {
        assert_eq!(CpuNeed::ALL.len(), 5);
        assert_eq!(IoNeed::ALL.len(), 5);
        assert_eq!(MemNeed::ALL.len(), 3);
        assert_eq!(Launch::ALL.len(), 7);
        for text in CpuNeed::ALL {
            let value = CpuNeed::parse(text).expect(text);
            assert_eq!(value.as_str(), *text);
            assert_eq!(value.rank(), CpuNeed::ALL.iter().position(|t| *t == *text).unwrap());
        }
        assert!(CpuNeed::parse("unknown").is_none());
        assert!(CpuNeed::parse("Throughput").is_none());
        assert!(IoNeed::parse("stream_read").is_none());
        assert_eq!(IoNeed::None.rank(), 0);
        assert_eq!(IoNeed::Latency.rank(), 1);
        assert_eq!(MemNeed::Streaming.rank(), 1);
    }

    #[test]
    fn the_operations_are_inherent_and_need_no_import() {
        // No `use` of `Vocabulary` in this test: the inherent methods are
        // found first.
        assert_eq!(IoNeed::StreamWrite.as_str(), "stream-write");
        assert_eq!(Launch::parse("flatpak"), Some(Launch::Flatpak));
        assert_eq!(Launch::Vm.position(), 5);
        assert_eq!(CpuNeed::Realtime.rank(), 4);
        assert_eq!(Attention::Background.as_str(), "background");
        assert!(AgentClass::parse("root").is_none());
    }

    #[test]
    fn urgency_follows_declaration_order() {
        assert!(CpuNeed::Interactive > CpuNeed::Throughput);
        assert!(CpuNeed::Idle < CpuNeed::Background);
        assert!(CpuNeed::Realtime > CpuNeed::Interactive);
    }

    #[test]
    fn wire_spelling_is_kebab_case() {
        assert_eq!(serde_json::to_string(&IoNeed::StreamRead).unwrap(), "\"stream-read\"");
        assert_eq!(serde_json::to_string(&Launch::UserService).unwrap(), "\"user-service\"");
        assert_eq!(serde_json::to_string(&Attention::Unknown).unwrap(), "\"unknown\"");
    }

    fn profile_json() -> serde_json::Value {
        serde_json::json!({
            "schema": 1,
            "unit": "user-1000/app-gnome-org.gnome.Nautilus-4242.scope",
            "identity": {
                "launch": "user-app",
                "desktop_id": "org.gnome.Nautilus",
                "desktop_categories": ["Utility"],
                "flatpak_id": null,
                "steam_appid": null,
                "rpm": "nautilus",
                "exe": ["/usr/bin/nautilus"],
                "exe_count": 1,
                "names": ["nautilus"],
                "names_count": 1,
                "agent_class": null
            },
            "attention": {"state": "focused", "fullscreen": false},
            "axes": {
                "cpu": {"value": "interactive", "confidence": 0.5, "source": "io.kleinia.core/focused-interactive", "stable_ms": 900},
                "io": {"value": "unknown", "confidence": 0.0, "source": null, "stable_ms": 900},
                "mem": {"value": "stable", "confidence": 0.6, "source": "io.kleinia.core/mem-stable", "stable_ms": 900}
            },
            "devices": {"gpu": null, "audio": null},
            "scenario": null,
            "stable_ms": 900,
            "evidence": [],
            "revision": 7,
            "cgroup": "/sys/fs/cgroup/user.slice/user-1000.slice/app-gnome-org.gnome.Nautilus-4242.scope"
        })
    }

    #[test]
    fn profile_key_set_is_exact_and_round_trips() {
        let json = profile_json();
        let profile: Profile = serde_json::from_value(json.clone()).expect("valid profile");
        assert_eq!(profile.identity.launch, Some(Launch::UserApp));
        assert_eq!(profile.axes.cpu.value, Some(CpuNeed::Interactive));
        assert_eq!(profile.axes.io.value, None);
        let back = serde_json::to_value(&profile).unwrap();
        assert_eq!(back, json, "serialization must reproduce the exact key set");
        let object = back.as_object().expect("profile is an object");
        let keys: Vec<&str> = object.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            ["attention", "axes", "cgroup", "devices", "evidence", "identity", "revision", "scenario", "schema", "stable_ms", "unit"],
            "serde_json emits object keys in sorted order; the set is the contract"
        );
    }

    #[test]
    fn unknown_is_a_word_and_foreign_axis_values_are_errors() {
        let mut json = profile_json();
        json["axes"]["cpu"]["value"] = serde_json::json!("unknown");
        let profile: Profile = serde_json::from_value(json).expect("unknown is accepted");
        assert_eq!(profile.axes.cpu.value, None);

        let mut json = profile_json();
        json["axes"]["cpu"]["value"] = serde_json::json!("turbo");
        assert!(serde_json::from_value::<Profile>(json).is_err());
    }

    #[test]
    fn subject_ids_round_trip() {
        for (manager, unit) in [
            (Manager::System, "docker.service".to_owned()),
            (Manager::User(1000), "app-gnome-org.gnome.Nautilus-4242.scope".to_owned()),
        ] {
            let id = manager.subject_id(&unit);
            let parsed = Manager::split_subject_id(&id).expect("own output parses");
            assert_eq!(parsed, (manager, unit));
        }
        assert_eq!(Manager::User(1000).subject_id("x.scope"), "user-1000/x.scope");
    }
}
