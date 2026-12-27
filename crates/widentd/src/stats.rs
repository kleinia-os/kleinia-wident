// SPDX-License-Identifier: Apache-2.0
//! What the daemon costs and what it did.
//!
//! The figures answer two questions. What did it cost: its own CPU time,
//! the CPU time of the children it waited for, the context switches of the
//! thread that owns the core, the core timers that fired, the files it
//! read, how many readings of a cgroup it took with the files they cost,
//! the pid file descriptors it opened, the descriptor tables it walked for
//! DRM and the GPU counters it read, and the identity reads with the files
//! they cost, among them environments and command lines. What did it do:
//! how many events of each source and of each kind it handled, what the
//! process-events connector reported before any of that, how often the core
//! evaluated a subject and matched the rule set by layer, how many signals
//! it sent and what it refused or could not use.
//!
//! The first group is taken from the kernel's accounting of the process, so
//! it can be crossed against what a tracing tool sees from the outside.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use wident_core::Tallies;
use wident_model::{Event, SCHEMA_VERSION};
use wident_providers::{procfs::InspectReads, ReadMeter};

/// The counters, shared between every thread of the daemon.
#[derive(Debug)]
pub struct Stats {
    start_us: u64,
    main_thread: libc::pid_t,
    timers_fired: AtomicU64,
    events_total: AtomicU64,
    events_by_source: Mutex<BTreeMap<&'static str, u64>>,
    events_by_kind: Mutex<BTreeMap<&'static str, u64>>,
    connector_events_by_kind: Mutex<BTreeMap<&'static str, u64>>,
    signals_emitted: AtomicU64,
    commands: AtomicU64,
    procconn_gaps: AtomicU64,
    samples: AtomicU64,
    sample_file_reads: AtomicU64,
    pidfd_opens: AtomicU64,
    drm_scans: AtomicU64,
    drm_samples: AtomicU64,
    identity_reads: AtomicU64,
    identity_file_reads: AtomicU64,
    environ_reads: AtomicU64,
    cmdline_reads: AtomicU64,
}

impl Stats {
    /// Counters at zero, with the daemon's uptime running from `start_us`.
    pub fn start(start_us: u64) -> Self {
        // SAFETY: `gettid` only reads the caller's thread id.
        let main_thread = unsafe { libc::gettid() };
        Self {
            start_us,
            main_thread,
            timers_fired: AtomicU64::new(0),
            events_total: AtomicU64::new(0),
            events_by_source: Mutex::new(BTreeMap::new()),
            events_by_kind: Mutex::new(BTreeMap::new()),
            connector_events_by_kind: Mutex::new(BTreeMap::new()),
            signals_emitted: AtomicU64::new(0),
            commands: AtomicU64::new(0),
            procconn_gaps: AtomicU64::new(0),
            samples: AtomicU64::new(0),
            sample_file_reads: AtomicU64::new(0),
            pidfd_opens: AtomicU64::new(0),
            drm_scans: AtomicU64::new(0),
            drm_samples: AtomicU64::new(0),
            identity_reads: AtomicU64::new(0),
            identity_file_reads: AtomicU64::new(0),
            environ_reads: AtomicU64::new(0),
            cmdline_reads: AtomicU64::new(0),
        }
    }

    /// Counts one event handled by the core, by the source it came from and
    /// by its kind.
    pub fn count_event(&self, event: &Event) {
        self.events_total.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut sources) = self.events_by_source.lock() {
            *sources.entry(event.source().as_str()).or_insert(0) += 1;
        }
        self.count_in(&self.events_by_kind, event.kind());
    }

    /// Counts one event the process-events connector reported, by its kind.
    /// These are what the kernel announced — forks, execs and exits —
    /// before the daemon decided what to do about any of them; a task the
    /// daemon came to track is counted apart, by [`Stats::count_event`].
    pub fn count_connector(&self, kind: &'static str) {
        self.count_in(&self.connector_events_by_kind, kind);
    }

    fn count_in(&self, counts: &Mutex<BTreeMap<&'static str, u64>>, kind: &'static str) {
        if let Ok(mut counts) = counts.lock() {
            *counts.entry(kind).or_insert(0) += 1;
        }
    }

    /// Counts the core timers that fired.
    pub fn count_timers(&self, fired: usize) {
        self.timers_fired.fetch_add(fired as u64, Ordering::Relaxed);
    }

    /// Counts one signal sent.
    pub fn count_signal(&self) {
        self.signals_emitted.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one command handed to the sources.
    pub fn count_command(&self) {
        self.commands.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one loss of process events.
    pub fn count_gap(&self) {
        self.procconn_gaps.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one reading of a cgroup and the `file_reads` files it took.
    pub fn count_sample(&self, file_reads: u64) {
        self.samples.fetch_add(1, Ordering::Relaxed);
        self.sample_file_reads.fetch_add(file_reads, Ordering::Relaxed);
    }

    /// Counts one pid file descriptor opened for a tracked process.
    pub fn count_pidfd_open(&self) {
        self.pidfd_opens.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one walk of a process's descriptor table looking for DRM
    /// descriptors.
    pub fn count_drm_scan(&self) {
        self.drm_scans.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one reading of a process's DRM GPU engine counters.
    pub fn count_drm_sample(&self) {
        self.drm_samples.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one read of what a process is with what it read: an
    /// inspection of `/proc/<pid>`, or the start time alone that pins a
    /// process to its pid. A read that got no file is not counted: the
    /// process was gone before the first.
    pub fn count_identity(&self, reads: InspectReads) {
        if reads.files == 0 {
            return;
        }
        self.identity_reads.fetch_add(1, Ordering::Relaxed);
        self.identity_file_reads.fetch_add(reads.files, Ordering::Relaxed);
        if reads.environ {
            self.environ_reads.fetch_add(1, Ordering::Relaxed);
        }
        if reads.cmdline {
            self.cmdline_reads.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The figures as of `now_us`.
    pub fn snapshot(&self, now_us: u64, meter: &ReadMeter) -> Snapshot {
        let map = |values: &Mutex<BTreeMap<&'static str, u64>>| {
            values
                .lock()
                .map(|values| values.iter().map(|(name, count)| (name.to_string(), *count)).collect())
                .unwrap_or_default()
        };
        Snapshot {
            process_cpu_time_us: rusage_cpu_us(libc::RUSAGE_SELF),
            child_cpu_time_us: rusage_cpu_us(libc::RUSAGE_CHILDREN),
            voluntary_ctxt_switches: voluntary_ctxt_switches(self.main_thread),
            timers_fired: self.timers_fired.load(Ordering::Relaxed),
            file_reads: meter.reads(),
            file_read_bytes: meter.bytes(),
            events_total: self.events_total.load(Ordering::Relaxed),
            events_by_source: map(&self.events_by_source),
            events_by_kind: map(&self.events_by_kind),
            connector_events_by_kind: map(&self.connector_events_by_kind),
            signals_emitted: self.signals_emitted.load(Ordering::Relaxed),
            commands: self.commands.load(Ordering::Relaxed),
            procconn_gaps: self.procconn_gaps.load(Ordering::Relaxed),
            samples: self.samples.load(Ordering::Relaxed),
            sample_file_reads: self.sample_file_reads.load(Ordering::Relaxed),
            pidfd_opens: self.pidfd_opens.load(Ordering::Relaxed),
            drm_scans: self.drm_scans.load(Ordering::Relaxed),
            drm_samples: self.drm_samples.load(Ordering::Relaxed),
            identity_reads: self.identity_reads.load(Ordering::Relaxed),
            identity_file_reads: self.identity_file_reads.load(Ordering::Relaxed),
            environ_reads: self.environ_reads.load(Ordering::Relaxed),
            cmdline_reads: self.cmdline_reads.load(Ordering::Relaxed),
            uptime_us: now_us.saturating_sub(self.start_us),
            schema_version: SCHEMA_VERSION,
            ..Snapshot::default()
        }
    }
}

/// The figures at one moment.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Snapshot {
    /// CPU time the whole process used, user and system.
    pub process_cpu_time_us: u64,
    /// CPU time of the processes the daemon waited for, user and system
    /// together: the package lookups are its only children.
    pub child_cpu_time_us: u64,
    /// Voluntary context switches of the thread that owns the core: each one
    /// is a wait that ended, so this is how often the daemon had something
    /// to do.
    pub voluntary_ctxt_switches: u64,
    /// Core timers that fired.
    pub timers_fired: u64,
    /// Files read through the meter.
    pub file_reads: u64,
    /// Bytes read through the meter.
    pub file_read_bytes: u64,
    /// Events handled.
    pub events_total: u64,
    /// Events handled per source.
    pub events_by_source: BTreeMap<String, u64>,
    /// Events handled per kind.
    pub events_by_kind: BTreeMap<String, u64>,
    /// Events the process-events connector reported, per kind.
    pub connector_events_by_kind: BTreeMap<String, u64>,
    /// D-Bus signals sent.
    pub signals_emitted: u64,
    /// Commands handed to the sources.
    pub commands: u64,
    /// Times process events were lost.
    pub procconn_gaps: u64,
    /// Readings of a cgroup taken.
    pub samples: u64,
    /// Files read by those readings.
    pub sample_file_reads: u64,
    /// Pid file descriptors opened to keep tracked pids reserved.
    pub pidfd_opens: u64,
    /// Walks of a process's descriptor table that looked for DRM descriptors.
    pub drm_scans: u64,
    /// Readings of a process's GPU engine counters.
    pub drm_samples: u64,
    /// Reads of what a process is: inspections and fork pins together.
    pub identity_reads: u64,
    /// Files read through the meter by those identity reads.
    pub identity_file_reads: u64,
    /// `/proc/<pid>/environ` files read while a process was inspected.
    pub environ_reads: u64,
    /// `/proc/<pid>/cmdline` files read while a process was inspected.
    pub cmdline_reads: u64,
    /// Time since the daemon started.
    pub uptime_us: u64,
    /// The profile schema version.
    pub schema_version: u32,
    /// Re-evaluations the core did. Zero until the core's own tallies are
    /// folded in.
    pub evaluations: u64,
    /// Passes of the name layer of the rule set over a rebuilt view.
    pub name_match_runs: u64,
    /// Passes of the behaviour layers — the scenario definitions and the
    /// fallback rules, which run together — over a rebuilt view.
    pub behaviour_match_runs: u64,
}

impl Snapshot {
    /// Folds the core's own tallies in, which the caller read under the
    /// core's lock: how often it evaluated a subject and matched the rule
    /// set, by layer. The core only ever adds to them, so a snapshot taken
    /// later never shows a smaller number.
    pub fn fold_core_counts(&mut self, tallies: Tallies) {
        self.evaluations = tallies.evaluations;
        self.name_match_runs = tallies.name_match_runs;
        self.behaviour_match_runs = tallies.behaviour_match_runs;
    }
}

/// CPU time the kernel accounts to this process (`RUSAGE_SELF`) or to the
/// processes it waited for (`RUSAGE_CHILDREN`), user and system together.
fn rusage_cpu_us(which: libc::c_int) -> u64 {
    // SAFETY: `getrusage` only writes into the provided structure.
    let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
    // SAFETY: as above.
    if unsafe { libc::getrusage(which, &mut usage) } != 0 {
        return 0;
    }
    (usage.ru_utime.tv_sec + usage.ru_stime.tv_sec) as u64 * 1_000_000
        + (usage.ru_utime.tv_usec + usage.ru_stime.tv_usec) as u64
}

/// Voluntary context switches of one thread of this process.
fn voluntary_ctxt_switches(tid: libc::pid_t) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/self/task/{tid}/status")).unwrap_or_default();
    status
        .lines()
        .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use wident_model::{Manager, Resource};

    #[test]
    fn events_are_counted_in_total_and_per_source() {
        let stats = Stats::start(1_000);
        stats.count_event(&Event::ManagerUp { manager: Manager::System });
        stats.count_event(&Event::UnitRemoved { manager: Manager::System, unit: "a".to_owned() });
        stats.count_event(&Event::Pressure {
            scope: wident_model::PressureScope::System { resource: Resource::Cpu },
        });
        let snapshot = stats.snapshot(2_000, &ReadMeter::new());
        assert_eq!(snapshot.events_total, 3);
        assert_eq!(
            snapshot.events_by_source,
            [("psi".to_owned(), 1), ("systemd".to_owned(), 2)].into_iter().collect()
        );
        assert_eq!(
            snapshot.events_by_kind,
            [("manager_up".to_owned(), 1), ("pressure".to_owned(), 1), ("unit_removed".to_owned(), 1)]
                .into_iter()
                .collect()
        );
        assert_eq!(snapshot.uptime_us, 1_000);
    }

    #[test]
    fn the_cost_figures_come_from_the_kernel() {
        let stats = Stats::start(0);
        let meter = ReadMeter::new();
        meter.read_small(std::path::Path::new("/proc/self/status")).expect("read");
        let before = stats.snapshot(0, &meter);
        let until = std::time::Instant::now() + Duration::from_millis(20);
        while std::time::Instant::now() < until {
            std::hint::spin_loop();
        }
        meter.read_small(std::path::Path::new("/proc/self/status")).expect("read");
        let after = stats.snapshot(1, &meter);
        assert!(after.process_cpu_time_us > before.process_cpu_time_us, "busy waiting is CPU time");
        assert!(after.child_cpu_time_us >= before.child_cpu_time_us, "children only add");
        assert_eq!((after.file_reads, after.file_reads - before.file_reads), (2, 1));
        assert!(after.file_read_bytes > before.file_read_bytes);
        assert_eq!((after.timers_fired, after.signals_emitted, after.commands, after.procconn_gaps), (0, 0, 0, 0));
    }

    #[test]
    fn the_core_s_tallies_arrive_in_the_snapshot() {
        let stats = Stats::start(0);
        let mut snapshot = stats.snapshot(0, &ReadMeter::new());
        assert_eq!((snapshot.evaluations, snapshot.name_match_runs, snapshot.behaviour_match_runs), (0, 0, 0));
        snapshot.fold_core_counts(Tallies {
            evaluations: 7,
            name_match_runs: 7,
            behaviour_match_runs: 5,
        });
        assert_eq!((snapshot.evaluations, snapshot.name_match_runs, snapshot.behaviour_match_runs), (7, 7, 5));
    }

    #[test]
    fn counters_move_only_when_told_to() {
        let stats = Stats::start(0);
        stats.count_timers(3);
        stats.count_signal();
        stats.count_signal();
        stats.count_command();
        stats.count_gap();
        let snapshot = stats.snapshot(0, &ReadMeter::new());
        assert_eq!(
            (snapshot.timers_fired, snapshot.signals_emitted, snapshot.commands, snapshot.procconn_gaps),
            (3, 2, 1, 1)
        );
    }

    #[test]
    fn a_reading_counts_itself_and_its_files() {
        let stats = Stats::start(0);
        stats.count_sample(6);
        stats.count_sample(6);
        stats.count_sample(7);
        let snapshot = stats.snapshot(0, &ReadMeter::new());
        assert_eq!((snapshot.samples, snapshot.sample_file_reads), (3, 19));
    }

    #[test]
    fn process_and_gpu_work_is_counted_alongside_the_files_it_reads() {
        let stats = Stats::start(0);
        stats.count_pidfd_open();
        stats.count_pidfd_open();
        stats.count_drm_scan();
        stats.count_drm_sample();
        stats.count_drm_sample();
        stats.count_drm_sample();
        stats.count_identity(InspectReads {
            files: 5,
            environ: true,
            cmdline: true,
        });
        stats.count_identity(InspectReads {
            files: 1,
            ..InspectReads::default()
        });
        stats.count_identity(InspectReads {
            files: 3,
            environ: true,
            ..InspectReads::default()
        });
        // A read that got no file is no read: the process was gone.
        stats.count_identity(InspectReads::default());
        let snapshot = stats.snapshot(0, &ReadMeter::new());
        assert_eq!(snapshot.pidfd_opens, 2);
        assert_eq!(snapshot.drm_scans, 1);
        assert_eq!(snapshot.drm_samples, 3);
        assert_eq!(snapshot.identity_reads, 3);
        assert_eq!(snapshot.identity_file_reads, 9);
        assert_eq!(snapshot.environ_reads, 2);
        assert_eq!(snapshot.cmdline_reads, 1);
    }

    #[test]
    fn connector_events_are_counted_apart_from_the_events_handled() {
        let stats = Stats::start(0);
        stats.count_connector("fork");
        stats.count_connector("exec");
        stats.count_connector("exec");
        stats.count_connector("exit");
        stats.count_event(&Event::Resync {});
        let snapshot = stats.snapshot(0, &ReadMeter::new());
        assert_eq!(
            snapshot.connector_events_by_kind,
            [("exec".to_owned(), 2), ("exit".to_owned(), 1), ("fork".to_owned(), 1)]
                .into_iter()
                .collect()
        );
        assert_eq!(snapshot.events_total, 1, "what the connector reported is not an event handled");
        assert_eq!(
            snapshot.events_by_kind,
            [("resync".to_owned(), 1)].into_iter().collect(),
            "and is not counted by kind either"
        );
    }
}
