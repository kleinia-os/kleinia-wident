// SPDX-License-Identifier: Apache-2.0
//! Events: everything the signal sources observe, in the state before any
//! judgement.
//!
//! An [`Event`] is what one signal source reports at one moment. The core
//! consumes events and never talks to the system itself, and a trace is
//! nothing but a time-stamped sequence of events. Two fields are deliberately
//! never serialized — [`Event::TaskSeen::cmdline`] and
//! [`Event::Sample::pids`] — because the first can hold secrets passed on a
//! command line and the second is fully implied by the recorded task
//! events; replaying treats both as absent.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{AgentClass, Manager, SourceHealth};

/// Identity of a thread-group leader: its pid together with its start time
/// in clock ticks since boot (field 22 of `/proc/<pid>/stat`). A pid is only
/// reused after its former owner is gone, so the pair identifies one process
/// for its whole lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TaskId {
    /// Thread-group id, i.e. what userspace calls the pid.
    pub pid: u32,
    /// Start time in clock ticks since boot.
    pub start_ticks: u64,
}

/// Storage-side byte counters of a cgroup, summed over all devices, as read
/// from `io.stat`. They exist only when the `io` controller is enabled for
/// the cgroup's parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IoStat {
    /// Bytes read from storage.
    pub rbytes: u64,
    /// Bytes written to storage.
    pub wbytes: u64,
    /// Read requests submitted to storage.
    pub rios: u64,
    /// Write requests submitted to storage.
    pub wios: u64,
}

/// Cumulative counters of one subject's cgroup. Everything is monotonic
/// until the cgroup is recreated; rates are differences between two samples
/// taken by the core.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CgroupStat {
    /// `cpu.stat`: CPU time consumed by the cgroup.
    pub cpu_usage_usec: u64,
    /// `cpu.pressure`: total time some task was stalled waiting for CPU.
    pub cpu_some_total_usec: u64,
    /// `cpu.pressure`: total time every non-idle task was stalled at once.
    pub cpu_full_total_usec: u64,
    /// `io.pressure`: total time some task was stalled on IO.
    pub io_some_total_usec: u64,
    /// `io.pressure`: total time every non-idle task was stalled on IO at
    /// once.
    pub io_full_total_usec: u64,
    /// `memory.pressure`: total time some task was stalled on memory.
    pub mem_some_total_usec: u64,
    /// `memory.pressure`: total time every non-idle task was stalled on
    /// memory at once.
    pub mem_full_total_usec: u64,
    /// `memory.current`, absent when the file cannot be read.
    pub memory_current: Option<u64>,
    /// `io.stat`, absent when the cgroup has no `io.stat`.
    pub io: Option<IoStat>,
}

/// Busy time of one GPU engine class for one task, and how many identical
/// engines the class stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineCounters {
    /// Nanoseconds the engine class spent executing the task's work, summed
    /// over the task's DRM clients. Not required to be monotonic; the core
    /// keeps the largest value seen until a larger one arrives.
    pub active_ns: u64,
    /// Number of identical hardware engines the class represents; `1` when
    /// the driver does not report a capacity.
    pub capacity: u32,
}

/// Per-task GPU counters read from the `drm-engine-*` lines of the task's
/// DRM file descriptors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuCounters {
    /// Rendering engines (`render`, `3d`, `gfx`).
    pub render: EngineCounters,
    /// Video decode engines (`video`, `decode`).
    pub decode: EngineCounters,
    /// Compute engines.
    pub compute: EngineCounters,
}

/// Direction of an audio stream as seen from the application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioDirection {
    /// The application produces audio (`Stream/Output/Audio`).
    Playback,
    /// The application consumes audio from a microphone or loopback
    /// (`Stream/Input/Audio`).
    Capture,
}

/// Scheduling state of a PipeWire node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioState {
    /// The stream is being processed.
    Running,
    /// The stream exists but is not processed.
    Idle,
    /// The stream exists and consumes no resources.
    Suspended,
}

/// One published agent as listed by agentfs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    /// Agent name.
    pub name: String,
    /// Agent class.
    pub class: AgentClass,
    /// Thread-group ids of the agent's members.
    pub pids: Vec<u32>,
}

/// What a desktop-entry lookup found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopEntry {
    /// Desktop-entry id the information belongs to.
    pub desktop_id: String,
    /// `Categories` of the entry, in file order.
    pub categories: Vec<String>,
    /// `X-Kleinia-Workload` of the entry.
    pub workload: Option<String>,
}

/// One shown window of a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    /// Process owning the window, when the compositor could determine it.
    pub pid: Option<u32>,
    /// Whether the window covers the whole screen.
    pub fullscreen: bool,
}

/// The resource a pressure trigger watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resource {
    /// CPU time.
    Cpu,
    /// Memory.
    Memory,
    /// IO.
    Io,
}

/// What a pressure trigger watches.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum PressureScope {
    /// System-wide pressure of one resource.
    System {
        /// Resource being watched.
        resource: Resource,
    },
    /// Pressure inside one subject's cgroup.
    Subject {
        /// Manager owning the unit.
        manager: Manager,
        /// Unit name.
        unit: String,
        /// Resource being watched.
        resource: Resource,
    },
}

/// A signal source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// systemd managers: units, their cgroups, sessions.
    Systemd,
    /// The process events connector: exec, fork, exit.
    Procconn,
    /// Cgroup files: resource counters and task lists.
    Cgroup,
    /// Pressure stall information triggers.
    Psi,
    /// DRM file-descriptor info: GPU engine counters.
    Drm,
    /// Desktop entries: categories and self-declared workload.
    Desktop,
    /// RPM database: package owning an executable.
    Rpm,
    /// PipeWire: audio streams.
    Pipewire,
    /// The GNOME Shell extension: focus and shown windows.
    Focus,
    /// agentfs: published agents and their members.
    Acb,
}

impl Source {
    /// Wire spelling, also used as the key in `GetStats` and system state.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Systemd => "systemd",
            Self::Procconn => "procconn",
            Self::Cgroup => "cgroup",
            Self::Psi => "psi",
            Self::Drm => "drm",
            Self::Desktop => "desktop",
            Self::Rpm => "rpm",
            Self::Pipewire => "pipewire",
            Self::Focus => "focus",
            Self::Acb => "acb",
        }
    }
}

/// One observation of one signal source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// A manager was seeded and is being watched. A manager that goes away
    /// and comes back is a new `ManagerUp`; nothing of its earlier subjects
    /// survives a `ManagerDown`.
    ManagerUp {
        /// Manager that came up.
        manager: Manager,
    },
    /// A manager is gone: the user logged out or the bus connection was
    /// lost. Every subject of the manager ends.
    ManagerDown {
        /// Manager that went away.
        manager: Manager,
    },
    /// A unit that owns processes was started or rediscovered.
    UnitAppeared {
        /// Manager owning the unit.
        manager: Manager,
        /// Unit name.
        unit: String,
        /// `ControlGroup` property of the unit: the cgroup path as it
        /// appears in `/proc/<pid>/cgroup`.
        cgroup: String,
        /// `MainPID` of a service, `0` and therefore `None` for a scope.
        main_pid: Option<u32>,
    },
    /// A unit was stopped or garbage-collected.
    UnitRemoved {
        /// Manager owning the unit.
        manager: Manager,
        /// Unit name.
        unit: String,
    },
    /// Answer to [`super::Command::ListTasks`]: every pid in the cgroup at
    /// the time of the read.
    TaskList {
        /// Manager owning the unit.
        manager: Manager,
        /// Unit name.
        unit: String,
        /// Thread-group ids listed by `cgroup.procs`.
        pids: Vec<u32>,
    },
    /// A thread-group leader was first seen, or was seen again after an
    /// exec. An exec keeps the [`TaskId`] and replaces every other field.
    TaskSeen {
        /// Task identity.
        task: TaskId,
        /// Process name (`comm`), at most 15 bytes.
        comm: String,
        /// Target of `/proc/<pid>/exe`; `None` for kernel threads and when
        /// the link cannot be read.
        exe: Option<String>,
        /// Cgroup path as it appears in `/proc/<pid>/cgroup`.
        cgroup: String,
        /// Whitelisted variables found in the task's environment; the only
        /// keys ever present are `SteamAppId`, `SteamGameId`, `FLATPAK_ID`,
        /// `GAMEMODERUNEXEC`, `container`, `podman_runtime`, `UMU_ID`,
        /// `GAMEID`, `STORE`, `HEROIC_APP_NAME`, `HEROIC_APP_SOURCE` and
        /// `LUTRIS_GAME_UUID`.
        env: BTreeMap<String, String>,
        /// Command line. Held in memory for matching only.
        #[serde(skip_serializing, default)]
        cmdline: Option<String>,
    },
    /// A thread-group leader exited or left its cgroup.
    TaskGone {
        /// Task identity.
        task: TaskId,
    },
    /// One reading of a subject's cgroup counters.
    Sample {
        /// Manager owning the unit.
        manager: Manager,
        /// Unit name.
        unit: String,
        /// Counters as read.
        stat: CgroupStat,
        /// Thread-group ids in the cgroup at the time of the read, when the
        /// source lists them; lets the core reconcile its task table without
        /// a separate request.
        #[serde(skip_serializing, default)]
        pids: Option<Vec<u32>>,
    },
    /// GPU counters of a task that holds DRM file descriptors.
    Gpu {
        /// Task identity.
        task: TaskId,
        /// Counters as read.
        counters: GpuCounters,
    },
    /// A task no longer holds any DRM file descriptor.
    GpuGone {
        /// Task identity.
        task: TaskId,
    },
    /// The focused window of a session changed. Window titles are used for
    /// matching only and never reach a profile.
    Focus {
        /// User whose session reported the change.
        uid: u32,
        /// Process owning the focused window, when the compositor could
        /// determine it.
        pid: Option<u32>,
        /// Application id reported by the compositor.
        app_id: Option<String>,
        /// Title of the focused window.
        title: Option<String>,
        /// Whether the focused window covers the whole screen.
        fullscreen: bool,
    },
    /// The set of shown windows of a session changed; the list replaces the
    /// previous one in full.
    Windows {
        /// User whose session reported the change.
        uid: u32,
        /// Every shown window.
        windows: Vec<Window>,
    },
    /// The focus source of a session became unavailable: the extension was
    /// disabled or the session bus went away. Nothing is known about
        /// attention from then on.
    FocusLost {
        /// User whose focus source went away.
        uid: u32,
    },
    /// A PipeWire stream was created or its properties or state changed.
    /// Only nodes whose `media.class` starts with `Stream/` are reported.
    Audio {
        /// PipeWire node id.
        node: u32,
        /// `media.class`, e.g. `Stream/Output/Audio`.
        media_class: String,
        /// User whose PipeWire daemon reported the stream.
        uid: u32,
        /// Client process, taken from the credentials the PipeWire daemon
        /// attached to the connection.
        pid: Option<u32>,
        /// Application id a portal reported for the stream.
        app_id: Option<String>,
        /// `media.role`.
        role: Option<String>,
        /// `media.category`.
        category: Option<String>,
        /// `stream.is-live`.
        live: bool,
        /// Direction seen from the application.
        direction: AudioDirection,
        /// Scheduling state.
        state: AudioState,
    },
    /// An audio stream was removed.
    AudioRemoved {
        /// User whose PipeWire daemon reported the stream.
        uid: u32,
        /// PipeWire node id.
        node: u32,
    },
    /// The complete list of published agents; it replaces the previous one.
    Agents {
        /// Every published agent.
        agents: Vec<AgentInfo>,
    },
    /// The process-events stream lost messages, or a source is not sure
    /// its view is complete any more. The core asks for the task list of
    /// every subject to reconcile its task table.
    Resync {},
    /// A pressure trigger fired. A trigger fires at most once per window
    /// while the pressure stays above its threshold.
    Pressure {
        /// Trigger that fired.
        scope: PressureScope,
    },
    /// Answer to [`super::Command::LookupDesktop`]; `None` when no desktop
    /// entry of that id is installed for any data directory.
    DesktopInfo {
        /// What was found.
        entry: Option<DesktopEntry>,
    },
    /// Answer to [`super::Command::LookupRpm`]; `None` when no package owns
    /// the path or the package database cannot be queried.
    RpmOwner {
        /// Path that was looked up.
        path: String,
        /// Package name.
        package: Option<String>,
    },
    /// The state of a signal source changed.
    SourceStatus {
        /// Source whose state changed.
        source: Source,
        /// New health.
        health: SourceHealth,
        /// Explanation, empty when healthy.
        detail: String,
    },
}

impl Event {
    /// The signal source an event of this kind comes from.
    pub fn source(&self) -> Source {
        match self {
            Self::ManagerUp { .. }
            | Self::ManagerDown { .. }
            | Self::UnitAppeared { .. }
            | Self::UnitRemoved { .. }
            | Self::TaskList { .. } => Source::Systemd,
            Self::Resync {} => Source::Procconn,
            Self::Gpu { .. } | Self::GpuGone { .. } => Source::Drm,
            Self::Focus { .. } | Self::Windows { .. } | Self::FocusLost { .. } => Source::Focus,
            Self::Pressure { .. } => Source::Psi,
            Self::DesktopInfo { .. } => Source::Desktop,
            Self::RpmOwner { .. } => Source::Rpm,
            Self::Agents { .. } => Source::Acb,
            Self::Audio { .. } | Self::AudioRemoved { .. } => Source::Pipewire,
            Self::SourceStatus { source, .. } => *source,
            // A task that appears, changes or leaves is a process event. The
            // process-events connector is what reports it, directly or, when
            // the connector is not available, through the task list read for
            // that purpose.
            Self::TaskSeen { .. } | Self::TaskGone { .. } => Source::Procconn,
            // A sample is a reading of the subject's cgroup files.
            Self::Sample { .. } => Source::Cgroup,
        }
    }

    /// The stable name of this event's kind: the same word its JSON
    /// spelling carries in `kind`. `GetStats` counts the events it handled
    /// under these names.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ManagerUp { .. } => "manager_up",
            Self::ManagerDown { .. } => "manager_down",
            Self::UnitAppeared { .. } => "unit_appeared",
            Self::UnitRemoved { .. } => "unit_removed",
            Self::TaskList { .. } => "task_list",
            Self::TaskSeen { .. } => "task_seen",
            Self::TaskGone { .. } => "task_gone",
            Self::Sample { .. } => "sample",
            Self::Gpu { .. } => "gpu",
            Self::GpuGone { .. } => "gpu_gone",
            Self::Focus { .. } => "focus",
            Self::Windows { .. } => "windows",
            Self::FocusLost { .. } => "focus_lost",
            Self::Audio { .. } => "audio",
            Self::AudioRemoved { .. } => "audio_removed",
            Self::Agents { .. } => "agents",
            Self::Resync {} => "resync",
            Self::Pressure { .. } => "pressure",
            Self::DesktopInfo { .. } => "desktop_info",
            Self::RpmOwner { .. } => "rpm_owner",
            Self::SourceStatus { .. } => "source_status",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_round_trip_through_json_lines() {
        let events = vec![
            Event::UnitAppeared {
                manager: Manager::User(1000),
                unit: "app-gnome-org.gnome.Nautilus-4242.scope".to_owned(),
                cgroup: "/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-org.gnome.Nautilus-4242.scope".to_owned(),
                main_pid: None,
            },
            Event::TaskSeen {
                task: TaskId { pid: 4242, start_ticks: 98_765_432 },
                comm: "nautilus".to_owned(),
                exe: Some("/usr/bin/nautilus".to_owned()),
                cgroup: "/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-org.gnome.Nautilus-4242.scope".to_owned(),
                env: BTreeMap::from([("FLATPAK_ID".to_owned(), "org.gnome.Nautilus".to_owned())]),
                cmdline: Some("nautilus --new-window".to_owned()),
            },
            Event::Sample {
                manager: Manager::System,
                unit: "docker.service".to_owned(),
                stat: CgroupStat {
                    cpu_usage_usec: 10,
                    cpu_some_total_usec: 1,
                    cpu_full_total_usec: 2,
                    io_some_total_usec: 3,
                    io_full_total_usec: 4,
                    mem_some_total_usec: 5,
                    mem_full_total_usec: 6,
                    memory_current: Some(4096),
                    io: Some(IoStat { rbytes: 7, wbytes: 8, rios: 9, wios: 10 }),
                },
                pids: Some(vec![1, 2]),
            },
            Event::Gpu {
                task: TaskId { pid: 4242, start_ticks: 1 },
                counters: GpuCounters {
                    render: EngineCounters { active_ns: 5_000_000, capacity: 1 },
                    decode: EngineCounters { active_ns: 0, capacity: 2 },
                    compute: EngineCounters { active_ns: 0, capacity: 1 },
                },
            },
            Event::Focus {
                uid: 1000,
                pid: Some(4242),
                app_id: Some("org.gnome.Nautilus".to_owned()),
                title: Some("Home".to_owned()),
                fullscreen: false,
            },
            Event::Windows {
                uid: 1000,
                windows: vec![Window { pid: Some(4242), fullscreen: false }],
            },
            Event::Audio {
                node: 75,
                media_class: "Stream/Output/Audio".to_owned(),
                uid: 1000,
                pid: Some(6001),
                app_id: None,
                role: Some("Communication".to_owned()),
                category: None,
                live: true,
                direction: AudioDirection::Capture,
                state: AudioState::Running,
            },
            Event::AudioRemoved { uid: 1000, node: 75 },
            Event::Resync {},
            Event::Agents {
                agents: vec![AgentInfo {
                    name: "sys.agentd".to_owned(),
                    class: AgentClass::Sys,
                    pids: vec![1234],
                }],
            },
            Event::Pressure {
                scope: PressureScope::System { resource: Resource::Memory },
            },
            Event::Pressure {
                scope: PressureScope::Subject {
                    manager: Manager::System,
                    unit: "docker.service".to_owned(),
                    resource: Resource::Cpu,
                },
            },
            Event::DesktopInfo {
                entry: Some(DesktopEntry {
                    desktop_id: "org.gnome.Nautilus".to_owned(),
                    categories: vec!["Utility".to_owned()],
                    workload: None,
                }),
            },
            Event::RpmOwner {
                path: "/usr/bin/nautilus".to_owned(),
                package: Some("nautilus".to_owned()),
            },
            Event::SourceStatus {
                source: Source::Procconn,
                health: SourceHealth::Unavailable,
                detail: "bind: Operation not permitted".to_owned(),
            },
        ];

        let mut lines = Vec::new();
        for event in &events {
            lines.push(serde_json::to_string(event).expect("event serializes"));
        }
        let tags: Vec<String> = lines
            .iter()
            .map(|line| {
                let value: serde_json::Value = serde_json::from_str(line).unwrap();
                value["kind"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(
            tags,
            [
                "unit_appeared", "task_seen", "sample", "gpu", "focus", "windows", "audio",
                "audio_removed", "resync", "agents", "pressure", "pressure", "desktop_info",
                "rpm_owner", "source_status",
            ]
        );

        // The two private fields are dropped by serialization.
        assert!(lines[1].contains("\"comm\":\"nautilus\""));
        assert!(!lines[1].contains("cmdline"));
        assert!(!lines[1].contains("--new-window"));
        assert!(!lines[2].contains("pids"));

        // After serialization the two private fields read back as absent.
        let mut expected = events.clone();
        if let Event::TaskSeen { cmdline, .. } = &mut expected[1] {
            *cmdline = None;
        }
        if let Event::Sample { pids, .. } = &mut expected[2] {
            *pids = None;
        }
        for (line, event) in lines.iter().zip(&expected) {
            let back: Event = serde_json::from_str(line).expect("event parses");
            assert_eq!(&back, event, "round trip of {line}");
        }
    }

    #[test]
    fn every_event_names_its_source() {
        let events = [
            Event::ManagerUp { manager: Manager::System },
            Event::ManagerDown { manager: Manager::System },
            Event::UnitRemoved { manager: Manager::System, unit: String::new() },
            Event::TaskList { manager: Manager::System, unit: String::new(), pids: Vec::new() },
            Event::Resync {},
            Event::TaskGone { task: TaskId { pid: 1, start_ticks: 1 } },
            Event::Sample {
                manager: Manager::System,
                unit: String::new(),
                stat: CgroupStat {
                    cpu_usage_usec: 0,
                    cpu_some_total_usec: 0,
                    cpu_full_total_usec: 0,
                    io_some_total_usec: 0,
                    io_full_total_usec: 0,
                    mem_some_total_usec: 0,
                    mem_full_total_usec: 0,
                    memory_current: None,
                    io: None,
                },
                pids: None,
            },
            Event::GpuGone { task: TaskId { pid: 1, start_ticks: 1 } },
            Event::FocusLost { uid: 1000 },
            Event::AudioRemoved { uid: 1000, node: 1 },
            Event::Agents { agents: Vec::new() },
        ];
        let sources: Vec<Source> = events.iter().map(Event::source).collect();
        assert_eq!(
            sources,
            [
                Source::Systemd, Source::Systemd, Source::Systemd, Source::Systemd,
                Source::Procconn, Source::Procconn, Source::Cgroup, Source::Drm,
                Source::Focus, Source::Pipewire, Source::Acb,
            ]
        );
    }

    #[test]
    fn every_event_has_one_stable_kind_name() {
        let events = [
            Event::ManagerUp { manager: Manager::System },
            Event::ManagerDown { manager: Manager::System },
            Event::UnitAppeared {
                manager: Manager::System,
                unit: "a.service".to_owned(),
                cgroup: "/system.slice/a.service".to_owned(),
                main_pid: None,
            },
            Event::UnitRemoved { manager: Manager::System, unit: "a".to_owned() },
            Event::TaskList { manager: Manager::System, unit: "a".to_owned(), pids: Vec::new() },
            Event::TaskSeen {
                task: TaskId { pid: 1, start_ticks: 1 },
                comm: "a".to_owned(),
                exe: None,
                cgroup: "/".to_owned(),
                env: BTreeMap::new(),
                cmdline: None,
            },
            Event::TaskGone { task: TaskId { pid: 1, start_ticks: 1 } },
            Event::Sample {
                manager: Manager::System,
                unit: "a".to_owned(),
                stat: CgroupStat {
                    cpu_usage_usec: 0,
                    cpu_some_total_usec: 0,
                    cpu_full_total_usec: 0,
                    io_some_total_usec: 0,
                    io_full_total_usec: 0,
                    mem_some_total_usec: 0,
                    mem_full_total_usec: 0,
                    memory_current: None,
                    io: None,
                },
                pids: None,
            },
            Event::Gpu {
                task: TaskId { pid: 1, start_ticks: 1 },
                counters: GpuCounters {
                    render: EngineCounters { active_ns: 0, capacity: 1 },
                    decode: EngineCounters { active_ns: 0, capacity: 1 },
                    compute: EngineCounters { active_ns: 0, capacity: 1 },
                },
            },
            Event::GpuGone { task: TaskId { pid: 1, start_ticks: 1 } },
            Event::Focus {
                uid: 1000,
                pid: None,
                app_id: None,
                title: None,
                fullscreen: false,
            },
            Event::Windows { uid: 1000, windows: Vec::new() },
            Event::FocusLost { uid: 1000 },
            Event::Audio {
                node: 1,
                media_class: "Stream/Output/Audio".to_owned(),
                uid: 1000,
                pid: None,
                app_id: None,
                role: None,
                category: None,
                live: false,
                direction: AudioDirection::Playback,
                state: AudioState::Running,
            },
            Event::AudioRemoved { uid: 1000, node: 1 },
            Event::Agents { agents: Vec::new() },
            Event::Resync {},
            Event::Pressure {
                scope: PressureScope::System { resource: Resource::Cpu },
            },
            Event::DesktopInfo { entry: None },
            Event::RpmOwner {
                path: "/usr/bin/a".to_owned(),
                package: None,
            },
            Event::SourceStatus {
                source: Source::Psi,
                health: SourceHealth::Ok,
                detail: String::new(),
            },
        ];
        assert_eq!(events.len(), 21, "one of every variant");
        let mut kinds: Vec<&str> = events.iter().map(Event::kind).collect();
        assert!(kinds.iter().all(|kind| !kind.is_empty()));
        // The name is the word the JSON spelling carries in `kind`.
        for (event, kind) in events.iter().zip(&kinds) {
            let wire = serde_json::to_value(event).expect("serializes");
            assert_eq!(wire["kind"].as_str(), Some(*kind), "{kind}");
        }
        kinds.sort();
        kinds.dedup();
        assert_eq!(kinds.len(), events.len(), "the kinds are distinct");
    }

    #[test]
    fn task_id_orders_by_pid_then_start_time() {
        let a = TaskId { pid: 10, start_ticks: 5 };
        let b = TaskId { pid: 10, start_ticks: 9 };
        let c = TaskId { pid: 11, start_ticks: 0 };
        assert!(a < b && b < c);
        assert_ne!(a, b);
    }

    #[test]
    fn source_names_are_stable() {
        let names: Vec<&str> = [
            Source::Systemd, Source::Procconn, Source::Cgroup, Source::Psi, Source::Drm,
            Source::Desktop, Source::Rpm, Source::Pipewire, Source::Focus, Source::Acb,
        ]
        .iter()
        .map(Source::as_str)
        .collect();
        assert_eq!(
            names,
            ["systemd", "procconn", "cgroup", "psi", "drm", "desktop", "rpm", "pipewire", "focus", "acb"]
        );
    }
}
