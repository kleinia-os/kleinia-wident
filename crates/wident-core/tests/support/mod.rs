// SPDX-License-Identifier: Apache-2.0
//! What every integration test of the core needs: the rule packs of the
//! repository, the cgroup fixtures of the kleinia kernel, and a driver that
//! feeds events in order and answers what the engine asks for.
//!
//! The driver keeps a monotonic time in microseconds and is given moments
//! in milliseconds. Before an event is handled, every timer due before its
//! moment has fired. Every sample the engine asks for is answered at once
//! with what the scripted counter source of the subject says its cgroup
//! holds at that time; a subject without a source reports counters that
//! never move. Nothing else is answered: tasks, desktop entries, packages,
//! GPU counters and audio streams arrive only when a test sends them.
//!
//! The driver also keeps what came out: one line per output, and the
//! profile a subject had at each of its `ProfileChanged` outputs.

// Every test binary includes this module and uses a different part of it.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use wident_core::{Engine, Output};
use wident_model::{
    AgentClass, AgentInfo, AudioDirection, AudioState, Command, CgroupStat, Event, GpuCounters,
    Manager, Resource, TaskId, Window,
};
use wident_rules::RuleSet;

/// Microseconds in a millisecond: the engine speaks microseconds, the
/// driver is addressed in milliseconds.
pub const MS: u64 = 1000;

/// One second, in the driver's milliseconds.
pub const SECOND: u64 = 1000;

/// The rule packs of the repository.
pub fn rules() -> RuleSet {
    let (rules, rejected) = RuleSet::load(&[rules_dir()]);
    assert!(rejected.is_empty(), "the repository's rule packs all load: {rejected:?}");
    rules
}

fn repository_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn rules_dir() -> PathBuf {
    repository_root().join("rules.d")
}

fn fixture_dir(name: &str) -> PathBuf {
    repository_root().join("tests/fixtures/cgroup").join(name)
}

fn text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn first_field(path: &Path, key: &str) -> u64 {
    for line in text(path).lines() {
        if let Some(rest) = line.strip_prefix(key) {
            if let Some(value) = rest.strip_prefix(' ') {
                return value.trim().parse().unwrap_or_else(|error| panic!("{}: {value:?}: {error}", path.display()));
            }
        }
    }
    panic!("{}: no {key} line", path.display())
}

fn pressure_total(path: &Path, line: &str) -> u64 {
    for text in text(path).lines().filter(|text| text.starts_with(line)) {
        for field in text.split_ascii_whitespace() {
            if let Some(value) = field.strip_prefix("total=") {
                return value.parse().unwrap_or_else(|error| panic!("{}: {field:?}: {error}", path.display()));
            }
        }
    }
    panic!("{}: no {line} line with a total", path.display())
}

/// A reading of one fixture directory of the kleinia kernel, parsed the way
/// the provider parses a cgroup. `io` is `None` for a fixture without an
/// `io.stat`.
pub fn fixture(name: &str) -> CgroupStat {
    let dir = fixture_dir(name);
    CgroupStat {
        cpu_usage_usec: first_field(&dir.join("cpu.stat"), "usage_usec"),
        cpu_some_total_usec: pressure_total(&dir.join("cpu.pressure"), "some"),
        cpu_full_total_usec: pressure_total(&dir.join("cpu.pressure"), "full"),
        io_some_total_usec: pressure_total(&dir.join("io.pressure"), "some"),
        io_full_total_usec: pressure_total(&dir.join("io.pressure"), "full"),
        mem_some_total_usec: pressure_total(&dir.join("memory.pressure"), "some"),
        mem_full_total_usec: pressure_total(&dir.join("memory.pressure"), "full"),
        memory_current: Some(text(&dir.join("memory.current")).trim().parse().unwrap_or_else(|error| {
            panic!("{}: {error}", dir.display())
        })),
        io: io_stat(&dir.join("io.stat")),
    }
}

fn io_stat(path: &Path) -> Option<wident_model::IoStat> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut total = wident_model::IoStat {
        rbytes: 0,
        wbytes: 0,
        rios: 0,
        wios: 0,
    };
    for field in text.split_ascii_whitespace() {
        let Some((key, value)) = field.split_once('=') else {
            continue;
        };
        let value: u64 = value.parse().unwrap_or_else(|error| panic!("{}: {field:?}: {error}", path.display()));
        match key {
            "rbytes" => total.rbytes += value,
            "wbytes" => total.wbytes += value,
            "rios" => total.rios += value,
            "wios" => total.wios += value,
            _ => {}
        }
    }
    Some(total)
}

/// Counters that grow linearly from zero.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Growth {
    /// Busy cores.
    pub cores: f64,
    /// Megabytes read from storage per second.
    pub read_mb_s: f64,
    /// Megabytes written to storage per second.
    pub write_mb_s: f64,
    /// Bytes per storage request.
    pub request_bytes: u64,
    /// Megabytes per second the memory use grows; negative when it shrinks.
    pub mem_mb_s: f64,
    /// Share of the time some task was stalled on CPU, in percent.
    pub cpu_stall_pct: f64,
    /// Share of the time some task was stalled on IO, in percent.
    pub io_stall_pct: f64,
    /// Share of the time some task was stalled on memory, in percent.
    pub mem_stall_pct: f64,
}

impl Growth {
    /// Counters that never move.
    pub const STILL: Growth = Growth {
        cores: 0.0,
        read_mb_s: 0.0,
        write_mb_s: 0.0,
        request_bytes: 4096,
        mem_mb_s: 0.0,
        cpu_stall_pct: 0.0,
        io_stall_pct: 0.0,
        mem_stall_pct: 0.0,
    };

    /// Counters with that many busy cores and nothing else.
    pub fn cores(cores: f64) -> Growth {
        Growth {
            cores,
            ..Growth::STILL
        }
    }

    /// The reading at `at_us`, counted from time zero.
    pub fn stat(&self, at_us: u64) -> CgroupStat {
        let seconds = at_us as f64 / 1e6;
        let megabytes = |per_second: f64| (per_second.max(0.0) * seconds * 1e6) as u64;
        let requests = |megabytes: u64| if self.request_bytes == 0 { 0 } else { megabytes / self.request_bytes };
        let read = megabytes(self.read_mb_s);
        let written = megabytes(self.write_mb_s);
        CgroupStat {
            cpu_usage_usec: (self.cores * seconds * 1e6) as u64,
            cpu_some_total_usec: (self.cpu_stall_pct * seconds * 1e4) as u64,
            cpu_full_total_usec: 0,
            io_some_total_usec: (self.io_stall_pct * seconds * 1e4) as u64,
            io_full_total_usec: 0,
            mem_some_total_usec: (self.mem_stall_pct * seconds * 1e4) as u64,
            mem_full_total_usec: 0,
            memory_current: Some((100_000_000.0 + self.mem_mb_s * seconds * 1e6).max(0.0) as u64),
            io: Some(wident_model::IoStat {
                rbytes: read,
                wbytes: written,
                rios: requests(read),
                wios: requests(written),
            }),
        }
    }
}

/// The driver: one engine, one clock, scripted counters.
pub struct Driver {
    /// Whether a sample the engine asks for is answered at once. A driver
    /// in manual mode never answers, so that a test decides which reading
    /// arrives when.
    manual: bool,
    /// The engine under test.
    pub engine: Engine,
    /// One line per output, in order.
    pub trace: Vec<String>,
    /// The profile a subject had at each of its `ProfileChanged` outputs.
    pub profiles: Vec<(String, serde_json::Value)>,
    /// The outputs of the last event fed and of the samples answered for
    /// it, without those of the timers that fired before it.
    pub last: Vec<Output>,
    /// How many timers fired so far.
    pub ticks: usize,
    /// How many samples the engine asked for so far.
    pub samples: usize,
    now: u64,
    sources: BTreeMap<String, Box<dyn FnMut(u64) -> CgroupStat>>,
}

impl Default for Driver {
    fn default() -> Self {
        Self::new()
    }
}

impl Driver {
    /// A driver with the repository's rule packs, at time zero, that
    /// answers every sample the engine asks for.
    pub fn new() -> Self {
        Self {
            manual: false,
            engine: Engine::new(rules()),
            trace: Vec::new(),
            profiles: Vec::new(),
            last: Vec::new(),
            ticks: 0,
            samples: 0,
            now: 0,
            sources: BTreeMap::new(),
        }
    }

    /// A driver that leaves every sample the engine asks for unanswered.
    pub fn manual() -> Self {
        Self {
            manual: true,
            ..Self::new()
        }
    }

    /// Makes the cgroup of a unit report counters that grow as `growth`
    /// says, counted from time zero.
    pub fn growing(&mut self, manager: Manager, unit: &str, growth: Growth) {
        self.counters(manager, unit, move |at_us| growth.stat(at_us));
    }

    /// Makes the cgroup of a unit report whatever `source` says it holds at
    /// a moment.
    pub fn counters(&mut self, manager: Manager, unit: &str, source: impl FnMut(u64) -> CgroupStat + 'static) {
        self.sources.insert(manager.subject_id(unit), Box::new(source));
    }

    /// Reads the cgroup of a unit now.
    pub fn read(&mut self, manager: Manager, unit: &str) -> CgroupStat {
        let now = self.now;
        match self.sources.get_mut(&manager.subject_id(unit)) {
            Some(source) => source(now),
            None => Growth::STILL.stat(now),
        }
    }

    /// Handles `event` at `now_ms`. Every timer due before that moment
    /// fires first, and its outputs come before the event's own; the
    /// event's own are also kept in [`Driver::last`].
    pub fn feed(&mut self, now_ms: u64, event: Event) -> Vec<Output> {
        let before = now_ms * MS;
        let mut outputs = self.advance_to(before.saturating_sub(1));
        self.now = now_ms * MS;
        self.last.clear();
        outputs.extend(self.handle(event));
        outputs
    }

    /// Lets time run until `now_ms`: every timer due at or before it fires.
    pub fn advance(&mut self, now_ms: u64) -> Vec<Output> {
        self.advance_to(now_ms * MS)
    }

    /// Feeds every event of a stream at its moment, in time order, and
    /// lets time run on until `until_ms`. Events with the same moment are
    /// fed in the order they are listed.
    pub fn play(&mut self, stream: Vec<(u64, Event)>, until_ms: u64) -> Vec<Output> {
        let mut outputs = Vec::new();
        let mut stream = stream;
        stream.sort_by_key(|(at, _)| *at);
        for (at, event) in stream {
            outputs.extend(self.feed(at, event));
        }
        outputs.extend(self.advance(until_ms));
        outputs
    }

    /// The driver's time, in milliseconds.
    pub fn now_ms(&self) -> u64 {
        self.now / MS
    }

    /// The driver's time, in microseconds. The engine's own time is never
    /// ahead of it.
    pub fn now_us(&self) -> u64 {
        self.now
    }

    /// The profile of a subject.
    pub fn profile(&self, unit: &str) -> serde_json::Value {
        serde_json::to_value(self.engine.profile(unit).expect("tracked subject")).expect("serializes")
    }

    /// The system-wide state as of `now_ms`.
    pub fn state(&self, now_ms: u64) -> serde_json::Value {
        serde_json::to_value(self.engine.system_state(now_ms * MS)).expect("serializes")
    }

    fn advance_to(&mut self, until_us: u64) -> Vec<Output> {
        let mut outputs = Vec::new();
        while let Some(deadline) = self.engine.next_deadline_us().filter(|deadline| *deadline <= until_us) {
            self.now = self.now.max(deadline);
            let (fired, produced) = self.engine.due_timers(deadline);
            assert!(fired >= 1, "a due timer fires");
            self.ticks += fired;
            self.note(&produced, &mut outputs);
            let samples: Vec<(Manager, String)> = produced
                .iter()
                .filter(|_| !self.manual)
                .filter_map(|output| match output {
                    Output::Command(Command::Sample { manager, unit }) => Some((*manager, unit.clone())),
                    _ => None,
                })
                .collect();
            for (manager, unit) in samples {
                let stat = self.read(manager, &unit);
                outputs.extend(self.handle(Event::Sample {
                    manager,
                    unit,
                    stat,
                    pids: None,
                }));
            }
        }
        self.now = self.now.max(until_us);
        outputs
    }

    fn handle(&mut self, event: Event) -> Vec<Output> {
        let mut outputs = Vec::new();
        let mut queue = vec![event];
        while let Some(event) = queue.pop() {
            let produced = self.engine.handle(self.now, event);
            self.note(&produced, &mut outputs);
            for output in produced {
                if let Output::Command(Command::Sample { manager, unit }) = output {
                    if self.manual {
                        continue;
                    }
                    let stat = self.read(manager, &unit);
                    queue.push(Event::Sample {
                        manager,
                        unit,
                        stat,
                        pids: None,
                    });
                }
            }
        }
        outputs
    }

    fn note(&mut self, produced: &[Output], outputs: &mut Vec<Output>) {
        self.last.extend_from_slice(produced);
        self.samples += produced
            .iter()
            .filter(|output| matches!(output, Output::Command(Command::Sample { .. })))
            .count();
        for output in produced {
            self.trace.push(format!("{output:?}"));
            if let Output::ProfileChanged { unit } = output {
                self.profiles.push((unit.clone(), self.profile(unit)));
            }
        }
        outputs.extend_from_slice(produced);
    }
}

/// The commands among some outputs.
pub fn commands(outputs: &[Output]) -> Vec<&Command> {
    outputs
        .iter()
        .filter_map(|output| match output {
            Output::Command(command) => Some(command),
            _ => None,
        })
        .collect()
}

/// The subjects of the `ProfileChanged` outputs.
pub fn changed(outputs: &[Output]) -> Vec<&str> {
    outputs
        .iter()
        .filter_map(|output| match output {
            Output::ProfileChanged { unit } => Some(unit.as_str()),
            _ => None,
        })
        .collect()
}

/// How many `SystemChanged` outputs there are.
pub fn system_changes(outputs: &[Output]) -> usize {
    outputs
        .iter()
        .filter(|output| matches!(output, Output::SystemChanged))
        .count()
}

/// The part of a profile a `ProfileChanged` output is about: everything that
/// is published as a key value, without the volatile rest.
pub fn key_values(profile: &serde_json::Value) -> serde_json::Value {
    let mut key = profile.clone();
    let object = key.as_object_mut().expect("a profile is an object");
    // The change counter moves with every publication, the devices with every
    // reading of them.
    for volatile in ["devices", "stable_ms", "evidence", "revision"] {
        object.remove(volatile);
    }
    let identity = object.get_mut("identity").expect("identity").as_object_mut().expect("an object");
    for volatile in ["exe", "names", "exe_count", "names_count"] {
        identity.remove(volatile);
    }
    // The rule behind a value, its confidence and its age may all change
    // while the value stays.
    for axis in object.get_mut("axes").expect("axes").as_object_mut().expect("an object").values_mut() {
        let axis = axis.as_object_mut().expect("an axis is an object");
        axis.remove("stable_ms");
        axis.remove("confidence");
        axis.remove("source");
    }
    key
}

/// The value an axis of a profile publishes. An axis without a value is
/// published as the word `unknown`, not as `null`.
pub fn axis<'a>(profile: &'a serde_json::Value, axis: &str) -> &'a serde_json::Value {
    &profile["axes"][axis]["value"]
}

/// The change counter a profile or a system state carries.
pub fn revision(document: &serde_json::Value) -> u64 {
    document["revision"].as_u64().expect("a change counter")
}

/// The word a profile publishes for an axis without a value.
pub const UNKNOWN: &str = "unknown";

/// `Event::UnitAppeared` of a unit whose cgroup is under `/system.slice`
/// when it belongs to the system manager.
pub fn unit_appeared(manager: Manager, unit: &str, cgroup: &str) -> Event {
    Event::UnitAppeared {
        manager,
        unit: unit.to_owned(),
        cgroup: cgroup.to_owned(),
        main_pid: None,
    }
}

/// `Event::TaskSeen` of a process in a cgroup.
pub fn task_seen(pid: u32, start_ticks: u64, comm: &str, cgroup: &str) -> Event {
    task(pid, start_ticks, comm, Some(&format!("/usr/bin/{comm}")), cgroup, &[], None)
}

/// `Event::TaskSeen` with every field spelled out.
pub fn task(
    pid: u32,
    start_ticks: u64,
    comm: &str,
    exe: Option<&str>,
    cgroup: &str,
    env: &[(&str, &str)],
    cmdline: Option<&str>,
) -> Event {
    Event::TaskSeen {
        task: TaskId {
            pid,
            start_ticks,
        },
        comm: comm.to_owned(),
        exe: exe.map(str::to_owned),
        cgroup: cgroup.to_owned(),
        env: env
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
        cmdline: cmdline.map(str::to_owned),
    }
}

/// `Event::Sample` of one reading.
pub fn sample(manager: Manager, unit: &str, stat: CgroupStat) -> Event {
    Event::Sample {
        manager,
        unit: unit.to_owned(),
        stat,
        pids: None,
    }
}

/// `Event::Gpu` with only the rendering engines doing anything.
pub fn gpu_render(pid: u32, start_ticks: u64, active_ns: u64, capacity: u32) -> Event {
    let idle = wident_model::EngineCounters {
        active_ns: 0,
        capacity: 1,
    };
    Event::Gpu {
        task: TaskId {
            pid,
            start_ticks,
        },
        counters: GpuCounters {
            render: wident_model::EngineCounters {
                active_ns,
                capacity,
            },
            decode: idle,
            compute: idle,
        },
    }
}

/// `Event::Focus` of a process.
pub fn focus(uid: u32, pid: u32, fullscreen: bool) -> Event {
    Event::Focus {
        uid,
        pid: Some(pid),
        app_id: None,
        title: None,
        fullscreen,
    }
}

/// The user whose PipeWire daemon the audio helpers report streams of.
pub const AUDIO_UID: u32 = 1000;

/// `Event::Audio` of a stream of the user [`AUDIO_UID`].
pub fn audio(node: u32, pid: u32, direction: AudioDirection, live: bool, role: Option<&str>, state: AudioState) -> Event {
    audio_of(AUDIO_UID, node, pid, direction, live, role, state)
}

/// `Event::Audio` of a stream of user `uid`.
pub fn audio_of(uid: u32, node: u32, pid: u32, direction: AudioDirection, live: bool, role: Option<&str>, state: AudioState) -> Event {
    Event::Audio {
        node,
        uid,
        media_class: match direction {
            AudioDirection::Playback => "Stream/Output/Audio",
            AudioDirection::Capture => "Stream/Input/Audio",
        }
        .to_owned(),
        pid: Some(pid),
        app_id: None,
        role: role.map(str::to_owned),
        category: None,
        live,
        direction,
        state,
    }
}

/// `Event::AudioRemoved` of a stream of the user [`AUDIO_UID`]. A node id
/// only means something together with the user whose daemon handed it out.
pub fn audio_removed(node: u32) -> Event {
    Event::AudioRemoved {
        uid: AUDIO_UID,
        node,
    }
}

/// `Event::Windows` of one process.
pub fn windows(uid: u32, pids: &[u32]) -> Event {
    Event::Windows {
        uid,
        windows: pids
            .iter()
            .map(|pid| Window {
                pid: Some(*pid),
                fullscreen: false,
            })
            .collect(),
    }
}

/// `Event::Agents` with one agent.
pub fn agents(class: AgentClass, pids: &[u32]) -> Event {
    Event::Agents {
        agents: vec![AgentInfo {
            name: "agent".to_owned(),
            class,
            pids: pids.to_vec(),
        }],
    }
}

/// Whether a scope's three pressure triggers were armed.
pub fn watches(outputs: &[Output], manager: Manager, unit: &str) -> usize {
    commands(outputs)
        .iter()
        .filter(|command| matches!(command, Command::WatchPressure { scope: wident_model::PressureScope::Subject { manager: m, unit: u, resource: _ } } if *m == manager && u == unit))
        .count()
}

/// The subject id of a unit.
pub fn id(manager: Manager, unit: &str) -> String {
    manager.subject_id(unit)
}

/// The three resources, for callers that spell out trigger scopes.
pub const RESOURCES: [Resource; 3] = [Resource::Cpu, Resource::Memory, Resource::Io];
