// SPDX-License-Identifier: Apache-2.0
//! The worker thread: every file read the core asks for.
//!
//! The thread that owns the core never blocks, so all reading happens here:
//! cgroup samples, process identity, GPU counters, desktop entries, the
//! AppStream catalogs and the package database. Results come back as events
//! through the queue, so the core sees them like everything else.
//!
//! One read is much cheaper than a full one: when the process-events
//! connector reports a fork, the child is still a copy of its parent, so its
//! identity is the parent's and only its start time has to be read to pin it
//! down. The full read waits for the exec, which nearly every child does at
//! once.
//!
//! An error that means "the process or the cgroup is gone" is not an error:
//! units end and processes exit all the time. Anything else is a cause the
//! daemon keeps under a key that does not name the process or the unit —
//! "the identity of a process cannot be read", never which one — and
//! forgets when the read works again.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use wident_model::{Command, DesktopEntry, Event, Manager, Source, TaskId};
use wident_providers::{
    acb,
    appstream::AppStreamIndex,
    cgroup,
    desktop::DesktopIndex,
    drm,
    pidfd::WatchId,
    procfs::{self, InspectReads},
    rpm::RpmError,
    sink::EventSink,
};

use crate::log::{self, Level};
use crate::queue::Control;
use crate::runtime::{lock, Shared, TaskIdentity};

/// How long a package lookup waits for more paths, so that one `rpm`
/// process answers many questions.
const RPM_BATCH: Duration = Duration::from_millis(200);
/// The most paths one `rpm` process is asked about.
const RPM_BATCH_LIMIT: usize = 500;
/// How long the worker waits for a job when no package lookup is pending.
/// It is only the argument of the wait; nothing is done when it passes.
const LONG_WAIT: Duration = Duration::from_secs(3600);

/// What the main thread asks the worker to do.
pub enum Job {
    /// A command of the core.
    Command(Command),
    /// The connector reported a process created by a fork.
    Forked {
        /// The parent, as a thread-group id.
        parent: u32,
        /// The new process.
        child: u32,
    },
    /// Read the published agents.
    ReadAgents,
    /// Read the rule packs, the desktop entries and the AppStream catalogs
    /// again; the outcome goes to `reply`, when somebody asked for the
    /// reading.
    Reload {
        /// Where the outcome is reported.
        reply: Option<async_channel::Sender<Result<(), String>>>,
    },
    /// Finish the job in hand and end the thread.
    Stop,
}

/// The handle that hands jobs to the worker. It can be cloned and used from
/// any thread, synchronously or asynchronously.
#[derive(Clone)]
pub struct JobSink {
    jobs: SyncSender<Job>,
}

impl JobSink {
    /// Queues a job without waiting; fails only when the worker is gone.
    pub fn submit(&self, job: Job) -> Result<(), TrySendError<Job>> {
        self.jobs.try_send(job)
    }
}

/// The worker thread.
pub struct Worker {
    jobs: Option<JobSink>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// Starts the worker for `shared`.
    pub fn start(shared: Arc<Shared>) -> Self {
        // The queue is laid out once, so it is no larger than a burst needs
        // to be: a few hundred jobs are a second of the busiest system.
        const QUEUE: usize = 256;
        let (jobs, receiver) = std::sync::mpsc::sync_channel::<Job>(QUEUE);
        let thread = std::thread::Builder::new()
            .name("wident-worker".to_owned())
            .spawn(move || run(shared, receiver))
            .expect("the worker thread is started");
        Self {
            jobs: Some(JobSink { jobs }),
            thread: Some(thread),
        }
    }

    /// The handle that hands jobs to the worker, for the threads that do
    /// not own it.
    pub fn jobs(&self) -> JobSink {
        self.jobs.as_ref().expect("the handle lives as long as the worker").clone()
    }

    /// Hands over one job. The queue is bounded so that a storm of events
    /// cannot use up memory; when it is full the caller waits until the
    /// worker has caught up.
    pub fn submit(&self, job: Job) {
        // Sending fails only when the worker has ended, which happens when
        // the daemon shuts down.
        let jobs = self.jobs.as_ref().expect("the handle lives as long as the worker");
        if let Err(error) = jobs.jobs.send(job) {
            log::log(Level::Debug, format_args!("the worker is gone: {error}"));
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Other threads hold handles of the queue too, so closing it is
        // not what ends the worker; the stop job is.
        if let Some(jobs) = &self.jobs {
            let _ = jobs.submit(Job::Stop);
        }
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(shared: Arc<Shared>, jobs: Receiver<Job>) {
    let mut rpm = RpmBatch::default();
    loop {
        match jobs.recv_timeout(rpm.wait()) {
            Ok(Job::Stop) => {
                rpm.flush(&shared);
                return;
            }
            Ok(job) => handle(&shared, job, &mut rpm),
            Err(RecvTimeoutError::Timeout) => rpm.flush(&shared),
            Err(RecvTimeoutError::Disconnected) => {
                rpm.flush(&shared);
                return;
            }
        }
    }
}

/// Package lookups collected until it is worth starting `rpm`.
#[derive(Default)]
struct RpmBatch {
    paths: Vec<String>,
    first: Option<Instant>,
}

impl RpmBatch {
    fn push(&mut self, path: String) {
        if self.paths.is_empty() {
            self.first = Some(Instant::now());
        }
        self.paths.push(path);
    }

    fn full(&self) -> bool {
        self.paths.len() >= RPM_BATCH_LIMIT
    }

    fn wait(&self) -> Duration {
        match self.first {
            Some(first) if !self.full() => RPM_BATCH.saturating_sub(first.elapsed()),
            Some(_) => Duration::ZERO,
            None => LONG_WAIT,
        }
    }

    fn flush(&mut self, shared: &Shared) {
        let paths = std::mem::take(&mut self.paths);
        self.first = None;
        if paths.is_empty() {
            return;
        }
        match shared.rpm.owners_of(&paths) {
            Ok(owners) => {
                shared.status.resolve(Source::Rpm, "query");
                for (path, package) in paths.into_iter().zip(owners) {
                    shared.queue.emit(shared.clock.now_us(), Event::RpmOwner { path, package });
                }
            }
            Err(RpmError::ProgramMissing { program }) => {
                shared.status.missing(Source::Rpm, "program", format!("{} does not exist, so no package is known", program.display()));
            }
            Err(error) => {
                shared.status.failed(Source::Rpm, "query", &error, "packages cannot be looked up");
                // The core waits for an answer to every lookup; "not known"
                // is an answer, silence is not.
                for path in paths {
                    shared.queue.emit(shared.clock.now_us(), Event::RpmOwner { path, package: None });
                }
            }
        }
    }
}

fn handle(shared: &Shared, job: Job, rpm: &mut RpmBatch) {
    match job {
        Job::Stop => unreachable!("the worker's loop takes the stop job before anything is handled"),
        Job::Forked { parent, child } => forked(shared, parent, child),
        Job::ReadAgents => agents(shared),
        Job::Reload { reply } => reload(shared, reply),
        Job::Command(Command::ListTasks { manager, unit }) => list_tasks(shared, manager, &unit),
        Job::Command(Command::InspectPids { pids }) => {
            for pid in pids {
                inspect(shared, pid);
            }
        }
        Job::Command(Command::Sample { manager, unit }) => sample(shared, manager, &unit),
        Job::Command(Command::SampleGpu { tasks }) => sample_gpu(shared, &tasks),
        Job::Command(Command::RefreshGpuFds { tasks }) => refresh_gpu(shared, &tasks),
        Job::Command(Command::LookupDesktop { desktop_id }) => lookup_desktop(shared, &desktop_id),
        Job::Command(Command::LookupRpm { path }) => {
            rpm.push(path);
            if rpm.full() {
                rpm.flush(shared);
            }
        }
        // Pressure triggers are registered by the thread that owns the
        // poller; they never reach the worker.
        Job::Command(Command::WatchPressure { .. } | Command::UnwatchPressure { .. }) => {}
    }
}

/// Reads the rule packs, the desktop entries and the AppStream catalogs
/// again, and leaves the decision to the thread that owns the core: a rule
/// set with refused packs is not put in force there. The three readings are
/// one job, so that what reaches the core together is one reload: reading
/// the catalogs takes up to a second, and doing it on the thread that owns
/// the core would hold every event back for that long.
fn reload(shared: &Shared, reply: Option<async_channel::Sender<Result<(), String>>>) {
    let (rules, rejected) = crate::rules::load(&shared.rule_dirs());
    let desktop = DesktopIndex::open(None, None, shared.meter.clone())
        .map(Arc::new)
        .map_err(|error| error.to_string());
    let appstream = Arc::new(AppStreamIndex::open(&shared.appstream_dirs, shared.meter.clone()));
    shared.queue.push_control(Control::ReplaceRules { rules, rejected, desktop, appstream, reply });
}

/// The child of a fork has its parent's identity until it execs.
fn forked(shared: &Shared, parent: u32, child: u32) {
    let Some(identity) = shared.identity_of(parent) else {
        inspect(shared, child);
        return;
    };
    let Some((watch, task)) = pin(shared, child) else {
        return;
    };
    shared.remember(shared.clock.now_us(), child, watch, task, identity);
}

/// Reads everything about a process, counts what the reading took, and
/// reports the process.
fn inspect(shared: &Shared, pid: u32) {
    let (outcome, reads) = procfs::inspect_counted(pid, &shared.meter, false);
    shared.core.stats.count_identity(reads);
    let facts = match outcome {
        Ok(Some(facts)) => facts,
        Ok(None) => return,
        Err(error) if error.is_gone() => return,
        Err(error) => {
            shared.status.failed(Source::Procconn, "inspect", &error, "the identity of a process cannot be read");
            return;
        }
    };
    shared.status.resolve(Source::Procconn, "inspect");
    if facts.denied {
        // A task reported without its environment and executable is a
        // lesser identification, not the one the daemon is there to make.
        // Said once; it stays until the daemon runs again with the right,
        // since nothing tells whether a later task that has no environment
        // was one it may not read.
        shared.status.degrade(
            Source::Procconn,
            "permission",
            "the environment and the executable of other users' processes cannot be read: the daemon may not inspect them".to_owned(),
        );
    }
    let Some((watch, task)) = pin(shared, pid) else {
        return;
    };
    let identity = TaskIdentity {
        comm: facts.comm,
        exe: facts.exe,
        cgroup: facts.cgroup,
        env: facts.env,
        cmdline: facts.cmdline,
    };
    shared.remember(shared.clock.now_us(), pid, watch, task, identity);
}

/// Opens a pid file descriptor for `pid`, which keeps the pid from being
/// reused, and reads the one line that identifies the process; `None` when
/// the process is already gone. The descriptor reports nothing until
/// [`Shared::remember`] registers it, once the process is in the table.
/// The descriptor opened and the line read are counted.
fn pin(shared: &Shared, pid: u32) -> Option<(WatchId, TaskId)> {
    let (watch, watched_already) = {
        let Ok(mut pidfds) = shared.pidfds.lock() else {
            return None;
        };
        let watched_already = pidfds.is_watched(pid).is_some();
        match pidfds.open(pid) {
            Ok(Some(watch)) => (watch, watched_already),
            Ok(None) => return None,
            Err(error) => {
                drop(pidfds);
                shared.status.failed(Source::Procconn, "pidfd", &error, "a pid file descriptor cannot be opened");
                return None;
            }
        }
    };
    // A process watched already keeps the descriptor it has.
    if !watched_already {
        shared.core.stats.count_pidfd_open();
    }
    shared.status.resolve(Source::Procconn, "pidfd");
    let line = shared.meter.read_small(std::path::Path::new(&format!("/proc/{pid}/stat")));
    shared.core.stats.count_identity(InspectReads {
        files: u64::from(line.is_ok()),
        ..InspectReads::default()
    });
    // The descriptor holds the process that owned the pid when it was
    // opened, so a line that cannot be read or names another pid is a torn
    // read; the process is not tracked rather than tracked wrong. Either
    // way the descriptor goes: kept, it would hold the pid and, once the
    // process is gone, report an end of a process nobody knows.
    let identified = line.ok().and_then(|line| wident_providers::stat::parse_proc_stat(&line).ok()).filter(|stat| stat.pid == pid);
    let Some(stat) = identified else {
        release(shared, watch);
        return None;
    };
    Some((watch, stat.task_id()))
}

/// Releases the watch of a process that is not tracked after all.
fn release(shared: &Shared, watch: WatchId) {
    if let Ok(mut pidfds) = shared.pidfds.lock() {
        let _ = pidfds.unwatch(watch);
    }
}

fn list_tasks(shared: &Shared, manager: Manager, unit: &str) {
    let Some(dir) = shared.subject_dir(manager, unit) else {
        return;
    };
    match cgroup::read_procs(&shared.meter, &dir) {
        Ok(pids) => {
            shared.status.resolve(Source::Cgroup, "read");
            shared.queue.emit(
                shared.clock.now_us(),
                Event::TaskList {
                    manager,
                    unit: unit.to_owned(),
                    pids,
                },
            );
        }
        Err(cgroup::CgroupError::Gone(_)) => {}
        Err(error) => shared.status.failed(Source::Cgroup, "read", &error, "the task list of a cgroup cannot be read"),
    }
}

fn sample(shared: &Shared, manager: Manager, unit: &str) {
    let Some(dir) = shared.subject_dir(manager, unit) else {
        return;
    };
    // Without the connector, new tasks are only noticed through the task
    // list, so it is read with every sample.
    let with_pids = !shared.procconn_available();
    let reads_before = shared.meter.reads();
    let reading = match cgroup::read_sample(&shared.meter, &dir, with_pids) {
        Ok(reading) => reading,
        Err(cgroup::CgroupError::Gone(_)) => return,
        Err(error) => {
            shared.status.failed(Source::Cgroup, "read", &error, "a cgroup cannot be sampled");
            return;
        }
    };
    shared.core.stats.count_sample(shared.meter.reads() - reads_before);
    shared.status.resolve(Source::Cgroup, "read");
    // The GPU counters come first, so that the sample that closes the
    // cycle is evaluated with them in: the other way round, every sample
    // would be evaluated once without and once with them.
    sample_gpu(shared, &shared.gpu_tasks(&Manager::subject_id(&manager, unit)));
    shared.queue.emit(
        shared.clock.now_us(),
        Event::Sample {
            manager,
            unit: unit.to_owned(),
            stat: reading.stat,
            pids: reading.pids,
        },
    );
}

/// Reads the GPU counters of tasks known to hold DRM descriptors.
fn sample_gpu(shared: &Shared, tasks: &[TaskId]) {
    for (task, pid, fds) in shared.drm_of(tasks) {
        let outcome = drm::sample(pid, &fds, &shared.meter);
        if outcome.is_ok() {
            shared.core.stats.count_drm_sample();
        }
        match outcome {
            Ok(Some(counters)) => {
                shared.status.resolve(Source::Drm, "read");
                shared.queue.emit(shared.clock.now_us(), Event::Gpu { task, counters });
            }
            Ok(None) => {
                shared.forget_drm(&task);
            }
            Err(error) if error.is_gone() => {
                shared.forget_drm(&task);
            }
            Err(error) => shared.status.failed(Source::Drm, "read", &error, "the GPU counters of a process cannot be read"),
        }
    }
}

/// Finds out which DRM descriptors the tasks hold now and reads them.
fn refresh_gpu(shared: &Shared, tasks: &[TaskId]) {
    for task in tasks {
        let outcome = drm::discover(task.pid, &shared.meter, shared.clock.now_us());
        // A task that is gone has no table to walk. Every other outcome is
        // a walk, whatever it found and wherever it failed.
        if !matches!(&outcome, Err(error) if error.is_gone()) {
            shared.core.stats.count_drm_scan();
        }
        match outcome {
            Ok(fds) => {
                shared.status.resolve(Source::Drm, "scan");
                if fds.fds.is_empty() {
                    if shared.forget_drm(task) {
                        shared.queue.emit(shared.clock.now_us(), Event::GpuGone { task: *task });
                    }
                } else {
                    shared.remember_drm(task, &fds);
                    sample_gpu(shared, std::slice::from_ref(task));
                }
            }
            Err(error) if error.is_gone() => {
                if shared.forget_drm(task) {
                    shared.queue.emit(shared.clock.now_us(), Event::GpuGone { task: *task });
                }
            }
            Err(error) => shared.status.failed(Source::Drm, "scan", &error, "the DRM descriptors of a process cannot be listed"),
        }
    }
}

fn lookup_desktop(shared: &Shared, desktop_id: &str) {
    let entry = lock(&shared.desktop)
        .as_ref()
        .and_then(|index| index.lookup(desktop_id))
        .map(|entry| DesktopEntry {
            desktop_id: entry.desktop_id,
            categories: entry.categories,
            workload: entry.workload,
        });
    shared.queue.emit(shared.clock.now_us(), Event::DesktopInfo { entry });
}

fn agents(shared: &Shared) {
    let Some(root) = shared.agentfs.as_ref() else {
        return;
    };
    let agents = match acb::read_agents(root, &shared.meter) {
        Ok(agents) => agents,
        Err(error) if error.is_gone() => return,
        Err(error) => {
            shared.status.failed(Source::Acb, "read", &error, "the published agents cannot be read");
            return;
        }
    };
    shared.status.resolve(Source::Acb, "read");
    shared.queue.emit(shared.clock.now_us(), Event::Agents { agents });
}
