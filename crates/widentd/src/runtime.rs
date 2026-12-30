// SPDX-License-Identifier: Apache-2.0
//! The live daemon: the signal sources, the loop that owns the core, and
//! the wiring between them.
//!
//! # Threads
//!
//! * The main thread owns the core and the `epoll` instance. It handles
//!   events, fires the core's timers and publishes changes; it never blocks
//!   on anything but `epoll_wait`. With nothing to do there is no deadline
//!   and no readable descriptor, so the wait has no timeout and the thread
//!   sleeps until the system wakes it.
//! * The worker thread does the file reads the core asks for.
//! * D-Bus connections run on their own executor threads and hand what they
//!   observe to the queue.
//!
//! # Who keeps what
//!
//! The main thread is the only one to touch the poller, the pressure
//! triggers and the watch on the users' rules directories. Everything shared
//! with the other threads is in [`Shared`]: the queue, the core behind a
//! lock, the task table and the table of the units' cgroups.
//!
//! # Nothing is invented when something ends
//!
//! A unit that ends, a process that exits, a cgroup that disappears while it
//! is read: none of that is an error. The records are dropped and the core
//! is told. Everything else is a cause kept by the [`Reporter`], under a key
//! that outlives the occasion.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use wident_core::{Application, Applications, Engine, Output};
use wident_model::{Command, Event, Manager, PressureScope, RejectedPack, Resource, Source, SystemState, TaskId};
use wident_providers::{
    acb,
    cgroup::{self, CgroupRoot},
    appstream::AppStreamIndex,
    clock::{monotonic_us, Clock, MonotonicClock},
    desktop::DesktopIndex,
    drm::DrmFds,
    EventSink,
    pidfd::{PidfdError, PidfdWatch, WatchId},
    poll::{Event as PollEvent, Poller, READ},
    procconn::{Connector, ProcEvent},
    psi::{PsiError, TriggerSet, TriggerSpec},
    rpm::RpmLookup,
    ReadMeter,
};

use crate::{
    dbus,
    history::{self, WallClock},
    log::{self, Level},
    options::{Options, Serving},
    queue::{Control, Queue, Signal},
    record::Recorder,
    status::Reporter,
    stats::Stats,
    watch::RulesWatch,
    worker::{Job, Worker},
};


/// Key of the queue's descriptor. The keys of the descriptors owned by the
/// loop use the top bit, which a descriptor number of a pressure trigger
/// can never reach.
const KEY_QUEUE: u64 = 1 << 63;
/// Key of the process-events socket.
const KEY_CONNECTOR: u64 = (1 << 63) | 1;
/// Key of the pid file descriptors.
const KEY_PIDFDS: u64 = (1 << 63) | 2;
/// Key of the termination signals.
const KEY_SIGNALS: u64 = (1 << 63) | 3;
/// Key of the change notifications of the users' rules directories.
const KEY_RULES_FS: u64 = (1 << 63) | 4;

/// How often the published agents are read when agentfs is mounted; the
/// filesystem has no change notification.
const AGENTS_PERIOD_US: u64 = 5_000_000;
/// How long a package lookup may take before `rpm` is stopped.
const RPM_TIMEOUT: Duration = Duration::from_secs(10);
/// How many calls of the core's timer firing one turn of the loop makes at
/// the most. The core fires a bounded number of timers per call, so one turn
/// fires at most this many times that number; a burst that is larger leaves
/// the rest due. Before the next turn the loop polls its descriptors, so a
/// termination signal is taken in the middle of such a burst and never
/// later than after this many calls.
const TIMER_CALLS_PER_TURN: usize = 8;

/// Why the daemon cannot run.
#[derive(Debug)]
pub struct RuntimeError {
    what: String,
    cause: Option<Box<dyn Error + Send + Sync + 'static>>,
}

impl RuntimeError {
    /// A failure with its cause.
    pub fn new(what: impl Into<String>, cause: impl Error + Send + Sync + 'static) -> Self {
        Self {
            what: what.into(),
            cause: Some(Box::new(cause)),
        }
    }

    /// A failure without a cause.
    pub fn plain(what: impl Into<String>) -> Self {
        Self {
            what: what.into(),
            cause: None,
        }
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.what)?;
        if let Some(cause) = &self.cause {
            write!(f, ": {cause}")?;
        }
        Ok(())
    }
}

impl Error for RuntimeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.cause.as_ref().map(|cause| &**cause as &(dyn Error + 'static))
    }
}

/// What a process is, as far as the rules can see it.
#[derive(Debug, Clone)]
pub struct TaskIdentity {
    /// Process name.
    pub comm: String,
    /// Executable, when it can be read.
    pub exe: Option<String>,
    /// Cgroup path.
    pub cgroup: String,
    /// The few environment variables the rules may test.
    pub env: BTreeMap<String, String>,
    /// Command line; kept for matching only.
    pub cmdline: Option<String>,
}

impl TaskIdentity {
    /// The event that reports a task with this identity.
    pub fn into_seen(self, task: TaskId) -> Event {
        Event::TaskSeen {
            task,
            comm: self.comm,
            exe: self.exe,
            cgroup: self.cgroup,
            env: self.env,
            cmdline: self.cmdline,
        }
    }
}

/// What the daemon keeps about one tracked process.
#[derive(Debug, Clone)]
pub struct TaskRecord {
    /// Identity of the process.
    pub task: TaskId,
    /// The pid file descriptor that reports its exit.
    pub watch: WatchId,
    /// What the process is.
    pub identity: TaskIdentity,
    /// The DRM descriptors it holds, once they were looked for.
    pub drm: Option<DrmFds>,
    /// The subject it belongs to, when its cgroup is under one.
    pub subject: Option<String>,
}

/// The processes the daemon tracks, by pid and by pid file descriptor.
#[derive(Default)]
struct Tasks {
    by_pid: BTreeMap<u32, TaskRecord>,
    by_watch: BTreeMap<WatchId, u32>,
}

/// What the last loading of the rule packs refused.
#[derive(Default)]
pub struct RuleReports {
    /// The packs that were refused, in load order.
    pub rejected: Vec<RejectedPack>,
}

/// The core with what is asked of it and what it cost. It is shared between
/// the loop that drives the core and the D-Bus layer that reads from it.
pub struct Core {
    /// The clock the figures are stamped with.
    pub clock: Arc<dyn Clock>,
    /// Counts the files the daemon reads.
    pub meter: Arc<ReadMeter>,
    /// What the daemon did.
    pub stats: Arc<Stats>,
    /// The core.
    pub engine: Arc<Mutex<Engine>>,
    /// What the last loading of the rule packs refused.
    pub rules: Mutex<RuleReports>,
    /// What every published value was during the last hour.
    pub history: history::Log,
}

impl Core {
    /// The system-wide state as the daemon reports it: what the core says,
    /// completed with the rule packs that were refused. The core does not
    /// know those: it is only ever given the packs that were accepted.
    pub fn system_state(&self, now_us: u64) -> SystemState {
        let mut state = lock(&self.engine).system_state(now_us);
        state.rules.rejected = lock(&self.rules).rejected.clone();
        state
    }
}

/// A lock's content. The core's thread aborts the process on a panic, so a
/// poisoned lock can only come from a test, where the content is complete.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Everything the threads of the live daemon share.
pub struct Shared {
    /// The core with its figures.
    pub core: Arc<Core>,
    /// Where every source hands over what it observed.
    pub queue: Arc<Queue>,
    /// The clock every source stamps its events with.
    pub clock: Arc<dyn Clock>,
    /// Counts the files the daemon reads.
    pub meter: Arc<ReadMeter>,
    /// One pid file descriptor per tracked process.
    pub pidfds: Arc<Mutex<PidfdWatch>>,
    /// Where the cgroup v2 filesystem is mounted.
    pub cgroup_root: CgroupRoot,
    /// The desktop entries, when they could be indexed. The worker swaps
    /// them when the rule packs are read again.
    pub desktop: Arc<Mutex<Option<Arc<DesktopIndex>>>>,
    /// The directories the AppStream catalogs are read from. They are read
    /// by the worker, in the job that reads the rule packs, on every reload.
    pub appstream_dirs: Vec<PathBuf>,
    /// Which package owns a file.
    pub rpm: RpmLookup,
    /// Where agentfs is mounted, when it is.
    pub agentfs: Option<PathBuf>,
    /// The directories the rule packs are read from.
    pub rules_dirs: Vec<PathBuf>,
    /// Whether [`Shared::rules_dirs`] are the default directories, which
    /// need not exist.
    pub rules_dirs_are_default: bool,
    /// Why a signal source delivers less than it should, and the way such
    /// a cause is reported.
    pub status: Reporter,
    tasks: Mutex<Tasks>,
    subjects: Mutex<BTreeMap<(Manager, String), String>>,
    procconn: AtomicBool,
}

impl Shared {
    /// The shared state of a daemon that reads rule packs from `rules_dirs`
    /// and has observed nothing yet.
    pub fn new(
        core: Arc<Core>,
        queue: Arc<Queue>,
        pidfds: PidfdWatch,
        cgroup_root: CgroupRoot,
        rules_dirs: Vec<PathBuf>,
        rules_dirs_are_default: bool,
        agentfs: Option<PathBuf>,
        desktop: Option<Arc<DesktopIndex>>,
        appstream_dirs: Vec<PathBuf>,
    ) -> Self {
        Self {
            clock: core.clock.clone(),
            meter: core.meter.clone(),
            desktop: Arc::new(Mutex::new(desktop)),
            appstream_dirs,
            status: Reporter::new(queue.clone(), core.clock.clone()),
            core,
            queue,
            pidfds: Arc::new(Mutex::new(pidfds)),
            cgroup_root,
            rpm: RpmLookup::new(PathBuf::from("/usr/bin/rpm"), RPM_TIMEOUT),
            agentfs,
            rules_dirs,
            rules_dirs_are_default,
            tasks: Mutex::new(Tasks::default()),
            subjects: Mutex::new(BTreeMap::new()),
            procconn: AtomicBool::new(false),
        }
    }

    /// Starts tracking a process and reports it seen, as one step. A process
    /// tracked under the same pid before is replaced; that is the same
    /// process after an exec, never another one, because the pid file
    /// descriptor keeps the pid reserved.
    ///
    /// The sighting is queued while the table is still locked, so that no
    /// end of the process can be taken out of the table in between. Ends are
    /// queued after they are taken out (see [`Main::process_ended`]), and
    /// through the queue the two reach the core in the order of the table.
    ///
    /// The descriptor is registered last, with the process in the table: an
    /// end that it reports always finds the process known, and what
    /// [`PidfdWatch::drain`] hands out is never dropped for want of a table
    /// entry. A watch that was taken out in between is one of a process
    /// that ended while it was being read — forgetting the process is the
    /// only thing that takes a watch out — so the record is undone and the
    /// end is queued after the sighting: the core gets the task and loses
    /// it again.
    pub fn remember(&self, at_us: u64, pid: u32, watch: WatchId, task: TaskId, identity: TaskIdentity) {
        let subject = self.subject_of(&identity.cgroup);
        let mut tasks = lock(&self.tasks);
        let drm = tasks.by_pid.get(&pid).and_then(|old| old.drm.clone());
        if let Some(old) = tasks.by_pid.insert(
            pid,
            TaskRecord {
                task,
                watch,
                identity: identity.clone(),
                drm,
                subject,
            },
        ) {
            tasks.by_watch.remove(&old.watch);
        }
        tasks.by_watch.insert(watch, pid);
        self.queue.emit(at_us, identity.into_seen(task));
        match lock(&self.pidfds).arm(watch) {
            Ok(()) => {}
            Err(PidfdError::NotArmed { .. }) => {
                tasks.by_pid.remove(&pid);
                tasks.by_watch.remove(&watch);
                self.queue.emit(self.clock.now_us(), Event::TaskGone { task });
            }
            Err(error) => log::log_error(Level::Error, "the end of a process cannot be watched", &error),
        }
    }

    /// Stops tracking a process and releases its pid file descriptor.
    pub fn forget(&self, pid: u32) -> Option<TaskRecord> {
        let record = {
            let mut tasks = lock(&self.tasks);
            let record = tasks.by_pid.remove(&pid)?;
            tasks.by_watch.remove(&record.watch);
            record
        };
        let _ = lock(&self.pidfds).unwatch(record.watch);
        Some(record)
    }

    /// Stops tracking every process of a subject and returns how many there
    /// were.
    pub fn forget_subject_tasks(&self, subject: &str) -> usize {
        let pids: Vec<u32> = lock(&self.tasks)
            .by_pid
            .iter()
            .filter(|(_, record)| record.subject.as_deref() == Some(subject))
            .map(|(pid, _)| *pid)
            .collect();
        pids.iter().filter_map(|pid| self.forget(*pid)).count()
    }

    /// What a tracked process is, for the child it forks: the child is a
    /// copy of it until it executes its own program.
    pub fn identity_of(&self, pid: u32) -> Option<TaskIdentity> {
        lock(&self.tasks).by_pid.get(&pid).map(|record| record.identity.clone())
    }

    /// The directories to read the rule packs from now; see
    /// [`crate::options::Options::rule_dirs`]. A default directory is
    /// looked for again every time, so that a pack installed later is found.
    pub fn rule_dirs(&self) -> Vec<PathBuf> {
        crate::options::existing_rule_dirs(&self.rules_dirs, self.rules_dirs_are_default)
    }

    /// The pid a pid file descriptor was opened for.
    pub fn by_watch(&self, watch: WatchId) -> Option<u32> {
        lock(&self.tasks).by_watch.get(&watch).copied()
    }

    /// Notes the cgroup a unit owns.
    pub fn note_subject(&self, manager: Manager, unit: &str, cgroup: &str) {
        lock(&self.subjects).insert((manager, unit.to_owned()), cgroup.to_owned());
    }

    /// Forgets a unit; `true` if it was known.
    pub fn forget_subject(&self, manager: Manager, unit: &str) -> bool {
        lock(&self.subjects).remove(&(manager, unit.to_owned())).is_some()
    }

    /// The directory of a unit's cgroup, when the unit is known.
    pub fn subject_dir(&self, manager: Manager, unit: &str) -> Option<PathBuf> {
        let cgroup = lock(&self.subjects).get(&(manager, unit.to_owned())).cloned()?;
        self.cgroup_root.dir_of(&cgroup).ok()
    }

    /// The subject a cgroup belongs to: the unit that owns it, or the
    /// nearest unit above it when systemd placed the processes in a nested
    /// cgroup.
    pub fn subject_of(&self, cgroup: &str) -> Option<String> {
        let subjects = lock(&self.subjects);
        let exact = subjects.iter().find(|(_, owned)| owned.as_str() == cgroup).map(|((manager, unit), _)| (*manager, unit));
        let (manager, unit) = exact.or_else(|| {
            subjects
                .iter()
                .filter(|(_, owned)| below(cgroup, owned))
                .max_by_key(|(_, owned)| owned.matches('/').count())
                .map(|((manager, unit), _)| (*manager, unit))
        })?;
        Some(manager.subject_id(unit))
    }

    /// Whether the process-events connector delivers events.
    pub fn procconn_available(&self) -> bool {
        self.procconn.load(Ordering::Relaxed)
    }

    /// Notes whether the process-events connector delivers events.
    pub fn set_procconn(&self, available: bool) {
        self.procconn.store(available, Ordering::Relaxed);
    }

    /// The tasks of a subject that are known to hold DRM descriptors.
    pub fn gpu_tasks(&self, subject: &str) -> Vec<TaskId> {
        lock(&self.tasks)
            .by_pid
            .values()
            .filter(|record| record.drm.is_some() && record.subject.as_deref() == Some(subject))
            .map(|record| record.task)
            .collect()
    }

    /// The pid and the DRM descriptors of the given tasks, for those that
    /// have any.
    pub fn drm_of(&self, tasks: &[TaskId]) -> Vec<(TaskId, u32, DrmFds)> {
        let by_pid = lock(&self.tasks);
        tasks
            .iter()
            .filter_map(|task| {
                let record = by_pid.by_pid.get(&task.pid)?;
                (record.task == *task).then(|| record.drm.clone().map(|drm| (*task, task.pid, drm)))
            })
            .flatten()
            .collect()
    }

    /// Notes the DRM descriptors a task holds.
    pub fn remember_drm(&self, task: &TaskId, fds: &DrmFds) {
        if let Some(record) = lock(&self.tasks).by_pid.get_mut(&task.pid) {
            if record.task == *task {
                record.drm = Some(fds.clone());
            }
        }
    }

    /// Forgets the DRM descriptors of a task; `true` if there were any.
    pub fn forget_drm(&self, task: &TaskId) -> bool {
        lock(&self.tasks)
            .by_pid
            .get_mut(&task.pid)
            .filter(|record| record.task == *task)
            .map_or(false, |record| record.drm.take().is_some())
    }
}

/// Whether `cgroup` lies under `root` on a directory boundary.
fn below(cgroup: &str, root: &str) -> bool {
    let root = root.trim_end_matches('/');
    cgroup.starts_with(root) && cgroup[root.len()..].starts_with('/')
}

/// The termination signals, as a descriptor.
pub(crate) struct Shutdown {
    fd: OwnedFd,
}

impl Shutdown {
    /// Blocks `SIGTERM` and `SIGINT` and takes them from a descriptor from
    /// now on. Must run before any other thread is started: the threads
    /// inherit the blocked mask, so a termination signal reaches nobody but
    /// this descriptor.
    pub(crate) fn arm() -> io::Result<Self> {
        // SAFETY: a signal set is a plain structure that the calls below
        // fill in.
        let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
        // SAFETY: the calls only read and write `set` and the thread's own
        // signal mask.
        unsafe {
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTERM);
            libc::sigaddset(&mut set, libc::SIGINT);
            if libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        // SAFETY: `set` is a valid signal set and the descriptor is new.
        let fd = unsafe { libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor that was just created is owned by this
        // process alone.
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    pub(crate) fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// Takes the signals that arrived.
    pub(crate) fn take(&self) -> Vec<i32> {
        let mut taken = Vec::new();
        // SAFETY: `signalfd_siginfo` is a plain structure that `read` fills
        // in completely.
        let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: the descriptor is open and `info` is writable for the
            // size the call expects.
            let count = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    (&mut info as *mut libc::signalfd_siginfo).cast(),
                    std::mem::size_of::<libc::signalfd_siginfo>(),
                )
            };
            if count as usize != std::mem::size_of::<libc::signalfd_siginfo>() {
                break;
            }
            taken.push(info.ssi_signo as i32);
        }
        taken
    }
}

/// The loop that owns the core.
struct Main {
    shared: Arc<Shared>,
    shutdown: Shutdown,
    poller: Poller,
    triggers: TriggerSet,
    connector: Option<Connector>,
    worker: Worker,
    watch: RulesWatch,
    outbox: Option<async_channel::Sender<Signal>>,
    recorder: Option<Recorder>,
    next_agents_us: Option<u64>,
    stopping: bool,
}

impl Main {
    /// Runs until a termination signal arrives.
    fn spin(&mut self) -> Result<(), RuntimeError> {
        let mut events = Vec::new();
        loop {
            self.fire_due_timers()?;
            let now = self.shared.clock.now_us();
            if self.watch.take_reload(now) {
                // The packs, the desktop entries and the AppStream catalogs
                // are read on the worker thread; what it read and what is
                // refused reaches the loop as a control message.
                self.worker.submit(Job::Reload { reply: None });
            }
            if self.agents_due(now) {
                self.worker.submit(Job::ReadAgents);
            }
            self.poller
                .wait(self.next_wakeup(now), &mut events)
                .map_err(|error| RuntimeError::new("waiting for the system failed", error))?;
            for event in &events {
                self.on_pollable(event)?;
            }
            if self.stopping {
                return Ok(());
            }
            let batch = self.shared.queue.drain();
            for control in batch.controls {
                self.on_control(control)?;
            }
            for (at_us, event) in batch.events {
                self.on_event(at_us, event)?;
            }
        }
    }

    /// Fires the core timers that are due, in at most
    /// [`TIMER_CALLS_PER_TURN`] calls of the core. A burst that is larger
    /// leaves the rest due; the loop's next wait ends at once for them, and
    /// only after its descriptors were polled — a termination signal among
    /// them — does the next turn fire on.
    fn fire_due_timers(&mut self) -> Result<(), RuntimeError> {
        self.fire_due_timers_up_to(TIMER_CALLS_PER_TURN)
    }

    /// [`Main::fire_due_timers`] with the number of calls of the core given.
    fn fire_due_timers_up_to(&mut self, calls: usize) -> Result<(), RuntimeError> {
        for _ in 0..calls {
            let now = self.shared.clock.now_us();
            let due = lock(&self.shared.core.engine).next_deadline_us().is_some_and(|deadline| deadline <= now);
            if !due {
                return Ok(());
            }
            let (fired, outputs) = lock(&self.shared.core.engine).due_timers(now);
            if fired == 0 {
                // The core fires at most a bounded number of timers per
                // call and leaves the rest due for a later call, so a past
                // deadline that survives a call that fired something is
                // normal. One that survives a call that fired nothing is a
                // broken core; waiting again would spin the thread for good.
                return Err(RuntimeError::plain(
                    "the core reports a timer due in the past without firing it",
                ));
            }
            self.shared.core.stats.count_timers(fired);
            self.on_outputs(outputs, now)?;
        }
        Ok(())
    }

    /// Whether it is time to read the published agents again.
    fn agents_due(&mut self, now: u64) -> bool {
        match self.next_agents_us {
            Some(next) if next <= now => {
                self.next_agents_us = Some(now + AGENTS_PERIOD_US);
                true
            }
            _ => false,
        }
    }

    /// How long to wait: until the next core timer, the next reading of the
    /// agents or the reload a change of the rules directories asked for,
    /// rounded up to a whole millisecond. `None` when nothing is pending,
    /// which is the state of an idle system.
    fn next_wakeup(&self, now: u64) -> Option<Duration> {
        let timers = lock(&self.shared.core.engine).next_deadline_us();
        timers
            .into_iter()
            .chain(self.next_agents_us)
            .chain(self.watch.due_us())
            .map(|deadline| deadline.saturating_sub(now))
            .min()
            .map(|micros| Duration::from_micros(micros.div_ceil(1_000) * 1_000))
    }

    fn on_pollable(&mut self, event: &PollEvent) -> Result<(), RuntimeError> {
        let now = self.shared.clock.now_us();
        if event.key == KEY_SIGNALS {
            self.shutdown.take();
            log::log(Level::Info, "termination signal received");
            self.stopping = true;
        } else if event.key == KEY_CONNECTOR {
            self.on_connector(now)?;
        } else if event.key == KEY_PIDFDS {
            self.on_pidfds();
        } else if event.key == KEY_RULES_FS {
            self.watch
                .drain(now)
                .map_err(|error| RuntimeError::new("the rules directories of the users cannot be watched", error))?;
        } else if event.key != KEY_QUEUE {
            if let Some(scope) = self.triggers.scope_of(event.key).cloned() {
                if event.priority {
                    self.on_event(now, Event::Pressure { scope: scope.clone() })?;
                }
                // An error or a hang-up means the cgroup is gone; the
                // core asks for the trigger again if the unit returns.
                if event.failed || event.hung_up {
                    self.triggers.disarm(&self.poller, &scope);
                }
            }
        }
        Ok(())
    }

    fn on_connector(&mut self, now: u64) -> Result<(), RuntimeError> {
        // The result is taken out first: handling it needs `self` again.
        let taken = self.connector.as_mut().map(Connector::drain);
        let events = match taken {
            Some(Ok(events)) => events,
            Some(Err(error)) => {
                // An error leaves the connector without a usable view, so
                // it is dropped — which tells the kernel — and subscribed
                // again. Whatever was not read is lost, and said to be.
                log::log_error(Level::Error, "the process events cannot be read; they are subscribed again", &error);
                self.events_lost(now);
                self.connector = None;
                self.connector = subscribe(&self.shared, &self.poller)?;
                return Ok(());
            }
            None => return Ok(()),
        };
        for event in events {
            self.shared.core.stats.count_connector(event.kind());
            match event {
                // An exec ends with the new identity in place only once
                // the event is out; reading before it can catch the new
                // program with the old one's arguments. So every exec is
                // read again, whatever was read before.
                ProcEvent::Exec { pid, .. } => {
                    self.worker.submit(Job::Command(Command::InspectPids { pids: vec![pid] }));
                }
                ProcEvent::Fork { parent, child, child_is_thread: false, .. } => {
                    self.worker.submit(Job::Forked { parent, child });
                }
                ProcEvent::Fork { .. } | ProcEvent::Acknowledged { .. } => {}
                ProcEvent::Exit { pid, tid, at_us: _ } => {
                    if pid == tid {
                        self.process_ended(pid);
                    }
                }
                ProcEvent::Resync {} => self.events_lost(now),
            }
        }
        Ok(())
    }

    /// The connector lost events: the task lists are read again so that the
    /// core's table agrees with the system. Losing events is what a full
    /// socket means, not a source that stopped working; it is counted.
    fn events_lost(&mut self, now: u64) {
        self.shared.core.stats.count_gap();
        log::log(Level::Warning, "process events were lost; the task lists are read again");
        if let Err(error) = self.on_event(now, Event::Resync {}) {
            log::log_error(Level::Error, "the core cannot take the resynchronisation", &error);
        }
    }

    /// Deals with the watched processes that ended. A watch is registered
    /// only once its process is in the table ([`Shared::remember`]), so a
    /// watch handed out names a process to end — unless the worker took the
    /// moment between the handing out and the lookup to enter the process
    /// again: then it found the watch taken out, undid its entry and queued
    /// the end itself, and there is nothing left to do here.
    fn on_pidfds(&mut self) {
        let ended = lock(&self.shared.pidfds).drain();
        match ended {
            Ok(watches) => {
                for watch in watches {
                    match self.shared.by_watch(watch) {
                        Some(pid) => self.process_ended(pid),
                        None => log::log(Level::Debug, format_args!("the end of a process was reported while it was being entered again (watch {watch:?})")),
                    }
                }
            }
            Err(error) => {
                self.shared.status.degrade(Source::Procconn, "pidfd", format!("exits cannot be read: {error}"));
            }
        }
    }

    /// A process ended. The core is told through the queue, as it is told
    /// that a process was seen ([`Shared::remember`]). Handed over
    /// directly, an end that came within the turn of the loop after the
    /// sighting was queued was handled first, found no such task in the
    /// core, and the task stayed in the core for good — under a storm of
    /// short-lived processes with every one of them. Through the queue the
    /// two keep the order of the table. A process that ends before it is
    /// in the table is not reported here; its descriptor reports it once
    /// the worker has written the table.
    fn process_ended(&mut self, pid: u32) {
        if let Some(record) = self.shared.forget(pid) {
            self.shared.queue.emit(self.shared.clock.now_us(), Event::TaskGone { task: record.task });
        }
    }

    /// Hands one event to the core and deals with what it produces.
    fn on_event(&mut self, at_us: u64, event: Event) -> Result<(), RuntimeError> {
        if let Event::UnitAppeared { manager, unit, cgroup, .. } = &event {
            self.shared.note_subject(*manager, unit, cgroup);
        }
        if let Some(recorder) = &self.recorder {
            recorder.write(at_us, &event);
        }
        self.shared.core.stats.count_event(&event);
        let outputs = lock(&self.shared.core.engine).handle(at_us, event);
        self.on_outputs(outputs, at_us)
    }

    fn on_outputs(&mut self, outputs: Vec<Output>, at_us: u64) -> Result<(), RuntimeError> {
        for output in &outputs {
            match output {
                Output::Command(command @ (Command::WatchPressure { .. } | Command::UnwatchPressure { .. })) => {
                    self.pressure(command.clone());
                }
                Output::Command(command) => {
                    self.shared.core.stats.count_command();
                    self.worker.submit(Job::Command(command.clone()));
                }
                Output::SubjectRemoved { unit } => self.subject_ended(unit),
                Output::ProfileChanged { .. } | Output::SystemChanged => {}
            }
        }
        // The subject that ended is forgotten before its removal is
        // announced, so that a client asking about it right after the signal
        // is told it is unknown.
        announce(&self.shared.core, self.outbox.as_ref(), &outputs, at_us);
        Ok(())
    }

    fn subject_ended(&mut self, unit: &str) {
        if let Some((manager, name)) = Manager::split_subject_id(unit) {
            self.shared.forget_subject(manager, &name);
            self.shared.forget_subject_tasks(unit);
            self.triggers.disarm_subject(&self.poller, &manager, &name);
        }
    }

    /// Deals with what the core asks of the pressure triggers.
    fn pressure(&mut self, command: Command) {
        let (scope, wanted) = match command {
            Command::WatchPressure { scope } => (scope, true),
            Command::UnwatchPressure { scope } => (scope, false),
            other => {
                debug_assert!(false, "{other:?} is not a command about pressure triggers");
                return;
            }
        };
        if !wanted {
            self.triggers.disarm(&self.poller, &scope);
            return;
        }
        let spec = match self.trigger_spec() {
            Ok(spec) => spec,
            // The packs in force were checked for this when they were put
            // in force. It cannot happen, and is not hidden if it does.
            Err(error) => {
                self.shared.status.degrade(Source::Psi, "spec", error.to_string());
                return;
            }
        };
        self.watch_pressure(scope, &spec);
    }

    /// The trigger the packs in force ask for.
    fn trigger_spec(&self) -> Result<TriggerSpec, RuntimeError> {
        let (window_ms, threshold_us) = {
            let engine = lock(&self.shared.core.engine);
            let timing = engine.rules().timing();
            (timing.psi_window_ms, timing.psi_threshold_us)
        };
        TriggerSpec::new(window_ms, threshold_us)
            .map_err(|error| RuntimeError::new("the rule packs ask for a trigger that cannot be registered", error))
    }

    /// Registers the trigger of `scope` on its pressure file, or says why
    /// there is none. A subject whose cgroup is gone is not reported: the
    /// core asks again if the unit returns.
    fn watch_pressure(&mut self, scope: PressureScope, spec: &TriggerSpec) {
        let Some(path) = self.pressure_file(&scope) else {
            return;
        };
        // A system-wide trigger that cannot exist is a property of the
        // system, named by its resource; a subject's trigger that fails is
        // a failure, and one cause whatever the subject.
        let (key, subject) = match &scope {
            PressureScope::System { resource } => (resource_name(*resource), false),
            PressureScope::Subject { .. } => ("arm", true),
        };
        match self.triggers.arm(&self.poller, scope, &path, spec) {
            Ok(()) => self.shared.status.resolve(Source::Psi, key),
            Err(PsiError::Gone(_)) if subject => {}
            Err(PsiError::Gone(_) | PsiError::Disabled(_)) => self.shared.status.missing(
                Source::Psi,
                key,
                format!("the kernel has no pressure information for {key} ({})", path.display()),
            ),
            Err(error) => self.shared.status.failed(Source::Psi, "arm", &error, "a cgroup pressure trigger cannot be registered"),
        }
    }

    /// Registers the system-wide triggers, and every trigger a subject has
    /// again, with what the packs in force ask for: those may have changed
    /// in a reload. A subject whose trigger cannot be registered now is
    /// left without one until the core asks again.
    fn arm_triggers(&mut self) -> Result<(), RuntimeError> {
        let spec = self.trigger_spec()?;
        let subjects: Vec<PressureScope> = self
            .triggers
            .scopes()
            .filter(|scope| matches!(scope, PressureScope::Subject { .. }))
            .cloned()
            .collect();
        // A scope that has a trigger keeps it, whatever its specification,
        // so each is taken out before it is put back.
        for scope in &subjects {
            self.triggers.disarm(&self.poller, scope);
        }
        for resource in [Resource::Cpu, Resource::Memory, Resource::Io] {
            let scope = PressureScope::System { resource };
            self.triggers.disarm(&self.poller, &scope);
            self.watch_pressure(scope, &spec);
        }
        for scope in subjects {
            self.watch_pressure(scope, &spec);
        }
        Ok(())
    }

    /// The pressure file a scope is registered on, when it exists. The
    /// system's are under `/proc/pressure`; a cgroup's are in its own
    /// directory.
    fn pressure_file(&self, scope: &PressureScope) -> Option<PathBuf> {
        match scope {
            PressureScope::System { resource } => Some(Path::new("/proc/pressure").join(resource_name(*resource))),
            PressureScope::Subject { manager, unit, resource } => {
                Some(self.shared.subject_dir(*manager, unit)?.join(format!("{}.pressure", resource_name(*resource))))
            }
        }
    }

    fn on_control(&mut self, control: Control) -> Result<(), RuntimeError> {
        let Control::ReplaceRules { rules, rejected, desktop, appstream, reply } = control else {
            // The users' sessions changed: what their rules directories hold
            // is read again, and the ones that are followed move with them.
            // Nothing is read here when the same users are followed still.
            let now = self.shared.clock.now_us();
            let users = crate::rules::session_users();
            if users != self.watch.users() {
                log::log(Level::Info, format_args!("the sessions of the users changed; their rule packs are read again"));
            }
            self.watch.set_users(users, now);
            return Ok(());
        };
        // The desktop entries are independent of the packs: whatever
        // became of them is looked up from now on, except when they could
        // not be read, in which case the ones in force stay.
        // The AppStream index was built by the worker with the packs, in the
        // same job, so nothing is read here and the index that goes with
        // this rule set is the one of the same reload.
        report_appstream(&appstream);
        lock(&self.shared.core.engine).set_applications(applications_of(appstream));
        match desktop {
            Ok(index) => {
                *lock(&self.shared.desktop) = Some(index);
                self.shared.status.resolve(Source::Desktop, "index");
            }
            Err(detail) => {
                self.shared.status.degrade(Source::Desktop, "index", format!("desktop entries cannot be indexed: {detail}"));
            }
        }
        let outcome = if rejected.is_empty() {
            let now = self.shared.clock.now_us();
            let outputs = lock(&self.shared.core.engine).replace_rules(now, rules);
            lock(&self.shared.core.rules).rejected.clear();
            self.arm_triggers()?;
            match self.on_outputs(outputs, now) {
                Ok(()) => Ok(()),
                Err(error) => Err(error.to_string()),
            }
        } else {
            let refused: Vec<String> = rejected
                .iter()
                .map(|pack| format!("{} ({}): {}", pack.pack, pack.path, pack.reason))
                .collect();
            log::log(
                Level::Warning,
                format_args!("the rule packs in force are kept; refused: {}", refused.join("; ")),
            );
            lock(&self.shared.core.rules).rejected = rejected;
            Err(format!("the rule packs in force are kept; refused: {}", refused.join("; ")))
        };
        // A reply that cannot be delivered means the requester is gone;
        // there is nobody left to tell.
        if let Some(reply) = reply {
            let _ = reply.try_send(outcome);
        }
        Ok(())
    }
}

/// Announces the changes among what the core produced: a profile that
/// changed, a subject that ended, the system-wide state. Commands are not
/// dealt with here; what the changes are is read from the core at the
/// moment they are announced.
///
/// The history is written here, for the same reason the signals are sent
/// here: what a client was told is exactly what the history holds.
pub fn announce(core: &Core, outbox: Option<&async_channel::Sender<Signal>>, outputs: &[Output], at_us: u64) {
    for output in outputs {
        let signal = match output {
            Output::ProfileChanged { unit } => {
                let Some(profile) = lock(&core.engine).profile(unit) else {
                    continue;
                };
                core.history.profile(unit, &profile);
                match serde_json::to_string(&profile) {
                    Ok(json) => Signal::new("ProfileChanged", unit.clone(), json, at_us),
                    Err(error) => {
                        log::log_error(Level::Error, &format!("the profile of {unit} cannot be encoded"), &error);
                        continue;
                    }
                }
            }
            Output::SubjectRemoved { unit } => {
                core.history.removed(unit);
                Signal::new("SubjectRemoved", unit.clone(), String::new(), at_us)
            }
            Output::SystemChanged => {
                let state = core.system_state(at_us);
                core.history.system(&state);
                match serde_json::to_string(&state) {
                    Ok(json) => Signal::new("SystemChanged", String::new(), json, at_us),
                    Err(error) => {
                        log::log_error(Level::Error, "the system state cannot be encoded", &error);
                        continue;
                    }
                }
            }
            Output::Command(_) => continue,
        };
        let Some(outbox) = outbox else {
            continue;
        };
        // The outbox has no bound: a D-Bus thread drains it, and the daemon
        // puts one item in per change. A closed outbox means the bus is
        // gone, which shutting down explains.
        if outbox.try_send(signal).is_ok() {
            core.stats.count_signal();
        }
    }
}

/// The name of a resource as the kernel spells it in its pressure files.
fn resource_name(resource: Resource) -> &'static str {
    match resource {
        Resource::Cpu => "cpu",
        Resource::Memory => "memory",
        Resource::Io => "io",
    }
}

/// Builds the core with what it is asked and what it cost, and reads the
/// rule packs. A pack that is refused is logged and kept in the reports:
/// the daemon runs with the packs that were accepted. A merged set that
/// fails the completeness invariant ends the daemon instead: the engine
/// derives every timer and every quantised level from those numbers, and
/// a set without them must never enter service.
fn core(rules_dirs: &[PathBuf], started: u64) -> Result<Arc<Core>, RuntimeError> {
    let (rules, refused) = crate::rules::load(rules_dirs);
    for pack in &refused {
        log::log(
            Level::Warning,
            format_args!("rule pack {} ({}) is refused: {}", pack.pack, pack.path, pack.reason),
        );
    }
    if rules.builtin_only() {
        log::log(Level::Info, "no rule pack was found on disk; the built-in core pack is in effect");
    }
    let completeness = rules.completeness_reasons();
    if !completeness.is_empty() {
        return Err(RuntimeError::plain(format!(
            "the rule packs in force are incomplete: {}",
            completeness.join("; ")
        )));
    }
    Ok(Arc::new(Core {
        clock: Arc::new(MonotonicClock),
        meter: Arc::new(ReadMeter::new()),
        stats: Arc::new(Stats::start(started)),
        engine: Arc::new(Mutex::new(Engine::new(rules))),
        rules: Mutex::new(RuleReports { rejected: refused }),
        history: history::Log::new(Arc::new(WallClock)),
    }))
}

/// Asks the kernel for its process events and starts waiting for them. A
/// kernel or a system that has none is reported as such, and the daemon
/// runs without: tasks are then noticed through the task lists only.
fn subscribe(shared: &Shared, poller: &Poller) -> Result<Option<Connector>, RuntimeError> {
    let connected = match Connector::subscribe() {
        Ok(connected) => connected,
        Err(error) => {
            shared.set_procconn(false);
            let detail = format!("process events cannot be subscribed ({error}); tasks are noticed through the task lists only");
            log::log(Level::Warning, format_args!("{detail}"));
            shared.status.missing(Source::Procconn, "connector", detail);
            return Ok(None);
        }
    };
    poller
        .add(connected.fd(), KEY_CONNECTOR, READ)
        .map_err(|error| RuntimeError::new("process events cannot be watched", error))?;
    shared.set_procconn(true);
    log::log(Level::Info, "process events are subscribed");
    Ok(Some(connected))
}

/// Says what the AppStream catalogs hold: which of them could not be read
/// and are skipped, and, when no catalog was found at all, which directories
/// were searched. A machine without AppStream — a development host, say —
/// has no catalogs, which is no error and leaves the index empty.
fn report_appstream(index: &AppStreamIndex) {
    for fault in index.problems() {
        log::log(
            Level::Error,
            format_args!("an AppStream catalog cannot be read and is skipped: {fault}"),
        );
    }
    if index.components() == 0 && index.catalogs().is_empty() {
        let dirs: Vec<String> = index.directories().iter().map(|dir| dir.display().to_string()).collect();
        log::log(
            Level::Info,
            format_args!(
                "no AppStream catalog was found in {}; no application is named after its executable",
                dirs.join(", ")
            ),
        );
    } else if index.components() == 0 {
        log::log(
            Level::Warning,
            format_args!("the {} AppStream catalogs that were read hold no component", index.catalogs().len()),
        );
    } else {
        log::log(
            Level::Info,
            format_args!(
                "{} AppStream components are known from {} catalogs",
                index.components(),
                index.catalogs().len()
            ),
        );
    }
}

/// The applications of an AppStream index, as the core asks them: by the file
/// name of an executable. The index stays in the daemon, and the core keeps
/// no copy of the catalogs.
fn applications_of(index: Arc<AppStreamIndex>) -> Applications {
    Applications::new(move |executable| {
        index.application_of(executable).map(|application| Application {
            desktop_id: application.desktop_id.clone(),
            categories: application.categories.clone(),
        })
    })
}

/// Runs the daemon as it was asked to.
pub fn run(options: Options) -> Result<(), RuntimeError> {
    // Before anything else, so that every thread inherits the mask.
    let shutdown = Shutdown::arm().map_err(|error| RuntimeError::new("termination signals cannot be caught", error))?;
    log::set_debug(options.debug);
    let started = monotonic_us();

    // The rules directories are watched before the packs are read, so that a
    // pack written while the daemon starts is not missed between the reading
    // and the watch. A daemon that cannot watch them would not load a pack a
    // user writes until something else asked it to; there is no lesser answer
    // to give, so it does not start.
    let watch = RulesWatch::new(crate::rules::session_users())
        .map_err(|error| RuntimeError::new("the rules directories of the users cannot be watched", error))?;
    let core = core(&options.rule_dirs(), started)?;
    let meter = core.meter.clone();
    let cgroup_root =
        cgroup::locate_root(&meter).map_err(|error| RuntimeError::new("the cgroup v2 filesystem cannot be found", error))?;
    let pidfds = PidfdWatch::new().map_err(|error| RuntimeError::new("pid file descriptors cannot be watched", error))?;
    let queue = Arc::new(Queue::new().map_err(|error| RuntimeError::new("the event queue cannot be created", error))?);
    let agentfs = acb::mount_point(&meter);
    let desktop = DesktopIndex::open(None, None, meter.clone()).map(Arc::new);
    // The catalogs are read once here, before the loop is up: nothing is
    // waiting for an event yet, and the daemon serves with the index from
    // its first event on. Reading them takes up to a second, so every later
    // reading — the one a reload needs — happens on the worker with the
    // packs instead of on the thread that owns the core.
    let appstream = Arc::new(AppStreamIndex::open(&options.appstream_catalog_dirs(), meter.clone()));
    report_appstream(&appstream);
    lock(&core.engine).set_applications(applications_of(appstream));
    // The profile of a subject names its cgroup with the mount point of the
    // cgroup v2 filesystem, which is where the daemon reads the counters of
    // that cgroup from as well.
    lock(&core.engine).set_cgroup_root(cgroup_root.path().to_path_buf());
    let shared = Arc::new(Shared::new(
        core,
        queue,
        pidfds,
        cgroup_root,
        options.rules_dirs.clone(),
        options.rules_dirs_are_default,
        agentfs.as_ref().ok().cloned().flatten(),
        desktop.as_ref().ok().cloned(),
        options.appstream_catalog_dirs(),
    ));
    match &agentfs {
        Ok(Some(_)) => {}
        Ok(None) => {
            shared.status.missing(Source::Acb, "mount", "agentfs is not mounted; published agents are not known".to_owned());
        }
        Err(error) => {
            shared.status.degrade(Source::Acb, "mount", format!("the agentfs mount cannot be found: {error}"));
        }
    }
    if let Err(error) = &desktop {
        shared.status.degrade(Source::Desktop, "index", format!("desktop entries cannot be indexed: {error}"));
    }

    let recorder = match &options.record {
        Some(record) => Some(
            Recorder::start(&record.path, record.anonymize, record.subjects.clone())
                .map_err(|error| RuntimeError::new("the trace cannot be written", error))?,
        ),
        None => None,
    };
    let worker = Worker::start(shared.clone());
    let poller = Poller::new().map_err(|error| RuntimeError::new("the poller cannot be created", error))?;
    poller
        .add(watch.fd(), KEY_RULES_FS, READ)
        .map_err(|error| RuntimeError::new("the rules directories of the users cannot be watched", error))?;
    let connector = subscribe(&shared, &poller)?;
    let bus = zbus::block_on(dbus::start(&options, shared.clone(), worker.jobs()))
        .map_err(|error| RuntimeError::new("the daemon cannot be reached over D-Bus", error))?;
    log::log(Level::Info, format_args!("started; {}", match &options.serving {
        Serving::System => "serving on the system bus".to_owned(),
        Serving::Address(address) => format!("serving on the bus at {address}"),
        Serving::None => "not serving on D-Bus".to_owned(),
    }));

    poller.add(shared.queue.fd(), KEY_QUEUE, READ).map_err(|error| RuntimeError::new("the queue cannot be watched", error))?;
    poller.add(shutdown.fd(), KEY_SIGNALS, READ).map_err(|error| RuntimeError::new("the termination signals cannot be watched", error))?;
    // Registering needs the descriptor only for the moment of the call,
    // so the watcher's own is borrowed under its lock.
    poller.add(lock(&shared.pidfds).fd(), KEY_PIDFDS, READ).map_err(|error| RuntimeError::new("the pid file descriptors cannot be watched", error))?;

    let next_agents_us = shared.agentfs.as_ref().map(|_| shared.clock.now_us());
    let mut main = Main {
        shared: shared.clone(),
        shutdown,
        poller,
        triggers: TriggerSet::new(),
        connector,
        worker,
        watch,
        outbox: bus.outbox(),
        recorder,
        next_agents_us,
        stopping: false,
    };
    main.arm_triggers()?;
    let outcome = main.spin();
    log::log(Level::Info, "terminating");
    bus.stop();
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    /// The shared state of a daemon with nothing but the built-in rule
    /// pack, on this machine's cgroup filesystem.
    fn shared() -> Arc<Shared> {
        let core = core(&[], 0).expect("the built-in rule pack is complete");
        let cgroup_root = cgroup::locate_root(&core.meter).expect("the cgroup v2 filesystem");
        lock(&core.engine).set_cgroup_root(cgroup_root.path().to_path_buf());
        let pidfds = PidfdWatch::new().expect("pid file descriptors can be watched");
        let queue = Arc::new(Queue::new().expect("the event queue"));
        Arc::new(Shared::new(core, queue, pidfds, cgroup_root, Vec::new(), false, None, None, Vec::new()))
    }

    fn identity() -> TaskIdentity {
        TaskIdentity {
            comm: "sleep".to_owned(),
            exe: Some("/usr/bin/sleep".to_owned()),
            cgroup: "/".to_owned(),
            env: BTreeMap::new(),
            cmdline: None,
        }
    }

    fn sleeper() -> std::process::Child {
        std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("sleep can be started")
    }

    #[test]
    fn a_process_is_in_the_table_and_its_descriptor_registered_as_one_step() {
        let shared = shared();
        let mut child = sleeper();
        let pid = child.id();
        let watch = lock(&shared.pidfds)
            .open(pid)
            .expect("opened")
            .expect("the process exists");
        let task = TaskId { pid, start_ticks: 7 };
        shared.remember(1_000, pid, watch, task, identity());
        assert_eq!(shared.by_watch(watch), Some(pid));
        assert_eq!(shared.identity_of(pid).map(|identity| identity.comm).as_deref(), Some("sleep"));

        // The descriptor is registered: the end of the process is reported.
        child.kill().expect("the process is ended");
        child.wait().expect("the process is reaped");
        assert_eq!(lock(&shared.pidfds).drain().expect("draining works"), vec![watch]);
        let batch = shared.queue.drain();
        assert!(
            matches!(batch.events.as_slice(), [(at_us, Event::TaskSeen { task: seen, .. })] if *at_us == 1_000 && *seen == task),
            "{:?}",
            batch.events
        );
    }

    #[test]
    fn a_watch_taken_out_before_the_process_is_in_the_table_undoes_the_sighting() {
        // The process ends while it is being read. Forgetting the process
        // is what takes its watch out, and it happened between the
        // descriptor and the table: the record must not stay, and the core
        // must lose the task it was just told about.
        let shared = shared();
        let mut child = sleeper();
        let pid = child.id();
        let watch = lock(&shared.pidfds)
            .open(pid)
            .expect("opened")
            .expect("the process exists");
        lock(&shared.pidfds).unwatch(watch).expect("it is armed");
        let task = TaskId { pid, start_ticks: 7 };
        shared.remember(1_000, pid, watch, task, identity());
        assert_eq!(shared.by_watch(watch), None);
        assert!(shared.identity_of(pid).is_none());
        assert!(shared.forget(pid).is_none());

        let batch = shared.queue.drain();
        assert!(matches!(batch.events[0].1, Event::TaskSeen { task: seen, .. } if seen == task));
        assert!(matches!(batch.events[1].1, Event::TaskGone { task: gone } if gone == task));
        assert_eq!(batch.events.len(), 2, "{:?}", batch.events);
        child.kill().expect("the process is ended");
        child.wait().expect("the process is reaped");
    }

    /// A clock that moves only when the test moves it.
    struct SetClock(AtomicU64);

    impl Clock for SetClock {
        fn now_us(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    /// The shared state of a daemon whose clock is `clock` and whose rule
    /// set is the built-in one, on this machine's cgroup filesystem.
    fn shared_on(clock: Arc<dyn Clock>) -> Arc<Shared> {
        let core = Arc::new(Core {
            clock,
            meter: Arc::new(ReadMeter::new()),
            stats: Arc::new(Stats::start(0)),
            engine: Arc::new(Mutex::new(Engine::new(wident_rules::RuleSet::builtin().0))),
            rules: Mutex::new(RuleReports { rejected: Vec::new() }),
            history: history::Log::new(Arc::new(WallClock)),
        });
        let cgroup_root = cgroup::locate_root(&core.meter).expect("the cgroup v2 filesystem");
        lock(&core.engine).set_cgroup_root(cgroup_root.path().to_path_buf());
        let pidfds = PidfdWatch::new().expect("pid file descriptors can be watched");
        let queue = Arc::new(Queue::new().expect("the event queue"));
        Arc::new(Shared::new(core, queue, pidfds, cgroup_root, Vec::new(), false, None, None, Vec::new()))
    }

    /// The loop of a daemon on `shared`, without a bus and without process
    /// events. The loop is not run here; its parts are called as needed.
    fn r#main(shared: Arc<Shared>) -> Main {
        Main {
            worker: Worker::start(shared.clone()),
            shared,
            shutdown: Shutdown::arm().expect("the termination signals can be caught"),
            poller: Poller::new().expect("the poller can be created"),
            triggers: TriggerSet::new(),
            connector: None,
            watch: RulesWatch::new(Vec::new()).expect("inotify"),
            outbox: None,
            recorder: None,
            next_agents_us: None,
            stopping: false,
        }
    }

    #[test]
    fn a_turn_fires_a_bounded_number_of_timer_calls_and_leaves_the_rest_due() {
        // Six hundred units appear together, so their first readings fall
        // due at the same moment. A turn that may call the core once fires
        // the core's share of them and stops. The rest stay due, and the
        // loop's next wait ends at once for them: the descriptors — a
        // termination signal among them — are polled before the next turn
        // fires on.
        let clock = Arc::new(SetClock(AtomicU64::new(0)));
        let shared = shared_on(clock.clone());
        let mut main = r#main(shared.clone());
        for index in 0..600u32 {
            let unit = format!("turn-{index}.service");
            main.on_event(
                0,
                Event::UnitAppeared {
                    manager: Manager::System,
                    unit,
                    cgroup: format!("/system.slice/turn-{index}.service"),
                    main_pid: None,
                },
            )
            .expect("the unit is handled");
        }
        clock.0.store(100_000, Ordering::Relaxed);
        let fired = || shared.core.stats.snapshot(0, &shared.meter).timers_fired;

        main.fire_due_timers_up_to(1).expect("the timers fire");
        assert_eq!(fired(), 512, "one call of the core fires its share");
        assert_eq!(lock(&shared.core.engine).next_deadline_us(), Some(100_000), "the rest stay due");
        assert_eq!(main.next_wakeup(100_000), Some(Duration::ZERO), "the next wait ends at once");

        main.fire_due_timers_up_to(1).expect("the timers fire");
        assert_eq!(fired(), 600, "the next call fires the rest");
        assert_eq!(
            lock(&shared.core.engine).next_deadline_us(),
            Some(200_000),
            "the readings asked for are an interval later"
        );
        assert_eq!(main.next_wakeup(100_000), Some(Duration::from_millis(100)));
    }
}
