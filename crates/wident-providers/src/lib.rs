// SPDX-License-Identifier: Apache-2.0
//! wident-providers — the signal sources of wident.
//!
//! Every module turns one kernel or desktop interface into
//! [`wident_model::Event`]s. The providers never decide anything: they
//! observe, they parse, and they report what they saw, including what they
//! could not see.
//!
//! # Read-only boundary
//!
//! * Files are only read. The single exception is registering a pressure
//! trigger by writing a specification to a `*.pressure` file, which tells the
//! kernel to send a notification and changes no state.
//! * Nothing is traced, no performance counters are used, nothing under
//! `/sys` is written, and no systemd property is set.
//! * No process is started except `rpm` to ask which package owns a file.
//! * Process environments and command lines are read only to extract a fixed
//! list of variables; the command line stays in memory for matching and is
//! never published or recorded.
//!
//! # Shape of a source
//!
//! A source is either a set of functions the daemon calls on its worker
//! thread (reading cgroup files, looking up a desktop entry), or a live
//! object owning a pollable descriptor (the process-events connector, pid
//! file descriptors, pressure triggers, D-Bus connections). Live objects
//! hand what they observe to an [`EventSink`] together with the monotonic
//! microsecond at which it was observed, so that a timestamp never depends on
//! when the main loop gets around to handling it. Every read goes through a
//! [`ReadMeter`], which is how the overhead figures are collected.

pub mod acb;
pub mod appstream;
pub mod cgroup;
pub mod clock;
pub mod desktop;
pub mod drm;
pub mod fs;
pub mod logind;
pub mod pidfd;
pub mod poll;
pub mod pipewire;
pub mod procconn;
pub mod procfs;
pub mod psi;
pub mod rpm;
pub mod session_bus;
pub mod sink;
pub mod stat;
pub mod systemd;

pub use clock::{Clock, MonotonicClock, monotonic_us};
pub use fs::ReadMeter;
pub use sink::EventSink;
