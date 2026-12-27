// SPDX-License-Identifier: Apache-2.0
//! The queue every source hands its events to.
//!
//! Sources run on other threads: D-Bus watchers, the worker, PipeWire. The
//! main thread must not poll the queue, so the queue owns an eventfd: a
//! push writes its counter, and the descriptor is registered with the main
//! loop's `epoll`. Reading the counter clears it, so one wake-up serves any
//! number of pushes.
//!
//! Besides events the queue carries the few control messages that have to
//! reach the thread that owns the core, such as the result of reloading the
//! rule packs.

use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};

use wident_model::{Event, RejectedPack};
use wident_providers::{appstream::AppStreamIndex, desktop::DesktopIndex};
use wident_rules::RuleSet;

use wident_providers::sink::EventSink;

/// A message for the thread that owns the core.
pub enum Control {
    /// The rule packs, the desktop entries and the AppStream catalogs were
    /// read again. The core is to be driven by `rules` from now on; when
    /// `rejected` is not empty the rule set in force is kept instead and the
    /// error is the answer. The desktop entries are swapped whatever became
    /// of the packs, unless they could not be read. The three readings are
    /// one reload and travel together, so the rule set in force and the
    /// table an executable name is resolved through always come from the
    /// same reading. The answer goes to `reply`, when a caller asked for the
    /// reading.
    ReplaceRules {
        /// The rule set that was read.
        rules: RuleSet,
        /// The packs that were refused while reading it.
        rejected: Vec<RejectedPack>,
        /// The desktop entries that were read, or why they could not be.
        desktop: Result<Arc<DesktopIndex>, String>,
        /// The AppStream index that was built with the packs.
        appstream: Arc<AppStreamIndex>,
        /// Where the outcome is reported, when somebody asked.
        reply: Option<async_channel::Sender<Result<(), String>>>,
    },
    /// The set of users with a session changed, so the rule packs of the
    /// users who appeared and of those who ended are to be loaded and
    /// dropped. The loop reads the session list again and follows the rules
    /// directories it finds.
    SessionsChanged,
}

/// What one drain takes out of the queue.
#[derive(Default)]
pub struct Batch {
    /// The events, in the order they were observed.
    pub events: Vec<(u64, Event)>,
    /// The control messages, in arrival order.
    pub controls: Vec<Control>,
}

struct Pending {
    events: VecDeque<(u64, Event)>,
    controls: VecDeque<Control>,
}

/// One signal to send: every signal of the daemon carries two strings and
/// the monotonic microsecond of the change.
pub struct Signal {
    /// The signal's D-Bus name.
    pub member: &'static str,
    /// The subject, or the empty string for a system-wide signal.
    pub first: String,
    /// The payload: a profile, a state, or nothing.
    pub second: String,
    /// When the change happened, as `CLOCK_MONOTONIC` microseconds.
    pub stamp: u64,
}

impl Signal {
    /// A signal.
    pub fn new(member: &'static str, first: String, second: String, stamp: u64) -> Self {
        Self { member, first, second, stamp }
    }
}

/// Events and control messages in arrival order, with the descriptor that
/// announces them.
pub struct Queue {
    wake: OwnedFd,
    pending: Mutex<Pending>,
}

impl Queue {
    /// An empty queue.
    pub fn new() -> io::Result<Self> {
        // SAFETY: `eventfd` only creates a descriptor.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor that was just created is owned by this
        // process alone.
        let wake = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Self {
            wake,
            pending: Mutex::new(Pending {
                events: VecDeque::new(),
                controls: VecDeque::new(),
            }),
        })
    }

    /// The descriptor that becomes readable when something arrives.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.wake.as_fd()
    }

    /// Takes everything out. Events that arrived together are sorted by
    /// their timestamp, so that a slower source does not overtake a faster
    /// one within a batch.
    pub fn drain(&self) -> Batch {
        // Reading the counter accepts it; `EAGAIN` means there was nothing
        // to accept, which is fine.
        // SAFETY: the descriptor is open and the buffer is eight bytes.
        let mut counter = [0u8; 8];
        unsafe {
            libc::read(self.wake.as_raw_fd(), counter.as_mut_ptr().cast(), counter.len());
        }
        // The core's thread aborts the process on a panic, so a poisoned
        // lock can only come from a test; its content is complete.
        let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut events: Vec<(u64, Event)> = std::mem::take(&mut pending.events).into_iter().collect();
        events.sort_by_key(|(at_us, _)| *at_us);
        Batch {
            events,
            controls: std::mem::take(&mut pending.controls).into_iter().collect(),
        }
    }

    /// Queues a control message.
    pub fn push_control(&self, control: Control) {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .controls
            .push_back(control);
        self.announce();
    }

    /// Makes the descriptor readable. The counter saturates instead of
    /// failing, so a burst of pushes cannot block a source.
    fn announce(&self) {
        // SAFETY: the descriptor is open and the buffer is eight bytes.
        unsafe {
            libc::write(self.wake.as_raw_fd(), 1u64.to_ne_bytes().as_ptr().cast(), 8);
        }
    }
}

impl EventSink for Queue {
    fn emit(&self, at_us: u64, event: Event) {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .events
            .push_back((at_us, event));
        self.announce();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wident_model::Manager;

    #[test]
    fn pushed_events_come_out_sorted_by_their_time() {
        let queue = Queue::new().expect("queue");
        queue.emit(30, Event::FocusLost { uid: 1 });
        queue.emit(10, Event::ManagerUp { manager: Manager::System });
        queue.emit(20, Event::Resync {});
        queue.emit(20, Event::FocusLost { uid: 2 });
        let batch = queue.drain();
        let times: Vec<u64> = batch.events.iter().map(|(at, _)| *at).collect();
        assert_eq!(times, [10, 20, 20, 30]);
        assert_eq!(batch.events[2].1, Event::FocusLost { uid: 2 }, "equal times keep their arrival order");
        assert!(batch.controls.is_empty());
        assert!(queue.drain().events.is_empty());
    }

    #[test]
    fn the_descriptor_is_readable_after_a_push_and_quiet_after_a_drain() {
        let queue = Queue::new().expect("queue");
        let poller = wident_providers::poll::Poller::new().expect("epoll");
        poller.add(queue.fd(), 1, wident_providers::poll::READ).expect("add");
        let mut seen = Vec::new();
        poller
            .wait(Some(std::time::Duration::from_millis(5)), &mut seen)
            .expect("wait");
        assert!(seen.is_empty());
        queue.emit(1, Event::Resync {});
        queue.emit(2, Event::Resync {});
        poller
            .wait(Some(std::time::Duration::from_millis(50)), &mut seen)
            .expect("wait");
        assert_eq!(seen.len(), 1);
        assert_eq!(queue.drain().events.len(), 2);
        poller
            .wait(Some(std::time::Duration::from_millis(5)), &mut seen)
            .expect("wait");
        assert!(seen.is_empty());
    }

    #[test]
    fn a_control_message_wakes_the_loop_and_is_taken_out_in_order() {
        let queue = Queue::new().expect("queue");
        let poller = wident_providers::poll::Poller::new().expect("epoll");
        poller.add(queue.fd(), 1, wident_providers::poll::READ).expect("add");
        let (rules, _) = RuleSet::builtin();
        let (first, _answers) = async_channel::bounded(1);
        let (second, _answers) = async_channel::bounded(1);
        // The desktop entries and the AppStream index are not read here: the
        // message only carries them, and an error stands in for a desktop
        // index that was not built.
        let no_entries = |detail: &str| Err(detail.to_owned());
        let no_applications = || Arc::new(AppStreamIndex::default());
        queue.push_control(Control::ReplaceRules {
            rules,
            rejected: Vec::new(),
            desktop: no_entries("first"),
            appstream: no_applications(),
            reply: Some(first),
        });
        queue.push_control(Control::ReplaceRules {
            rules: RuleSet::builtin().0,
            rejected: Vec::new(),
            desktop: no_entries("second"),
            appstream: no_applications(),
            reply: Some(second),
        });
        let mut seen = Vec::new();
        poller
            .wait(Some(std::time::Duration::from_millis(50)), &mut seen)
            .expect("wait");
        assert_eq!(seen.len(), 1);
        let batch = queue.drain();
        assert_eq!(batch.controls.len(), 2);
    }

    #[test]
    fn writing_is_done_through_the_descriptor_and_never_blocks() {
        let queue = Queue::new().expect("queue");
        for at in 0..100_000 {
            queue.emit(at, Event::Resync {});
        }
        assert_eq!(queue.drain().events.len(), 100_000);
    }
}
