// SPDX-License-Identifier: Apache-2.0
//! The one `epoll` instance the daemon's event loop waits on.
//!
//! Every descriptor the daemon waits for is registered here directly, with a
//! `u64` key that says what it is. Nothing registered here may itself be an
//! `epoll` descriptor that holds pressure triggers: asking an `epoll`
//! descriptor whether it is ready makes the kernel poll its members, and
//! polling a pressure trigger *is* taking its event, so the firing would be
//! lost before anyone could wait for it. A pressure trigger therefore goes
//! into this instance itself, never into an instance nested in it.
//!
//! An error or a hang-up is always reported, whatever the interest says.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::time::Duration;

/// Interest in reading.
pub const READ: u32 = libc::EPOLLIN as u32;
/// Interest in urgent data, which is how a pressure trigger reports.
pub const PRIORITY: u32 = libc::EPOLLPRI as u32;
/// Interest in writing.
pub const WRITE: u32 = libc::EPOLLOUT as u32;

/// What the wait reported for one registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    /// The key given at registration.
    pub key: u64,
    /// Readable.
    pub readable: bool,
    /// Urgent data.
    pub priority: bool,
    /// Writable.
    pub writable: bool,
    /// The descriptor failed.
    pub failed: bool,
    /// The other end went away.
    pub hung_up: bool,
}

/// The `epoll` instance.
pub struct Poller {
    epfd: OwnedFd,
}

impl Poller {
    /// A new, empty instance.
    pub fn new() -> io::Result<Self> {
        // SAFETY: `epoll_create1` only creates a descriptor.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor that was just created is owned by this
        // process alone and is closed exactly once by `OwnedFd`.
        let epfd = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Self { epfd })
    }

    /// The descriptor of the instance itself, for anything that must wait
    /// on it without going through [`Poller::wait`]. See the module
    /// documentation for why that must not be `poll` or another `epoll`.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.epfd.as_fd()
    }

    /// Starts waiting for `fd` under `key`.
    pub fn add(&self, fd: BorrowedFd<'_>, key: u64, interest: u32) -> io::Result<()> {
        self.control(libc::EPOLL_CTL_ADD, fd, key, interest)
    }

    /// Changes the interest or the key of a registered descriptor.
    pub fn modify(&self, fd: BorrowedFd<'_>, key: u64, interest: u32) -> io::Result<()> {
        self.control(libc::EPOLL_CTL_MOD, fd, key, interest)
    }

    /// Stops waiting for `fd`. A descriptor that is already gone is fine.
    pub fn remove(&self, fd: BorrowedFd<'_>) -> io::Result<()> {
        let mut event = libc::epoll_event { events: 0, u64: 0 };
        // SAFETY: the epoll descriptor is open and `event` is a valid
        // (unused) argument for the removal operation.
        if unsafe { libc::epoll_ctl(self.epfd.as_raw_fd(), libc::EPOLL_CTL_DEL, fd.as_raw_fd(), &mut event) } != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ENOENT) && error.raw_os_error() != Some(libc::EBADF) {
                return Err(error);
            }
        }
        Ok(())
    }

    fn control(&self, op: libc::c_int, fd: BorrowedFd<'_>, key: u64, interest: u32) -> io::Result<()> {
        let mut event = libc::epoll_event { events: interest, u64: key };
        // SAFETY: the epoll descriptor is open, `fd` is an open descriptor of
        // this process, and `event` is filled in.
        if unsafe { libc::epoll_ctl(self.epfd.as_raw_fd(), op, fd.as_raw_fd(), &mut event) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Waits up to `timeout` and replaces `out` with what was reported. An
    /// empty `out` means the time passed without anything to do.
    pub fn wait(&self, timeout: Option<Duration>, out: &mut Vec<Event>) -> io::Result<()> {
        out.clear();
        let timeout_ms: i32 = match timeout {
            None => -1,
            Some(duration) => duration.as_millis().min(i32::MAX as u128) as i32,
        };
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 128];
        loop {
            // SAFETY: `events` is writable for as many entries as passed in.
            let count = unsafe {
                libc::epoll_wait(self.epfd.as_raw_fd(), events.as_mut_ptr(), events.len() as i32, timeout_ms)
            };
            if count < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            for raw in &events[..count as usize] {
                let mask = raw.events;
                out.push(Event {
                    key: raw.u64,
                    readable: mask & READ != 0,
                    priority: mask & PRIORITY != 0,
                    writable: mask & WRITE != 0,
                    failed: mask & libc::EPOLLERR as u32 != 0,
                    hung_up: mask & libc::EPOLLHUP as u32 != 0,
                });
            }
            if (count as usize) < events.len() {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::io::FromRawFd;

    const KEY: u64 = 7;

    /// A descriptor that becomes readable when an eight-byte counter is
    /// written to its other end.
    fn bell() -> (OwnedFd, std::fs::File) {
        // SAFETY: a new eventfd is owned by this process alone.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        assert!(fd >= 0);
        // SAFETY: `fd` was just created, and its duplicate is owned by the
        // returned `File`.
        let read_end = unsafe { OwnedFd::from_raw_fd(fd) };
        let write_end = unsafe { std::fs::File::from_raw_fd(libc::dup(fd)) };
        (read_end, write_end)
    }

    #[test]
    fn a_quiet_instance_times_out_and_reports_nothing() {
        let poller = Poller::new().expect("epoll");
        let (fd, _keep) = bell();
        poller.add(fd.as_fd(), KEY, READ).expect("add");
        let mut seen = Vec::new();
        poller.wait(Some(Duration::from_millis(5)), &mut seen).expect("wait");
        assert!(seen.is_empty());
    }

    #[test]
    fn readiness_carries_the_key_and_the_kind() {
        let poller = Poller::new().expect("epoll");
        let (fd, mut bell) = bell();
        poller.add(fd.as_fd(), KEY, READ | WRITE).expect("add");
        let mut seen = Vec::new();
        poller.wait(Some(Duration::from_millis(50)), &mut seen).expect("wait");
        assert_eq!(
            seen,
            [Event { key: KEY, readable: false, priority: false, writable: true, failed: false, hung_up: false }]
        );
        bell.write_all(&1u64.to_ne_bytes()).expect("ring");
        poller.wait(Some(Duration::from_millis(50)), &mut seen).expect("wait");
        assert_eq!(seen.len(), 1);
        assert!(seen[0].readable && seen[0].writable);
        assert_eq!(seen[0].key, KEY);
    }

    #[test]
    fn a_hang_up_is_reported_whatever_the_interest_and_removal_is_idempotent() {
        let poller = Poller::new().expect("epoll");
        let (read_end, write_end) = std::os::unix::net::UnixStream::pair().expect("pair");
        poller.add(read_end.as_fd(), KEY, WRITE).expect("add");
        // The other end is shut down rather than dropped: the test binary
        // runs other tests beside this one, some of which fork, and a fork
        // copies every open descriptor into the child. While such a child
        // holds the other end, closing it here would not end the socket and
        // epoll would report it writable with no hang-up. Shutting the
        // socket down acts on the socket itself, so it ends the connection
        // whatever else holds a copy of the descriptor.
        write_end.shutdown(std::net::Shutdown::Both).expect("shutdown");
        drop(write_end);
        let mut seen = Vec::new();
        poller.wait(Some(Duration::from_millis(50)), &mut seen).expect("wait");
        assert_eq!(seen.len(), 1);
        assert!(seen[0].hung_up);
        assert!(seen[0].writable);

        poller.remove(read_end.as_fd()).expect("remove");
        poller.remove(read_end.as_fd()).expect("removing twice is harmless");
        drop(read_end);
        // SAFETY: the test only asks for the removal of a number that is
        // not an open descriptor; nothing reads or writes through it.
        poller
            .remove(unsafe { std::os::fd::BorrowedFd::borrow_raw(999_999) })
            .expect("an unknown descriptor is harmless");
        poller.wait(Some(Duration::from_millis(5)), &mut seen).expect("wait");
        assert!(seen.is_empty());
    }

    #[test]
    fn modifying_replaces_the_interest() {
        let poller = Poller::new().expect("epoll");
        let (fd, mut bell) = bell();
        poller.add(fd.as_fd(), KEY, WRITE).expect("add");
        bell.write_all(&1u64.to_ne_bytes()).expect("ring");
        let mut seen = Vec::new();
        poller.wait(Some(Duration::from_millis(20)), &mut seen).expect("wait");
        assert!(seen.iter().all(|event| !event.readable));
        poller.modify(fd.as_fd(), KEY + 1, READ).expect("modify");
        poller.wait(Some(Duration::from_millis(20)), &mut seen).expect("wait");
        assert_eq!(seen.len(), 1);
        assert!(seen[0].readable);
        assert_eq!(seen[0].key, KEY + 1);
    }
}
