// SPDX-License-Identifier: Apache-2.0
//! Replaying a trace through the core as fast as it can take it.
//!
//! The sources are the trace: every event is handled at the time it was
//! observed, and the core's timers fire in between, in deadline order. The
//! clock is the trace's time, so whatever depends on time is the replay's.
//! Commands the core issues go nowhere; their answers are in the trace.
//!
//! The D-Bus service runs as in live mode, so that a replay can be
//! inspected from outside: the same methods, the same signals. `Reload` is
//! refused, since there is nothing to reload into a replay.
//!
//! When the trace is exhausted the service stays up until a termination
//! signal arrives, so that the final state can be read.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use wident_core::Engine;
use wident_providers::{clock::Clock, poll::Poller, ReadMeter};
use wident_rules::RuleSet;
use wident_testkit::replay::MAX_STEPS;
use wident_testkit::trace::Record;

use crate::{
    dbus,
    log::{self, Level},
    options::Options,
    runtime::{announce, lock, Core, RuleReports, RuntimeError, Shutdown},
    stats::Stats,
};

/// The trace's time.
struct TraceClock(AtomicU64);

impl Clock for TraceClock {
    fn now_us(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Replays `records` through a fresh core driven by the rule packs of the
/// options, and serves the result until a termination signal arrives.
pub fn run_replay(options: Options, records: Vec<Record>) -> Result<(), RuntimeError> {
    // Before any thread, so that every thread inherits the mask.
    let shutdown = Shutdown::arm().map_err(|error| RuntimeError::new("termination signals cannot be caught", error))?;
    log::set_debug(options.debug);

    let (rules, refused) = RuleSet::load(&options.rule_dirs());
    for pack in &refused {
        log::log(
            Level::Warning,
            format_args!("rule pack {} ({}) is refused: {}", pack.pack, pack.path, pack.reason),
        );
    }
    let clock = Arc::new(TraceClock(AtomicU64::new(0)));
    let engine = Arc::new(Mutex::new(Engine::new(rules)));
    let core = Arc::new(Core {
        clock: clock.clone(),
        meter: Arc::new(ReadMeter::new()),
        stats: Arc::new(Stats::start(0)),
        engine: engine.clone(),
        rules: Mutex::new(RuleReports { rejected: refused }),
        history: crate::history::Log::new(Arc::new(crate::history::WallClock)),
    });
    let desktop = Arc::new(Mutex::new(
        wident_providers::desktop::DesktopIndex::open(None, None, core.meter.clone()).map(Arc::new).ok(),
    ));
    let bus = zbus::block_on(dbus::serve(&options, core.clone(), desktop, None))
        .map_err(|error| RuntimeError::new("the daemon cannot be reached over D-Bus", error))?;
    let outbox = bus.as_ref().and_then(|bus| bus.outbox());

    for record in &records {
        clock.0.store(record.t, Ordering::Relaxed);
        let mut rounds = 0usize;
        while lock(&engine).next_deadline_us().is_some_and(|deadline| deadline <= record.t) {
            let (fired, outputs) = lock(&engine).due_timers(record.t);
            if fired == 0 {
                return Err(RuntimeError::plain(
                    "the core reports a timer due in the past without firing it",
                ));
            }
            core.stats.count_timers(fired);
            announce(&core, outbox.as_ref(), &outputs, record.t);
            rounds += 1;
            if rounds > MAX_STEPS {
                return Err(RuntimeError::plain(format!(
                    "more than {} timers fired before {} us: the core re-arms a timer without end",
                    MAX_STEPS, record.t
                )));
            }
        }
        let outputs = lock(&engine).handle(record.t, record.e.clone());
        core.stats.count_event(&record.e);
        announce(&core, outbox.as_ref(), &outputs, record.t);
    }

    let counts = lock(&engine).counts();
    log::log(
        Level::Info,
        format_args!(
            "replayed {} records in {} us: {} subjects, {} tasks, {} core timers fired",
            records.len(),
            clock.now_us(),
            counts.subjects,
            counts.tasks,
            core.stats.snapshot(0, &core.meter).timers_fired
        ),
    );

    let poller = Poller::new().map_err(|error| RuntimeError::new("the poller cannot be created", error))?;
    poller.add(shutdown.fd(), 1, wident_providers::poll::READ).map_err(|error| RuntimeError::new("the termination signals cannot be watched", error))?;
    let mut seen = Vec::new();
    while seen.is_empty() {
        poller.wait(None, &mut seen).map_err(|error: io::Error| RuntimeError::new("waiting for a termination signal failed", error))?;
    }
    log::log(Level::Info, "termination signal received");
    if let Some(bus) = bus {
        bus.stop();
    }
    Ok(())
}
