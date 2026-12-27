// SPDX-License-Identifier: Apache-2.0
//! The process-events connector: fork, exec and exit as the kernel sees them.
//!
//! # What the kernel sends
//!
//! The kernel's process-events connector announces, for every thread of the
//! system, when it is created, when it calls `execve` and when it ends, along
//! with changes nothing in wident needs (process name, ids, session, tracer,
//! coredump). Each announcement is one datagram of 76 bytes on multicast
//! group 1 of netlink protocol 11 (`NETLINK_CONNECTOR`):
//!
//! * 16 bytes of netlink header, whose type is `NLMSG_DONE`;
//! * 20 bytes of connector header: the routing id, a sequence number, an
//!   acknowledgement number and the length of what follows;
//! * 40 bytes of event block: the kind, the CPU, the kernel's monotonic time
//!   in nanoseconds and 24 bytes whose meaning depends on the kind.
//!
//! The kernel fills these structures in the byte order of the machine; every
//! target wident supports is little-endian.
//!
//! # Subscription
//!
//! [`Connector::subscribe`] creates a non-blocking datagram socket, binds it
//! to group 1 and sends a listen request. The kernel answers a request with a
//! datagram of kind `NONE`, which reaches the caller as
//! [`ProcEvent::Acknowledged`] in the output of [`Connector::drain`]. A
//! refusal to listen is the error [`ProcConnError::ListenRefused`] instead.
//! A requester that is not in the initial user namespace and the initial pid
//! namespace, and a kernel without the connector, answer nothing at all: no
//! confirmation and no event ever arrive, which a caller can only tell by the
//! confirmation staying away.
//!
//! The kernel lets every user bind a socket to this group. A system that
//! forbids it makes the bind fail, which is the error
//! [`ProcConnError::Socket`].
//!
//! # Sequence numbers and lost messages
//!
//! The sequence number in the connector header counts the messages one CPU
//! sent, each CPU on its own. The kernel advances the counter of a CPU for
//! every event generated there, before it decides whether a listener wants
//! that kind. The subscription therefore asks for every kind: a listener that
//! asked for a selection would see a gap for each event the kernel filtered
//! out for it, and a gap means lost messages.
//!
//! [`Connector::drain`] keeps the last number of every CPU. The first datagram
//! of a CPU is taken as the start of its sequence. A later datagram of that
//! CPU whose number is not one more than the previous one means messages were
//! lost, and a [`ProcEvent::Resync`] precedes the event of that datagram.
//! Messages are lost in two ways:
//!
//! * The receive queue of the socket is full. The kernel then marks the
//!   socket with the error `ENOBUFS`, which the next receive returns once and
//!   before it returns any datagram; the connector turns the mark into one
//!   `Resync` and keeps reading. The datagrams kept are then an unbroken
//!   prefix of the stream, so the gap check sees nothing and the mark is the
//!   only sign of the loss.
//! * A send inside the kernel fails, for want of memory. Nothing announces
//!   that; only the gap in the sequence shows it.
//!
//! # What an exit means
//!
//! Every thread that ends is announced, the thread-group leader included. An
//! [`ProcEvent::Exit`] whose `tid` equals `pid` says that the leader thread
//! ended, not that the thread group is gone: the other threads may live on.
//! Whether a thread group is over is what a pid file descriptor says (see
//! [`super::pidfd`]).
//!
//! # Timestamps
//!
//! `at_us` is the kernel's own time of the event, microseconds of
//! `CLOCK_MONOTONIC` truncated from nanoseconds. It never depends on when
//! the daemon gets around to reading.
//!
//! # What is written
//!
//! The two control requests are the only thing this module ever sends: the
//! listen request of [`Connector::subscribe`] and the ignore request a
//! [`Connector`] sends when it is dropped. The second one is needed because
//! the kernel keeps counting a listener after its socket is closed, and goes
//! on preparing an event for every fork, exec and exit of the system until
//! the reboot.

use std::fmt;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

/// Bytes of the netlink header at the start of every datagram.
const NLMSG_HDRLEN: usize = 16;
/// Bytes of the connector header that follows it.
const CN_MSG_LEN: usize = 20;
/// Offset of the event block inside the datagram.
const EVENT_OFFSET: usize = NLMSG_HDRLEN + CN_MSG_LEN;
/// Bytes of the event block up to the end of the 24-byte kind-specific part.
const EVENT_LEN: usize = 40;
/// Offset of the kind-specific part inside the datagram.
const UNION_OFFSET: usize = EVENT_OFFSET + 16;
/// Multicast group of the process-events connector; bit 0 of the group mask.
const PROC_GROUP: u32 = 1;
/// Routing id of the process-events connector: `idx` of the connector header.
const PROC_IDX: u32 = 1;
/// The other half of the routing id: `val` of the connector header.
const PROC_VAL: u32 = 1;
/// The kinds of events, the `what` field of the event block. Each is one bit.
const WHAT_NONE: u32 = 0x0000_0000;
const WHAT_FORK: u32 = 0x0000_0001;
const WHAT_EXEC: u32 = 0x0000_0002;
const WHAT_UID: u32 = 0x0000_0004;
const WHAT_GID: u32 = 0x0000_0040;
const WHAT_SID: u32 = 0x0000_0080;
const WHAT_PTRACE: u32 = 0x0000_0100;
const WHAT_COMM: u32 = 0x0000_0200;
const WHAT_COREDUMP: u32 = 0x4000_0000;
const WHAT_EXIT: u32 = 0x8000_0000;
/// Value of the payload of a control request: start, or stop, receiving.
const MCAST_LISTEN: u32 = 1;
const MCAST_IGNORE: u32 = 2;
/// The acknowledgement number the kernel puts on its answer to a request
/// that carried the acknowledgement number zero.
const ACK_OF_REQUEST: u32 = 1;
/// Receive buffer of the connector. The kernel sends 76 bytes per datagram,
/// so a datagram that fills the buffer is not one this connector decodes.
const RECEIVE_BUFFER: usize = 4096;

/// One observation of the connector, in the state before any judgement.
///
/// [`Connector::drain`] returns these in the order the datagrams arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcEvent {
    /// A thread was created.
    Fork {
        /// Thread-group id of the thread that created it.
        parent: u32,
        /// Thread-group id of the new thread: that of `parent` when the new
        /// thread joined it, a new one otherwise.
        child: u32,
        /// The new thread joined the group of its parent instead of starting
        /// a thread group of its own.
        child_is_thread: bool,
        /// When the kernel created the thread, microseconds of
        /// `CLOCK_MONOTONIC`.
        at_us: u64,
    },
    /// A thread called `execve`. From then on its thread group runs another
    /// program.
    Exec {
        /// Thread-group id of the thread that called `execve`.
        pid: u32,
        /// When the kernel ran the new program, microseconds of
        /// `CLOCK_MONOTONIC`.
        at_us: u64,
    },
    /// A thread ended.
    Exit {
        /// Thread-group id of the thread that ended.
        pid: u32,
        /// The thread that ended. It equals `pid` when the thread was the
        /// leader of its group, which does not mean the group is over; see
        /// the module documentation.
        tid: u32,
        /// When the kernel ended the thread, microseconds of
        /// `CLOCK_MONOTONIC`.
        at_us: u64,
    },
    /// The kernel accepted the listen request; events arrive from now on.
    Acknowledged {
        /// When the kernel accepted it, microseconds of `CLOCK_MONOTONIC`.
        at_us: u64,
    },
    /// Messages were lost, or the connector is not sure its view is complete
    /// any more. Everything before it in the same output is still what the
    /// kernel announced; what happened in between is unknown.
    Resync {},
}

impl ProcEvent {
    /// What kind of event this is: `fork` for a thread group of its own,
    /// `thread` for a thread that joined its parent's group, and otherwise
    /// `exec`, `exit`, `acknowledged` or `resync`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Fork { child_is_thread: false, .. } => "fork",
            Self::Fork { .. } => "thread",
            Self::Exec { .. } => "exec",
            Self::Exit { .. } => "exit",
            Self::Acknowledged { .. } => "acknowledged",
            Self::Resync {} => "resync",
        }
    }
}

/// Why the connector could not be used, or why a datagram could not be
/// decoded.
#[derive(Debug)]
pub enum ProcConnError {
    /// A call on the connector socket failed. `step` says which one.
    Socket {
        /// The call, in words.
        step: &'static str,
        /// What the system reported.
        source: io::Error,
    },
    /// The number of possible CPUs could not be read. The value is what
    /// `sysconf` returned, which is not a usable count.
    CpuCount(libc::c_long),
    /// The datagram holds fewer bytes than one of its three parts needs.
    TooShort {
        /// The part that is cut: the netlink header, the connector header or
        /// the event block.
        part: &'static str,
        /// Bytes there are.
        len: usize,
        /// Bytes the part needs.
        need: usize,
    },
    /// The length in the netlink header is not the length of the datagram.
    DatagramLength {
        /// `nlmsg_len` of the datagram.
        declared: u32,
        /// Bytes the datagram holds.
        len: usize,
    },
    /// The length in the netlink header is not the 36 bytes of headers plus
    /// the data length declared in the connector header.
    InconsistentLengths {
        /// `nlmsg_len` of the datagram.
        nlmsg_len: u32,
        /// `len` of the connector header.
        data_len: u16,
    },
    /// The netlink message is of a type the connector never sends.
    WrongType {
        /// `nlmsg_type` of the datagram.
        nlmsg_type: u16,
    },
    /// The message is addressed to another user of the connector.
    ForeignConnector {
        /// `idx` of the connector header.
        idx: u32,
        /// `val` of the connector header.
        val: u32,
    },
    /// The datagram carries no event kind and is not the answer to a request
    /// either.
    NotAConfirmation {
        /// `ack` of the connector header; an answer to this connector's
        /// request carries 1.
        ack: u32,
    },
    /// The kernel refused the listen request, so no event will ever arrive.
    ListenRefused {
        /// The error number the kernel put in its answer, as a positive
        /// value: 22 for an invalid request, 12 for want of memory.
        errno: u32,
    },
    /// The event is of a kind this connector does not know.
    UnknownKind {
        /// The `what` field of the event block.
        what: u32,
    },
    /// The event names a CPU that cannot exist on this system, which means
    /// the datagram is not shaped the way this connector decodes it.
    ImpossibleCpu {
        /// The `cpu` field of the event block.
        cpu: u32,
        /// Number of possible CPUs of this system.
        possible: usize,
    },
    /// A datagram filled the whole receive buffer, so it was cut by the read.
    Oversize {
        /// Bytes received, equal to the size of the receive buffer.
        len: usize,
    },
}

impl ProcConnError {
    /// The error of the system call that has just failed.
    fn socket(step: &'static str) -> Self {
        Self::Socket {
            step,
            source: io::Error::last_os_error(),
        }
    }
}

impl fmt::Display for ProcConnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Socket { step, source } => write!(f, "{step}: {source}"),
            Self::CpuCount(value) => {
                write!(f, "the number of possible CPUs could not be read, sysconf returned {value}")
            }
            Self::TooShort { part, len, need } => {
                write!(f, "the datagram is too short for the {part}: {len} bytes, {need} needed")
            }
            Self::DatagramLength { declared, len } => write!(
                f,
                "the netlink header declares {declared} bytes but the datagram holds {len}"
            ),
            Self::InconsistentLengths { nlmsg_len, data_len } => write!(
                f,
                "the netlink length {nlmsg_len} is not the 36 bytes of headers plus the {data_len} \
                 bytes of data the connector header declares"
            ),
            Self::WrongType { nlmsg_type } => {
                write!(f, "netlink message type {nlmsg_type} is not the connector's type 3")
            }
            Self::ForeignConnector { idx, val } => write!(
                f,
                "the message is addressed to connector {idx}:{val}, not to the process-events \
                 connector 1:1"
            ),
            Self::NotAConfirmation { ack } => write!(
                f,
                "the datagram carries no event kind and is not an answer to a request either: \
                 such an answer carries ack 1, this one carries {ack}"
            ),
            Self::ListenRefused { errno } => write!(
                f,
                "the kernel refused to send process events: {}",
                io::Error::from_raw_os_error(*errno as i32)
            ),
            Self::UnknownKind { what } => {
                write!(f, "the event kind {what:#010x} is not one this connector knows")
            }
            Self::ImpossibleCpu { cpu, possible } => write!(
                f,
                "the event names cpu {cpu}, but this system has {possible} possible CPUs"
            ),
            Self::Oversize { len } => write!(
                f,
                "a datagram filled the whole {len}-byte receive buffer and was cut by the read"
            ),
        }
    }
}

impl std::error::Error for ProcConnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Socket { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// The kernel's `struct sockaddr_nl`: the address family, two unused bytes,
/// the port id and the mask of multicast groups.
#[repr(C)]
struct NetlinkAddress {
    family: u16,
    pad: u16,
    /// The socket's own port id in a bind request, where zero lets the kernel
    /// pick one; the recipient's port id in a send, where zero is the kernel.
    port_id: u32,
    /// Multicast groups to receive, group 1 being bit 0.
    groups: u32,
}

impl NetlinkAddress {
    /// The address of a socket that belongs to the kernel.
    const KERNEL: Self = Self {
        family: libc::AF_NETLINK as u16,
        pad: 0,
        port_id: 0,
        groups: 0,
    };

    /// The size the system calls expect for the address.
    const LEN: libc::socklen_t = std::mem::size_of::<Self>() as libc::socklen_t;

    /// The address as the generic socket address the system calls take.
    fn as_generic(&self) -> *const libc::sockaddr {
        self as *const Self as *const libc::sockaddr
    }
}

/// The fixed part of one datagram, once its lengths have been checked.
struct Envelope {
    /// Sequence number of the connector header.
    seq: u32,
    /// Acknowledgement number of the connector header.
    ack: u32,
    /// The `what` field of the event block.
    what: u32,
    /// The `cpu` field of the event block.
    cpu: u32,
    /// `timestamp_ns` of the event block, in microseconds.
    at_us: u64,
    /// The 24 bytes of the kind-specific part, as six little-endian words.
    words: [u32; 6],
}

/// Reads a little-endian `u16` at `at`. The two bytes must be within `buf`;
/// every caller has checked the length of the datagram first.
fn u16_at(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([buf[at], buf[at + 1]])
}

/// Reads a little-endian `u32` at `at`. The four bytes must be within `buf`;
/// every caller has checked the length of the datagram first.
fn u32_at(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

/// Checks the shape of a datagram and reads its fixed part.
///
/// A datagram must hold exactly one netlink message: the length in the
/// netlink header is the length of the datagram and of the netlink header,
/// the connector header and the data together. The data must be at least the
/// 40 bytes every event block has; a longer block is accepted, because every
/// field this connector reads lies within the first 40.
fn decode(buf: &[u8]) -> Result<Envelope, ProcConnError> {
    if buf.len() < NLMSG_HDRLEN {
        return Err(ProcConnError::TooShort {
            part: "netlink header",
            len: buf.len(),
            need: NLMSG_HDRLEN,
        });
    }
    let nlmsg_len = u32_at(buf, 0);
    if nlmsg_len as usize != buf.len() {
        return Err(ProcConnError::DatagramLength {
            declared: nlmsg_len,
            len: buf.len(),
        });
    }
    let nlmsg_type = u16_at(buf, 4);
    if nlmsg_type != libc::NLMSG_DONE as u16 {
        return Err(ProcConnError::WrongType { nlmsg_type });
    }
    if buf.len() < EVENT_OFFSET {
        return Err(ProcConnError::TooShort {
            part: "connector header",
            len: buf.len(),
            need: EVENT_OFFSET,
        });
    }
    let data_len = u16_at(buf, EVENT_OFFSET - 4);
    if nlmsg_len != (EVENT_OFFSET + data_len as usize) as u32 {
        return Err(ProcConnError::InconsistentLengths {
            nlmsg_len,
            data_len,
        });
    }
    if (data_len as usize) < EVENT_LEN {
        return Err(ProcConnError::TooShort {
            part: "event block",
            len: data_len as usize,
            need: EVENT_LEN,
        });
    }
    let idx = u32_at(buf, NLMSG_HDRLEN);
    let val = u32_at(buf, NLMSG_HDRLEN + 4);
    if idx != PROC_IDX || val != PROC_VAL {
        return Err(ProcConnError::ForeignConnector { idx, val });
    }

    let timestamp_ns = u64::from_le_bytes([
        buf[EVENT_OFFSET + 8],
        buf[EVENT_OFFSET + 9],
        buf[EVENT_OFFSET + 10],
        buf[EVENT_OFFSET + 11],
        buf[EVENT_OFFSET + 12],
        buf[EVENT_OFFSET + 13],
        buf[EVENT_OFFSET + 14],
        buf[EVENT_OFFSET + 15],
    ]);
    let mut words = [0u32; 6];
    for (index, word) in words.iter_mut().enumerate() {
        *word = u32_at(buf, UNION_OFFSET + index * 4);
    }
    Ok(Envelope {
        seq: u32_at(buf, NLMSG_HDRLEN + 8),
        ack: u32_at(buf, NLMSG_HDRLEN + 12),
        what: u32_at(buf, EVENT_OFFSET),
        cpu: u32_at(buf, EVENT_OFFSET + 4),
        at_us: timestamp_ns / 1000,
        words,
    })
}

/// Turns the fixed part of a datagram into what it means.
///
/// `Ok(None)` is an event of a kind this connector has no use for. The kinds
/// are the `what` values of the kernel's event enumeration: one bit for an
/// event, zero for the answer to a control request. In a fork the four words
/// are the thread and group ids of the parent thread and of the new thread,
/// in that order; in an exec and an exit the first two are the thread id and
/// the thread-group id of the thread it concerns.
fn translate(envelope: &Envelope) -> Result<Option<ProcEvent>, ProcConnError> {
    let at_us = envelope.at_us;
    let [first, second, third, fourth, ..] = envelope.words;
    Ok(Some(match envelope.what {
        WHAT_NONE => {
            if envelope.ack != ACK_OF_REQUEST {
                return Err(ProcConnError::NotAConfirmation { ack: envelope.ack });
            }
            if first != 0 {
                return Err(ProcConnError::ListenRefused { errno: first });
            }
            ProcEvent::Acknowledged { at_us }
        }
        WHAT_FORK => ProcEvent::Fork {
            parent: second,
            child: fourth,
            child_is_thread: third != fourth,
            at_us,
        },
        WHAT_EXEC => ProcEvent::Exec { pid: second, at_us },
        WHAT_EXIT => ProcEvent::Exit {
            pid: second,
            tid: first,
            at_us,
        },
        WHAT_UID | WHAT_GID | WHAT_SID | WHAT_PTRACE | WHAT_COMM | WHAT_COREDUMP => {
            return Ok(None);
        }
        what => return Err(ProcConnError::UnknownKind { what }),
    }))
}

/// Decodes one datagram of the connector.
///
/// `Ok(None)` is an event of a kind this connector has no use for. Every
/// error carries the numbers that make the datagram unusable, and no input
/// makes this function panic. The sequence number of a datagram is not
/// checked here; that needs the history of its CPU, which lives in a
/// [`Connector`].
pub fn parse_datagram(buf: &[u8]) -> Result<Option<ProcEvent>, ProcConnError> {
    translate(&decode(buf)?)
}

/// The last sequence number read for every possible CPU.
#[derive(Debug)]
struct Sequences {
    /// One entry per possible CPU, with the last sequence number read for it
    /// and `None` until the CPU is first heard.
    last: Vec<Option<u32>>,
}

impl Sequences {
    /// No CPU heard yet, for a system with `cpus` possible CPUs.
    fn new(cpus: usize) -> Self {
        Self {
            last: vec![None; cpus],
        }
    }

    /// Records a datagram of `cpu` with the sequence number `seq`, and says
    /// whether messages of that CPU were lost since the previous one. The
    /// first datagram of a CPU is never a loss.
    fn observe(&mut self, cpu: u32, seq: u32) -> Result<bool, ProcConnError> {
        let Some(previous) = self.last.get_mut(cpu as usize) else {
            return Err(ProcConnError::ImpossibleCpu {
                cpu,
                possible: self.last.len(),
            });
        };
        let lost = match previous.replace(seq) {
            None => false,
            Some(last) => last.wrapping_add(1) != seq,
        };
        Ok(lost)
    }
}

/// A subscribed socket of the process-events connector.
///
/// The descriptor is non-blocking; the daemon's event loop waits for it with
/// [`Connector::fd`] and calls [`Connector::drain`] whenever it is readable.
/// An error from `drain` leaves the connector without a usable view: the
/// events already read in that call are not returned, so the caller must
/// drop the connector and subscribe again, or report the source as
/// unavailable.
pub struct Connector {
    socket: OwnedFd,
    sequences: Sequences,
}

impl Connector {
    /// Creates a socket, binds it to multicast group 1 and asks the kernel
    /// for its process events.
    ///
    /// The call does not wait for the kernel's answer; the answer arrives
    /// through [`Connector::drain`]. Every failure, a refused bind included,
    /// is an error.
    pub fn subscribe() -> Result<Self, ProcConnError> {
        let cpus = possible_cpus()?;
        let socket = create_socket()?;
        let address = NetlinkAddress {
            groups: PROC_GROUP,
            ..NetlinkAddress::KERNEL
        };
        // SAFETY: `address` is a fully initialised `NetlinkAddress` that
        // lives for the call, and `LEN` is its size in bytes.
        let bound = unsafe {
            libc::bind(
                socket.as_raw_fd(),
                address.as_generic(),
                NetlinkAddress::LEN,
            )
        };
        if bound < 0 {
            return Err(ProcConnError::socket(
                "binding the process-events socket to multicast group 1",
            ));
        }
        // Only a socket that got its listen request through becomes a
        // `Connector`, so that dropping one always answers a listen.
        send_request(&socket, MCAST_LISTEN)?;
        Ok(Self {
            socket,
            sequences: Sequences::new(cpus),
        })
    }

    /// The descriptor to wait for. It is readable while a datagram is queued
    /// or the kernel marked the socket with `ENOBUFS`.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }

    /// Reads the socket until it is empty and returns what the datagrams
    /// mean, in the order they arrived.
    ///
    /// A sequence gap of a CPU and a pending `ENOBUFS` mark each produce one
    /// [`ProcEvent::Resync`] at the place they are noticed. One lost-message
    /// incident of a full receive queue therefore shows up twice in the usual
    /// case: once when the mark is read, once when the next datagram of the
    /// affected CPU shows the gap.
    pub fn drain(&mut self) -> Result<Vec<ProcEvent>, ProcConnError> {
        let mut events = Vec::new();
        let mut buffer = [0u8; RECEIVE_BUFFER];
        loop {
            // SAFETY: `buffer` is a live array of `buffer.len()` bytes, and
            // the call only writes into it what one datagram holds.
            let received = unsafe {
                libc::recv(
                    self.socket.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    0,
                )
            };
            if received < 0 {
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(libc::EINTR) => continue,
                    Some(libc::EAGAIN) => break,
                    Some(libc::ENOBUFS) => {
                        events.push(ProcEvent::Resync {});
                        continue;
                    }
                    _ => return Err(ProcConnError::Socket {
                        step: "receiving a process event",
                        source: error,
                    }),
                }
            }
            let len = received as usize;
            if len == buffer.len() {
                return Err(ProcConnError::Oversize { len });
            }
            self.absorb(&buffer[..len], &mut events)?;
        }
        Ok(events)
    }

    /// Decodes one datagram, checks its place in the sequence of its CPU and
    /// appends what it means to `events`.
    fn absorb(
        &mut self,
        datagram: &[u8],
        events: &mut Vec<ProcEvent>,
    ) -> Result<(), ProcConnError> {
        let envelope = decode(datagram)?;
        if self.sequences.observe(envelope.cpu, envelope.seq)? {
            events.push(ProcEvent::Resync {});
        }
        if let Some(event) = translate(&envelope)? {
            events.push(event);
        }
        Ok(())
    }
}

impl Drop for Connector {
    fn drop(&mut self) {
        // Closing the socket does not make the kernel stop counting this
        // listener, so the request that does is sent here. A failure has
        // nothing left to be reported to: the socket closes either way.
        let _ = send_request(&self.socket, MCAST_IGNORE);
    }
}

/// Sends a control request to the kernel from the connector socket.
fn send_request(socket: &OwnedFd, operation: u32) -> Result<(), ProcConnError> {
    let request = control_request(operation);
    let step = match operation {
        MCAST_LISTEN => "sending the listen request",
        _ => "sending the ignore request",
    };
    // SAFETY: `request` is a live array of `request.len()` initialised
    // bytes, and `KERNEL` is a fully initialised address that lives for
    // the call, as long as `LEN` says.
    let sent = unsafe {
        libc::sendto(
            socket.as_raw_fd(),
            request.as_ptr().cast(),
            request.len(),
            0,
            NetlinkAddress::KERNEL.as_generic(),
            NetlinkAddress::LEN,
        )
    };
    if sent < 0 {
        return Err(ProcConnError::socket(step));
    }
    Ok(())
}

/// The number of possible CPUs of this system, which is one more than the
/// largest CPU index the kernel can name.
fn possible_cpus() -> Result<usize, ProcConnError> {
    // SAFETY: the call takes a number and only reads a configuration value.
    let count = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) };
    if count <= 0 {
        return Err(ProcConnError::CpuCount(count));
    }
    Ok(count as usize)
}

/// A non-blocking datagram socket of the connector protocol.
fn create_socket() -> Result<OwnedFd, ProcConnError> {
    // SAFETY: the call takes three numbers and only creates a descriptor.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            libc::NETLINK_CONNECTOR,
        )
    };
    if fd < 0 {
        return Err(ProcConnError::socket(
            "creating the process-events socket",
        ));
    }
    // A burst of events — a build, a script that spawns a pipeline — must
    // not overflow the queue between two wake-ups: an overflow costs a
    // resynchronisation over every subject. The largest queue an
    // unprivileged process may have is asked for; the kernel gives what the
    // system's limit allows and no less than the default.
    let wanted: libc::c_int = 4 << 20;
    // SAFETY: `setsockopt` reads the `int` it is given for the length it is
    // given and sets an option of this socket.
    if unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&wanted as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    } < 0
    {
        return Err(ProcConnError::socket(
            "enlarging the receive queue of the process-events socket",
        ));
    }
    // SAFETY: `socket` has just returned this descriptor and nothing else
    // owns it; `fd` is not `-1` here, and `OwnedFd` closes it exactly once.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The 40 bytes of a control request: netlink header, connector header and
/// the four-byte operation.
fn control_request(operation: u32) -> [u8; EVENT_OFFSET + 4] {
    let mut request = [0u8; EVENT_OFFSET + 4];
    let total = request.len() as u32;
    request[..4].copy_from_slice(&total.to_le_bytes());
    request[4..6].copy_from_slice(&(libc::NLMSG_DONE as u16).to_le_bytes());
    request[NLMSG_HDRLEN..NLMSG_HDRLEN + 4].copy_from_slice(&PROC_IDX.to_le_bytes());
    request[NLMSG_HDRLEN + 4..NLMSG_HDRLEN + 8].copy_from_slice(&PROC_VAL.to_le_bytes());
    request[EVENT_OFFSET - 4..EVENT_OFFSET - 2].copy_from_slice(&4u16.to_le_bytes());
    request[EVENT_OFFSET..].copy_from_slice(&operation.to_le_bytes());
    request
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Twenty-one datagrams a host kernel sent after one listen request: the
    /// answer, then forks, execs and exits of shells and their children, in
    /// the order they were read.
    macro_rules! capture {
        ($($name:literal),* $(,)?) => {
            &[$(include_bytes!(concat!(
                "../../../tests/fixtures/procconn/",
                $name
            )) as &[u8]),*]
        };
    }
    const CAPTURE: &[&[u8]] = capture![
        "recv-000.bin", "recv-001.bin", "recv-002.bin", "recv-003.bin",
        "recv-004.bin", "recv-005.bin", "recv-006.bin", "recv-007.bin",
        "recv-008.bin", "recv-009.bin", "recv-010.bin", "recv-011.bin",
        "recv-012.bin", "recv-013.bin", "recv-014.bin", "recv-015.bin",
        "recv-016.bin", "recv-017.bin", "recv-018.bin", "recv-019.bin",
        "recv-020.bin",
    ];

    /// What each captured datagram means. The nanosecond timestamps are
    /// truncated to microseconds; the last exit is that of a thread that was
    /// not the leader of its group.
    const EXPECTED: [Option<ProcEvent>; 21] = [
        Some(ProcEvent::Acknowledged { at_us: 2_234_233_931_005 }),
        Some(ProcEvent::Fork {
            parent: 1_466_525,
            child: 1_466_526,
            child_is_thread: false,
            at_us: 2_234_233_933_906,
        }),
        Some(ProcEvent::Exec { pid: 1_466_526, at_us: 2_234_233_934_246 }),
        Some(ProcEvent::Exit { pid: 1_466_526, tid: 1_466_526, at_us: 2_234_233_936_166 }),
        Some(ProcEvent::Fork {
            parent: 1_466_525,
            child: 1_466_527,
            child_is_thread: false,
            at_us: 2_234_234_084_546,
        }),
        Some(ProcEvent::Exec { pid: 1_466_527, at_us: 2_234_234_085_397 }),
        Some(ProcEvent::Exit { pid: 1_466_527, tid: 1_466_527, at_us: 2_234_234_088_442 }),
        Some(ProcEvent::Exit { pid: 1_466_360, tid: 1_466_360, at_us: 2_234_234_274_590 }),
        Some(ProcEvent::Fork {
            parent: 1_370_159,
            child: 1_466_528,
            child_is_thread: false,
            at_us: 2_234_234_275_127,
        }),
        Some(ProcEvent::Exec { pid: 1_466_528, at_us: 2_234_234_276_863 }),
        Some(ProcEvent::Exit { pid: 1_466_528, tid: 1_466_528, at_us: 2_234_234_278_930 }),
        Some(ProcEvent::Fork {
            parent: 1_370_159,
            child: 1_466_529,
            child_is_thread: false,
            at_us: 2_234_234_279_120,
        }),
        Some(ProcEvent::Exec { pid: 1_466_529, at_us: 2_234_234_279_480 }),
        Some(ProcEvent::Fork {
            parent: 1_981,
            child: 1_466_530,
            child_is_thread: false,
            at_us: 2_234_234_342_967,
        }),
        Some(ProcEvent::Exec { pid: 1_466_530, at_us: 2_234_234_344_110 }),
        Some(ProcEvent::Exit { pid: 1_466_530, tid: 1_466_530, at_us: 2_234_234_346_331 }),
        Some(ProcEvent::Fork {
            parent: 1_981,
            child: 1_466_531,
            child_is_thread: false,
            at_us: 2_234_234_851_754,
        }),
        Some(ProcEvent::Exec { pid: 1_466_531, at_us: 2_234_234_852_367 }),
        Some(ProcEvent::Exit { pid: 1_466_531, tid: 1_466_531, at_us: 2_234_234_855_127 }),
        Some(ProcEvent::Exit { pid: 1_381_823, tid: 1_466_439, at_us: 2_234_235_131_138 }),
        Some(ProcEvent::Fork {
            parent: 1_981,
            child: 1_466_532,
            child_is_thread: false,
            at_us: 2_234_235_358_843,
        }),
    ];

    /// What `parse_datagram` makes of a datagram, with an error reduced to
    /// its message, so that results can be compared.
    fn parsed(buf: &[u8]) -> Result<Option<ProcEvent>, String> {
        parse_datagram(buf).map_err(|error| error.to_string())
    }

    /// Builds a datagram with a valid shape around the given fields.
    fn datagram(
        what: u32,
        cpu: u32,
        seq: u32,
        ack: u32,
        timestamp_ns: u64,
        words: [u32; 6],
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(EVENT_LEN as u32 + EVENT_OFFSET as u32).to_le_bytes());
        buf.extend_from_slice(&(libc::NLMSG_DONE as u16).to_le_bytes());
        buf.extend_from_slice(&[0u8; 2]);
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&PROC_IDX.to_le_bytes());
        buf.extend_from_slice(&PROC_VAL.to_le_bytes());
        buf.extend_from_slice(&seq.to_le_bytes());
        buf.extend_from_slice(&ack.to_le_bytes());
        buf.extend_from_slice(&(EVENT_LEN as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&what.to_le_bytes());
        buf.extend_from_slice(&cpu.to_le_bytes());
        buf.extend_from_slice(&timestamp_ns.to_le_bytes());
        for word in words {
            buf.extend_from_slice(&word.to_le_bytes());
        }
        buf
    }

    /// A copy of a captured datagram with other bytes at `at`.
    fn patched(source: &[u8], at: usize, bytes: &[u8]) -> Vec<u8> {
        let mut buf = source.to_vec();
        buf[at..at + bytes.len()].copy_from_slice(bytes);
        buf
    }

    #[test]
    fn the_captured_datagrams_decode_to_their_events() {
        assert_eq!(CAPTURE.len(), EXPECTED.len());
        for (index, (datagram, expected)) in CAPTURE.iter().zip(EXPECTED).enumerate() {
            assert_eq!(datagram.len(), 76, "capture {index}");
            assert_eq!(parsed(datagram), Ok(expected), "capture {index}");
        }
    }

    #[test]
    fn thread_creation_and_exit_use_the_thread_ids() {
        // A new thread of an existing group: the thread id differs from the
        // group id.
        let fork = datagram(
            WHAT_FORK,
            3,
            9,
            0,
            1_000_999,
            [520_198, 1_466_525, 1_466_526, 1_466_525, 0, 0],
        );
        assert_eq!(
            parsed(&fork),
            Ok(Some(ProcEvent::Fork {
                parent: 1_466_525,
                child: 1_466_525,
                child_is_thread: true,
                at_us: 1_000,
            }))
        );
        let exit = datagram(
            WHAT_EXIT,
            3,
            10,
            0,
            2_000,
            [1_466_439, 1_381_823, 0, u32::MAX, 0, 0],
        );
        assert_eq!(
            parsed(&exit),
            Ok(Some(ProcEvent::Exit {
                pid: 1_381_823,
                tid: 1_466_439,
                at_us: 2,
            }))
        );
    }

    #[test]
    fn kinds_the_connector_does_not_use_are_not_events() {
        for what in [WHAT_UID, WHAT_GID, WHAT_SID, WHAT_PTRACE, WHAT_COMM, WHAT_COREDUMP] {
            let unused = datagram(what, 0, 1, 0, 5, [0; 6]);
            assert_eq!(parsed(&unused), Ok(None), "kind {what:#x}");
        }
    }

    #[test]
    fn the_answer_to_the_listen_request_is_reported() {
        let accepted = datagram(WHAT_NONE, 7, 62_108, 1, 12_345_678, [0; 6]);
        assert_eq!(
            parsed(&accepted),
            Ok(Some(ProcEvent::Acknowledged { at_us: 12_345 }))
        );
    }

    #[test]
    fn the_captured_datagrams_form_an_unbroken_sequence_per_cpu() {
        let mut sequences = Sequences::new(32);
        let mut cpus = Vec::new();
        for (index, datagram) in CAPTURE.iter().enumerate() {
            let envelope = decode(datagram).expect("a captured datagram decodes");
            cpus.push(envelope.cpu);
            assert!(
                !sequences
                    .observe(envelope.cpu, envelope.seq)
                    .expect("a possible CPU"),
                "capture {index} is not a loss"
            );
        }
        // Eight CPUs spoke, several of them for the first time in the middle
        // of the stream, which is not a loss either.
        let mut distinct = cpus.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct, [0, 3, 4, 5, 6, 7, 8, 10]);
    }

    #[test]
    fn a_lost_datagram_is_a_gap_when_its_cpu_speaks_again() {
        // Capture 3 is the exit on cpu 6 between sequence numbers 3765 and
        // 3767; without it the next datagram of cpu 6 is capture 7.
        let mut sequences = Sequences::new(32);
        for (index, datagram) in CAPTURE.iter().enumerate() {
            if index == 3 {
                continue;
            }
            let envelope = decode(datagram).expect("a captured datagram decodes");
            let lost = sequences
                .observe(envelope.cpu, envelope.seq)
                .expect("a possible CPU");
            assert_eq!(lost, index == 7, "capture {index}");
        }
    }

    #[test]
    fn the_sequence_counter_wraps_without_a_report() {
        let mut sequences = Sequences::new(1);
        assert!(!sequences.observe(0, u32::MAX).expect("cpu 0 exists"));
        assert!(!sequences.observe(0, 0).expect("cpu 0 exists"));
        assert!(sequences.observe(0, 2).expect("cpu 0 exists"));
    }

    #[test]
    fn a_cpu_that_cannot_exist_is_an_error() {
        let mut sequences = Sequences::new(1);
        assert_eq!(
            sequences
                .observe(1, 4)
                .expect_err("cpu 1 does not exist")
                .to_string(),
            "the event names cpu 1, but this system has 1 possible CPUs"
        );
    }

    #[test]
    fn truncated_datagrams_name_what_is_missing() {
        assert!(matches!(
            parse_datagram(&[]),
            Err(ProcConnError::TooShort { part: "netlink header", len: 0, need: 16 })
        ));
        assert!(matches!(
            parse_datagram(&CAPTURE[1][..9]),
            Err(ProcConnError::TooShort { part: "netlink header", len: 9, need: 16 })
        ));
        for cut in [17, 36, 40, 60, 75] {
            assert!(
                matches!(
                    parse_datagram(&CAPTURE[1][..cut]),
                    Err(ProcConnError::DatagramLength { declared: 76, len }) if len == cut
                ),
                "cut to {cut} bytes"
            );
        }
    }

    #[test]
    fn lengths_that_disagree_are_errors_naming_both_numbers() {
        // More bytes declared than there are.
        let longer = patched(&CAPTURE[1], 0, &80u32.to_le_bytes());
        assert!(matches!(
            parse_datagram(&longer),
            Err(ProcConnError::DatagramLength { declared: 80, len: 76 })
        ));

        // The connector header announces other data than the netlink header.
        let other_data_len = patched(&CAPTURE[1], EVENT_OFFSET - 4, &39u16.to_le_bytes());
        assert!(matches!(
            parse_datagram(&other_data_len),
            Err(ProcConnError::InconsistentLengths { nlmsg_len: 76, data_len: 39 })
        ));

        // Both agree on an event block that is too short for an event.
        let mut short_block = patched(&CAPTURE[1], EVENT_OFFSET - 4, &36u16.to_le_bytes());
        short_block.truncate(EVENT_OFFSET + 36);
        short_block[..4].copy_from_slice(&((EVENT_OFFSET + 36) as u32).to_le_bytes());
        assert!(matches!(
            parse_datagram(&short_block),
            Err(ProcConnError::TooShort { part: "event block", len: 36, need: 40 })
        ));

        // Both agree on a datagram that ends inside the connector header.
        let mut header_only = patched(&CAPTURE[1], 0, &20u32.to_le_bytes());
        header_only.truncate(20);
        assert!(matches!(
            parse_datagram(&header_only),
            Err(ProcConnError::TooShort { part: "connector header", len: 20, need: 36 })
        ));
    }

    #[test]
    fn a_longer_event_block_still_decodes() {
        let mut longer = patched(&CAPTURE[2], 0, &80u32.to_le_bytes());
        longer.extend_from_slice(&[0u8; 4]);
        longer = patched(&longer, EVENT_OFFSET - 4, &44u16.to_le_bytes());
        assert_eq!(parsed(&longer), Ok(EXPECTED[2]));
    }

    #[test]
    fn foreign_and_unknown_datagrams_are_errors() {
        let wrong_type = patched(&CAPTURE[1], 4, &2u16.to_le_bytes());
        assert!(matches!(
            parse_datagram(&wrong_type),
            Err(ProcConnError::WrongType { nlmsg_type: 2 })
        ));
        let other_idx = patched(&CAPTURE[1], NLMSG_HDRLEN, &2u32.to_le_bytes());
        assert!(matches!(
            parse_datagram(&other_idx),
            Err(ProcConnError::ForeignConnector { idx: 2, val: 1 })
        ));
        let other_val = patched(&CAPTURE[1], NLMSG_HDRLEN + 4, &7u32.to_le_bytes());
        assert!(matches!(
            parse_datagram(&other_val),
            Err(ProcConnError::ForeignConnector { idx: 1, val: 7 })
        ));
        for what in [0x0000_1000u32, 0x0000_0008, 0x2000_0000, 0x0000_0003] {
            let unknown = patched(&CAPTURE[1], EVENT_OFFSET, &what.to_le_bytes());
            assert!(
                matches!(
                    parse_datagram(&unknown),
                    Err(ProcConnError::UnknownKind { what: got }) if got == what
                ),
                "kind {what:#010x}"
            );
        }
        let unanswered = patched(&CAPTURE[1], EVENT_OFFSET, &0u32.to_le_bytes());
        assert!(matches!(
            parse_datagram(&unanswered),
            Err(ProcConnError::NotAConfirmation { ack: 0 })
        ));
    }

    #[test]
    fn a_refused_listen_request_is_an_error_with_the_kernel_number() {
        let refused = datagram(WHAT_NONE, 4, 4265, 1, 99_999, [22, 0, 0, 0, 0, 0]);
        let error =
            parse_datagram(&refused).expect_err("22 is the kernel's invalid-request number");
        assert!(
            matches!(error, ProcConnError::ListenRefused { errno: 22 }),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains("refused to send process events: Invalid argument"),
            "{error}"
        );
    }

    #[test]
    fn error_messages_carry_their_numbers() {
        let cases: Vec<(ProcConnError, Vec<&str>)> = vec![
            (
                ProcConnError::TooShort { part: "event block", len: 32, need: 40 },
                vec!["event block", "32 bytes", "40 needed"],
            ),
            (
                ProcConnError::DatagramLength { declared: 80, len: 76 },
                vec!["declares 80", "holds 76"],
            ),
            (
                ProcConnError::InconsistentLengths { nlmsg_len: 76, data_len: 39 },
                vec!["length 76", "36 bytes", "39"],
            ),
            (ProcConnError::WrongType { nlmsg_type: 2 }, vec!["type 2", "type 3"]),
            (
                ProcConnError::ForeignConnector { idx: 2, val: 1 },
                vec!["connector 2:1", "connector 1:1"],
            ),
            (ProcConnError::NotAConfirmation { ack: 0 }, vec!["ack 1", "carries 0"]),
            (ProcConnError::UnknownKind { what: 0x1000 }, vec!["0x00001000"]),
            (
                ProcConnError::ImpossibleCpu { cpu: u32::MAX, possible: 12 },
                vec!["cpu 4294967295", "12 possible"],
            ),
            (ProcConnError::CpuCount(-1), vec!["sysconf returned -1"]),
            (ProcConnError::Oversize { len: 4096 }, vec!["4096-byte"]),
        ];
        for (error, fragments) in cases {
            let text = error.to_string();
            for fragment in fragments {
                assert!(text.contains(fragment), "{text:?} lacks {fragment:?}");
            }
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn a_failed_call_names_its_step_and_the_system_error() {
        let error = ProcConnError::Socket {
            step: "binding the process-events socket to multicast group 1",
            source: io::Error::from_raw_os_error(libc::EPERM),
        };
        let expected = concat!(
            "binding the process-events socket to multicast group 1",
            ": Operation not permitted (os error 1)"
        );
        assert_eq!(error.to_string(), expected);
        assert_eq!(
            std::error::Error::source(&error)
                .and_then(|source| source.downcast_ref::<io::Error>())
                .and_then(io::Error::raw_os_error),
            Some(libc::EPERM)
        );
    }

    #[test]
    fn control_requests_carry_their_operation() {
        for (operation, text) in [(MCAST_LISTEN, "listen"), (MCAST_IGNORE, "ignore")] {
            let request = control_request(operation);
            assert_eq!(request.len(), 40, "{text} request");
            assert_eq!(u32_at(&request, 0), 40, "{text}: netlink length");
            assert_eq!(
                u16_at(&request, 4),
                libc::NLMSG_DONE as u16,
                "{text}: netlink type"
            );
            assert_eq!(&request[6..16], &[0; 10], "{text}: flags, seq and pid are zero");
            assert_eq!(u32_at(&request, NLMSG_HDRLEN), PROC_IDX, "{text}: idx");
            assert_eq!(u32_at(&request, NLMSG_HDRLEN + 4), PROC_VAL, "{text}: val");
            assert_eq!(
                &request[NLMSG_HDRLEN + 8..EVENT_OFFSET - 4],
                &[0; 8],
                "{text}: seq and ack are zero"
            );
            assert_eq!(u16_at(&request, EVENT_OFFSET - 4), 4, "{text}: data length");
            assert_eq!(&request[EVENT_OFFSET..], &operation.to_le_bytes(), "{text}: operation");
        }
    }

    #[test]
    fn the_netlink_address_is_twelve_bytes() {
        assert_eq!(std::mem::size_of::<NetlinkAddress>(), 12);
        assert_eq!(NetlinkAddress::LEN, 12);
    }

    proptest! {
        #[test]
        fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..200)) {
            let _ = parse_datagram(&bytes);
        }

        #[test]
        fn event_words_are_decoded_as_they_are(
            what in prop_oneof![Just(WHAT_FORK), Just(WHAT_EXEC), Just(WHAT_EXIT)],
            cpu in 0u32..(1 << 20),
            seq in any::<u32>(),
            timestamp_ns in any::<u64>(),
            words in any::<[u32; 6]>(),
        ) {
            let event = parse_datagram(&datagram(what, cpu, seq, 0, timestamp_ns, words));
            let event = event.map_err(|error| error.to_string());
            prop_assert_eq!(event, Ok(Some(match what {
                WHAT_FORK => ProcEvent::Fork {
                    parent: words[1],
                    child: words[3],
                    child_is_thread: words[2] != words[3],
                    at_us: timestamp_ns / 1000,
                },
                WHAT_EXEC => ProcEvent::Exec { pid: words[1], at_us: timestamp_ns / 1000 },
                _ => ProcEvent::Exit { pid: words[1], tid: words[0], at_us: timestamp_ns / 1000 },
            })));
        }

        #[test]
        fn any_cpu_index_is_handled(
            cpus in 1usize..8,
            datagrams in proptest::collection::vec((0u32..12, any::<u32>()), 0..64),
        ) {
            let mut sequences = Sequences::new(cpus);
            for (cpu, seq) in datagrams {
                let result = sequences.observe(cpu, seq);
                // The booleans are bound first: the text of the condition
                // becomes part of the failure message, which takes no braces.
                if (cpu as usize) < cpus {
                    let tracked = matches!(result, Ok(_));
                    prop_assert!(tracked);
                } else {
                    let refused = matches!(
                        result,
                        Err(ProcConnError::ImpossibleCpu { cpu: got, possible })
                            if got == cpu && possible == cpus
                    );
                    prop_assert!(refused);
                }
            }
        }
    }
}
