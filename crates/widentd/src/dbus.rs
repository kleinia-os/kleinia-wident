// SPDX-License-Identifier: Apache-2.0
//! The daemon's D-Bus service.
//!
//! Bus name `io.kleinia.Wident`, object `/io/kleinia/Wident`, interface
//! `io.kleinia.Classify1`.
//!
//! * `ListSubjects`, `ListScenarios`, `GetProfile`, `GetSystemState`,
//!   `GetStats`, `GetHistory` and `Resolve` are read-only and open to every
//!   user through the bus policy. `GetHistory` answers what the subjects
//!   and the system-wide scenario were during the last hour, which the
//!   daemon keeps in memory.
//! * `Reload` reads the rule packs again. Root may call it; every other
//!   caller is authorized through polkit's `io.kleinia.wident.reload`
//!   action, which may ask the user for a password. A reload that refuses
//!   any pack keeps the rule packs in force and answers with the error, so a
//!   broken pack never replaces a working set. The daemon reads the packs by
//!   itself as well, when the sessions change and when a user's rules
//!   directory changes; `Reload` covers what those notifications cannot see,
//!   such as a pack installed into a system directory.
//! * `ProfileChanged`, `SubjectRemoved` and `SystemChanged` are emitted only
//!   when a published value changes.
//!
//! The state of the system as reported here names the rule packs that were
//! refused, which the core does not know: it is only ever given the packs
//! that were accepted.
//!
//! The methods read the core behind the lock that the loop also uses. Each
//! read is a short lock and no method awaits while holding it.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use wident_model::{stats_key, Source, SourceHealth, SCHEMA_VERSION};
use wident_providers::{
    desktop::DesktopIndex,
    sink::SharedSink,
};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::{
    log::{self, Level},
    options::{Options, Serving, BUS_NAME, OBJECT_PATH},
    queue::Signal,
    runtime::{lock, Core, RuntimeError, Shared},
    stats::Snapshot,
    users,
    worker::{Job, JobSink},
};

/// How long to wait before PID 1's manager is followed again.
const RECONNECT: std::time::Duration = std::time::Duration::from_secs(1);

/// The cause key of everything that is PID 1's manager.
const SYSTEM_MANAGER: &str = "system-manager";

/// The polkit action that permits reloading the rule packs.
const RELOAD_ACTION: &str = "io.kleinia.wident.reload";
/// What a caller is told when polkit did not authorize a reload.
const AUTHORIZATION_REQUIRED: &str = "authorization required for io.kleinia.wident.reload";
/// The polkit authority on the bus.
const POLKIT_SERVICE: &str = "org.freedesktop.PolicyKit1";
/// Where the polkit authority is.
const POLKIT_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
/// The polkit authority's interface.
const POLKIT_INTERFACE: &str = "org.freedesktop.PolicyKit1.Authority";

/// The daemon's presence on a bus.
pub struct Bus {
    connection: zbus::Connection,
    outbox: Option<async_channel::Sender<Signal>>,
    stops: Vec<async_channel::Sender<()>>,
    stopping: Arc<AtomicBool>,
}

impl Bus {
    /// Where the changes to publish are put, when the daemon serves on a
    /// bus.
    pub fn outbox(&self) -> Option<async_channel::Sender<Signal>> {
        self.outbox.clone()
    }

    /// Tells everything that runs on the bus to end.
    pub fn stop(self) {
        self.stopping.store(true, Ordering::Relaxed);
        for stop in &self.stops {
            let _ = stop.try_send(());
        }
    }
}

/// Serves the daemon on the bus the options name, and starts everything
/// that watches the system over D-Bus: PID 1's manager, logind, and each
/// logged-in user's bus.
///
/// Observing needs the system bus even when the daemon does not serve on
/// it: the units are reported by the managers.
pub async fn start(options: &Options, shared: Arc<Shared>, jobs: JobSink) -> Result<Bus, RuntimeError> {
    let served = serve(options, shared.core.clone(), shared.desktop.clone(), Some(jobs)).await?;
    // The system is observed on the system bus. Only a daemon that serves
    // there uses that one connection for both; one that serves on a bus of
    // its own — a test's private bus — observes the real system all the
    // same, since the units are reported by the managers and by nobody else.
    let connection = match &options.serving {
        Serving::System => served
            .as_ref()
            .expect("a daemon that serves on the system bus holds that connection")
            .connection
            .clone(),
        Serving::Address(_) | Serving::None => {
            zbus::Connection::system().await.map_err(|error| RuntimeError::new("the system bus cannot be reached", error))?
        }
    };
    let sink: SharedSink = shared.queue.clone();
    let mut stops = Vec::new();
    let stopping = Arc::new(AtomicBool::new(false));

    let (stop, receiver) = async_channel::bounded::<()>(1);
    stops.push(stop);
    let receiver = Arc::new(receiver);
    connection
        .executor()
        .spawn(
            follow_system_manager(connection.clone(), shared.clone(), sink, receiver, stopping.clone()),
            "wident-system-units",
        )
        .detach();

    // One channel: logind's changes and the loss of a user's bus both end
    // in the hands of the task that keeps the users' buses open.
    let (events, changes) = async_channel::unbounded::<users::SessionEvent>();
    let (stop, receiver) = async_channel::bounded::<()>(1);
    stops.push(stop);
    connection.executor().spawn(users::manage(shared.clone(), changes, events.clone(), receiver), "wident-users").detach();
    let (stop, receiver) = async_channel::bounded::<()>(1);
    stops.push(stop);
    connection
        .executor()
        .spawn(users::follow(connection.clone(), shared.clone(), events, receiver), "wident-sessions")
        .detach();

    Ok(Bus {
        connection,
        outbox: served.and_then(|bus| bus.outbox),
        stops,
        stopping,
    })
}

/// Serves the daemon's interface where the options say; `None` when the
/// daemon is not to be reached. `desktop` is where the desktop entries are
/// looked up for `Resolve`, shared with the thread that swaps them.
pub async fn serve(
    options: &Options,
    core: Arc<Core>,
    desktop: Arc<Mutex<Option<Arc<DesktopIndex>>>>,
    jobs: Option<JobSink>,
) -> Result<Option<Bus>, RuntimeError> {
    let path: OwnedObjectPath =
        OBJECT_PATH.try_into().map_err(|error| RuntimeError::new("the object path is not valid", error))?;
    let name: zbus::names::WellKnownName =
        BUS_NAME.try_into().map_err(|error| RuntimeError::new("the bus name is not valid", error))?;
    let classify = Classify { core, desktop, jobs };
    let connection = match &options.serving {
        Serving::Address(address) => {
            let address: zbus::Address =
                address.parse().map_err(|error| RuntimeError::new("the bus address is not valid", error))?;
            Some(open(zbus::connection::Builder::address(address), name, path.clone(), classify).await?)
        }
        Serving::System => Some(open(zbus::connection::Builder::system(), name, path.clone(), classify).await?),
        Serving::None => None,
    };
    let Some(connection) = connection else {
        return Ok(None);
    };
    let (outbox, signals) = async_channel::unbounded::<Signal>();
    connection
        .executor()
        .spawn(emit_signals(connection.clone(), path, signals), "wident-signals")
        .detach();
    Ok(Some(Bus {
        connection,
        outbox: Some(outbox),
        stops: Vec::new(),
        stopping: Arc::new(AtomicBool::new(false)),
    }))
}

/// Takes the daemon's name on a bus and serves the interface on it.
async fn open(
    builder: zbus::Result<zbus::connection::Builder<'static>>,
    name: zbus::names::WellKnownName<'static>,
    path: OwnedObjectPath,
    classify: Classify,
) -> Result<zbus::Connection, RuntimeError> {
    let mut builder = builder.map_err(|error| RuntimeError::new("the bus cannot be reached", error))?;
    builder = builder.name(name).map_err(|error| RuntimeError::new("the bus name cannot be taken", error))?;
    builder = builder.serve_at(path, classify).map_err(|error| RuntimeError::new("the interface cannot be served", error))?;
    builder.build().await.map_err(|error| RuntimeError::new("the bus cannot be reached", error))
}

/// Sends every signal the loop puts in the queue.
async fn emit_signals(connection: zbus::Connection, path: OwnedObjectPath, signals: async_channel::Receiver<Signal>) {
    let emitter = SignalEmitter::new(&connection, path).expect("the object path is valid");
    let mut reported = false;
    while let Ok(signal) = signals.recv().await {
        let sent = match signal.member {
            "ProfileChanged" => Classify::profile_changed(&emitter, &signal.first, &signal.second, signal.stamp).await,
            "SubjectRemoved" => Classify::subject_removed(&emitter, &signal.first, signal.stamp).await,
            "SystemChanged" => Classify::system_changed(&emitter, &signal.second, signal.stamp).await,
            other => {
                log::log(Level::Error, format_args!("{other} is not a signal of the daemon"));
                continue;
            }
        };
        if let Err(error) = sent {
            if !reported {
                log::log_error(Level::Error, "a change cannot be announced; the bus is gone", &error);
                reported = true;
            }
        }
    }
}

/// Watches PID 1's manager for as long as the daemon runs, starting again
/// when the manager stops answering.
async fn follow_system_manager(
    connection: zbus::Connection,
    shared: Arc<Shared>,
    sink: SharedSink,
    stop: Arc<async_channel::Receiver<()>>,
    stopping: Arc<AtomicBool>,
) {
    loop {
        let (local, local_stop) = async_channel::bounded::<()>(1);
        connection.executor().spawn(forward_stop(stop.clone(), local), "wident-stop-units").detach();
        let (ready_shared, ready_key) = (shared.clone(), SYSTEM_MANAGER.to_owned());
        let outcome = wident_providers::systemd::watch(
            connection.clone(),
            wident_model::Manager::System,
            sink.clone(),
            shared.clock.clone(),
            local_stop,
            move || ready_shared.status.resolve(Source::Systemd, &ready_key),
        )
        .await;
        if let Err(error) = outcome {
            shared.status.degrade(Source::Systemd, SYSTEM_MANAGER, format!("PID 1's manager cannot be followed: {error}"));
        }
        if stopping.load(Ordering::Relaxed) {
            return;
        }
        async_io::Timer::after(RECONNECT).await;
    }
}

/// Hands the daemon-wide stop to one round of watching.
async fn forward_stop(stop: Arc<async_channel::Receiver<()>>, local: async_channel::Sender<()>) {
    if stop.recv().await.is_ok() {
        let _ = local.try_send(());
    }
}

/// The daemon's interface.
struct Classify {
    core: Arc<Core>,
    desktop: Arc<Mutex<Option<Arc<DesktopIndex>>>>,
    jobs: Option<JobSink>,
}

#[zbus::interface(name = "io.kleinia.Classify1")]
impl Classify {
    /// Every tracked subject, sorted.
    fn list_subjects(&self) -> Vec<String> {
        lock(&self.core.engine).subjects()
    }

    /// The profile of one subject, as JSON.
    fn get_profile(&self, unit: &str) -> zbus::fdo::Result<String> {
        let profile = lock(&self.core.engine)
            .profile(unit)
            .ok_or_else(|| zbus::fdo::Error::UnknownObject(format!("no such subject: {unit}")))?;
        encode(&profile)
    }

    /// The system-wide state, as JSON.
    fn get_system_state(&self) -> String {
        let state = self.core.system_state(self.core.clock.now_us());
        encode(&state).unwrap_or_else(|error| {
            log::log_error(Level::Error, "the system state cannot be encoded", &error);
            "null".to_owned()
        })
    }

    /// What the daemon did and what it cost.
    fn get_stats(&self) -> HashMap<String, OwnedValue> {
        // The core's own tallies are read under the core's lock, together
        // with the state of its sources.
        let (counts, degraded) = {
            let engine = lock(&self.core.engine);
            let degraded: Vec<String> = engine
                .source_status()
                .iter()
                .filter(|(_, status)| status.health != SourceHealth::Ok)
                .map(|(source, status)| format!("{source}: {}", status.detail))
                .collect();
            (engine.tallies(), degraded)
        };
        let rejected: Vec<String> = lock(&self.core.rules)
            .rejected
            .iter()
            .map(|pack| format!("{}: {}", pack.pack, pack.reason))
            .collect();
        let mut snapshot = self.core.stats.snapshot(self.core.clock.now_us(), &self.core.meter);
        snapshot.fold_core_counts(counts);
        statistics(snapshot, rejected, degraded)
    }

    /// The profile a subject with these identity attributes would have,
    /// as JSON, without looking at anything running. The keys are identity
    /// attributes: `desktop_id`, `flatpak_id`, `unit`, `exe`, `comm` and
    /// the like.
    fn resolve(&self, keys: HashMap<String, String>) -> zbus::fdo::Result<String> {
        let keys: std::collections::BTreeMap<String, String> = keys.into_iter().collect();
        let mut view = wident_rules::identity_view(&keys).map_err(|error| zbus::fdo::Error::InvalidArgs(error.to_string()))?;
        // What the desktop entry says about the application is part of its
        // identity and comes from the file, not from the lookup.
        let desktop = lock(&self.desktop).clone();
        if let (Some(index), Some(desktop_id)) = (desktop.as_ref(), view.get("desktop_id").first().cloned()) {
            if let Some(entry) = index.lookup(&desktop_id) {
                view.set("desktop_category", entry.categories.iter().cloned());
                if let Some(workload) = entry.workload {
                    view.set("workload", [workload]);
                }
            }
        }
        let profile = lock(&self.core.engine).resolve(&view);
        encode(&profile)
    }

    /// Every declared scenario with the id of the pack that declares it, as
    /// `(scenario, pack)` pairs. A scenario declared by several packs has one
    /// pair per pack, and the pairs are in load order. Scenarios a user
    /// declared in their own rules directory are listed like any other; what
    /// they conclude still applies to that user's subjects only.
    fn list_scenarios(&self) -> Vec<(String, String)> {
        lock(&self.core.engine).rules().scenario_declarations()
    }

    /// What the subjects and the system-wide scenario were during the last
    /// `window_ms` milliseconds, as JSON. The window is one minute at least
    /// and one hour at most.
    fn get_history(&self, window_ms: u32) -> zbus::fdo::Result<String> {
        encode(&self.core.history.history(u64::from(window_ms)))
    }

    /// Reads the rule packs and the desktop entries again. Root needs no
    /// permission; every other caller is authorized through polkit's
    /// `io.kleinia.wident.reload` action, which may prompt.
    async fn reload(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::fdo::Result<()> {
        let sender = header.sender().ok_or_else(|| zbus::fdo::Error::AccessDenied("the caller is not known".to_owned()))?;
        let driver = match zbus::fdo::DBusProxy::new(connection).await {
            Ok(driver) => driver,
            Err(error) => return Err(zbus::fdo::Error::Failed(format!("the bus driver cannot be asked who the caller is: {error}"))),
        };
        let uid = match driver.get_connection_unix_user(sender.as_ref().into()).await {
            Ok(uid) => uid,
            Err(error) => {
                return Err(zbus::fdo::Error::AccessDenied(format!("the caller cannot be identified: {error}")))
            }
        };
        let consent = if uid == 0 { Ok(true) } else { ask_polkit(connection, sender.as_str()).await };
        permit(uid, consent)?;
        let jobs = self
            .jobs
            .as_ref()
            .ok_or_else(|| zbus::fdo::Error::NotSupported("nothing can be reloaded now".to_owned()))?;
        let (reply, answer) = async_channel::bounded(1);
        jobs.submit(Job::Reload { reply: Some(reply) })
            .map_err(|_| zbus::fdo::Error::Failed("the daemon is shutting down".to_owned()))?;
        match answer.recv().await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(zbus::fdo::Error::Failed(error)),
            Err(_) => Err(zbus::fdo::Error::Failed("the daemon gave no answer".to_owned())),
        }
    }

    /// The version of the profile format.
    #[zbus(property)]
    fn schema_version(&self) -> u32 {
        SCHEMA_VERSION
    }

    /// A published value of a subject's profile changed.
    #[zbus(signal)]
    pub async fn profile_changed(emitter: &SignalEmitter<'_>, unit: &str, profile: &str, stamp: u64) -> zbus::Result<()>;

    /// A subject ended.
    #[zbus(signal)]
    pub async fn subject_removed(emitter: &SignalEmitter<'_>, unit: &str, stamp: u64) -> zbus::Result<()>;

    /// The system-wide state changed.
    #[zbus(signal)]
    pub async fn system_changed(emitter: &SignalEmitter<'_>, state: &str, stamp: u64) -> zbus::Result<()>;
}

/// Encodes something the daemon publishes.
fn encode<T: serde::Serialize>(value: &T) -> zbus::fdo::Result<String> {
    serde_json::to_string(value).map_err(|error| zbus::fdo::Error::Failed(format!("cannot be encoded: {error}")))
}

/// Whether a caller may reload the rule packs, given who it is and what
/// polkit answered. Root needs no permission. A caller polkit did not
/// authorize — because it refused or because the user dismissed the prompt
/// — is denied; a polkit that cannot be asked at all is a failure, and the
/// reason is part of the answer, since the caller cannot help it.
fn permit(uid: u32, consent: Result<bool, String>) -> zbus::fdo::Result<()> {
    if uid == 0 {
        return Ok(());
    }
    match consent {
        Ok(true) => Ok(()),
        Ok(false) => Err(zbus::fdo::Error::AccessDenied(AUTHORIZATION_REQUIRED.to_owned())),
        Err(reason) => Err(zbus::fdo::Error::Failed(format!("polkit cannot be asked: {reason}"))),
    }
}

/// Asks polkit whether `sender` may reload. `Ok` carries polkit's verdict;
/// `Err` is why there is none.
pub async fn ask_polkit(connection: &zbus::Connection, sender: &str) -> Result<bool, String> {
    let body = authorization_request(sender);
    let reply = connection
        .call_method(
            Some(POLKIT_SERVICE),
            POLKIT_PATH,
            Some(POLKIT_INTERFACE),
            "CheckAuthorization",
            &body,
        )
        .await
        .map_err(|error| format!("the polkit authority cannot be reached: {error}"))?;
    let (authorized, _challenge, _details): (bool, bool, HashMap<String, String>) = reply
        .body()
        .deserialize()
        .map_err(|error| format!("the answer of the polkit authority cannot be read: {error}"))?;
    Ok(authorized)
}

/// The arguments of `CheckAuthorization`, in the order and of the types
/// polkit declares: `((sa{sv})sa{ss}us)`.
type AuthorizationRequest<'a> = (
    (&'static str, HashMap<&'static str, Value<'a>>),
    &'static str,
    HashMap<&'static str, &'static str>,
    u32,
    &'static str,
);

/// The arguments of `CheckAuthorization` in the shape polkit declares it,
/// `((sa{sv})sa{ss}us)`. The subject is a structure: its kind is
/// `"system-bus-name"` and its details name the caller's bus name under
/// `"name"`. The action is `RELOAD_ACTION`, the details are empty, the flag
/// is 1 so that polkit may ask the user, and there is no cancellation id.
fn authorization_request(sender: &str) -> AuthorizationRequest<'_> {
    let mut details: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
    details.insert("name", Value::Str(sender.into()));
    (("system-bus-name", details), RELOAD_ACTION, HashMap::new(), 1, "")
}

/// The figures as the `a{sv}` of `GetStats`.
fn statistics(snapshot: Snapshot, rejected: Vec<String>, degraded: Vec<String>) -> HashMap<String, OwnedValue> {
    let mut stats = HashMap::new();
    let numbers: [(&str, u64); 22] = [
        (stats_key::PROCESS_CPU_TIME_US, snapshot.process_cpu_time_us),
        (stats_key::CHILD_CPU_TIME_US, snapshot.child_cpu_time_us),
        (stats_key::VOLUNTARY_CTX_SWITCHES, snapshot.voluntary_ctxt_switches),
        (stats_key::TIMERS_FIRED, snapshot.timers_fired),
        (stats_key::FILE_READS, snapshot.file_reads),
        (stats_key::FILE_READ_BYTES, snapshot.file_read_bytes),
        (stats_key::SAMPLES, snapshot.samples),
        (stats_key::SAMPLE_FILE_READS, snapshot.sample_file_reads),
        (stats_key::PIDFD_OPENS, snapshot.pidfd_opens),
        (stats_key::DRM_SCANS, snapshot.drm_scans),
        (stats_key::DRM_SAMPLES, snapshot.drm_samples),
        (stats_key::IDENTITY_READS, snapshot.identity_reads),
        (stats_key::IDENTITY_FILE_READS, snapshot.identity_file_reads),
        (stats_key::ENVIRON_READS, snapshot.environ_reads),
        (stats_key::CMDLINE_READS, snapshot.cmdline_reads),
        (stats_key::EVENTS_TOTAL, snapshot.events_total),
        (stats_key::EVALUATIONS, snapshot.evaluations),
        (stats_key::NAME_MATCH_RUNS, snapshot.name_match_runs),
        (stats_key::BEHAVIOUR_MATCH_RUNS, snapshot.behaviour_match_runs),
        (stats_key::SIGNALS_EMITTED, snapshot.signals_emitted),
        (stats_key::UPTIME_US, snapshot.uptime_us),
        (stats_key::PROC_CONN_GAPS, snapshot.procconn_gaps),
    ];
    for (key, number) in numbers {
        put(&mut stats, key, Value::U64(number));
    }
    put(&mut stats, stats_key::SCHEMA_VERSION, Value::U32(snapshot.schema_version));
    put(&mut stats, stats_key::EVENTS_BY_SOURCE, counts_dictionary(&snapshot.events_by_source));
    put(&mut stats, stats_key::EVENTS_BY_KIND, counts_dictionary(&snapshot.events_by_kind));
    put(
        &mut stats,
        stats_key::CONNECTOR_EVENTS_BY_KIND,
        counts_dictionary(&snapshot.connector_events_by_kind),
    );
    put(
        &mut stats,
        stats_key::REJECTED_RULEPACKS,
        strings(rejected),
    );
    put(
        &mut stats,
        stats_key::DEGRADED_SOURCES,
        strings(degraded),
    );
    stats
}

/// A count map as a dictionary whose values are variants. The dictionary's
/// values are variants, so the count goes in as one. A text and a number
/// are what it holds, so this cannot fail; if it did, the figure would be
/// missing and that is said, not left to be noticed.
fn counts_dictionary(counts: &BTreeMap<String, u64>) -> Value<'_> {
    let mut dict = zbus::zvariant::Dict::new(&signature("s"), &signature("v"));
    for (name, count) in counts {
        let key = Value::Str(name.as_str().into());
        let value = Value::Value(Box::new(Value::U64(*count)));
        if let Err(error) = dict.append(key, value) {
            log::log_error(
                Level::Error,
                &format!("the count of {name} cannot be put into the dictionary"),
                &error,
            );
        }
    }
    Value::Dict(dict)
}

/// An array of strings as a variant's value.
fn strings<'a>(items: impl IntoIterator<Item = String>) -> Value<'a> {
    let mut array = zbus::zvariant::Array::new(&signature("s"));
    for item in items {
        array
            .append(Value::Str(item.into()))
            .unwrap_or_else(|error| panic!("a string goes into an array of strings: {error}"));
    }
    Value::Array(array)
}

/// A type code of the D-Bus wire format.
fn signature(text: &'static str) -> zbus::zvariant::Signature {
    text.parse().unwrap_or_else(|error| panic!("the type code {text:?} is valid: {error}"))
}

fn put(stats: &mut HashMap<String, OwnedValue>, key: &str, value: Value<'_>) {
    match value.try_to_owned() {
        Ok(value) => {
            stats.insert(key.to_owned(), value);
        }
        Err(error) => log::log_error(Level::Error, &format!("the figure {key} cannot be put into the dictionary"), &error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{Core, RuleReports};
    use zbus::zvariant::{
        serialized::Context,
        to_bytes_for_signature, LE,
    };
    use crate::stats::Stats;
    use wident_model::{Event, Manager};
    use wident_providers::{clock::MonotonicClock, procfs::InspectReads, ReadMeter};
    use wident_rules::RuleSet;

    /// The interface with the rule set of a daemon that read no pack beyond
    /// the built-in core.
    fn interface(rules: RuleSet) -> Classify {
        Classify {
            core: Arc::new(Core {
                clock: Arc::new(MonotonicClock),
                meter: Arc::new(ReadMeter::new()),
                stats: Arc::new(Stats::start(0)),
                engine: Arc::new(Mutex::new(wident_core::Engine::new(rules))),
                rules: Mutex::new(RuleReports { rejected: Vec::new() }),
                history: crate::history::Log::new(Arc::new(crate::history::WallClock)),
            }),
            desktop: Arc::new(Mutex::new(None)),
            jobs: None,
        }
    }

    #[test]
    fn root_needs_no_permission_to_reload() {
        assert!(permit(0, Ok(false)).is_ok(), "root is let through without asking");
        assert!(permit(0, Err("polkit is not there".to_owned())).is_ok(), "and without polkit");
    }

    #[test]
    fn a_caller_polkit_authorized_may_reload() {
        assert!(permit(1000, Ok(true)).is_ok());
    }

    #[test]
    fn a_caller_polkit_did_not_authorize_is_denied_naming_the_action() {
        match permit(1000, Ok(false)) {
            Err(zbus::fdo::Error::AccessDenied(detail)) => assert_eq!(detail, AUTHORIZATION_REQUIRED),
            other => panic!("a refusal is an access denial, not {other:?}"),
        }
    }

    #[test]
    fn a_polkit_that_cannot_be_asked_is_a_failure_carrying_its_reason() {
        match permit(1000, Err("the authority is not on the bus".to_owned())) {
            Err(zbus::fdo::Error::Failed(detail)) => {
                assert!(detail.contains("the authority is not on the bus"), "{detail}");
            }
            other => panic!("an unreachable polkit is a failure, not {other:?}"),
        }
    }

    #[test]
    fn the_authorization_request_encodes_as_the_signature_polkit_declares() {
        /// The arguments read back from the wire, in polkit's order.
        type Answer<'a> = (
            (String, HashMap<String, Value<'a>>),
            String,
            HashMap<String, String>,
            u32,
            String,
        );
        let body = authorization_request(":1.42");
        let data = to_bytes_for_signature(
            Context::new_dbus(LE, 0),
            "((sa{sv})sa{ss}us)",
            &body,
        )
        .expect("the request has the shape CheckAuthorization declares");
        let ((kind, subject), action, details, flags, cancellation): Answer<'_> = data
            .deserialize_for_signature("((sa{sv})sa{ss}us)")
            .expect("the request reads back as it was written")
            .0;
        assert_eq!(kind, "system-bus-name", "the subject says which kind of subject it is");
        match &subject["name"] {
            Value::Str(name) => assert_eq!(name.as_str(), ":1.42", "the subject names the caller"),
            other => panic!("the subject's name is a string, not {other:?}"),
        }
        assert_eq!(action, RELOAD_ACTION);
        assert_eq!(flags, 1, "the user may be asked");
        assert!(details.is_empty());
        assert!(cancellation.is_empty());
    }

    #[test]
    fn every_declared_scenario_is_listed_with_the_pack_that_declared_it() {
        let (rules, rejected) = RuleSet::builtin();
        assert!(rejected.is_empty(), "{rejected:?}");
        let expected = rules.scenario_declarations();
        let listed = interface(rules).list_scenarios();
        assert!(!listed.is_empty(), "the built-in core pack declares scenarios");
        assert_eq!(listed, expected, "the method answers what the rule set declares");
        for (scenario, pack) in &listed {
            assert!(!scenario.is_empty(), "a scenario has a name");
            assert_eq!(pack, "io.kleinia.core", "the built-in core pack declares it");
        }
    }

    #[test]
    fn the_interface_version_follows_the_schema_version() {
        assert_eq!(SCHEMA_VERSION, 3, "revision and cgroup are part of version 3");
        assert_eq!(interface(RuleSet::builtin().0).schema_version(), SCHEMA_VERSION);
    }

    #[test]
    fn every_figure_comes_out_under_its_key() {
        let stats = Stats::start(1_000);
        stats.count_event(&Event::ManagerUp { manager: Manager::System });
        stats.count_timers(2);
        stats.count_sample(6);
        stats.count_pidfd_open();
        stats.count_drm_scan();
        stats.count_drm_sample();
        stats.count_connector("fork");
        stats.count_connector("exec");
        stats.count_connector("exit");
        stats.count_identity(InspectReads {
            files: 5,
            environ: true,
            cmdline: true,
        });
        let mut snapshot = stats.snapshot(2_000, &ReadMeter::new());
        snapshot.fold_core_counts(wident_core::Tallies {
            evaluations: 9,
            name_match_runs: 7,
            behaviour_match_runs: 5,
        });
        let dictionary = statistics(
            snapshot,
            vec!["p.bad: why".to_owned()],
            vec!["psi: none".to_owned()],
        );
        for key in [
            stats_key::PROCESS_CPU_TIME_US,
            stats_key::CHILD_CPU_TIME_US,
            stats_key::VOLUNTARY_CTX_SWITCHES,
            stats_key::TIMERS_FIRED,
            stats_key::FILE_READS,
            stats_key::FILE_READ_BYTES,
            stats_key::SAMPLES,
            stats_key::SAMPLE_FILE_READS,
            stats_key::PIDFD_OPENS,
            stats_key::DRM_SCANS,
            stats_key::DRM_SAMPLES,
            stats_key::IDENTITY_READS,
            stats_key::IDENTITY_FILE_READS,
            stats_key::ENVIRON_READS,
            stats_key::CMDLINE_READS,
            stats_key::EVENTS_TOTAL,
            stats_key::EVALUATIONS,
            stats_key::NAME_MATCH_RUNS,
            stats_key::BEHAVIOUR_MATCH_RUNS,
            stats_key::EVENTS_BY_SOURCE,
            stats_key::EVENTS_BY_KIND,
            stats_key::CONNECTOR_EVENTS_BY_KIND,
            stats_key::SIGNALS_EMITTED,
            stats_key::REJECTED_RULEPACKS,
            stats_key::DEGRADED_SOURCES,
            stats_key::UPTIME_US,
            stats_key::SCHEMA_VERSION,
        ] {
            assert!(dictionary.contains_key(key), "{key} is missing");
        }
        assert_eq!(dictionary[stats_key::TIMERS_FIRED], Value::U64(2).try_to_owned().expect("a number"));
        assert_eq!(dictionary[stats_key::SAMPLE_FILE_READS], Value::U64(6).try_to_owned().expect("a number"));
        assert_eq!(dictionary[stats_key::PIDFD_OPENS], Value::U64(1).try_to_owned().expect("a number"));
        assert_eq!(dictionary[stats_key::DRM_SCANS], Value::U64(1).try_to_owned().expect("a number"));
        assert_eq!(dictionary[stats_key::DRM_SAMPLES], Value::U64(1).try_to_owned().expect("a number"));
        assert_eq!(dictionary[stats_key::IDENTITY_READS], Value::U64(1).try_to_owned().expect("a number"));
        assert_eq!(dictionary[stats_key::IDENTITY_FILE_READS], Value::U64(5).try_to_owned().expect("a number"));
        assert_eq!(dictionary[stats_key::ENVIRON_READS], Value::U64(1).try_to_owned().expect("a number"));
        assert_eq!(dictionary[stats_key::CMDLINE_READS], Value::U64(1).try_to_owned().expect("a number"));
        assert_eq!(dictionary[stats_key::EVALUATIONS], Value::U64(9).try_to_owned().expect("a number"));
        assert_eq!(dictionary[stats_key::NAME_MATCH_RUNS], Value::U64(7).try_to_owned().expect("a number"));
        assert_eq!(dictionary[stats_key::BEHAVIOUR_MATCH_RUNS], Value::U64(5).try_to_owned().expect("a number"));
        // A dictionary's values are variants, and every count is in it.
        for (key, expected) in [
            (stats_key::EVENTS_BY_SOURCE, vec![("systemd", 1)]),
            (stats_key::EVENTS_BY_KIND, vec![("manager_up", 1)]),
            (
                stats_key::CONNECTOR_EVENTS_BY_KIND,
                vec![("exec", 1), ("exit", 1), ("fork", 1)],
            ),
        ] {
            let Value::Dict(entries) = &*dictionary[key] else {
                panic!("the counts under {key} are a dictionary");
            };
            let listed: Vec<(String, u64)> = entries
                .iter()
                .map(|(name, value)| match (name, value) {
                    (Value::Str(source), Value::Value(count)) => match &**count {
                        Value::U64(count) => (source.to_string(), *count),
                        other => panic!("a count is a number, not {other:?}"),
                    },
                    (name, other) => panic!("the count of {name} is a variant, not {other:?}"),
                })
                .collect();
            let expected: Vec<(String, u64)> = expected.into_iter().map(|(name, count)| (name.to_owned(), count)).collect();
            assert_eq!(listed, expected, "{key}");
        }
        assert_eq!(dictionary[stats_key::UPTIME_US], Value::U64(1_000).try_to_owned().expect("a number"));
        assert_eq!(dictionary[stats_key::SCHEMA_VERSION], Value::U32(SCHEMA_VERSION).try_to_owned().expect("a number"));
        assert_eq!(dictionary.len(), 28, "{dictionary:?}");
    }
}
