// SPDX-License-Identifier: Apache-2.0
//! widentd — the daemon of wident, the workload identification layer.
//!
//! The daemon wires the pure decision core to the signal sources and
//! publishes what the core concludes:
//!
//! * One thread owns the core and every pollable descriptor. It waits on a
//!   single `epoll` instance, so an idle system costs no wake-up at all.
//! * A worker thread does the file reads the core asks for.
//! * D-Bus connections run on their own executor threads and hand what they
//!   observe to the main thread through an event queue.
//!
//! # Why the main loop does not use an async reactor
//!
//! A pressure trigger reports through urgent data (`POLLPRI`), and polling
//! a trigger takes its event. An `epoll` descriptor that holds triggers
//! must therefore never be waited on through `poll` or another `epoll`:
//! both make the kernel poll the members, and the firing is lost. The main
//! loop owns the `epoll` instance the triggers live in, and D-Bus stays on
//! async-io elsewhere.
//!
//! # Modes
//!
//! * Live ([`run`]): the sources are the system, the results go to D-Bus
//!   and, with `--record`, to a trace file.
//! * Replay ([`run_replay`], `--source=replay:<trace>`): the sources are a
//!   trace and the clock is the trace's time; the results go to D-Bus as
//!   in live mode.

pub mod dbus;
pub mod history;
pub mod log;
pub mod options;
pub mod queue;
pub mod record;
pub mod replay;
mod rules;
pub mod runtime;
pub mod status;
pub mod stats;
pub mod users;
mod watch;
pub mod worker;

pub use options::{Options, PROGRAM};
pub use replay::run_replay;
pub use runtime::run;
