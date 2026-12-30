// SPDX-License-Identifier: Apache-2.0
//! The state of the decision core and how it reacts to one input.
//!
//! [`Inner`] owns everything the core remembers between two inputs: the
//! subjects and their tasks, the sampling timers, what the sessions report
//! about focus, windows and audio, and the caches of the desktop-entry and
//! package lookups. The one table that does not arrive through a command is
//! the applications of executables ([`Applications`]), which the driver
//! hands in: it names a subject whose unit name carries no desktop-entry
//! id, and the core only reads it. Otherwise it performs no I/O: it is
//! driven by time-stamped events, it asks for data only through commands,
//! and its only notion of time is the microsecond value every call
//! receives. The engine of the crate root keeps the rule set and forwards
//! every call here.
//!
//! # Invariants
//!
//! * Every task in the task table names exactly one tracked subject, and
//!   that subject lists the task. A task that cannot be attributed to a
//!   subject is not stored; the next task list of the subject it belongs to
//!   finds it again.
//! * A subject has at most one timer, and an asleep subject has none.
//! * Time never goes backwards: every entry point raises `now` to at least
//!   the last time it saw, so no duration ever shrinks.
//! * A profile never carries a window title or a command line. Both exist
//!   only in the attribute view a rule is matched against.
//! * Only what happens to the system wakes a subject and asks for a sample
//!   at once: a unit or a process appearing or leaving, a focus or window
//!   change, an audio stream, a pressure trigger. Nothing the core asked for
//!   itself does — a sample, GPU counters, a task list, a desktop entry, a
//!   package, the agents — because the answer to a request must never be a
//!   reason to ask again: the worker that reads a cgroup reports the GPU
//!   counters of the subject right after the reading, and were those to ask
//!   for the next reading the two would chase each other without a pause.
//!   Everything else only re-evaluates.
//!
//! # How a subject is re-evaluated
//!
//! Re-evaluating a subject rebuilds the attribute view from everything
//! known about it and feeds every lane a proposal. The proposal of a lane
//! is the first of three layers that provides one: the matching name rule,
//! which acts at once; the active scenario definitions; the matching
//! behaviour rules. The last two only count once their conditions have held
//! for their dwell time, which the subject tracks per rule. The lane then
//! decides whether the proposal is published now, later or not at all.
//!
//! References by pid — a focused window, a shown window, a stream, an agent
//! member — are resolved when they are used, never when they arrive: a
//! stream that is reported before the process that owns it is known
//! belongs to that process's subject as soon as the process is. Whenever an
//! input changes what such a reference resolves to, the subjects on both
//! sides of the change are re-evaluated.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use wident_model::{
    key, AgentClass, AgentInfo, Attention, AttentionState, AudioDirection, AudioState, AudioUsage,
    AxisState, Axes, Command, CpuNeed, CgroupStat, DesktopEntry, Devices, Dominant, Event, Evidence,
    EvidenceKind, GpuCounters, GpuUsage, Identity, IoNeed, Launch, Manager, MemNeed, PressureScope,
    Profile, Resource, RuleStatus, SCHEMA_VERSION, SourceStatus, SystemState, TaskId, Window,
};
use wident_rules::{Hit, RuleSet, Thresholds, View};

use crate::identity::{self, TaskIdentity};
use crate::sampler::{self, GpuTrack, GpuLevels, Levels};
use crate::state::{Lane, Origin, Policy, Proposal};
use crate::tasks::{Task, TaskTable};
use crate::{Counts, Output, Tallies};

/// How long the core waits for the report about a pid it asked to inspect
/// before it asks for the same pid again, in microseconds.
///
/// The source skips a pid that no longer exists without saying so. Without
/// a limit such a pid would stay unanswered for good, and a later process
/// that happens to get the same pid would never be looked at.
const INSPECT_RETRY_US: u64 = 1_000_000;

/// The resources a subject's pressure triggers watch, in the order the
/// triggers are armed.
const RESOURCES: [Resource; 3] = [Resource::Cpu, Resource::Memory, Resource::Io];

/// Where the cgroup v2 filesystem is mounted when no driver says otherwise.
/// A live daemon reads the mount point from the mount table and hands it in
/// with [`Inner::set_cgroup_root`]; a replay of a trace has no mount table
/// and reports the path every distribution mounts cgroup2 on.
const STANDARD_CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// The least delay a timer is given, in microseconds from the moment it
/// is armed. The clock is monotonic, but two moments may share one
/// microsecond stamp, and a timer armed for the moment it is armed is due
/// again in the very `due_timers` call that fired it — one that re-arms
/// itself on firing, a sample of a rule pack without a heartbeat say,
/// would keep that call going round for good. A millisecond is far below
/// every interval the timing declares and far above the step two stamps
/// need to differ.
const MIN_ARM_DELAY_US: u64 = 1_000;

/// The most timers one `due_timers` call fires. Hundreds of units may
/// appear within one moment and fall due together; firing them all in one
/// call would hold the loop that called it for the whole of their work.
/// The rest stay due, and the next call — of the same turn or of the
/// driver's next one — fires them.
const DUE_TIMER_FIRES_CAP: usize = 512;

/// Milliseconds to microseconds.
fn us(milliseconds: u64) -> u64 {
    milliseconds.saturating_mul(1000)
}

/// Microseconds to milliseconds, rounded down.
fn ms(microseconds: u64) -> u64 {
    microseconds / 1000
}

/// What a published index says about one application: the desktop entry it
/// is installed under and the categories of that entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Application {
    /// Desktop-entry id without the `.desktop` suffix.
    pub desktop_id: String,
    /// `Categories` of the application, in the order the index gives them.
    pub categories: Vec<String>,
}

/// The applications of executables, as a table the core asks.
///
/// The core reads no file: the driver builds the table from the AppStream
/// catalogs of the machine when it starts and when it loads its rules again.
/// The answers are held behind a function, so the core keeps no copy of a
/// catalog. A core that was given no table — a replay, whose trace already
/// carries what the run it replays answered — looks nothing up.
#[derive(Clone)]
pub struct Applications(Arc<dyn Fn(&str) -> Option<Application> + Send + Sync>);

impl Applications {
    /// A table whose answers come from `lookup`, which is given the file
    /// name of an executable, without a directory in it.
    pub fn new(lookup: impl Fn(&str) -> Option<Application> + Send + Sync + 'static) -> Self {
        Self(Arc::new(lookup))
    }

    /// The application of an executable file name.
    fn application(&self, executable: &str) -> Option<Application> {
        (self.0)(executable)
    }
}

impl fmt::Debug for Applications {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Applications")
    }
}

/// The file name of an executable path, which is what a catalog names.
fn file_name(path: &str) -> Option<&str> {
    Path::new(path).file_name()?.to_str()
}

/// How the sampling of a subject continues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cadence {
    /// The subject appeared or woke up: the interval doubles with every
    /// sample until it reaches the ceiling.
    Ramp,
    /// The interval follows the subject's conclusions.
    Steady,
    /// Nothing is sampled. No timer exists, and only an event wakes the
    /// subject.
    Asleep,
}

/// What one timer waits for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Timer {
    /// The next sample of a subject is due.
    Sample {
        /// Subject to sample.
        subject: String,
    },
    /// The focused subject and its scenario may have been unchanged long
    /// enough to become the system-wide one.
    SystemScenario,
}

/// The focused window of one session, as the focus source last reported it.
#[derive(Debug, Clone, PartialEq)]
struct FocusState {
    pid: Option<u32>,
    app_id: Option<String>,
    title: Option<String>,
    fullscreen: bool,
    /// Number of the input that reported it. The largest number of all
    /// sessions is the most recent focus change, which is the one the
    /// system-wide state follows.
    latest: u64,
}

/// One PipeWire stream node.
#[derive(Debug, Clone, PartialEq)]
struct Stream {
    media_class: String,
    pid: Option<u32>,
    app_id: Option<String>,
    role: Option<String>,
    category: Option<String>,
    live: bool,
    direction: AudioDirection,
    state: AudioState,
}

impl Stream {
    /// Whether the node is an audio stream, which is what `media.class`
    /// says for every node the audio attributes are about.
    fn is_audio(&self) -> bool {
        self.media_class.contains("Audio")
    }
}

/// What the sessions report: focus, shown windows and stream nodes.
#[derive(Debug, Default)]
struct Sessions {
    focus: BTreeMap<u32, FocusState>,
    windows: BTreeMap<u32, Vec<Window>>,
    /// Stream nodes by the user whose PipeWire daemon reported them and the
    /// node id. Node ids are handed out by each user's daemon on its own, so
    /// the same number names an unrelated stream of another user.
    streams: BTreeMap<(u32, u32), Stream>,
}

impl Sessions {
    /// The subject the focused window of one session belongs to. The
    /// process decides when it is known; otherwise the application id names
    /// a subject by its Flatpak id or its desktop-entry id.
    fn focus_subject(&self, state: &FocusState, registry: &Registry) -> Option<String> {
        if let Some(pid) = state.pid {
            if let Some(subject) = registry.task_subject(pid) {
                return Some(subject.to_owned());
            }
        }
        state
            .app_id
            .as_deref()
            .and_then(|app_id| registry.subject_of_app_id(app_id, true))
    }

    /// The subject an audio stream belongs to, by its process or, when that
    /// is not known, by the application id a portal reported and a subject's
    /// Flatpak id. A node that is not an audio stream belongs to nobody.
    fn stream_subject(&self, stream: &Stream, registry: &Registry) -> Option<String> {
        if !stream.is_audio() {
            return None;
        }
        if let Some(pid) = stream.pid {
            if let Some(subject) = registry.task_subject(pid) {
                return Some(subject.to_owned());
            }
        }
        stream
            .app_id
            .as_deref()
            .and_then(|app_id| registry.subject_of_app_id(app_id, false))
    }

    /// The subject that owns a shown window.
    fn window_subject<'a>(&self, window: &Window, registry: &'a Registry) -> Option<&'a str> {
        window.pid.and_then(|pid| registry.task_subject(pid))
    }

    /// The attention state of a subject. `None` while no session reports a
    /// focus: nothing is known about attention then, which is not the same
    /// as being in the background.
    fn attention_of(&self, id: &str, registry: &Registry) -> Option<AttentionState> {
        if self.focus.is_empty() {
            return None;
        }
        let mut focused: Option<&FocusState> = None;
        for state in self.focus.values() {
            if self.focus_subject(state, registry).as_deref() != Some(id) {
                continue;
            }
            if focused.is_none_or(|latest| latest.latest < state.latest) {
                focused = Some(state);
            }
        }
        if let Some(state) = focused {
            return Some(AttentionState {
                state: Attention::Focused,
                fullscreen: state.fullscreen,
            });
        }
        let visible = self
            .windows
            .values()
            .flatten()
            .any(|window| self.window_subject(window, registry) == Some(id));
        Some(AttentionState {
            state: if visible {
                Attention::Visible
            } else {
                Attention::Background
            },
            fullscreen: false,
        })
    }

    /// The running audio streams of a subject, and the `media.category` of
    /// every one of them. `None` when the subject has no audio stream, be it
    /// running or not.
    fn audio_of(&self, id: &str, registry: &Registry) -> Option<(AudioUsage, BTreeSet<String>)> {
        let mut found: Option<(AudioUsage, BTreeSet<String>)> = None;
        for stream in self.streams.values() {
            if self.stream_subject(stream, registry).as_deref() != Some(id) {
                continue;
            }
            let found = found.get_or_insert_with(|| {
                (
                    AudioUsage {
                        playback: false,
                        capturing: false,
                        roles: Vec::new(),
                    },
                    BTreeSet::new(),
                )
            });
            if stream.state != AudioState::Running {
                continue;
            }
            match (stream.direction, stream.live) {
                (AudioDirection::Playback, _) => found.0.playback = true,
                (AudioDirection::Capture, true) => found.0.capturing = true,
                (AudioDirection::Capture, false) => {}
            }
            if let Some(role) = &stream.role {
                found.0.roles.push(role.clone());
            }
            if let Some(category) = &stream.category {
                found.1.insert(category.clone());
            }
        }
        found.map(|(mut usage, categories)| {
            usage.roles.sort();
            usage.roles.dedup();
            (usage, categories)
        })
    }

    /// The shown windows of a session, grouped by the subject that owns
    /// them. A window is its process and whether it covers the screen.
    fn window_sets(&self, uid: u32, registry: &Registry) -> BTreeMap<String, Vec<(Option<u32>, bool)>> {
        let mut owners: BTreeMap<String, Vec<(Option<u32>, bool)>> = BTreeMap::new();
        for window in self.windows.get(&uid).into_iter().flatten() {
            if let Some(subject) = self.window_subject(window, registry) {
                owners
                    .entry(subject.to_owned())
                    .or_default()
                    .push((window.pid, window.fullscreen));
            }
        }
        owners
    }

    /// Every subject that a focused window, a shown window or a stream
    /// resolves to right now.
    fn referenced_subjects(&self, registry: &Registry) -> BTreeSet<String> {
        let mut subjects = BTreeSet::new();
        for state in self.focus.values() {
            if let Some(subject) = self.focus_subject(state, registry) {
                subjects.insert(subject);
            }
        }
        for window in self.windows.values().flatten() {
            if let Some(subject) = self.window_subject(window, registry) {
                subjects.insert(subject.to_owned());
            }
        }
        for stream in self.streams.values() {
            if let Some(subject) = self.stream_subject(stream, registry) {
                subjects.insert(subject);
            }
        }
        subjects
    }
}

/// The published agents and the class each of their members belongs to.
#[derive(Debug, Default)]
struct Agents {
    list: Vec<AgentInfo>,
    classes: BTreeMap<u32, AgentClass>,
}

impl Agents {
    /// Replaces the list. A process that belongs to several agents takes the
    /// class of the one listed first.
    fn replace(&mut self, list: Vec<AgentInfo>) {
        self.classes.clear();
        for agent in &list {
            for pid in &agent.pids {
                self.classes.entry(*pid).or_insert(agent.class);
            }
        }
        self.list = list;
    }

    /// The classes the tasks of every subject belong to, by subject.
    fn subject_classes(&self, registry: &Registry) -> BTreeMap<String, BTreeSet<AgentClass>> {
        let mut classes: BTreeMap<String, BTreeSet<AgentClass>> = BTreeMap::new();
        for (pid, class) in &self.classes {
            if let Some(subject) = registry.task_subject(*pid) {
                classes
                    .entry(subject.to_owned())
                    .or_default()
                    .insert(*class);
            }
        }
        classes
    }
}

/// The timers of the core, ordered by deadline.
#[derive(Debug, Default)]
struct Timers {
    map: BTreeMap<(u64, u64), Timer>,
    next: u64,
}

impl Timers {
    /// Deadline of the earliest timer.
    fn earliest(&self) -> Option<u64> {
        self.map.keys().next().map(|key| key.0)
    }

    /// Deadline of the subject's timer, when one is still waiting in the
    /// table. The key a subject carries outlives its timer: whoever cancels
    /// one is not always the owner that clears the field, so the table is
    /// what says whether a timer is still there to be replaced.
    fn deadline_of(&self, subject: &Subject) -> Option<u64> {
        subject.timer.filter(|key| self.map.contains_key(key)).map(|key| key.0)
    }

    /// Removes and returns the timer due at `now_us`, if any.
    fn pop_due(&mut self, now_us: u64) -> Option<Timer> {
        let ((deadline, _), _) = self.map.first_key_value()?;
        if *deadline > now_us {
            return None;
        }
        self.map.pop_first().map(|(_, timer)| timer)
    }

    /// Arms the subject's only timer, replacing the one it had. The
    /// deadline is never sooner than [`MIN_ARM_DELAY_US`] after `now_us`:
    /// a timer due at the very moment of its arming would come round again
    /// in the same call that fired it.
    fn arm_subject(&mut self, subject: &mut Subject, now_us: u64, deadline_us: u64) {
        self.cancel_subject(subject);
        let key = (deadline_us.max(now_us.saturating_add(MIN_ARM_DELAY_US)), self.next);
        self.next += 1;
        self.map
            .insert(key, Timer::Sample {
                subject: subject.id.clone(),
            });
        subject.timer = Some(key);
    }

    /// Disarms the subject's timer.
    fn cancel_subject(&mut self, subject: &Subject) {
        if let Some(key) = subject.timer {
            self.map.remove(&key);
        }
    }

    /// Arms the timer of the system-wide scenario, replacing the one it
    /// had, under the same least delay as a subject's timer.
    fn arm_system(&mut self, system: &mut SystemScenario, now_us: u64, deadline_us: u64) {
        self.cancel_system(system);
        let key = (deadline_us.max(now_us.saturating_add(MIN_ARM_DELAY_US)), self.next);
        self.next += 1;
        self.map.insert(key, Timer::SystemScenario);
        system.timer = Some(key);
    }

    /// Disarms the timer of the system-wide scenario.
    fn cancel_system(&mut self, system: &mut SystemScenario) {
        if let Some(key) = system.timer {
            self.map.remove(&key);
        }
    }
}

/// The answers to lookups the core asked for, and what is still unanswered.
#[derive(Debug, Default)]
struct Lookups {
    /// Desktop-entry id to what is installed under it; `None` for an id no
    /// entry is installed under.
    desktop: BTreeMap<String, Option<DesktopEntry>>,
    /// Desktop-entry ids asked for and not answered, oldest first.
    desktop_unanswered: VecDeque<String>,
    /// Executable path to the package that owns it; `None` when none does.
    rpm: BTreeMap<String, Option<String>>,
    /// Executable paths asked for and not answered.
    rpm_unanswered: BTreeSet<String>,
    /// Pid to when it was last asked for; only pids inside
    /// [`INSPECT_RETRY_US`] of that are left alone.
    inspect: BTreeMap<u32, u64>,
}

impl Lookups {
    fn desktop_entry(&self, desktop_id: &str) -> Option<&DesktopEntry> {
        self.desktop.get(desktop_id).and_then(|entry| entry.as_ref())
    }

    fn desktop_known(&self, desktop_id: &str) -> bool {
        self.desktop.contains_key(desktop_id)
    }

    /// Asks for a desktop entry, unless it was asked for already.
    fn request_desktop(&mut self, desktop_id: &str, out: &mut Vec<Output>) {
        if self.desktop_unanswered.iter().any(|asked| asked == desktop_id) {
            return;
        }
        self.desktop_unanswered
            .push_back(desktop_id.to_owned());
        out.push(Output::Command(Command::LookupDesktop {
            desktop_id: desktop_id.to_owned(),
        }));
    }

    /// Records what a lookup found.
    fn remember_desktop(&mut self, entry: DesktopEntry) {
        self.desktop_unanswered
            .retain(|asked| *asked != entry.desktop_id);
        self.desktop.insert(entry.desktop_id.clone(), Some(entry));
    }

    /// Takes the lookup that has been waiting longest, which is the one a
    /// negative answer belongs to.
    fn oldest_desktop_question(&mut self) -> Option<String> {
        self.desktop_unanswered.pop_front()
    }

    /// Records that no entry is installed under `desktop_id`.
    fn forget_desktop(&mut self, desktop_id: &str) {
        self.desktop
            .insert(desktop_id.to_owned(), None);
    }

    /// The package that owns `path`, when that was looked up already.
    fn rpm_owner(&self, path: &str) -> Option<&str> {
        self.rpm.get(path).and_then(|owner| owner.as_deref())
    }

    /// Asks for the package that owns `path`, unless the answer is known or
    /// on its way.
    fn request_rpm(&mut self, path: &str, out: &mut Vec<Output>) {
        if self.rpm.contains_key(path) || !self.rpm_unanswered.insert(path.to_owned()) {
            return;
        }
        out.push(Output::Command(Command::LookupRpm {
            path: path.to_owned(),
        }));
    }

    /// Records what the package database answered.
    fn remember_rpm(&mut self, path: String, package: Option<String>) {
        self.rpm_unanswered.remove(&path);
        self.rpm.insert(path, package);
    }

    /// Asks for a pid to be inspected; returns whether the request is new.
    /// A pid that was asked for recently is left alone.
    fn ask_to_inspect(&mut self, pid: u32, now_us: u64) -> bool {
        match self.inspect.get(&pid) {
            Some(requested_at) if now_us.saturating_sub(*requested_at) < INSPECT_RETRY_US => false,
            _ => {
                self.inspect.insert(pid, now_us);
                true
            }
        }
    }
}

/// The focused subject and the scenario that is on its way to become the
/// system-wide one.
#[derive(Debug, PartialEq, Eq)]
struct Pair {
    unit: Option<String>,
    scenario: Option<String>,
    since: u64,
}

/// What the last `SystemChanged` output announced.
#[derive(Debug, Default, PartialEq, Eq)]
struct Announced {
    /// Scenario and unit of the dominant scenario.
    dominant: Option<(String, String)>,
    /// The focused subject.
    focus: Option<String>,
}

/// The system-wide dominant scenario.
#[derive(Debug, Default)]
struct SystemScenario {
    /// The focused subject and its published scenario, and since when both
    /// were last unchanged.
    pair: Option<Pair>,
    /// Key of the timer waiting for the pair to have lasted long enough.
    timer: Option<(u64, u64)>,
    announced: Announced,
    /// Whether the state of a signal source changed since the last output.
    dirty: bool,
}

/// The GPU state of one task as seen from its subject.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct GpuTask {
    counters: GpuTrack,
    /// Whether a scan of the task's descriptors was asked for and not
    /// answered yet.
    scanning: bool,
}

/// The four lanes of a subject.
#[derive(Debug, Default, PartialEq)]
struct Lanes {
    cpu: Lane<CpuNeed>,
    io: Lane<IoNeed>,
    mem: Lane<MemNeed>,
    scenario: Lane<String>,
}

impl Lanes {
    /// Whether a published value rests on the subject's identity: it came
    /// from a name rule, or from the workload a desktop entry declares for
    /// itself, which is recorded as one.
    fn rests_on_identity(&self) -> bool {
        fn named<T>(lane: &Lane<T>) -> bool {
            lane.published().is_some_and(|published| published.origin.kind == EvidenceKind::Name)
        }
        named(&self.cpu) || named(&self.io) || named(&self.mem) || named(&self.scenario)
    }
}

/// The published values a consumer is told about. A `ProfileChanged` output
/// is emitted when, and only when, one of them changes; everything else in
/// a profile may change silently.
#[derive(Debug, Clone, PartialEq)]
struct Key {
    launch: Launch,
    desktop_id: Option<String>,
    desktop_categories: Vec<String>,
    flatpak_id: Option<String>,
    steam_appid: Option<String>,
    rpm: Option<String>,
    agent_class: Option<AgentClass>,
    attention: Attention,
    fullscreen: bool,
    cpu: Option<CpuNeed>,
    io: Option<IoNeed>,
    mem: Option<MemNeed>,
    scenario: Option<String>,
}

impl Key {
    fn of(subject: &Subject) -> Self {
        let attention = subject.attention.clone().unwrap_or(AttentionState {
            state: Attention::Unknown,
            fullscreen: false,
        });
        Self {
            launch: subject.launch,
            desktop_id: subject.desktop.as_ref().map(|entry| entry.desktop_id.clone()),
            desktop_categories: subject
                .desktop
                .as_ref()
                .map(|entry| entry.categories.clone())
                .unwrap_or_default(),
            flatpak_id: subject.flatpak_id.clone(),
            steam_appid: subject.steam_appid.clone(),
            rpm: subject.rpm.clone(),
            agent_class: subject.agent_class,
            attention: attention.state,
            fullscreen: attention.fullscreen,
            cpu: subject.lanes.cpu.value().copied(),
            io: subject.lanes.io.value().copied(),
            mem: subject.lanes.mem.value().copied(),
            scenario: subject.lanes.scenario.value().cloned(),
        }
    }
}

/// One systemd unit that owns a cgroup, and everything the core concluded
/// about it.
#[derive(Debug)]
struct Subject {
    id: String,
    manager: Manager,
    unit: String,
    cgroup: String,
    /// `MainPID` of a service.
    main_pid: Option<u32>,
    /// Launcher pid at the end of an application scope's name.
    launcher_pid: Option<u32>,
    /// Launch class from the unit's name, cgroup and manager alone.
    launch_by_name: Launch,
    /// Launch class once the tasks are taken into account.
    launch: Launch,
    /// Flatpak id the scope's name carries.
    scope_flatpak_id: Option<String>,
    /// Desktop-entry ids the scope's name suggests, most likely first.
    desktop_candidates: Vec<String>,
    /// Index in `desktop_candidates` of the id being tried.
    desktop_cursor: usize,
    /// Desktop-entry id asked for and not answered.
    desktop_lookup: Option<String>,
    desktop: Option<DesktopEntry>,
    flatpak_id: Option<String>,
    steam_appid: Option<String>,
    agent_class: Option<AgentClass>,
    attention: Option<AttentionState>,
    /// Executable whose package names the subject.
    rpm_path: Option<String>,
    rpm: Option<String>,
    exe: Vec<String>,
    exe_count: usize,
    names: Vec<String>,
    names_count: usize,
    /// Tasks that belong to the subject.
    tasks: BTreeSet<TaskId>,
    /// The previous reading of the cgroup counters and when it was taken;
    /// the baseline every rate is computed from.
    stat: Option<(u64, CgroupStat)>,
    /// Levels of the last interval that was long enough for rates.
    levels: Option<Levels>,
    gpu: BTreeMap<TaskId, GpuTask>,
    /// When the subject's tasks were last scanned for DRM file descriptors.
    gpu_scan_at: Option<u64>,
    /// Whether a scan was asked for and not every task answered yet.
    gpu_scan_outstanding: bool,
    /// Whether a scan of the subject's tasks ever completed. Only then do
    /// the GPU attributes exist.
    gpu_scanned: bool,
    lanes: Lanes,
    /// Rule reference to when its conditions started to hold without
    /// interruption.
    dwell: BTreeMap<String, u64>,
    /// Whether the subject's cgroup holds other tracked subjects: on it, as
    /// a twin of one unit run by two managers, or below it, inside. A
    /// reading of its counters is then the sum of their work and says
    /// nothing about the subject itself, so it publishes its identity only
    /// and is never sampled. Judged when subjects come and go; see
    /// [`Inner::rejudge_aggregate`].
    aggregate: bool,
    /// Name rules that lost against the matching one at equal specificity.
    name_conflicts: Vec<String>,
    /// Whether no lane has a candidate and no dwelling rule would change a
    /// lane once it has dwelt long enough.
    stable: bool,
    cadence: Cadence,
    interval_ms: u64,
    /// Consecutive samples that showed no activity.
    idle_streak: u32,
    /// Whether the last reading said anything: it came long enough after
    /// the one before for a rate. A first reading, and one that came too
    /// soon, says neither that the subject is at work nor that it is idle.
    rated: bool,
    /// When a sample was last asked for and not answered.
    sample_pending: Option<u64>,
    /// When the dwell of the first rule that matches but has not held
    /// long enough ends; `None` when no rule is dwelling.
    dwell_due: Option<u64>,
    /// Key of the subject's timer.
    timer: Option<(u64, u64)>,
    key: Option<Key>,
    /// Since when the published key values are unchanged.
    key_since: u64,
}

impl Subject {
    /// A subject that just appeared and knows nothing but its name. The
    /// identity is derived at once from the name, the cgroup and the
    /// manager; everything else waits for events.
    fn new(
        id: String,
        manager: Manager,
        unit: String,
        cgroup: String,
        main_pid: Option<u32>,
        scope: Option<identity::AppScope>,
        interval_ms: u64,
        now: u64,
    ) -> Self {
        let launch = identity::launch_class(manager, &unit, &cgroup);
        Self {
            launch_by_name: launch,
            launch,
            scope_flatpak_id: scope.as_ref().and_then(|scope| scope.flatpak_id.clone()),
            launcher_pid: scope.as_ref().map(|scope| scope.launcher_pid),
            desktop_candidates: scope.map(|scope| scope.desktop_candidates).unwrap_or_default(),
            id,
            manager,
            unit,
            cgroup,
            main_pid,
            desktop_cursor: 0,
            desktop_lookup: None,
            desktop: None,
            flatpak_id: None,
            steam_appid: None,
            agent_class: None,
            attention: None,
            rpm_path: None,
            rpm: None,
            exe: Vec::new(),
            exe_count: 0,
            names: Vec::new(),
            names_count: 0,
            tasks: BTreeSet::new(),
            stat: None,
            levels: None,
            gpu: BTreeMap::new(),
            gpu_scan_at: None,
            gpu_scan_outstanding: false,
            gpu_scanned: false,
            lanes: Lanes::default(),
            dwell: BTreeMap::new(),
            aggregate: false,
            name_conflicts: Vec::new(),
            stable: false,
            cadence: Cadence::Ramp,
            interval_ms,
            idle_streak: 0,
            rated: false,
            dwell_due: None,
            sample_pending: None,
            timer: None,
            key: None,
            key_since: now,
        }
    }

    /// Utilisation of each engine class, summed over the tasks and cut at
    /// `1.0`.
    fn gpu_usage(&self) -> GpuUsage {
        sampler::sum_usage(self.gpu.values().map(|state| state.counters.usage()))
    }

    /// Ends a scan once every task it was issued for has answered or left.
    fn scan_settled(&mut self) {
        if self.gpu_scan_outstanding && !self.gpu.values().any(|state| state.scanning) {
            self.gpu_scan_outstanding = false;
            self.gpu_scanned = true;
        }
    }
}

/// The subjects and the tasks.
#[derive(Debug, Default)]
struct Registry {
    subjects: BTreeMap<String, Subject>,
    tasks: TaskTable,
    /// Subject ids by the cgroup path they sit on. Every tracked subject is
    /// entered under its own path, and two may share one. The order by
    /// path answers, with one range query, whether a cgroup holds tracked
    /// subjects on itself or below it.
    by_cgroup: BTreeMap<String, BTreeSet<String>>,
    /// Counter that numbers tasks by when they were first seen.
    first_seen: u64,
}

impl Registry {
    /// Notes which cgroup path a subject sits on.
    fn note_cgroup(&mut self, id: &str, cgroup: &str) {
        self.by_cgroup
            .entry(cgroup.to_owned())
            .or_default()
            .insert(id.to_owned());
    }

    /// Forgets which cgroup path a subject sits on. Nothing happens for a
    /// subject that was not noted, so a path noted gone twice is harmless.
    fn forget_cgroup(&mut self, id: &str, cgroup: &str) {
        if let Some(ids) = self.by_cgroup.get_mut(cgroup) {
            ids.remove(id);
            if ids.is_empty() {
                self.by_cgroup.remove(cgroup);
            }
        }
    }

    /// Whether another tracked subject than `id` sits on `cgroup` itself or
    /// below it: on it, with another id, are the twins of a unit that both
    /// managers run; below it, on a directory boundary, are the units
    /// inside.
    fn covers_tracked(&self, cgroup: &str, id: &str) -> bool {
        if self
            .by_cgroup
            .get(cgroup)
            .is_some_and(|ids| ids.iter().any(|other| other != id))
        {
            return true;
        }
        // The keys with `cgroup` as a directory prefix are the ones from
        // `cgroup/` up to but without `cgroup/0`: `0` is the byte after
        // `/`, so nothing outside the range starts with `cgroup/`.
        let below = format!("{cgroup}/");
        let beyond = format!("{cgroup}0");
        self.by_cgroup.range(below..beyond).next().is_some()
    }

    /// The subjects that sit on `cgroup` itself or on a directory above
    /// it, except `except`. The root itself is never one of them: a unit
    /// whose cgroup has no components is never tracked.
    fn containers_of(&self, cgroup: &str, except: &str) -> Vec<String> {
        let mut found: BTreeSet<String> = BTreeSet::new();
        if let Some(ids) = self.by_cgroup.get(cgroup) {
            found.extend(ids.iter().cloned());
        }
        let mut cut = cgroup.len();
        while let Some(slash) = cgroup[..cut].rfind('/') {
            cut = slash;
            if cut == 0 {
                break;
            }
            if let Some(ids) = self.by_cgroup.get(&cgroup[..cut]) {
                found.extend(ids.iter().cloned());
            }
        }
        found.remove(except);
        found.into_iter().collect()
    }

    /// The subject a task with that cgroup belongs to: the one whose cgroup
    /// is the same, else the one with the longest cgroup that contains the
    /// task's as a directory. Of two equally deep ones the smaller id wins,
    /// so the answer never depends on iteration order. `None` when no
    /// subject contains the cgroup, or when the cgroup is empty.
    fn subject_of_cgroup(&self, cgroup: &str) -> Option<String> {
        if identity::cgroup_depth(cgroup) == 0 {
            return None;
        }
        let mut best: Option<(&str, usize)> = None;
        for (id, subject) in &self.subjects {
            if identity::cgroup_depth(&subject.cgroup) == 0
                || !identity::cgroup_contains(&subject.cgroup, cgroup)
            {
                continue;
            }
            let depth = identity::cgroup_depth(&subject.cgroup);
            let better = match best {
                Some((best_id, best_depth)) => {
                    depth > best_depth || (depth == best_depth && id.as_str() < best_id)
                }
                None => true,
            };
            if better {
                best = Some((id, depth));
            }
        }
        best.map(|(id, _)| id.to_owned())
    }

    /// The subject the task with that pid belongs to.
    fn task_subject(&self, pid: u32) -> Option<&str> {
        self.tasks.with_pid(pid).map(|task| task.subject.as_str())
    }

    /// The subject an application id names: the smallest subject id whose
    /// Flatpak id is `app_id` or, when `desktop` is set, whose desktop-entry
    /// id is.
    fn subject_of_app_id(&self, app_id: &str, desktop: bool) -> Option<String> {
        self.subjects
            .iter()
            .find(|(_, subject)| {
                subject.flatpak_id.as_deref() == Some(app_id)
                    || (desktop
                        && subject
                            .desktop
                            .as_ref()
                            .is_some_and(|entry| entry.desktop_id == app_id))
            })
            .map(|(id, _)| id.clone())
    }

    /// The executable whose package names the subject: that of the task with
    /// the main pid, else that of the launcher, else that of the task seen
    /// first that has an executable at all.
    fn main_executable(&self, subject: &Subject) -> Option<String> {
        let of_pid = |pid: u32| {
            let range = TaskId {
                pid,
                start_ticks: 0,
            }..=TaskId {
                pid,
                start_ticks: u64::MAX,
            };
            subject
                .tasks
                .range(range)
                .filter_map(|task| self.tasks.get(task))
                .find_map(|task| task.exe.clone())
        };
        subject
            .main_pid
            .and_then(of_pid)
            .or_else(|| subject.launcher_pid.and_then(of_pid))
            .or_else(|| {
                subject
                    .tasks
                    .iter()
                    .filter_map(|task| self.tasks.get(task))
                    .filter(|task| task.exe.is_some())
                    .min_by_key(|task| task.first_seen)
                    .and_then(|task| task.exe.clone())
            })
    }

    /// Makes `task` belong to `subject`.
    fn attach(&mut self, subject: &str, task: TaskId) {
        if let Some(subject) = self.subjects.get_mut(subject) {
            subject.tasks.insert(task);
        }
    }

    /// Removes a task from the table and from its subject. The task's GPU
    /// state goes with it.
    fn detach(&mut self, subject: &str, task: TaskId) -> Option<Task> {
        if let Some(subject) = self.subjects.get_mut(subject) {
            subject.tasks.remove(&task);
            subject.gpu.remove(&task);
        }
        self.tasks.remove(&task)
    }
}

/// Everything one re-evaluation reads about a subject, gathered while the
/// engine is borrowed immutably.
struct Facts {
    view: View,
    launch: Launch,
    flatpak_id: Option<String>,
    steam_appid: Option<String>,
    agent_class: Option<AgentClass>,
    attention: Option<AttentionState>,
    /// The workload the desktop entry declares for itself, with the id of
    /// the entry.
    workload: Option<(String, String)>,
    exe: Vec<String>,
    exe_count: usize,
    names: Vec<String>,
    names_count: usize,
    main_executable: Option<String>,
}

impl Facts {
    fn of(
        subject: &Subject,
        registry: &Registry,
        sessions: &Sessions,
        agents: &Agents,
        thresholds: &Thresholds,
    ) -> Self {
        let mut identity = TaskIdentity::new();
        let mut launcher = LauncherIdentity::default();
        let mut classes = BTreeSet::new();
        for task in &subject.tasks {
            let Some(record) = registry.tasks.get(task) else {
                continue;
            };
            identity.observe(&record.comm, record.exe.as_deref(), &record.env, record.cmdline.as_deref());
            launcher.observe(&record.env);
            if let Some(class) = agents.classes.get(&task.pid) {
                classes.insert(*class);
            }
        }

        let launch = identity::launch_with_environment(subject.launch_by_name, identity.in_container());
        let flatpak_id = subject
            .scope_flatpak_id
            .clone()
            .or_else(|| identity.flatpak_id().map(str::to_owned));
        let attention = sessions.attention_of(&subject.id, registry);
        let (audio, audio_categories) = match sessions.audio_of(&subject.id, registry) {
            Some((usage, categories)) => (Some(usage), categories),
            None => (None, BTreeSet::new()),
        };

        let mut view = View::new();
        view.set(key::LAUNCH, [launch.as_str()]);
        view.set(key::UNIT, [&subject.unit]);
        view.set(key::CGROUP, [&subject.cgroup]);
        if let Some(entry) = &subject.desktop {
            view.set(key::DESKTOP_ID, [&entry.desktop_id]);
            view.set(key::DESKTOP_CATEGORY, entry.categories.iter().map(String::as_str));
            view.set(key::WORKLOAD, entry.workload.iter().map(String::as_str));
        }
        identity.write(&mut view);
        launcher.write(&mut view);
        if let Some(flatpak_id) = &flatpak_id {
            view.set(key::FLATPAK_ID, [flatpak_id]);
        }
        if let Some(rpm) = &subject.rpm {
            view.set(key::RPM, [rpm]);
        }
        view.set(key::AGENT_CLASS, classes.iter().map(|class| class.as_str()));
        if let Some(attention) = &attention {
            view.set(key::ATTENTION, [attention.state.as_str()]);
            if attention.fullscreen {
                view.set(key::FULLSCREEN, ["true"]);
            }
        }
        // Titles are matched against and never leave the view.
        for state in sessions.focus.values() {
            if let Some(title) = &state.title {
                if sessions.focus_subject(state, registry).as_deref() == Some(subject.id.as_str()) {
                    view.add(key::TITLE, title);
                }
            }
        }
        if let Some(levels) = &subject.levels {
            levels.write(&mut view);
        }
        if subject.gpu_scanned {
            GpuLevels::of(&subject.gpu_usage(), thresholds).write(&mut view);
        }
        if let Some(usage) = &audio {
            view.set(key::AUDIO_PLAYBACK, usage.playback.then_some("true"));
            view.set(key::AUDIO_CAPTURING, usage.capturing.then_some("true"));
            view.set(key::AUDIO_ROLE, usage.roles.iter().map(String::as_str));
        }
        view.set(key::AUDIO_CATEGORY, audio_categories.iter().map(String::as_str));

        let (exe, exe_count) = capped(identity.exe());
        let (names, names_count) = capped(identity.comm());
        let workload = subject.desktop.as_ref().and_then(|entry| {
            entry
                .workload
                .clone()
                .map(|workload| (workload, entry.desktop_id.clone()))
        });
        Self {
            view,
            launch,
            flatpak_id,
            steam_appid: identity.steam_appid().map(str::to_owned),
            agent_class: classes.first().copied(),
            attention,
            workload,
            exe,
            exe_count,
            names,
            names_count,
            main_executable: registry.main_executable(subject),
        }
    }
}

/// The identity a launcher stamps on the tasks it starts.
///
/// The values are sets, like the rest of the identity: a subject whose tasks
/// were started by different launchers carries every value. A variable set to
/// the empty text is no id and is skipped. `UMU_ID` and `GAMEID` name the
/// same fact: the umu id is `UMU_ID` when it is set, and a `GAMEID` only when
/// its value starts with `umu-`.
#[derive(Debug, Default)]
struct LauncherIdentity {
    umu_ids: BTreeSet<String>,
    stores: BTreeSet<String>,
    heroic_names: BTreeSet<String>,
    heroic_sources: BTreeSet<String>,
    lutris_uuids: BTreeSet<String>,
}

impl LauncherIdentity {
    /// Adds the variables one task carries.
    fn observe(&mut self, env: &BTreeMap<String, String>) {
        for (name, values) in [
            ("STORE", &mut self.stores),
            ("HEROIC_APP_NAME", &mut self.heroic_names),
            ("HEROIC_APP_SOURCE", &mut self.heroic_sources),
            ("LUTRIS_GAME_UUID", &mut self.lutris_uuids),
        ] {
            if let Some(value) = env.get(name).filter(|value| !value.is_empty()) {
                values.insert(value.clone());
            }
        }
        let umu_id = env
            .get("UMU_ID")
            .filter(|value| !value.is_empty())
            .or_else(|| env.get("GAMEID").filter(|value| value.starts_with("umu-")));
        if let Some(value) = umu_id {
            self.umu_ids.insert(value.clone());
        }
    }

    /// Writes every attribute into `view`; an attribute with no value is
    /// left absent.
    fn write(&self, view: &mut View) {
        view.set(key::UMU_ID, self.umu_ids.iter().cloned());
        view.set(key::STORE, self.stores.iter().cloned());
        view.set(key::HEROIC_APP_NAME, self.heroic_names.iter().cloned());
        view.set(key::HEROIC_APP_SOURCE, self.heroic_sources.iter().cloned());
        view.set(key::LUTRIS_GAME_UUID, self.lutris_uuids.iter().cloned());
    }
}

/// The values of a list attribute in sorted order, cut to the model's cap,
/// with the number there were before the cut.
fn capped(values: &BTreeSet<String>) -> (Vec<String>, usize) {
    let count = values.len();
    (values.iter().take(Identity::LIST_CAP).cloned().collect(), count)
}

/// The proposal for one lane: the value the name layer gives, else the
/// first active scenario definition that declares the lane, else the first
/// active behaviour rule that declares it. `dwell_ok` says whether a rule
/// has held long enough to count.
fn lane_proposal<T: Clone>(
    named: Option<T>,
    origin: Option<Origin>,
    scenarios: &[Hit],
    fallbacks: &[Hit],
    of: impl Fn(&Hit) -> Option<T>,
    dwell_ok: &dyn Fn(&Hit) -> bool,
) -> Option<Proposal<T>> {
    if let (Some(value), Some(origin)) = (named, origin) {
        return Some(Proposal {
            value,
            origin,
            immediate: true,
        });
    }
    for (hits, kind) in [(scenarios, EvidenceKind::Scenario), (fallbacks, EvidenceKind::Fallback)] {
        if let Some((value, hit)) = hits
            .iter()
            .filter(|hit| dwell_ok(hit))
            .find_map(|hit| of(hit).map(|value| (value, hit)))
        {
            return Some(Proposal {
                value,
                origin: Origin {
                    kind,
                    reference: hit.reference.clone(),
                    confidence: hit.confidence,
                },
                immediate: false,
            });
        }
    }
    None
}

/// The keys whose value differs between two maps, missing ones included.
fn changed_keys<K: Clone + Ord, V: PartialEq>(
    before: &BTreeMap<K, V>,
    after: &BTreeMap<K, V>,
) -> BTreeSet<K> {
    let mut changed = BTreeSet::new();
    for (key, _) in before.iter().chain(after.iter()) {
        if before.get(key) != after.get(key) {
            changed.insert(key.clone());
        }
    }
    changed
}

/// Whether a proposal names the value the lane publishes right now.
fn agrees<T: PartialEq>(proposal: &Option<Proposal<T>>, lane: &Lane<T>) -> bool {
    proposal.as_ref().map(|proposal| &proposal.value) == lane.value()
}

/// Order of the evidence kinds in a profile: name rule, scenario definition,
/// behaviour rule. Conflicts come last and are appended separately.
fn evidence_rank(kind: EvidenceKind) -> u8 {
    match kind {
        EvidenceKind::Name => 0,
        EvidenceKind::Scenario => 1,
        EvidenceKind::Fallback => 2,
        EvidenceKind::Conflict => 3,
    }
}

/// The rules behind the published values of a subject, most significant
/// first: name rules, scenario definitions, behaviour rules, then the name
/// rules that lost against the matching one.
fn evidence_of(subject: &Subject) -> Vec<Evidence> {
    let lanes: [(&str, Option<&Origin>); 4] = [
        ("cpu", subject.lanes.cpu.published().map(|published| &published.origin)),
        ("io", subject.lanes.io.published().map(|published| &published.origin)),
        ("mem", subject.lanes.mem.published().map(|published| &published.origin)),
        (
            "scenario",
            subject.lanes.scenario.published().map(|published| &published.origin),
        ),
    ];
    let mut entries: Vec<(EvidenceKind, String, f64, Vec<String>)> = Vec::new();
    for (lane, origin) in lanes {
        let Some(origin) = origin else {
            continue;
        };
        match entries
            .iter_mut()
            .find(|(kind, reference, _, _)| *kind == origin.kind && reference == &origin.reference)
        {
            Some(entry) => entry.3.push(lane.to_owned()),
            None => entries.push((
                origin.kind,
                origin.reference.clone(),
                origin.confidence,
                vec![lane.to_owned()],
            )),
        }
    }
    entries.sort_by_key(|(kind, _, _, _)| evidence_rank(*kind));
    let mut evidence: Vec<Evidence> = entries
        .into_iter()
        .map(|(kind, rule, confidence, lanes)| Evidence {
            kind,
            rule,
            confidence,
            lanes,
        })
        .collect();
    // A loser has no lanes and no confidence of its own: it is named so that
    // the clash can be told apart, not as a rule that produced anything.
    evidence.extend(subject.name_conflicts.iter().map(|rule| Evidence {
        kind: EvidenceKind::Conflict,
        rule: rule.clone(),
        confidence: 0.0,
        lanes: Vec::new(),
    }));
    evidence
}

/// How a published lane appears in a profile.
fn axis<T: Copy>(lane: &Lane<T>, now_us: u64) -> AxisState<T> {
    match lane.published() {
        Some(published) => AxisState {
            value: Some(published.value),
            confidence: published.origin.confidence,
            source: Some(published.origin.reference.clone()),
            stable_ms: ms(now_us.saturating_sub(published.since)),
        },
        None => AxisState::unknown(),
    }
}

/// The state of the decision core.
#[derive(Debug, Default)]
pub(crate) struct Inner {
    /// Last time seen, raised by every input; never moves backwards.
    now: u64,
    /// Number of the input being handled; strictly growing.
    tick: u64,
    /// Managers that came up.
    managers: BTreeSet<Manager>,
    registry: Registry,
    sessions: Sessions,
    agents: Agents,
    lookups: Lookups,
    /// The applications of executables, when the driver handed a table in.
    applications: Option<Applications>,
    timers: Timers,
    sources: BTreeMap<String, SourceStatus>,
    system: SystemScenario,
    /// What matching the rule set has cost so far. Only added to.
    tallies: Tallies,
    /// Number of changes published since the core was created; every
    /// `ProfileChanged` and `SystemChanged` it produces carries it with one
    /// more. See [`Profile::revision`].
    revision: u64,
    /// Where the cgroup v2 filesystem is mounted, which the profile of a
    /// subject prefixes its cgroup path with. The driver reads it from the
    /// mount table; see [`Inner::set_cgroup_root`].
    cgroup_root: PathBuf,
}

impl Inner {
    /// An engine that has seen no input.
    pub(crate) fn new() -> Self {
        Self {
            cgroup_root: PathBuf::from(STANDARD_CGROUP_ROOT),
            ..Self::default()
        }
    }

    /// Where the cgroup v2 filesystem is mounted, until the driver says
    /// otherwise: the mount point the distribution's kernel mounts it on.
    /// A trace carries cgroup paths and no mount table, so a replay keeps
    /// this one; the daemon replaces it with what `/proc/self/mountinfo`
    /// answers.
    pub(crate) fn set_cgroup_root(&mut self, root: PathBuf) {
        self.cgroup_root = root;
    }

    /// The number of changes published so far; see [`Profile::revision`].
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// Reports one published change and moves the counter forward, so that
    /// the change carries the number of changes up to and including it; see
    /// [`Profile::revision`].
    fn publish(&mut self, change: Output, out: &mut Vec<Output>) {
        self.revision = self.revision.saturating_add(1);
        out.push(change);
    }

    /// Hands the core the applications of executables. From then on a
    /// subject whose unit name names no installed desktop entry is named
    /// after the program its tasks run.
    pub(crate) fn set_applications(&mut self, applications: Applications) {
        self.applications = Some(applications);
    }

    /// Raises `now_us` to the last time seen and returns it.
    fn clock(&mut self, now_us: u64) -> u64 {
        self.now = self.now.max(now_us);
        self.now
    }

    /// Handles one event observed at `now_us`.
    pub(crate) fn handle(&mut self, rules: &RuleSet, now_us: u64, event: Event) -> Vec<Output> {
        self.clock(now_us);
        self.tick += 1;
        let mut out = Vec::new();
        let referenced_before = self.referenced_subjects();
        match event {
            Event::ManagerUp { manager } => {
                self.managers.insert(manager);
            }
            Event::ManagerDown { manager } => self.manager_down(rules, manager, &mut out),
            Event::UnitAppeared {
                manager,
                unit,
                cgroup,
                main_pid,
            } => self.unit_appeared(rules, manager, unit, cgroup, main_pid, &mut out),
            Event::UnitRemoved { manager, unit } => {
                let id = manager.subject_id(&unit);
                self.end_subject(rules, &id, &mut out);
            }
            Event::TaskList {
                manager,
                unit,
                pids,
            } => self.task_list(rules, manager, unit, pids, &mut out),
            Event::TaskSeen {
                task,
                comm,
                exe,
                cgroup,
                env,
                cmdline,
            } => self.task_seen(rules, task, comm, exe, cgroup, env, cmdline, &mut out),
            Event::TaskGone { task } => self.task_gone(rules, task, &mut out),
            Event::Sample {
                manager,
                unit,
                stat,
                pids,
            } => self.sample(rules, manager, unit, stat, pids, &mut out),
            Event::Gpu { task, counters } => self.gpu(rules, task, counters, &mut out),
            Event::GpuGone { task } => self.gpu_gone(rules, task, &mut out),
            Event::Focus {
                uid,
                pid,
                app_id,
                title,
                fullscreen,
            } => self.focus(rules, uid, pid, app_id, title, fullscreen, &mut out),
            Event::Windows { uid, windows } => self.windows(rules, uid, windows, &mut out),
            Event::FocusLost { uid } => self.focus_lost(rules, uid, &mut out),
            Event::Audio {
                node,
                media_class,
                uid,
                pid,
                app_id,
                role,
                category,
                live,
                direction,
                state,
            } => self.audio(
                rules,
                uid,
                node,
                Stream {
                    media_class,
                    pid,
                    app_id,
                    role,
                    category,
                    live,
                    direction,
                    state,
                },
                &mut out,
            ),
            Event::AudioRemoved { uid, node } => self.audio_removed(rules, uid, node, &mut out),
            Event::Agents { agents } => self.agents_changed(rules, agents, &mut out),
            Event::Resync {} => self.resync(&mut out),
            Event::Pressure { scope } => self.pressure(rules, scope, &mut out),
            Event::DesktopInfo { entry } => self.desktop_info(rules, entry, &mut out),
            Event::RpmOwner { path, package } => self.rpm_owner(rules, path, package, &mut out),
            Event::SourceStatus {
                source,
                health,
                detail,
            } => {
                let status = SourceStatus { health, detail };
                if self
                    .sources
                    .insert(source.as_str().to_owned(), status.clone())
                    .as_ref()
                    != Some(&status)
                {
                    self.system.dirty = true;
                }
            }
        }
        // A reference by pid may resolve to another subject now that tasks
        // and identities moved: bring both sides of such a change up to date.
        let referenced_after = self.referenced_subjects();
        for subject in referenced_before.symmetric_difference(&referenced_after) {
            self.evaluate(rules, subject, &mut out);
        }
        self.refresh_system(rules, &mut out);
        out
    }

    /// Replaces the rule set and re-evaluates every subject.
    ///
    /// A rule that named a value and is gone leaves each lane holding the
    /// value it had until the quiet period of the new rule set is over, the
    /// same way a name rule that stops matching does during a re-evaluation.
    /// No further event may arrive before that, so a subject the
    /// re-evaluation left with a waiting proposal is put back on a timer:
    /// nothing else would ask for it again, and the value would never leave.
    pub(crate) fn replace_rules(&mut self, rules: &RuleSet, now_us: u64) -> Vec<Output> {
        self.clock(now_us);
        self.tick += 1;
        let mut out = Vec::new();
        let ids: Vec<String> = self.registry.subjects.keys().cloned().collect();
        for id in ids {
            self.evaluate(rules, &id, &mut out);
        }
        self.arm_pending(rules);
        self.refresh_system(rules, &mut out);
        if out.last() != Some(&Output::SystemChanged) {
            self.publish(Output::SystemChanged, &mut out);
        }
        out
    }

    /// Arms the timer of every subject the re-evaluation left with a waiting
    /// proposal, at the moment that proposal becomes publishable.
    ///
    /// A subject with an armed timer is asked again by it, but not
    /// necessarily before the proposal is due: the timer takes the earlier of
    /// the two deadlines. A sleeping subject has no timer and would only be
    /// woken by an outside event, so the timer comes with the wake that makes
    /// it legal. An aggregate is never sampled and is re-judged when its
    /// descendants change; it is left alone.
    fn arm_pending(&mut self, rules: &RuleSet) {
        let timing = *rules.timing();
        let policy = Policy {
            quiet_us: us(timing.quiet_ms),
            cooldown_us: us(timing.cooldown_ms),
        };
        let ids: Vec<String> = self.registry.subjects.keys().cloned().collect();
        for id in ids {
            let Some(subject) = self.registry.subjects.get_mut(&id) else {
                continue;
            };
            if subject.aggregate {
                continue;
            }
            let deadline = [
                subject.lanes.cpu.pending_deadline_us(policy),
                subject.lanes.io.pending_deadline_us(policy),
                subject.lanes.mem.pending_deadline_us(policy),
                subject.lanes.scenario.pending_deadline_us(policy),
            ]
            .into_iter()
            .flatten()
            .min();
            let Some(deadline) = deadline else {
                continue;
            };
            if subject.cadence == Cadence::Asleep {
                subject.cadence = Cadence::Ramp;
                subject.interval_ms = timing.new_unit_step_ms;
                subject.idle_streak = 0;
            }
            // Arming moves the deadline only when the timer already waiting
            // would ask later than the proposal is due.
            let deadline = self.timers.deadline_of(subject).map_or(deadline, |at| at.min(deadline));
            Self::arm(subject, &mut self.timers, self.now, deadline);
        }
    }

    /// Fires the timers due at `now_us`, in deadline order, at most
    /// [`DUE_TIMER_FIRES_CAP`] of them. Whatever is left due stays in the
    /// table, so a deadline of a fired timer is never in the past when the
    /// call fired nothing.
    pub(crate) fn due_timers(&mut self, rules: &RuleSet, now_us: u64) -> (usize, Vec<Output>) {
        let now = self.clock(now_us);
        let mut out = Vec::new();
        let mut fired = 0;
        while fired < DUE_TIMER_FIRES_CAP {
            let Some(timer) = self.timers.pop_due(now) else {
                break;
            };
            fired += 1;
            match timer {
                Timer::Sample { subject } => self.sample_due(rules, &subject, &mut out),
                Timer::SystemScenario => {
                    self.system.timer = None;
                    self.refresh_system(rules, &mut out);
                }
            }
        }
        (fired, out)
    }

    /// Deadline of the earliest timer.
    pub(crate) fn next_deadline_us(&self) -> Option<u64> {
        self.timers.earliest()
    }

    /// Identifiers of every tracked subject, sorted.
    pub(crate) fn subjects(&self) -> Vec<String> {
        self.registry.subjects.keys().cloned().collect()
    }

    /// The current profile of a subject.
    pub(crate) fn profile(&self, unit: &str) -> Option<Profile> {
        let subject = self.registry.subjects.get(unit)?;
        let audio = self
            .sessions
            .audio_of(unit, &self.registry)
            .map(|(usage, _)| usage);
        let attention = subject.attention.clone().unwrap_or(AttentionState {
            state: Attention::Unknown,
            fullscreen: false,
        });
        let now = self.now;
        Some(Profile {
            schema: SCHEMA_VERSION,
            unit: subject.id.clone(),
            identity: Identity {
                launch: Some(subject.launch),
                desktop_id: subject.desktop.as_ref().map(|entry| entry.desktop_id.clone()),
                desktop_categories: subject
                    .desktop
                    .as_ref()
                    .map(|entry| entry.categories.clone())
                    .unwrap_or_default(),
                flatpak_id: subject.flatpak_id.clone(),
                steam_appid: subject.steam_appid.clone(),
                rpm: subject.rpm.clone(),
                exe: subject.exe.clone(),
                exe_count: subject.exe_count,
                names: subject.names.clone(),
                names_count: subject.names_count,
                agent_class: subject.agent_class,
            },
            attention,
            axes: Axes {
                cpu: axis(&subject.lanes.cpu, now),
                io: axis(&subject.lanes.io, now),
                mem: axis(&subject.lanes.mem, now),
            },
            devices: Devices {
                gpu: subject.gpu_scanned.then(|| subject.gpu_usage()),
                audio,
            },
            scenario: subject.lanes.scenario.value().cloned(),
            stable_ms: ms(now.saturating_sub(subject.key_since)),
            evidence: evidence_of(subject),
            revision: self.revision,
            cgroup: Some(self.cgroup_path(&subject.cgroup)),
        })
    }

    /// The absolute path of a cgroup, as a profile carries it: the mount
    /// point of the cgroup v2 filesystem joined with the path systemd
    /// reports for the unit.
    fn cgroup_path(&self, cgroup: &str) -> String {
        self.cgroup_root
            .join(cgroup.trim_start_matches('/'))
            .to_string_lossy()
            .into_owned()
    }

    /// The system-wide state as of `now_us`.
    pub(crate) fn system_state(&self, rules: &RuleSet, now_us: u64) -> SystemState {
        let now = now_us.max(self.now);
        let dominant = self.system.announced.dominant.as_ref().and_then(|(scenario, unit)| {
            let published = self
                .registry
                .subjects
                .get(unit)?
                .lanes
                .scenario
                .published()?;
            Some(Dominant {
                scenario: scenario.clone(),
                unit: unit.clone(),
                stable_ms: ms(now.saturating_sub(published.since)),
            })
        });
        SystemState {
            schema: SCHEMA_VERSION,
            dominant,
            focus: self.system_focus_subject(),
            subjects: self.registry.subjects.len() as u32,
            tasks: self.registry.tasks.len() as u32,
            sources: self.sources.clone(),
            rules: RuleStatus {
                loaded: rules.packs().iter().map(|pack| pack.id.clone()).collect(),
                rejected: Vec::new(),
                builtin_only: rules.builtin_only(),
            },
            revision: self.revision,
        }
    }

    /// Numbers of tracked subjects and tasks.
    pub(crate) fn counts(&self) -> Counts {
        Counts {
            subjects: self.registry.subjects.len(),
            tasks: self.registry.tasks.len(),
        }
    }

    /// What matching the rule set has cost so far.
    pub(crate) fn tallies(&self) -> Tallies {
        self.tallies
    }

    /// The state of every signal source, by name.
    pub(crate) fn source_status(&self) -> &BTreeMap<String, SourceStatus> {
        &self.sources
    }

    /// The subjects every reference by pid resolves to.
    fn referenced_subjects(&self) -> BTreeSet<String> {
        let mut subjects = self.sessions.referenced_subjects(&self.registry);
        subjects.extend(self.agents.subject_classes(&self.registry).into_keys());
        subjects
    }

    /// Ends every subject of a manager. Their tasks go with them: every
    /// task of the manager's cgroup tree belongs to one of its subjects.
    fn manager_down(&mut self, rules: &RuleSet, manager: Manager, out: &mut Vec<Output>) {
        self.managers.remove(&manager);
        let ended: Vec<String> = self
            .registry
            .subjects
            .values()
            .filter(|subject| subject.manager == manager)
            .map(|subject| subject.id.clone())
            .collect();
        // The subjects go together: their paths leave the index first, so
        // that none of them is re-judged into sampling for a container that
        // ends with it. A subject of another manager that now aggregates
        // nothing any more is still woken by its own ending.
        for id in &ended {
            let cgroup = self.registry.subjects[id].cgroup.clone();
            self.registry.forget_cgroup(id, &cgroup);
        }
        for id in &ended {
            self.end_subject(rules, id, out);
        }
    }

    /// Removes a subject with its tasks and its timer, and tells the outside
    /// world that it ended, and that its pressure triggers are no longer
    /// wanted unless it was an aggregate, which was never armed with any.
    /// The subjects on or above its cgroup may aggregate nothing any more;
    /// the last descendant to go puts its container back on the ramp.
    fn end_subject(&mut self, rules: &RuleSet, id: &str, out: &mut Vec<Output>) {
        let Some(subject) = self.registry.subjects.remove(id) else {
            return;
        };
        self.registry.forget_cgroup(id, &subject.cgroup);
        self.timers.cancel_subject(&subject);
        for task in &subject.tasks {
            self.registry.tasks.remove(task);
        }
        out.push(Output::SubjectRemoved {
            unit: subject.id.clone(),
        });
        if !subject.aggregate {
            for resource in RESOURCES {
                out.push(Output::Command(Command::UnwatchPressure {
                    scope: PressureScope::Subject {
                        manager: subject.manager,
                        unit: subject.unit.clone(),
                        resource,
                    },
                }));
            }
        }
        for container in self.registry.containers_of(&subject.cgroup, id) {
            self.rejudge_aggregate(rules, &container, out);
        }
    }

    /// Re-judges whether a subject aggregates tracked descendants and moves
    /// it between the two states if that changed. It becomes an aggregate
    /// when a tracked subject appears on or below its cgroup, twins on one
    /// path included, and stops being one when the last of them goes.
    ///
    /// Becoming one retracts at once what the behaviour lanes publish, under
    /// no quiet period: the values were read off the sum of the descendants'
    /// work and say nothing about the subject any more, and keeping them
    /// would name it as the one at work while only its descendants are. The
    /// retraction is the lane machinery itself, fed a proposal of absence
    /// with an empty policy; the evaluation that follows proposes again what
    /// the identity alone still supports. Its sampling request, if one is on
    /// its way, is forgotten, and its timer goes: an aggregate is not read.
    ///
    /// Leaving it puts the subject back on the ramp, for its own counters
    /// can be read again.
    fn rejudge_aggregate(&mut self, rules: &RuleSet, id: &str, out: &mut Vec<Output>) {
        let Some(subject) = self.registry.subjects.get(id) else {
            return;
        };
        let aggregate = self.registry.covers_tracked(&subject.cgroup, id);
        if aggregate == subject.aggregate {
            return;
        }
        let now = self.now;
        let Some(subject) = self.registry.subjects.get_mut(id) else {
            return;
        };
        subject.aggregate = aggregate;
        // The pressure triggers follow the state. One armed while the
        // subject was a leaf watches a cgroup that is now its descendants'
        // sum; one that was never armed is what a leaf wants back, since
        // its own stall is worth a sample again. Neither command was sent
        // by the appearance or the ending that moved the descendants, so
        // they go from here.
        let triggers = RESOURCES.iter().map(|resource| {
            Output::Command(if aggregate {
                Command::UnwatchPressure {
                    scope: PressureScope::Subject {
                        manager: subject.manager,
                        unit: subject.unit.clone(),
                        resource: *resource,
                    },
                }
            } else {
                Command::WatchPressure {
                    scope: PressureScope::Subject {
                        manager: subject.manager,
                        unit: subject.unit.clone(),
                        resource: *resource,
                    },
                }
            })
        });
        out.extend(triggers);
        if aggregate {
            subject.sample_pending = None;
            self.timers.cancel_subject(subject);
            let retracting = Policy {
                quiet_us: 0,
                cooldown_us: 0,
            };
            subject.lanes.cpu.propose(now, None, retracting);
            subject.lanes.io.propose(now, None, retracting);
            subject.lanes.mem.propose(now, None, retracting);
            subject.lanes.scenario.propose(now, None, retracting);
            self.evaluate(rules, id, out);
        } else {
            self.wake_and_evaluate(rules, id, out);
        }
    }

    /// Starts tracking a unit that owns a cgroup, and samples it right away
    /// unless it aggregates other tracked subjects, in which case a reading
    /// would be their sum. The subjects on or above its cgroup — twins on
    /// the same path included — aggregate it from now on.
    fn unit_appeared(
        &mut self,
        rules: &RuleSet,
        manager: Manager,
        unit: String,
        cgroup: String,
        main_pid: Option<u32>,
        out: &mut Vec<Output>,
    ) {
        // A unit without a cgroup is not a subject: nothing can ever belong
        // to it and nothing can be sampled from it.
        if identity::cgroup_depth(&cgroup) == 0 {
            return;
        }
        let id = manager.subject_id(&unit);
        if let Some(earlier) = self.registry.subjects.remove(&id) {
            // A restart. Nothing of the earlier subject survives: its tasks
            // are forgotten and found again by the task list below.
            self.registry.forget_cgroup(&id, &earlier.cgroup);
            self.timers.cancel_subject(&earlier);
            for task in &earlier.tasks {
                self.registry.tasks.remove(task);
            }
        }
        self.managers.insert(manager);
        // A name whose escapes cannot be read leaves the subject without an
        // application identity. The core has nowhere to report a malformed
        // unit name, and refusing to track the unit would hide more of it
        // than the name does.
        let scope = identity::parse_app_scope(&unit).unwrap_or(None);
        let mut subject = Subject::new(
            id.clone(),
            manager,
            unit.clone(),
            cgroup.clone(),
            main_pid,
            scope,
            rules.timing().new_unit_step_ms,
            self.now,
        );
        // Judged from the index before it is entered in it: a unit whose
        // cgroup holds tracked subjects, or shares it with one, aggregates
        // them from its first moment.
        let aggregate = self.registry.covers_tracked(&cgroup, &id);
        subject.aggregate = aggregate;
        self.registry.note_cgroup(&id, &cgroup);
        self.registry.subjects.insert(id.clone(), subject);
        out.push(Output::Command(Command::ListTasks {
            manager,
            unit: unit.clone(),
        }));
        if !aggregate {
            for resource in RESOURCES {
                out.push(Output::Command(Command::WatchPressure {
                    scope: PressureScope::Subject {
                        manager,
                        unit: unit.clone(),
                        resource,
                    },
                }));
            }
        }
        self.wake(rules, &id, out);
        self.advance_desktop(&id, out);
        self.evaluate(rules, &id, out);
        for container in self.registry.containers_of(&cgroup, &id) {
            self.rejudge_aggregate(rules, &container, out);
        }
    }

    /// Reconciles the task table with a list of the pids in a subject's
    /// cgroup. Returns how many of the subject's tasks are gone because they
    /// are no longer listed; pids the table does not know are asked for.
    fn reconcile(&mut self, id: &str, listed: &[u32], out: &mut Vec<Output>) -> usize {
        let now = self.now;
        let Some(subject) = self.registry.subjects.get(id) else {
            return 0;
        };
        let mut present = BTreeSet::new();
        let mut unknown = Vec::new();
        for &pid in listed {
            match self.registry.tasks.with_pid(pid) {
                Some(task) if task.subject == id => {
                    present.insert(pid);
                }
                // In this cgroup while the table has it under another
                // subject: the table is behind the process. It was read
                // before it moved here, as a process started in a scope is
                // when the scope is made around it; nothing else says that
                // it moved, the lists being read only when a subject
                // appears. It is read again, and the reading puts it where
                // it is.
                Some(_) => {
                    if self.lookups.ask_to_inspect(pid, now) {
                        unknown.push(pid);
                    }
                }
                None => {
                    if self.lookups.ask_to_inspect(pid, now) {
                        unknown.push(pid);
                    }
                }
            }
        }
        let gone: Vec<TaskId> = subject
            .tasks
            .iter()
            .filter(|task| !present.contains(&task.pid))
            .copied()
            .collect();
        for task in &gone {
            self.registry.detach(id, *task);
        }
        if let Some(subject) = self.registry.subjects.get_mut(id) {
            subject.scan_settled();
        }
        if !unknown.is_empty() {
            out.push(Output::Command(Command::InspectPids { pids: unknown }));
        }
        gone.len()
    }

    /// Reconciles the task table with the answer to a task list. The answer
    /// comes from a request of the core; a task that turns out to be gone
    /// changes the subject's profile, but the next sample is the one the
    /// cadence already provides.
    fn task_list(
        &mut self,
        rules: &RuleSet,
        manager: Manager,
        unit: String,
        pids: Vec<u32>,
        out: &mut Vec<Output>,
    ) {
        let id = manager.subject_id(&unit);
        if !self.registry.subjects.contains_key(&id) {
            return;
        }
        if self.reconcile(&id, &pids, out) > 0 {
            self.evaluate(rules, &id, out);
        }
    }

    /// Stores a task that was seen and attributes it to a subject.
    fn task_seen(
        &mut self,
        rules: &RuleSet,
        task: TaskId,
        comm: String,
        exe: Option<String>,
        cgroup: String,
        env: BTreeMap<String, String>,
        cmdline: Option<String>,
        out: &mut Vec<Output>,
    ) {
        self.lookups.inspect.remove(&task.pid);
        // Whatever the table holds for that pid is out of date: the process
        // was recycled, or it exec'd, or it moved.
        let previous = self
            .registry
            .tasks
            .with_pid(task.pid)
            .map(|record| (record.subject.clone(), record.id));
        if let Some((subject, id)) = &previous {
            self.registry.detach(subject, *id);
        }
        let Some(owner) = self.registry.subject_of_cgroup(&cgroup) else {
            // Not attributable to any subject: dropped. The task list of the
            // subject it belongs to finds it once that subject appears.
            if let Some((subject, _)) = previous {
                self.wake_and_evaluate(rules, &subject, out);
            }
            return;
        };
        let first_seen = self.registry.first_seen;
        self.registry.first_seen += 1;
        self.registry.tasks.insert(Task {
            id: task,
            comm,
            exe,
            cgroup,
            env,
            cmdline,
            subject: owner.clone(),
            first_seen,
        });
        self.registry.attach(&owner, task);
        self.wake_and_evaluate(rules, &owner, out);
        if let Some((subject, _)) = previous {
            if subject != owner {
                self.wake_and_evaluate(rules, &subject, out);
            }
        }
    }

    /// Forgets a task that is gone.
    ///
    /// Forgets a task that is gone.
    ///
    /// A task leaving is not a wake. It takes work away and adds none: a
    /// reading right after it can show less than the one before and never
    /// more, and a conclusion gives way only after a quiet period anyway.
    /// Were it a wake, a service that starts a short-lived helper now and
    /// then would be sampled for the helper's leaving as well as for its
    /// coming, and see nothing either time.
    ///
    /// The exception is a task that a conclusion rests on. A name rule
    /// matches what a task is — its executable, its name, a variable of its
    /// environment — and when that task leaves, what rested on it is open
    /// again and behaviour has to say what the subject is now. Such a
    /// subject is woken; the others are only evaluated.
    fn task_gone(&mut self, rules: &RuleSet, task: TaskId, out: &mut Vec<Output>) {
        self.lookups.inspect.remove(&task.pid);
        let Some(subject) = self.registry.tasks.get(&task).map(|record| record.subject.clone())
        else {
            return;
        };
        let rested_on_a_task = self
            .registry
            .subjects
            .get(&subject)
            .is_some_and(|owner| owner.lanes.rests_on_identity());
        self.registry.detach(&subject, task);
        if let Some(owner) = self.registry.subjects.get_mut(&subject) {
            owner.scan_settled();
        }
        if rested_on_a_task {
            self.wake_and_evaluate(rules, &subject, out);
        } else {
            self.evaluate(rules, &subject, out);
        }
    }

    /// Turns one reading of a subject's counters into levels and schedules
    /// the next reading.
    fn sample(
        &mut self,
        rules: &RuleSet,
        manager: Manager,
        unit: String,
        stat: CgroupStat,
        pids: Option<Vec<u32>>,
        out: &mut Vec<Output>,
    ) {
        let id = manager.subject_id(&unit);
        if let Some(subject) = self.registry.subjects.get_mut(&id) {
            subject.sample_pending = None;
        } else {
            return;
        }
        if self.registry.subjects.get(&id).is_some_and(|subject| subject.aggregate) {
            // A reading for an aggregate is not supposed to arrive: none is
            // asked for while it aggregates. One that does is a request that
            // was already on its way when a tracked descendant appeared. Its
            // counters are the descendants' sum, so it is dropped whole — it
            // reconciles no task list and changes no lane; the descendants'
            // own readings say what the work is.
            return;
        }
        // A task list that came with the reading is reconciled first. Tasks
        // it removes are accounted for by the evaluation below; nothing
        // here asks for another reading.
        if let Some(pids) = pids {
            self.reconcile(&id, &pids, out);
        }
        let now = self.now;
        let Some(subject) = self.registry.subjects.get_mut(&id) else {
            return;
        };
        subject.rated = false;
        match subject.stat {
            None => subject.stat = Some((now, stat)),
            Some((_, previous)) if sampler::counters_regressed(&previous, &stat) => {
                // The cgroup was recreated or a counter wrapped. The
                // reading becomes the new baseline and says nothing itself;
                // the levels of the interval before stay until the next one.
                subject.stat = Some((now, stat));
            }
            Some((at, _)) if now.saturating_sub(at) < sampler::MIN_INTERVAL_US => {
                // Too soon for a rate. The baseline stays where it is, so
                // that the next reading measures a real interval, and the
                // levels stay as they were.
            }
            Some((at, previous)) => {
                subject.levels = sampler::levels(&previous, &stat, now - at, rules.thresholds());
                subject.stat = Some((now, stat));
                subject.rated = true;
            }
        }
        self.evaluate(rules, &id, out);
        self.after_sample(rules, &id, out);
    }

    /// Records a reading of a task's GPU counters. The reading arrives
    /// because the core asked for it, right after a sample; it changes the
    /// devices and may let a scenario definition hold, which is why the
    /// subject is re-evaluated, but it is no reason to sample again.
    fn gpu(&mut self, rules: &RuleSet, task: TaskId, counters: GpuCounters, out: &mut Vec<Output>) {
        let Some(owner) = self.registry.tasks.get(&task).map(|record| record.subject.clone())
        else {
            return;
        };
        let now = self.now;
        if let Some(subject) = self.registry.subjects.get_mut(&owner) {
            let state = subject.gpu.entry(task).or_default();
            state.scanning = false;
            state.counters.observe(&counters, now);
            subject.scan_settled();
        }
        self.evaluate(rules, &owner, out);
    }

    /// Forgets the GPU state of a task that no longer holds DRM file
    /// descriptors. Like a reading, it is an answer to a request of the core
    /// and re-evaluates the subject without asking for anything.
    fn gpu_gone(&mut self, rules: &RuleSet, task: TaskId, out: &mut Vec<Output>) {
        let Some(owner) = self.registry.tasks.get(&task).map(|record| record.subject.clone())
        else {
            return;
        };
        if let Some(subject) = self.registry.subjects.get_mut(&owner) {
            if let Some(state) = subject.gpu.get_mut(&task) {
                state.scanning = false;
                state.counters.release();
            }
            subject.scan_settled();
        }
        self.evaluate(rules, &owner, out);
    }

    /// The subject the focus of one session belongs to.
    fn focus_subject_of(&self, uid: u32) -> Option<String> {
        self.sessions
            .focus
            .get(&uid)
            .and_then(|state| self.sessions.focus_subject(state, &self.registry))
    }

    /// Records a focus change. Attention becomes known to every subject with
    /// the first focus any session reports, and unknown again when the last
    /// session stops reporting one; both touch every subject.
    fn focus(
        &mut self,
        rules: &RuleSet,
        uid: u32,
        pid: Option<u32>,
        app_id: Option<String>,
        title: Option<String>,
        fullscreen: bool,
        out: &mut Vec<Output>,
    ) {
        let before = self.focus_subject_of(uid);
        let state = FocusState {
            pid,
            app_id,
            title,
            fullscreen,
            latest: self.tick,
        };
        let after = self.sessions.focus_subject(&state, &self.registry);
        let first = self.sessions.focus.is_empty();
        self.sessions.focus.insert(uid, state);
        if first {
            self.wake_and_evaluate_all(rules, out);
            return;
        }
        for id in [before, after].into_iter().flatten() {
            self.wake_and_evaluate(rules, &id, out);
        }
    }

    /// Replaces the shown windows of one session.
    fn windows(&mut self, rules: &RuleSet, uid: u32, windows: Vec<Window>, out: &mut Vec<Output>) {
        let before = self.sessions.window_sets(uid, &self.registry);
        self.sessions.windows.insert(uid, windows);
        let after = self.sessions.window_sets(uid, &self.registry);
        for id in changed_keys(&before, &after) {
            self.wake_and_evaluate(rules, &id, out);
        }
    }

    /// Forgets the focus of one session.
    fn focus_lost(&mut self, rules: &RuleSet, uid: u32, out: &mut Vec<Output>) {
        let Some(previous) = self.sessions.focus.remove(&uid) else {
            return;
        };
        if self.sessions.focus.is_empty() {
            self.wake_and_evaluate_all(rules, out);
            return;
        }
        // Other sessions still report a focus, so only the subject that was
        // focused by this one changes.
        if let Some(old) = self.sessions.focus_subject(&previous, &self.registry) {
            self.wake_and_evaluate(rules, &old, out);
        }
    }

    /// Records the audio stream `node` as reported by the PipeWire daemon
    /// of user `uid`, replacing what was known about that stream.
    fn audio(&mut self, rules: &RuleSet, uid: u32, node: u32, stream: Stream, out: &mut Vec<Output>) {
        let key = (uid, node);
        let before = self
            .sessions
            .streams
            .get(&key)
            .and_then(|stream| self.sessions.stream_subject(stream, &self.registry));
        let after = self.sessions.stream_subject(&stream, &self.registry);
        self.sessions.streams.insert(key, stream);
        for id in [before, after].into_iter().flatten() {
            self.wake_and_evaluate(rules, &id, out);
        }
    }

    /// Forgets the audio stream `node` of user `uid`. The same node id of
    /// another user is a different stream and stays.
    fn audio_removed(&mut self, rules: &RuleSet, uid: u32, node: u32, out: &mut Vec<Output>) {
        let Some(stream) = self.sessions.streams.remove(&(uid, node)) else {
            return;
        };
        if let Some(owner) = self.sessions.stream_subject(&stream, &self.registry) {
            self.wake_and_evaluate(rules, &owner, out);
        }
    }

    /// Replaces the published agents and re-evaluates every subject whose
    /// classes are not what they were. The list is a snapshot a source hands
    /// over, not something that happened to a subject, so nobody is woken.
    fn agents_changed(&mut self, rules: &RuleSet, agents: Vec<AgentInfo>, out: &mut Vec<Output>) {
        let before = self.agents.subject_classes(&self.registry);
        self.agents.replace(agents);
        let after = self.agents.subject_classes(&self.registry);
        for id in changed_keys(&before, &after) {
            self.evaluate(rules, &id, out);
        }
    }

    /// Asks for the task list of every subject.
    fn resync(&mut self, out: &mut Vec<Output>) {
        // A pid asked for before the stream lost messages may never be
        // reported; the task lists that follow ask for it again.
        self.lookups.inspect.clear();
        let units: Vec<(Manager, String)> = self
            .registry
            .subjects
            .values()
            .map(|subject| (subject.manager, subject.unit.clone()))
            .collect();
        for (manager, unit) in units {
            out.push(Output::Command(Command::ListTasks { manager, unit }));
        }
    }

    /// Reacts to a pressure trigger.
    fn pressure(&mut self, rules: &RuleSet, scope: PressureScope, out: &mut Vec<Output>) {
        match scope {
            PressureScope::Subject {
                manager,
                unit,
                resource: _,
            } => self.wake_by_pressure(rules, &manager.subject_id(&unit), out),
            // Pressure of the whole system names nobody: whatever stalls has
            // pressure of its own, and its own trigger says so. What the
            // system-wide trigger can tell is whether the subject the user
            // looks at is the one that stalls, and the system-wide scenario
            // is that subject's: so the focused subjects are asked for a
            // sample now, and nothing else is touched.
            PressureScope::System { resource: _ } => {
                let focused: Vec<String> = self
                    .sessions
                    .focus
                    .keys()
                    .filter_map(|uid| self.focus_subject_of(*uid))
                    .collect();
                for id in focused {
                    self.wake_by_pressure(rules, &id, out);
                }
            }
        }
    }

    /// Tries the desktop-entry candidates of a subject until one is
    /// installed, asks for the first one that is not known yet, and asks
    /// for nothing once every candidate turned out to be missing.
    fn advance_desktop(&mut self, id: &str, out: &mut Vec<Output>) {
        let Some(subject) = self.registry.subjects.get_mut(id) else {
            return;
        };
        subject.desktop_lookup = None;
        subject.desktop = None;
        while subject.desktop_cursor < subject.desktop_candidates.len() {
            let candidate = subject.desktop_candidates[subject.desktop_cursor].clone();
            if let Some(entry) = self.lookups.desktop_entry(&candidate) {
                subject.desktop = Some(entry.clone());
                return;
            }
            if self.lookups.desktop_known(&candidate) {
                subject.desktop_cursor += 1;
                continue;
            }
            subject.desktop_lookup = Some(candidate.clone());
            self.lookups.request_desktop(&candidate, out);
            return;
        }
    }

    /// Records the answer to a desktop-entry lookup and wakes every subject
    /// that was waiting for it.
    fn desktop_info(&mut self, rules: &RuleSet, entry: Option<DesktopEntry>, out: &mut Vec<Output>) {
        let asked = match entry {
            Some(entry) => {
                let desktop_id = entry.desktop_id.clone();
                self.lookups.remember_desktop(entry);
                desktop_id
            }
            None => {
                // A negative answer does not say which id it is about. It
                // belongs to the lookup that has been waiting longest.
                let Some(desktop_id) = self.lookups.oldest_desktop_question() else {
                    return;
                };
                self.lookups.forget_desktop(&desktop_id);
                desktop_id
            }
        };
        let found = self.lookups.desktop_entry(&asked).is_some();
        let waiting: Vec<String> = self
            .registry
            .subjects
            .values()
            .filter(|subject| subject.desktop_lookup.as_deref() == Some(asked.as_str()))
            .map(|subject| subject.id.clone())
            .collect();
        for id in waiting {
            if !found {
                if let Some(subject) = self.registry.subjects.get_mut(&id) {
                    subject.desktop_cursor += 1;
                }
            }
            self.advance_desktop(&id, out);
            self.evaluate(rules, &id, out);
        }
    }

    /// Records the answer to a package lookup and re-evaluates every subject
    /// whose main executable it is about.
    fn rpm_owner(
        &mut self,
        rules: &RuleSet,
        path: String,
        package: Option<String>,
        out: &mut Vec<Output>,
    ) {
        self.lookups.remember_rpm(path.clone(), package);
        let waiting: Vec<String> = self
            .registry
            .subjects
            .values()
            .filter(|subject| subject.rpm_path.as_deref() == Some(path.as_str()))
            .map(|subject| subject.id.clone())
            .collect();
        for id in waiting {
            self.evaluate(rules, &id, out);
        }
    }

    /// Wakes a subject and re-evaluates it.
    fn wake_and_evaluate(&mut self, rules: &RuleSet, id: &str, out: &mut Vec<Output>) {
        self.wake(rules, id, out);
        self.evaluate(rules, id, out);
    }

    /// Wakes and re-evaluates every subject.
    fn wake_and_evaluate_all(&mut self, rules: &RuleSet, out: &mut Vec<Output>) {
        let ids: Vec<String> = self.registry.subjects.keys().cloned().collect();
        for id in ids {
            self.wake_and_evaluate(rules, &id, out);
        }
    }

    /// Puts a subject back on the ramp and asks for a sample.
    ///
    /// Called for what happens to the system: a unit or a process appearing,
    /// a focus or window change, an audio stream, a pressure trigger. Never
    /// called for an answer to a request of the core, which only
    /// re-evaluates: an answer that asked for more would ask for good. Nor
    /// for a process leaving, which adds nothing to see.
    ///
    /// One sample is asked for at a time. While an earlier request is
    /// unanswered, none is added; instead a timer is armed one interval after
    /// that request, so that a request whose answer never comes is repeated
    /// and the subject cannot be left without a timer for good. A sample
    /// that arrives in time re-arms the timer at its own pace.
    ///
    /// A reading less than one interval old stands in for the sample: the
    /// next one is due one interval after it, and no sooner, since a rate
    /// takes at least [`sampler::MIN_INTERVAL_US`] and a reading closer to
    /// the last one says nothing a rate is made of. Were every process that
    /// appears in a busy scope read at once, a storm of short-lived
    /// processes would have the scope read thousands of times a second for
    /// nothing.
    fn wake(&mut self, rules: &RuleSet, id: &str, out: &mut Vec<Output>) {
        let now = self.now;
        let interval = us(rules.timing().new_unit_step_ms).max(sampler::MIN_INTERVAL_US);
        let Some(subject) = self.registry.subjects.get_mut(id) else {
            return;
        };
        if subject.aggregate {
            // An aggregate is never sampled: its counters are the sum of its
            // descendants' work, and they sample themselves. Only the
            // re-evaluation that the caller does remains.
            return;
        }
        subject.cadence = Cadence::Ramp;
        subject.interval_ms = rules.timing().new_unit_step_ms;
        subject.idle_streak = 0;
        match subject.stat {
            Some((at, _)) if now.saturating_sub(at) < interval && subject.sample_pending.is_none() => {
                Self::arm(subject, &mut self.timers, now, at.saturating_add(interval));
            }
            _ => Self::sample_now(subject, &mut self.timers, now, us(rules.timing().new_unit_step_ms), out),
        }
    }

    /// Wakes a subject because pressure was reported for it.
    ///
    /// Pressure says that something stalls, not that the subject is new. A
    /// subject that sleeps is read once: a reading that shows it busy puts
    /// it on the ramp, as a new subject is, since what it does may have
    /// changed altogether, and a reading that shows nothing puts it back to
    /// sleep at once, without a second one on a timer. A trigger fires
    /// again every window for as long as the pressure lasts, and a system
    /// at rest has some pressure of its own, so a timed second reading
    /// would be a timer per window for nothing; should something begin
    /// right when the reading is taken, the next window's trigger finds it.
    /// A subject that is sampled already is asked for one sample now and
    /// keeps its cadence: to start the ramp over each time would sample a
    /// subject that merely keeps busy as fast as one that just changed.
    fn wake_by_pressure(&mut self, rules: &RuleSet, id: &str, out: &mut Vec<Output>) {
        if self.registry.subjects.get(id).is_some_and(|subject| subject.aggregate) {
            // Pressure of an aggregate's cgroup is its descendants' pressure,
            // and their own triggers say which of them stalls. The subject
            // itself is only re-evaluated.
            self.evaluate(rules, id, out);
            return;
        }
        let Some(subject) = self.registry.subjects.get_mut(id) else {
            return;
        };
        if subject.cadence == Cadence::Asleep {
            subject.cadence = Cadence::Ramp;
            subject.interval_ms = rules.timing().new_unit_step_ms;
            // One reading that shows nothing is the second of the two it
            // takes to fall asleep: the one before is what put the subject
            // to sleep.
            subject.idle_streak = 1;
        }
        let again_in = us(subject.interval_ms);
        Self::sample_now(subject, &mut self.timers, self.now, again_in, out);
    }

    /// Asks for a sample now, under the rule that one is asked for at a
    /// time (see [`Engine::wake`][Self::wake]). `again_in` is how long an
    /// unanswered request is given before it is repeated.
    fn sample_now(
        subject: &mut Subject,
        timers: &mut Timers,
        now: u64,
        again_in: u64,
        out: &mut Vec<Output>,
    ) {
        match subject.sample_pending {
            Some(requested_at) => {
                let deadline = requested_at.saturating_add(again_in);
                if deadline <= now {
                    Self::issue_sample(subject, timers, now, out);
                } else {
                    timers.arm_subject(subject, now, deadline);
                }
            }
            None => Self::issue_sample(subject, timers, now, out),
        }
    }

    /// Asks for a sample and arms the timer that repeats the request.
    fn issue_sample(
        subject: &mut Subject,
        timers: &mut Timers,
        now_us: u64,
        out: &mut Vec<Output>,
    ) {
        out.push(Output::Command(Command::Sample {
            manager: subject.manager,
            unit: subject.unit.clone(),
        }));
        subject.sample_pending = Some(now_us);
        timers.arm_subject(subject, now_us, now_us.saturating_add(us(subject.interval_ms)));
    }

    /// Decides when the subject is sampled next.
    fn after_sample(&mut self, rules: &RuleSet, id: &str, out: &mut Vec<Output>) {
        let _ = out;
        let now = self.now;
        let timing = *rules.timing();
        let Some(subject) = self.registry.subjects.get_mut(id) else {
            return;
        };
        if !subject.rated {
            // A baseline, or a reading too soon for a rate. It is no sign of
            // idleness, so it does not count towards falling asleep — were
            // it counted, a subject whose tasks appear right after it does
            // would be asleep before it ever was measured — and the next
            // reading waits until a rate can be taken.
            let baseline_at = subject.stat.map_or(now, |(at, _)| at);
            let earliest = baseline_at.saturating_add(sampler::MIN_INTERVAL_US);
            let deadline = now.saturating_add(us(subject.interval_ms)).max(earliest);
            Self::arm(subject, &mut self.timers, now, deadline);
        } else if subject.levels.is_some_and(|levels| levels.is_active()) {
            subject.idle_streak = 0;
            match subject.cadence {
                Cadence::Ramp => {
                    subject.interval_ms = subject
                        .interval_ms
                        .saturating_mul(2)
                        .min(timing.new_unit_max_ms);
                    if subject.interval_ms >= timing.new_unit_max_ms {
                        subject.cadence = Cadence::Steady;
                    }
                }
                Cadence::Steady | Cadence::Asleep => {
                    subject.cadence = Cadence::Steady;
                    subject.interval_ms = if subject.stable {
                        timing.heartbeat_ms
                    } else {
                        timing.undecided_ms
                    };
                }
            }
            let deadline = now.saturating_add(us(subject.interval_ms));
            Self::arm(subject, &mut self.timers, now, deadline);
        } else {
            subject.idle_streak = subject.idle_streak.saturating_add(1);
            if subject.idle_streak >= 2 && subject.stable {
                subject.cadence = Cadence::Asleep;
                self.timers.cancel_subject(subject);
            } else {
                let deadline = now.saturating_add(us(subject.interval_ms));
                Self::arm(subject, &mut self.timers, now, deadline);
            }
        }
    }

    /// Arms the subject's timer for `deadline`, or for the moment the dwell
    /// of a dwelling rule ends when that is sooner: what the rule proposes
    /// once it has dwelt is published then, and not with whatever reading
    /// happens to come next, which may be a second away.
    fn arm(subject: &mut Subject, timers: &mut Timers, now: u64, deadline: u64) {
        let deadline = subject.dwell_due.map_or(deadline, |due| deadline.min(due.max(now)));
        timers.arm_subject(subject, now, deadline);
    }

    /// A subject's timer fired: ask for the next sample, refresh the DRM
    /// descriptors when they are due, and keep after a package that is still
    /// unknown.
    fn sample_due(&mut self, rules: &RuleSet, id: &str, out: &mut Vec<Output>) {
        let now = self.now;
        let Some(subject) = self.registry.subjects.get_mut(id) else {
            return;
        };
        subject.timer = None;
        if subject.aggregate {
            // An aggregate is not sampled. Its timer was cancelled when it
            // became one, so a timer that still fires is one armed before
            // that; nothing is asked for and nothing is scheduled. It is
            // sampled again once it is a leaf, which its next wake sees to.
            return;
        }
        Self::issue_sample(subject, &mut self.timers, now, out);
        let refresh = subject
            .gpu_scan_at
            .is_none_or(|at| now.saturating_sub(at) > us(rules.timing().gpu_refresh_ms));
        if refresh {
            subject.gpu_scan_at = Some(now);
            let tasks: Vec<TaskId> = subject.tasks.iter().copied().collect();
            for task in &tasks {
                subject.gpu.entry(*task).or_default().scanning = true;
            }
            if tasks.is_empty() {
                // Nothing to scan: no task holds a descriptor, which is
                // what a scan would have found.
                subject.gpu_scanned = true;
            } else {
                subject.gpu_scan_outstanding = true;
                out.push(Output::Command(Command::RefreshGpuFds { tasks }));
            }
        } else {
            let tasks: Vec<TaskId> = subject
                .gpu
                .iter()
                .filter(|(_, state)| state.counters.holds_fds())
                .map(|(task, _)| *task)
                .collect();
            if !tasks.is_empty() {
                out.push(Output::Command(Command::SampleGpu { tasks }));
            }
        }
        if subject.rpm.is_none() {
            if let Some(path) = subject.rpm_path.clone() {
                self.lookups.request_rpm(&path, out);
            }
        }
    }

    /// Fills in the desktop entry of a subject whose name named no installed
    /// one, from the applications of the executables its tasks run: the
    /// executable of its main task first, then those of its other tasks. The
    /// first application found provides the desktop-entry id and the
    /// categories that go with it; of two tasks whose executable answers,
    /// the one the task table lists first wins, which for two answers of one
    /// subject is the same executable.
    ///
    /// The answer is kept in [`Subject::desktop`], where a desktop entry
    /// found under the subject's own name also lives: it is published as the
    /// identity of the subject and it takes part in [`Key`], so a subject
    /// named this way reports the change a desktop entry would. A desktop
    /// entry found under the subject's name still wins, because
    /// [`Inner::advance_desktop`] puts it in place before this runs.
    ///
    /// Nothing happens without a table, and nothing happens twice: a subject
    /// that has an entry keeps it. The lookup costs one pass over the tasks
    /// of a subject that has no entry, and no allocation.
    fn resolve_application(&mut self, id: &str) {
        let Some(applications) = &self.applications else {
            return;
        };
        let application = {
            let Some(subject) = self.registry.subjects.get(id) else {
                return;
            };
            if subject.desktop.is_some() {
                return;
            }
            let main = self.registry.main_executable(subject);
            let named = main.as_deref().and_then(file_name).and_then(|name| applications.application(name));
            named.or_else(|| {
                subject.tasks.iter().find_map(|task| {
                    let name = self.registry.tasks.get(task)?.exe.as_deref().and_then(file_name)?;
                    applications.application(name)
                })
            })
        };
        let Some(application) = application else {
            return;
        };
        let Some(subject) = self.registry.subjects.get_mut(id) else {
            return;
        };
        subject.desktop = Some(DesktopEntry {
            desktop_id: application.desktop_id,
            categories: application.categories,
            workload: None,
        });
    }

    /// Re-evaluates a subject: rebuilds its view, proposes a value for every
    /// lane, publishes what is due, and reports a changed profile.
    fn evaluate(&mut self, rules: &RuleSet, id: &str, out: &mut Vec<Output>) {
        let now = self.now;
        self.resolve_application(id);
        let Some(subject) = self.registry.subjects.get(id) else {
            return;
        };
        self.tallies.evaluations += 1;
        let aggregate = subject.aggregate;
        let facts = Facts::of(subject, &self.registry, &self.sessions, &self.agents, rules.thresholds());
        let matched = {
            self.tallies.name_match_runs += 1;
            rules.match_name(&facts.view)
        };
        let (scenarios, fallbacks) = if aggregate {
            // An aggregate matches no behaviour rule: every counter its view
            // could offer is the descendants' sum, so neither layer could
            // see the subject's own work. Its scenario lane is named from
            // the identity alone, as the proposals below say.
            (Vec::new(), Vec::new())
        } else {
            self.tallies.behaviour_match_runs += 1;
            (rules.scenario_hits(&facts.view), rules.fallback_hits(&facts.view))
        };

        let Some(subject) = self.registry.subjects.get_mut(id) else {
            return;
        };

        // How long each rule's conditions have held, and whether that is
        // long enough. A rule that stopped matching is forgotten, so its
        // dwell starts over when it matches again.
        let mut held: BTreeMap<&str, bool> = BTreeMap::new();
        let mut soonest: Option<u64> = None;
        for hit in scenarios.iter().chain(fallbacks.iter()) {
            let dwell = us(hit.dwell_ms.unwrap_or(0));
            let since = *subject.dwell.entry(hit.reference.clone()).or_insert(now);
            let long_enough = now.saturating_sub(since) >= dwell;
            if !long_enough {
                let due = since.saturating_add(dwell);
                soonest = Some(soonest.map_or(due, |earliest| earliest.min(due)));
            }
            held.insert(hit.reference.as_str(), long_enough);
        }
        subject.dwell_due = soonest;
        subject
            .dwell
            .retain(|reference, _| held.contains_key(reference.as_str()));
        // A rule that began to dwell while the subject sleeps would never
        // finish: nothing asks for the subject again. It goes back on the
        // ramp, and is first read when the dwell ends.
        if subject.cadence == Cadence::Asleep && subject.dwell_due.is_some() {
            subject.cadence = Cadence::Ramp;
            subject.interval_ms = rules.timing().new_unit_step_ms;
            subject.idle_streak = 0;
            Self::arm(subject, &mut self.timers, now, u64::MAX);
        }

        let settled = |hit: &Hit| held.get(hit.reference.as_str()).copied().unwrap_or(false);
        // The workload a desktop entry declares for itself ranks as the most
        // specific name rule for the scenario lane. An aggregate proposes
        // nothing of its own on the need lanes: what it needs is what its
        // descendants need, and they propose for themselves.
        let needs = if aggregate {
            Default::default()
        } else {
            matched.winner.as_ref().map(|winner| winner.needs).unwrap_or_default()
        };
        let name_origin = matched.winner.as_ref().map(|winner| Origin {
            kind: EvidenceKind::Name,
            reference: winner.reference.clone(),
            confidence: winner.confidence,
        });
        let scenario_origin = facts
            .workload
            .as_ref()
            .filter(|(workload, _)| rules.has_scenario(workload))
            .map(|(_, desktop_id)| Origin {
                kind: EvidenceKind::Name,
                reference: format!("desktop/{desktop_id}"),
                confidence: 1.0,
            })
            .or_else(|| name_origin.clone());
        let scenario_named = facts
            .workload
            .as_ref()
            .filter(|(workload, _)| rules.has_scenario(workload))
            .map(|(workload, _)| workload.clone())
            .or_else(|| matched.winner.as_ref().and_then(|winner| winner.scenario.clone()));
        let proposals = |dwell_ok: &dyn Fn(&Hit) -> bool| {
            (
                lane_proposal(
                    needs.cpu,
                    name_origin.clone(),
                    &scenarios,
                    &fallbacks,
                    |hit: &Hit| hit.needs.cpu,
                    dwell_ok,
                ),
                lane_proposal(
                    needs.io,
                    name_origin.clone(),
                    &scenarios,
                    &fallbacks,
                    |hit: &Hit| hit.needs.io,
                    dwell_ok,
                ),
                lane_proposal(
                    needs.mem,
                    name_origin.clone(),
                    &scenarios,
                    &fallbacks,
                    |hit: &Hit| hit.needs.mem,
                    dwell_ok,
                ),
                lane_proposal(
                    scenario_named.clone(),
                    scenario_origin.clone(),
                    &scenarios,
                    &fallbacks,
                    |hit: &Hit| hit.scenario.clone(),
                    dwell_ok,
                ),
            )
        };
        let now_settled = proposals(&settled);
        // What the lanes would publish if every rule that matches now had
        // already dwelt long enough.
        let later_settled = proposals(&|_: &Hit| true);

        let timing = *rules.timing();
        let policy = Policy {
            quiet_us: us(timing.quiet_ms),
            cooldown_us: us(timing.cooldown_ms),
        };
        subject.lanes.cpu.propose(now, now_settled.0, policy);
        subject.lanes.io.propose(now, now_settled.1, policy);
        subject.lanes.mem.propose(now, now_settled.2, policy);
        subject.lanes.scenario.propose(now, now_settled.3, policy);

        subject.stable = !subject.lanes.cpu.is_pending()
            && !subject.lanes.io.is_pending()
            && !subject.lanes.mem.is_pending()
            && !subject.lanes.scenario.is_pending()
            && agrees(&later_settled.0, &subject.lanes.cpu)
            && agrees(&later_settled.1, &subject.lanes.io)
            && agrees(&later_settled.2, &subject.lanes.mem)
            && agrees(&later_settled.3, &subject.lanes.scenario);

        subject.launch = facts.launch;
        subject.flatpak_id = facts.flatpak_id.clone();
        subject.steam_appid = facts.steam_appid.clone();
        subject.agent_class = facts.agent_class;
        subject.attention = facts.attention.clone();
        subject.exe = facts.exe.clone();
        subject.exe_count = facts.exe_count;
        subject.names = facts.names.clone();
        subject.names_count = facts.names_count;
        subject.name_conflicts = matched.lost;

        // The package is resolved for the subjects of user managers only,
        // and again whenever the executable it is looked up for changes.
        let user = matches!(subject.manager, Manager::User(_));
        subject.rpm_path = facts.main_executable.filter(|_| user);
        subject.rpm = subject
            .rpm_path
            .as_deref()
            .and_then(|path| self.lookups.rpm_owner(path).map(str::to_owned));
        if subject.rpm.is_none() {
            if let Some(path) = subject.rpm_path.clone() {
                self.lookups.request_rpm(&path, out);
            }
        }

        let key = Key::of(subject);
        if subject.key.as_ref() != Some(&key) {
            subject.key = Some(key);
            subject.key_since = now;
            let unit = subject.id.clone();
            self.publish(Output::ProfileChanged { unit }, out);
        }
    }

    /// The subject of the most recent focus change of all sessions.
    fn system_focus_subject(&self) -> Option<String> {
        let state = self.sessions.focus.values().max_by_key(|state| state.latest)?;
        self.sessions.focus_subject(state, &self.registry)
    }

    /// Brings the system-wide dominant scenario up to date and reports a
    /// change. The scenario of the focused subject becomes the dominant one
    /// once that subject has been the focused one and the scenario has been
    /// published for the system dwell time without interruption; a timer
    /// waits for that moment while it has not come.
    fn refresh_system(&mut self, rules: &RuleSet, out: &mut Vec<Output>) {
        let now = self.now;
        let focus = self.system_focus_subject();
        let scenario = focus
            .as_ref()
            .and_then(|id| self.registry.subjects.get(id))
            .and_then(|subject| subject.lanes.scenario.value())
            .cloned();
        let unchanged = self
            .system
            .pair
            .as_ref()
            .is_some_and(|pair| pair.unit == focus && pair.scenario == scenario);
        if !unchanged {
            self.system.pair = Some(Pair {
                unit: focus.clone(),
                scenario: scenario.clone(),
                since: now,
            });
        }
        let Some(pair) = self.system.pair.as_ref() else {
            return;
        };
        let (unit, scenario, since) = (pair.unit.clone(), pair.scenario.clone(), pair.since);
        let dwell = us(rules.timing().system_dwell_ms);
        let lasted = now.saturating_sub(since);
        if scenario.is_some() && lasted < dwell {
            self.timers.arm_system(&mut self.system, now, since.saturating_add(dwell));
        } else {
            self.timers.cancel_system(&mut self.system);
        }
        let dominant = match (unit, scenario) {
            (Some(unit), Some(scenario)) if lasted >= dwell => Some((scenario, unit)),
            _ => None,
        };
        let changed = self.system.dirty
            || self.system.announced.dominant != dominant
            || self.system.announced.focus != focus;
        if changed {
            self.system.announced = Announced { dominant, focus };
            self.system.dirty = false;
            self.publish(Output::SystemChanged, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const POLICY_NONE: Policy = Policy {
        quiet_us: 0,
        cooldown_us: 0,
    };

    /// A system unit that has seen no event.
    fn blank(unit: &str, cgroup: &str) -> Subject {
        Subject::new(
            unit.to_owned(),
            Manager::System,
            unit.to_owned(),
            cgroup.to_owned(),
            None,
            None,
            100,
            0,
        )
    }

    fn origin(kind: EvidenceKind, reference: &str) -> Origin {
        Origin {
            kind,
            reference: reference.to_owned(),
            confidence: 0.5,
        }
    }

    #[test]
    fn evidence_is_ordered_by_layer_and_conflicts_come_last() {
        let mut subject = blank("a.scope", "/a.scope");
        subject.lanes.cpu.propose(
            0,
            Some(Proposal {
                value: CpuNeed::Interactive,
                origin: origin(EvidenceKind::Name, "pack/app"),
                immediate: true,
            }),
            POLICY_NONE,
        );
        subject.lanes.io.propose(
            0,
            Some(Proposal {
                value: IoNeed::Latency,
                origin: origin(EvidenceKind::Name, "pack/app"),
                immediate: true,
            }),
            POLICY_NONE,
        );
        subject.lanes.mem.propose(
            0,
            Some(Proposal {
                value: MemNeed::Stable,
                origin: origin(EvidenceKind::Fallback, "core/mem-stable"),
                immediate: false,
            }),
            POLICY_NONE,
        );
        subject.lanes.scenario.propose(
            0,
            Some(Proposal {
                value: "game".to_owned(),
                origin: origin(EvidenceKind::Scenario, "core/game"),
                immediate: false,
            }),
            POLICY_NONE,
        );
        subject.name_conflicts = vec!["pack/other-app".to_owned()];

        let evidence = evidence_of(&subject);
        let outline: Vec<(EvidenceKind, &str, Vec<&str>)> = evidence
            .iter()
            .map(|entry| {
                (
                    entry.kind,
                    entry.rule.as_str(),
                    entry.lanes.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            outline,
            [
                (EvidenceKind::Name, "pack/app", vec!["cpu", "io"]),
                (EvidenceKind::Scenario, "core/game", vec!["scenario"]),
                (EvidenceKind::Fallback, "core/mem-stable", vec!["mem"]),
                (EvidenceKind::Conflict, "pack/other-app", vec![]),
            ]
        );
        assert_eq!(evidence[3].confidence, 0.0);
        assert_eq!(evidence[0].confidence, 0.5);
    }

    #[test]
    fn a_list_is_cut_to_the_cap_and_keeps_its_total() {
        let values: BTreeSet<String> = (0..20).map(|number| format!("/bin/tool-{number:02}")).collect();
        let (list, count) = capped(&values);
        assert_eq!(list.len(), Identity::LIST_CAP);
        assert_eq!(count, 20);
        assert_eq!(list[0], "/bin/tool-00");
        assert_eq!(list[15], "/bin/tool-15");
        assert_eq!(
            capped(&BTreeSet::from(["only".to_owned()])),
            (vec!["only".to_owned()], 1)
        );
        assert_eq!(capped(&BTreeSet::new()), (Vec::<String>::new(), 0));
    }

    #[test]
    fn a_timer_replaces_the_earlier_one_of_its_subject() {
        let mut timers = Timers::default();
        let mut subject = blank("a.service", "/system.slice/a.service");
        assert_eq!(timers.earliest(), None);
        assert_eq!(timers.pop_due(1_000), None);
        timers.arm_subject(&mut subject, 0, 1_100);
        timers.arm_subject(&mut subject, 0, 1_300);
        assert_eq!(timers.map.len(), 1, "a subject has one timer");
        assert_eq!(timers.earliest(), Some(1_300));
        assert_eq!(timers.pop_due(1_299), None);
        assert!(matches!(timers.pop_due(1_300), Some(Timer::Sample { subject }) if subject == "a.service"));
        assert_eq!(subject.timer, Some((1_300, 1)), "the key is kept until the owner clears it");
        timers.cancel_subject(&subject);
        assert_eq!(timers.earliest(), None);
        timers.cancel_subject(&subject);
    }

    #[test]
    fn a_timer_armed_for_now_is_due_a_millisecond_later() {
        // The clock is monotonic, but two moments may share one microsecond
        // stamp. A timer due at the moment of its arming would be popped
        // again by the same call that fired it, and one that re-arms itself
        // on firing would keep that call going round for good.
        let mut timers = Timers::default();
        let mut subject = blank("a.service", "/system.slice/a.service");
        timers.arm_subject(&mut subject, 5_000, 5_000);
        assert_eq!(timers.earliest(), Some(6_000));
        assert_eq!(timers.pop_due(5_999), None);
        assert!(matches!(timers.pop_due(6_000), Some(Timer::Sample { .. })));
        // A deadline of its own that lies after the floor is kept.
        timers.arm_subject(&mut subject, 5_000, 100_000);
        assert_eq!(timers.earliest(), Some(100_000));
        // The timer of the system-wide scenario is under the same floor.
        let mut system = SystemScenario::default();
        timers.arm_system(&mut system, 8_000, 8_000);
        assert_eq!(timers.earliest(), Some(9_000));
        assert_eq!(timers.pop_due(8_999), None);
        assert_eq!(timers.pop_due(9_000), Some(Timer::SystemScenario));
    }

    #[test]
    fn the_system_timer_is_the_subject_of_no_subject() {
        let mut timers = Timers::default();
        let mut system = SystemScenario::default();
        timers.arm_system(&mut system, 0, 5_000);
        timers.arm_system(&mut system, 0, 9_000);
        assert_eq!(timers.map.len(), 1);
        assert_eq!(timers.earliest(), Some(9_000));
        assert_eq!(timers.pop_due(8_999), None);
        assert_eq!(timers.pop_due(9_000), Some(Timer::SystemScenario));
        assert_eq!(system.timer, Some((9_000, 1)));
        timers.cancel_system(&mut system);
        assert_eq!(timers.earliest(), None);
    }

    #[test]
    fn a_task_belongs_to_the_deepest_subject_whose_cgroup_contains_its_own() {
        let mut registry = Registry::default();
        for (id, cgroup) in [
            ("outer.scope", "/user.slice/user-1000.slice/session-2.scope"),
            ("inner.scope", "/user.slice/user-1000.slice/session-2.scope/inner"),
            ("other.scope", "/user.slice/user-1000.slice/session-20.scope"),
            ("rootless.service", ""),
        ] {
            registry.subjects.insert(id.to_owned(), blank(id, cgroup));
        }
        let owner = |cgroup: &str| registry.subject_of_cgroup(cgroup);
        assert_eq!(owner("/user.slice/user-1000.slice/session-2.scope").as_deref(), Some("outer.scope"));
        assert_eq!(owner("/user.slice/user-1000.slice/session-2.scope/inner").as_deref(), Some("inner.scope"));
        assert_eq!(owner("/user.slice/user-1000.slice/session-2.scope/inner/deeper").as_deref(), Some("inner.scope"));
        assert_eq!(owner("/user.slice/user-1000.slice/session-20.scope").as_deref(), Some("other.scope"));
        assert_eq!(owner("/user.slice/user-1000.slice/session-2.scope-ish"), None);
        assert_eq!(owner("/user.slice/user-1000.slice"), None);
        assert_eq!(owner(""), None, "a task without a cgroup belongs to nobody");
        assert_eq!(owner("/"), None, "the root cgroup is not swallowed by a unit without one");
    }

    #[test]
    fn attaching_and_detaching_a_task_keeps_the_subject_and_the_table_in_step() {
        let mut registry = Registry::default();
        let mut subject = blank("a.scope", "/a");
        subject.cgroup = "/a".to_owned();
        registry.subjects.insert("a.scope".to_owned(), subject);
        let task = TaskId {
            pid: 7,
            start_ticks: 1,
        };
        registry.tasks.insert(Task {
            id: task,
            comm: "worker".to_owned(),
            exe: None,
            cgroup: "/a".to_owned(),
            env: BTreeMap::new(),
            cmdline: None,
            subject: "a.scope".to_owned(),
            first_seen: 0,
        });
        registry.attach("a.scope", task);
        assert_eq!(registry.task_subject(7), Some("a.scope"));
        assert_eq!(
            registry.subjects["a.scope"].tasks.iter().copied().collect::<Vec<_>>(),
            [task]
        );
        let gone = registry.detach("a.scope", task);
        assert_eq!(gone.map(|task| task.id), Some(task));
        assert_eq!(registry.task_subject(7), None);
        assert!(registry.subjects["a.scope"].tasks.is_empty());
        assert_eq!(registry.detach("a.scope", task), None);
    }

    #[test]
    fn agents_are_replaced_as_a_whole_and_the_first_agent_decides_a_class() {
        let mut registry = Registry::default();
        registry.tasks.insert(Task {
            id: TaskId {
                pid: 7,
                start_ticks: 1,
            },
            comm: "worker".to_owned(),
            exe: None,
            cgroup: "/system.slice/a.service".to_owned(),
            env: BTreeMap::new(),
            cmdline: None,
            subject: "a.service".to_owned(),
            first_seen: 0,
        });
        let mut agents = Agents::default();
        assert!(agents.subject_classes(&registry).is_empty());
        agents.replace(vec![
            AgentInfo {
                name: "sys.agentd".to_owned(),
                class: AgentClass::Sys,
                pids: vec![7, 8],
            },
            AgentInfo {
                name: "app-agent".to_owned(),
                class: AgentClass::App,
                pids: vec![7],
            },
        ]);
        // A pid in two agents takes the class of the one listed first.
        assert_eq!(agents.classes.get(&7), Some(&AgentClass::Sys));
        assert_eq!(agents.classes.get(&8), Some(&AgentClass::Sys));
        assert_eq!(
            agents.subject_classes(&registry).get("a.service"),
            Some(&BTreeSet::from([AgentClass::Sys]))
        );
        // The same subject with another class is another entry.
        agents.replace(vec![AgentInfo {
            name: "app-agent".to_owned(),
            class: AgentClass::App,
            pids: vec![7, 8],
        }]);
        assert_eq!(
            agents.subject_classes(&registry).get("a.service"),
            Some(&BTreeSet::from([AgentClass::App]))
        );
        agents.replace(Vec::new());
        assert!(agents.classes.is_empty());
        assert!(agents.subject_classes(&registry).is_empty());
    }

    #[test]
    fn a_scan_completes_when_every_task_it_was_issued_for_answered() {
        let mut subject = blank("a.service", "/system.slice/a.service");
        let first = TaskId {
            pid: 1,
            start_ticks: 0,
        };
        let second = TaskId {
            pid: 2,
            start_ticks: 0,
        };
        for task in [first, second] {
            subject.gpu.insert(
                task,
                GpuTask {
                    counters: GpuTrack::new(),
                    scanning: true,
                },
            );
        }
        subject.scan_settled();
        assert!(!subject.gpu_scanned, "no scan was issued yet");
        subject.gpu_scan_outstanding = true;
        subject.gpu.get_mut(&first).expect("tracked").scanning = false;
        subject.scan_settled();
        assert!(!subject.gpu_scanned, "one task has not answered");
        subject.gpu.remove(&second);
        subject.scan_settled();
        assert!(subject.gpu_scanned, "a task that left counts as answered");
        assert!(!subject.gpu_scan_outstanding);
    }

    #[test]
    fn the_main_executable_is_the_main_task_then_the_launcher_then_the_first_task() {
        const SUBJECT: &str = "app-gnome-x-42.scope";
        const CGROUP: &str = "/user.slice/app-gnome-x-42.scope";

        /// Stores a task of the subject and links it to the subject.
        fn add(registry: &mut Registry, pid: u32, exe: Option<&str>, first_seen: u64) {
            let id = TaskId {
                pid,
                start_ticks: 1,
            };
            registry.tasks.insert(Task {
                id,
                comm: format!("p{pid}"),
                exe: exe.map(str::to_owned),
                cgroup: CGROUP.to_owned(),
                env: BTreeMap::new(),
                cmdline: None,
                subject: SUBJECT.to_owned(),
                first_seen,
            });
            registry.attach(SUBJECT, id);
        }

        fn main_executable(registry: &Registry) -> Option<String> {
            registry.main_executable(&registry.subjects[SUBJECT])
        }

        let mut registry = Registry::default();
        let mut subject = blank(SUBJECT, CGROUP);
        subject.main_pid = Some(9);
        subject.launcher_pid = Some(4);
        registry.subjects.insert(SUBJECT.to_owned(), subject);
        assert_eq!(main_executable(&registry), None);

        add(&mut registry, 7, Some("/bin/first"), 0);
        add(&mut registry, 4, Some("/bin/launcher"), 1);
        add(&mut registry, 9, Some("/bin/main"), 2);
        assert_eq!(main_executable(&registry).as_deref(), Some("/bin/main"));

        // The task of the main pid is gone: the launcher comes next.
        registry.detach(SUBJECT, TaskId {
            pid: 9,
            start_ticks: 1,
        });
        assert_eq!(main_executable(&registry).as_deref(), Some("/bin/launcher"));
        registry.detach(SUBJECT, TaskId {
            pid: 4,
            start_ticks: 1,
        });
        assert_eq!(main_executable(&registry).as_deref(), Some("/bin/first"));

        // A task without an executable is passed over, whatever its age.
        registry.detach(SUBJECT, TaskId {
            pid: 7,
            start_ticks: 1,
        });
        assert_eq!(main_executable(&registry), None);
        add(&mut registry, 7, None, 3);
        add(&mut registry, 8, Some("/bin/later"), 4);
        assert_eq!(main_executable(&registry).as_deref(), Some("/bin/later"));
    }
}

