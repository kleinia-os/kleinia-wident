// SPDX-License-Identifier: Apache-2.0
//! Identity of one thread-group leader, read from `/proc/<pid>`.
//!
//! # What is read, and in which order
//!
//! [`inspect`] reads a task in an order that keeps the answer true while
//! the task is being read:
//!
//! 1. The pid file descriptor, when one is asked for. From then on the
//!    kernel cannot hand the pid number to another thread group, whatever
//!    the task does in the meantime.
//! 2. `/proc/<pid>/stat`: the pid, the process name and the start time,
//!    which together are the [`TaskId`]. The pid in the file must be the one
//!    asked for.
//! 3. `/proc/<pid>/exe`: the program the task runs.
//! 4. `/proc/<pid>/cgroup`: the cgroup of the task on the unified hierarchy.
//! 5. `/proc/<pid>/environ`: the environment the task was started with.
//! 6. `/proc/<pid>/cmdline`: the command line the task was started with.
//!
//! # What is kept of the environment
//!
//! The environment is read whole and then cut down to the variables that
//! tell a workload apart: the storefront and sandbox markers `SteamAppId`,
//! `SteamGameId` and `FLATPAK_ID`, the GameMode marker `GAMEMODERUNEXEC`, the
//! container markers `container` and `podman_runtime`, and the launcher
//! markers `UMU_ID`, `GAMEID`, `STORE`, `HEROIC_APP_NAME`,
//! `HEROIC_APP_SOURCE` and `LUTRIS_GAME_UUID`. Nothing else of it is kept,
//! not even as a key. When a variable occurs twice, the first occurrence
//! wins, as it does for `getenv`. An empty value is kept as the empty text;
//! it is the identity layer that makes no id of it.
//!
//! # The command line may hold secrets
//!
//! A command line can carry passwords, tokens and file names that are nobody
//! else's business. `cmdline` is therefore held in memory for matching
//! only: it must never be written to a log, a trace, the bus or any file,
//! and it is gone with the value that holds it. The value of
//! `GAMEMODERUNEXEC` is a command line too, and is treated the same way.
//!
//! # Limits
//!
//! At most one mebibyte of the environment and four kibibytes of the
//! command line are read. A task whose environment is longer than that is
//! reported without the variables that come after the first mebibyte, and a
//! longer command line is reported without the end of its last argument.
//! An environment ends with a zero byte, so an entry cut by the limit is
//! recognised and left out whole.
//!
//! # Tasks that are gone, ended or never were
//!
//! * No thread group exists under the number: none does, or the number is
//!   that of a thread which is not the leader of its group. The result is
//!   `Ok(None)`.
//! * The task goes away while it is read. The result is `Ok(None)`.
//! * The leader thread has ended and no other thread of its group is left.
//!   Such a task does no more work and holds no descriptors, so the result
//!   is `Ok(None)`.
//! * The leader thread has ended while other threads of its group live on.
//!   The task is reported without an executable, an environment or a
//!   command line: all three belonged to the leader's address space, which
//!   is gone.
//! * A kernel thread is reported without an executable, an environment or
//!   a command line.
//!
//! # A task that is in the middle of an `execve`
//!
//! While an `execve` is running, there is a moment at which the kernel has
//! already given the task its new name, its new executable and its command
//! line, and has not yet put the environment into the new address space. In
//! that moment `environ` reads as empty while `cmdline` already reads as the
//! new one. The process-events connector announces an exec from inside that
//! window, so a read taken on the announcement can come back with the new
//! program and no environment at all — which is exactly how a task that has
//! no environment looks, and which would lose the identity markers
//! `SteamAppId`, `UMU_ID` and the other kept variables. A read taken on a
//! fork, or for a task picked from a list, can fall into the same window.
//!
//! An environment that reads as empty is therefore read again, at most eight
//! times with a millisecond between the reads, before the task is reported
//! with no environment. A task that really has no environment cannot be told
//! apart from one whose environment the kernel has not written yet through
//! `/proc`, so it pays the same wait, once per read of it: the wait is
//! bounded and short, and the last read is what the task is reported with.
//!
//! # What a missing permission means
//!
//! Reading the environment, the command line or the executable of a task
//! needs the right to inspect it. Root has that right for every task;
//! another user has it for its own tasks only. Without it the files answer
//! `EACCES` or `EPERM`, and the task is reported without the information:
//! an empty environment, no command line, no executable — and with
//! [`TaskFacts::denied`] set, so that whoever asked can tell a task that
//! has none of it from a task it may not look into, and say so. Every other
//! read error, and every file that cannot be understood, is an error of the
//! whole call.
//!
//! # Counted reads
//!
//! The four files are read through the [`ReadMeter`]. The executable is
//! read with `readlink`, which resolves a link and reads no file, so it is
//! not part of the meter's figures. [`inspect_counted`] also reports how
//! many files the inspection read and whether the environment and the
//! command line were among them.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::stat::{parse_proc_stat, StatParseError};
use wident_model::TaskId;

use crate::fs::ReadMeter;
use crate::pidfd::no_thread_group;

/// Largest environment read: one mebibyte.
const ENVIRON_LIMIT: usize = 1024 * 1024;
/// How long a read of an environment that came back empty waits before the
/// environment is read again.
///
/// The environment is put in place by the very `execve` that announced the
/// exec, so the wait only has to outlast the tail of that system call and
/// the time the task needs to be scheduled again if it was preempted in the
/// middle of it. One millisecond is the smallest slice the scheduler hands
/// out to a runnable task on a loaded machine: its minimum granularity is
/// 0.75 ms.
const ENVIRON_SETTLE: Duration = Duration::from_millis(1);
/// How often the environment is read while it comes back empty: eight reads,
/// seven waits, seven milliseconds at most. A task that execs is runnable
/// throughout that, so it gets a turn well within the window; a longer wait
/// would only put off the report of a task that genuinely has no
/// environment, which cannot be told apart from one whose environment is not
/// written yet.
const ENVIRON_ATTEMPTS: u32 = 8;
/// Largest command line read: four kibibytes.
const CMDLINE_LIMIT: usize = 4096;
/// The only variables of an environment that are kept.
const KEPT_ENVIRONMENT: [&str; 12] = [
    "SteamAppId",
    "SteamGameId",
    "FLATPAK_ID",
    "GAMEMODERUNEXEC",
    "container",
    "podman_runtime",
    "UMU_ID",
    "GAMEID",
    "STORE",
    "HEROIC_APP_NAME",
    "HEROIC_APP_SOURCE",
    "LUTRIS_GAME_UUID",
];

/// What one thread-group leader is.
#[derive(Debug)]
pub struct TaskFacts {
    /// Identity of the task.
    pub task: TaskId,
    /// Process name, at most 15 bytes.
    pub comm: String,
    /// Target of `/proc/<pid>/exe`, without the ` (deleted)` the kernel
    /// appends to the link of a program that was replaced or removed. It is
    /// `None` for a kernel thread, for a leader whose thread has ended, and
    /// when the link may not be read.
    pub exe: Option<String>,
    /// Path of the task's cgroup on the unified hierarchy, as it appears in
    /// `/proc/<pid>/cgroup`.
    pub cgroup: String,
    /// The variables kept out of the environment, by name. Empty when there
    /// are none and when the environment could not be read.
    pub env: BTreeMap<String, String>,
    /// The command line with its separating zero bytes replaced by spaces.
    /// `None` when there is none and when it could not be read. It may hold
    /// secrets and is never to leave memory; see the module documentation.
    pub cmdline: Option<String>,
    /// Whether the environment, the command line or the executable was left
    /// out because the reader may not inspect the task. Nothing of the kind
    /// was left out when it is `false`.
    pub denied: bool,
    /// The pid file descriptor the task was pinned with while it was read,
    /// when one was asked for. Keeping it open keeps the pid number
    /// reserved; it becomes readable once the thread group has ended.
    pub pidfd: Option<OwnedFd>,
}

/// What one inspection read through the [`ReadMeter`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct InspectReads {
    /// Files read, the executable's link not counted, as everywhere.
    pub files: u64,
    /// Whether the environment was read.
    pub environ: bool,
    /// Whether the command line was read.
    pub cmdline: bool,
}

/// Why a task could not be read.
#[derive(Debug)]
pub enum InspectError {
    /// The pid file descriptor could not be opened, although a thread group
    /// exists under that number.
    Pidfd {
        /// The pid that was asked for.
        pid: u32,
        /// What the system reported.
        source: io::Error,
    },
    /// A file of the task could not be read for a reason other than the task
    /// being gone, or the reader lacking a right that is done without.
    Read {
        /// The pid that was asked for.
        pid: u32,
        /// The entry below `/proc/<pid>`, such as `stat` or `environ`.
        file: &'static str,
        /// What the system reported.
        source: io::Error,
    },
    /// `/proc/<pid>/stat` could not be understood.
    Stat {
        /// The pid that was asked for.
        pid: u32,
        /// What is wrong with the line.
        source: StatParseError,
    },
    /// `/proc/<pid>` holds another task than the one asked for, which can
    /// only happen when the pid number was handed on in between.
    PidMismatch {
        /// The pid that was asked for.
        requested: u32,
        /// The pid the file names.
        read: u32,
    },
    /// `/proc/<pid>/cgroup` has no line for the unified hierarchy, so the
    /// task's cgroup cannot be named.
    NoUnifiedCgroup {
        /// The pid that was asked for.
        pid: u32,
    },
}

impl InspectError {
    /// Whether the task no longer exists, which is the case for exactly two
    /// system errors: `ESRCH`, no task has that number, and `ENOENT`, an
    /// entry below `/proc/<pid>` that is not there any more. A missing
    /// permission, a malformed file and a pid file descriptor that could not
    /// be opened for any other reason are not a task that is gone.
    pub fn is_gone(&self) -> bool {
        let source = match self {
            Self::Pidfd { source, .. } | Self::Read { source, .. } => source,
            _ => return false,
        };
        matches!(
            source.raw_os_error(),
            Some(libc::ESRCH) | Some(libc::ENOENT)
        )
    }
}

impl fmt::Display for InspectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pidfd { pid, source } => {
                write!(f, "opening a pid file descriptor of pid {pid}: {source}")
            }
            Self::Read { pid, file, source } => {
                write!(f, "reading /proc/{pid}/{file}: {source}")
            }
            Self::Stat { pid, source } => write!(
                f,
                "the line of /proc/{pid}/stat is not understood: {source}"
            ),
            Self::PidMismatch {
                requested,
                read,
            } => write!(f, "/proc/{requested} holds the task with pid {read}"),
            Self::NoUnifiedCgroup { pid } => write!(
                f,
                "/proc/{pid}/cgroup has no line for the unified hierarchy"
            ),
        }
    }
}

impl std::error::Error for InspectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Pidfd { source, .. } | Self::Read { source, .. } => Some(source),
            Self::Stat { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Reads what one thread-group leader is.
///
/// `pid` must be the id of a thread group. The result is `None` when no
/// thread group exists under that number, when the task goes away while it
/// is read, and when its leader thread has ended and nothing else is left
/// of its group; the module documentation lists the other cases that shape
/// the result.
///
/// With `open_pidfd` the pid file descriptor is opened first, so the pid
/// number cannot be handed to another thread group during the read, and the
/// descriptor is returned with the facts. Without it the read is not
/// protected against that, and nothing is returned to watch the task with.
///
/// An environment that reads as empty is read again for a short, bounded
/// while, since a task that has just exec'd may not have it in place yet; the
/// module documentation says how long and why.
///
/// Use [`inspect_counted`] to also learn what the inspection read.
pub fn inspect(
    pid: u32,
    meter: &ReadMeter,
    open_pidfd: bool,
) -> Result<Option<TaskFacts>, InspectError> {
    inspect_counted(pid, meter, open_pidfd).0
}

/// Reads what one thread-group leader is, as [`inspect`] does, and reports
/// beside the result what the inspection read: how many files it went
/// through, and whether the environment and the command line were among
/// them. A task that turned out to be gone is counted too, with the reads
/// it took before it went, and an environment that was read again while it
/// came back empty is counted for every read it took.
pub fn inspect_counted(
    pid: u32,
    meter: &ReadMeter,
    open_pidfd: bool,
) -> (Result<Option<TaskFacts>, InspectError>, InspectReads) {
    let mut reads = InspectReads::default();
    let outcome = inspect_into(pid, meter, open_pidfd, &mut reads);
    (outcome, reads)
}

/// [`inspect`] with the reads the inspection makes written into `reads`.
fn inspect_into(
    pid: u32,
    meter: &ReadMeter,
    open_pidfd: bool,
    reads: &mut InspectReads,
) -> Result<Option<TaskFacts>, InspectError> {
    let directory = PathBuf::from(format!("/proc/{pid}"));

    let pidfd = if open_pidfd {
        match crate::pidfd::open_pidfd(pid) {
            Ok(pidfd) => Some(pidfd),
            Err(error) if no_thread_group(&error) => return Ok(None),
            Err(source) => return Err(InspectError::Pidfd { pid, source }),
        }
    } else {
        None
    };

    let Some(stat_line) = read_entry(meter, &directory, pid, "stat", reads)? else {
        return Ok(None);
    };
    let stat = parse_proc_stat(&stat_line).map_err(|source| InspectError::Stat { pid, source })?;
    if stat.pid != pid {
        return Err(InspectError::PidMismatch {
            requested: pid,
            read: stat.pid,
        });
    }
    if group_has_ended(&stat_line, pid)? {
        return Ok(None);
    }

    let mut denied = false;
    let exe = match std::fs::read_link(directory.join("exe")) {
        Ok(target) => Some(executable(&target)),
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => None,
        Err(error) if forbidden(&error) => {
            denied = true;
            None
        }
        Err(source) => {
            return Err(InspectError::Read {
                pid,
                file: "exe",
                source,
            });
        }
    };

    let Some(cgroup) = read_entry(meter, &directory, pid, "cgroup", reads)? else {
        return Ok(None);
    };
    let cgroup = unified_cgroup(&cgroup).ok_or(InspectError::NoUnifiedCgroup { pid })?;

    let env = match environ_text(|| {
        let text = meter.read(&directory.join("environ"), ENVIRON_LIMIT)?;
        reads.files += 1;
        reads.environ = true;
        Ok(text)
    }) {
        Ok(text) => filter_environ(&text),
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
        Err(error) if forbidden(&error) => {
            denied = true;
            BTreeMap::new()
        }
        Err(error) if not_readable(&error) => BTreeMap::new(),
        Err(source) => {
            return Err(InspectError::Read {
                pid,
                file: "environ",
                source,
            });
        }
    };

    let cmdline = match meter.read(&directory.join("cmdline"), CMDLINE_LIMIT) {
        Ok(text) => {
            reads.files += 1;
            reads.cmdline = true;
            command_line(&text)
        }
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
        Err(error) if forbidden(&error) => {
            denied = true;
            None
        }
        Err(error) if not_readable(&error) => None,
        Err(source) => {
            return Err(InspectError::Read {
                pid,
                file: "cmdline",
                source,
            });
        }
    };

    Ok(Some(TaskFacts {
        task: stat.task_id(),
        comm: stat.comm,
        exe,
        cgroup,
        env,
        cmdline,
        denied,
        pidfd,
    }))
}

/// Reads an entry of `/proc/<pid>` whole. `None` means the entry does not
/// exist, which for a task that was there a moment ago means the task is
/// gone.
fn read_entry(
    meter: &ReadMeter,
    directory: &Path,
    pid: u32,
    file: &'static str,
    reads: &mut InspectReads,
) -> Result<Option<Vec<u8>>, InspectError> {
    match meter.read_small(&directory.join(file)) {
        Ok(bytes) => {
            reads.files += 1;
            Ok(Some(bytes))
        }
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Ok(None),
        Err(source) => Err(InspectError::Read { pid, file, source }),
    }
}

/// The whole text of an environment, read again while it comes back empty.
///
/// `read` is one read of `/proc/<pid>/environ`. An empty text is read again,
/// at most [`ENVIRON_ATTEMPTS`] times with [`ENVIRON_SETTLE`] in between: a
/// task that has just exec'd shows an empty environment until the kernel has
/// put it into the new address space, and only a text that is empty at all
/// is read again, so an environment whose every value is empty text is not
/// waited for. A read that fails is not read again: a failure is not an
/// environment that is not there yet.
fn environ_text(mut read: impl FnMut() -> io::Result<Vec<u8>>) -> io::Result<Vec<u8>> {
    let mut attempt = 1;
    loop {
        let text = read()?;
        if !text.is_empty() || attempt == ENVIRON_ATTEMPTS {
            return Ok(text);
        }
        std::thread::sleep(ENVIRON_SETTLE);
        attempt += 1;
    }
}

/// Whether a failed read means the reader may not inspect the task.
fn forbidden(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EACCES) | Some(libc::EPERM))
}

/// Whether a failed read of the environment or the command line means the
/// information is not to be had, rather than that something broke:
///
/// * `EACCES` and `EPERM`: the reader may not inspect the task;
/// * `ESRCH`: the task has no address space to read from, being a kernel
///   thread or a leader whose own thread has ended.
fn not_readable(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EACCES) | Some(libc::EPERM) | Some(libc::ESRCH)
    )
}

/// The cgroup path on the unified hierarchy: the text that follows `0::` on
/// the first line that starts with it, or `None` when there is no such
/// line. The other lines name the cgroups of the legacy hierarchies, which a
/// system may have beside the unified one.
fn unified_cgroup(text: &[u8]) -> Option<String> {
    text.split(|&byte| byte == b'\n')
        .filter_map(|line| line.strip_prefix(b"0::"))
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .next()
}

/// The kept variables of an environment, by name.
///
/// The environment is the one the task was started with, as `execve`
/// received it: entries separated by zero bytes, each a name, an equals sign
/// and a value. An entry without an equals sign is skipped, and so is an
/// entry that was cut, which the text shows by not ending with a zero byte.
fn filter_environ(text: &[u8]) -> BTreeMap<String, String> {
    let mut kept = BTreeMap::new();
    for entry in text[..complete_len(text)]
        .split(|&byte| byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let Some(equals) = entry.iter().position(|&byte| byte == b'=') else {
            continue;
        };
        let name = &entry[..equals];
        if !KEPT_ENVIRONMENT
            .iter()
            .any(|kept| kept.as_bytes() == name)
        {
            continue;
        }
        kept.entry(String::from_utf8_lossy(name).into_owned())
            .or_insert_with(|| String::from_utf8_lossy(&entry[equals + 1..]).into_owned());
    }
    kept
}

/// The length up to which every entry of an environment is complete: up to
/// the last zero byte, which ends the last complete entry. A text without a
/// zero byte holds no complete entry.
fn complete_len(text: &[u8]) -> usize {
    text.iter().rposition(|&byte| byte == 0).unwrap_or(0)
}

/// The command line with its zero-byte separators replaced by spaces. The
/// zero bytes that only pad the line after the last argument are dropped. A
/// task without arguments has no command line.
fn command_line(text: &[u8]) -> Option<String> {
    let end = text
        .iter()
        .rposition(|&byte| byte != 0)
        .map_or(0, |last| last + 1);
    let arguments = &text[..end];
    if arguments.is_empty() {
        return None;
    }
    let mut spaced = arguments.to_vec();
    for byte in &mut spaced {
        if *byte == 0 {
            *byte = b' ';
        }
    }
    Some(String::from_utf8_lossy(&spaced).into_owned())
}

/// The program a task runs, from the target of its `exe` link. The kernel
/// appends ` (deleted)` when the program was replaced or removed after the
/// task started it; the suffix is removed so that the path compares equal
/// to the one read before the replacement.
fn executable(target: &Path) -> String {
    let text = target.to_string_lossy();
    text.strip_suffix(" (deleted)").unwrap_or(text.as_ref()).to_owned()
}

/// Whether the thread-group leader that a `/proc/<pid>/stat` line describes
/// has ended and no other thread of its group is left.
///
/// The line is split the way `parse_proc_stat` splits it, after the last
/// closing parenthesis of the process name. The first field after it is the
/// state and the eighteenth is the number of threads of the group, the
/// leader included while it is a zombie.
fn group_has_ended(stat_line: &[u8], pid: u32) -> Result<bool, InspectError> {
    let Some(close) = stat_line.iter().rposition(|&byte| byte == b')') else {
        return Err(InspectError::Stat {
            pid,
            source: StatParseError::NoCommEnd,
        });
    };
    let mut fields = stat_line[close + 1..]
        .split(|&byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty());
    let state = fields.next().and_then(|field| field.first()).copied();
    let threads = fields
        .nth(16)
        .and_then(|field| std::str::from_utf8(field).ok())
        .and_then(|field| field.parse::<u32>().ok());
    let (Some(state), Some(threads)) = (state, threads) else {
        return Err(InspectError::Stat {
            pid,
            source: StatParseError::BadField {
                field: "num_threads",
                reason: "not a number",
            },
        });
    };
    // Z is a zombie, X and x a task that is being released.
    Ok(matches!(state, b'Z' | b'X' | b'x') && threads <= 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn only_a_refusal_to_inspect_is_said_to_be_one() {
        for errno in [libc::EACCES, libc::EPERM] {
            let refusal = io::Error::from_raw_os_error(errno);
            assert!(forbidden(&refusal));
            assert!(not_readable(&refusal));
        }
        // A task without an address space is no refusal, and a broken read
        // is neither: it is an error of the whole call.
        let no_address_space = io::Error::from_raw_os_error(libc::ESRCH);
        assert!(!forbidden(&no_address_space));
        assert!(not_readable(&no_address_space));
        let broken = io::Error::from_raw_os_error(libc::EIO);
        assert!(!forbidden(&broken));
        assert!(!not_readable(&broken));
    }

    /// Real `/proc/<pid>/stat` of a shell that had just run `grep`.
    const STAT: &[u8] = include_bytes!("../../../tests/fixtures/proc/stat.txt");
    /// Real `/proc/<pid>/stat` of two kernel threads.
    const KTHREADS: &[u8] = include_bytes!("../../../tests/fixtures/proc/stat-kthreads.txt");
    /// Real `/proc/<pid>/cgroup` of a task in a login session.
    const CGROUP: &[u8] = include_bytes!("../../../tests/fixtures/proc/cgroup");

    /// The real line of the shell with other values for its state and its
    /// number of threads.
    fn shell_line(state: &[u8], threads: &[u8]) -> Vec<u8> {
        let close = STAT.iter().rposition(|&byte| byte == b')').unwrap();
        let mut fields: Vec<&[u8]> = STAT[close + 1..]
            .split(|&byte| byte == b' ')
            .filter(|field| !field.is_empty())
            .collect();
        assert_eq!(fields[0], b"R", "the shell was running");
        assert_eq!(fields[17], b"1", "the shell had one thread");
        fields[0] = state;
        fields[17] = threads;
        let mut line = STAT[..=close].to_vec();
        for field in fields {
            line.push(b' ');
            line.extend_from_slice(field);
        }
        line
    }

    #[test]
    fn the_real_cgroup_line_gives_the_unified_path() {
        assert_eq!(
            unified_cgroup(CGROUP),
            Some("/user.slice/user-1000.slice/session-19.scope".to_owned())
        );
    }

    #[test]
    fn the_unified_line_is_found_among_legacy_ones() {
        // The unified line is not the first one: the hierarchies that are
        // not the unified one have their lines too.
        let hybrid = concat!(
            "12:pids:/user.slice/user-1000.slice/user@1000.service\n",
            "11:memory:/user.slice/user-1000.slice/user@1000.service\n",
            "0::/user.slice/user-1000.slice/user@1000.service",
            "/app.slice/app-gnome-org.gnome.Nautilus-4242.scope\n",
            "10:cpu:/user.slice\n",
        );
        assert_eq!(
            unified_cgroup(hybrid.as_bytes()),
            Some(concat!(
                "/user.slice/user-1000.slice/user@1000.service",
                "/app.slice/app-gnome-org.gnome.Nautilus-4242.scope"
            )
            .to_owned())
        );
        let legacy_only = b"12:pids:/user.slice\n11:memory:/user.slice/user-1000.slice\n";
        assert_eq!(unified_cgroup(legacy_only), None);
        assert_eq!(unified_cgroup(b""), None);
    }

    #[test]
    fn the_root_cgroup_is_a_slash() {
        assert_eq!(unified_cgroup(b"0::/\n"), Some("/".to_owned()));
    }

    #[test]
    fn an_environment_that_is_not_there_yet_is_read_again() {
        // The first two reads are the empty answer of a task that has just
        // exec'd; the third is the environment the kernel put in place.
        let mut answers = [b"".to_vec(), b"".to_vec(), b"UMU_ID=\0".to_vec()].into_iter();
        let mut reads = 0;
        let text = environ_text(|| {
            reads += 1;
            Ok(answers.next().expect("no more answers were asked for"))
        })
        .expect("the environment is read");
        assert_eq!(text, b"UMU_ID=\0");
        assert_eq!(reads, 3);

        // A text that is there is not read a second time.
        let mut reads = 0;
        environ_text(|| {
            reads += 1;
            Ok(b"STORE=steam\0".to_vec())
        })
        .expect("the environment is read");
        assert_eq!(reads, 1);

        // An environment whose every value is empty text is there: it is
        // kept as it is and not waited for.
        let mut reads = 0;
        let text = environ_text(|| {
            reads += 1;
            Ok(b"UMU_ID=\0STORE=\0".to_vec())
        })
        .expect("the environment is read");
        assert_eq!(text, b"UMU_ID=\0STORE=\0");
        assert_eq!(reads, 1);
    }

    #[test]
    fn a_task_without_an_environment_is_read_a_bounded_number_of_times() {
        // A task that really has no environment cannot be told apart from
        // one whose environment is not written yet, so the reads run out
        // instead of waiting for ever, and the last read is the answer.
        let mut reads = 0;
        let text = environ_text(|| {
            reads += 1;
            Ok(Vec::new())
        })
        .expect("no environment is an answer");
        assert!(text.is_empty());
        assert_eq!(reads, ENVIRON_ATTEMPTS);
    }

    #[test]
    fn a_failed_read_of_the_environment_is_not_read_again() {
        // A read that breaks is not an environment that is not there yet:
        // reading it again would turn a fault into a task without one.
        let mut reads = 0;
        let error = environ_text(|| {
            reads += 1;
            Err(io::Error::from_raw_os_error(libc::EIO))
        })
        .expect_err("a broken read is an error");
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        assert_eq!(reads, 1);
    }

    #[test]
    fn only_the_whitelisted_variables_are_kept() {
        let environment = concat!(
            "PATH=/usr/bin\0HOME=/home/nobody\0SteamAppId=440\0SteamGameId=440\0",
            "FLATPAK_ID=org.gnome.Nautilus\0GAMEMODERUNEXEC=/usr/bin/gamescope -- -- \0",
            "container=podman\0podman_runtime=/usr/bin/crun\0SteamAppId=570\0",
            "UMU_ID=umu-1091500\0GAMEID=umu-1091500\0STORE=steam\0",
            "HEROIC_APP_NAME=Cyberpunk 2077\0HEROIC_APP_SOURCE=gog\0",
            "LUTRIS_GAME_UUID=2f2e8ae4-1d6e-4a0f-9e4c-3c6a1d2b9f10\0",
            "BROKEN\0=empty-name\0LD_PRELOAD=/tmp/evil.so\0XDG_SESSION_TYPE=wayland\0",
        );
        let kept = filter_environ(environment.as_bytes());
        let expected = BTreeMap::from([
            ("SteamAppId".to_owned(), "440".to_owned()),
            ("SteamGameId".to_owned(), "440".to_owned()),
            ("FLATPAK_ID".to_owned(), "org.gnome.Nautilus".to_owned()),
            ("GAMEMODERUNEXEC".to_owned(), "/usr/bin/gamescope -- -- ".to_owned()),
            ("container".to_owned(), "podman".to_owned()),
            ("podman_runtime".to_owned(), "/usr/bin/crun".to_owned()),
            ("UMU_ID".to_owned(), "umu-1091500".to_owned()),
            ("GAMEID".to_owned(), "umu-1091500".to_owned()),
            ("STORE".to_owned(), "steam".to_owned()),
            ("HEROIC_APP_NAME".to_owned(), "Cyberpunk 2077".to_owned()),
            ("HEROIC_APP_SOURCE".to_owned(), "gog".to_owned()),
            (
                "LUTRIS_GAME_UUID".to_owned(),
                "2f2e8ae4-1d6e-4a0f-9e4c-3c6a1d2b9f10".to_owned(),
            ),
        ]);
        assert_eq!(kept, expected);
    }

    #[test]
    fn an_empty_value_is_kept_and_an_empty_environment_stays_empty() {
        assert_eq!(
            filter_environ(b"FLATPAK_ID=\0"),
            BTreeMap::from([("FLATPAK_ID".to_owned(), String::new())])
        );
        assert!(filter_environ(b"").is_empty());
    }

    #[test]
    fn a_cut_environment_leaves_out_the_last_entry() {
        // The last entry has no terminating zero byte, so it was cut.
        let cut = b"SteamAppId=440\0FLATPAK_ID=org.gno";
        assert_eq!(
            filter_environ(cut),
            BTreeMap::from([("SteamAppId".to_owned(), "440".to_owned())])
        );
        assert!(filter_environ(b"SteamAppId=440").is_empty());
    }

    #[test]
    fn this_process_environment_is_cut_down_to_the_whitelisted_variables() {
        let environment = std::fs::read("/proc/self/environ").expect("own environment");
        let kept = filter_environ(&environment);
        for (name, value) in &kept {
            assert!(KEPT_ENVIRONMENT.contains(&name.as_str()), "{name}");
            assert_eq!(std::env::var(name).ok().as_deref(), Some(value.as_str()));
        }
    }

    #[test]
    fn the_command_line_joins_arguments_with_spaces() {
        assert_eq!(command_line(b"sleep\0"), Some("sleep".to_owned()));
        assert_eq!(
            command_line(b"nautilus\0--new-window\0"),
            Some("nautilus --new-window".to_owned())
        );
        // An empty argument stays visible as two spaces.
        assert_eq!(command_line(b"a\0\0b\0"), Some("a  b".to_owned()));
        // Padding after the last argument is dropped.
        assert_eq!(command_line(b"custom title\0\0\0\0"), Some("custom title".to_owned()));
        assert_eq!(command_line(b""), None);
        assert_eq!(command_line(b"\0\0\0"), None);
        assert_eq!(command_line(b"\xff\0x"), Some("\u{fffd} x".to_owned()));
    }

    #[test]
    fn this_process_command_line_starts_with_its_own_path() {
        let cmdline = std::fs::read("/proc/self/cmdline").expect("own command line");
        let line = command_line(&cmdline).expect("a test binary has arguments");
        let program = std::env::args().next().expect("the program name");
        assert!(line.starts_with(&program), "{line:?}");
    }

    #[test]
    fn the_deleted_suffix_is_removed_once() {
        assert_eq!(
            executable(Path::new("/usr/bin/nautilus (deleted)")),
            "/usr/bin/nautilus"
        );
        assert_eq!(
            executable(Path::new("/usr/bin/nautilus")),
            "/usr/bin/nautilus"
        );
        assert_eq!(
            executable(Path::new("/opt/game (deleted) (deleted)")),
            "/opt/game (deleted)"
        );
    }

    #[test]
    fn live_leaders_are_told_from_ended_ones() {
        // The real lines are a running shell and two idle kernel threads.
        assert!(!group_has_ended(STAT, 6305).expect("a real line"));
        for line in KTHREADS.split(|&byte| byte == b'\n').filter(|line| !line.is_empty()) {
            assert!(!group_has_ended(line, 1).expect("a real line"));
        }
        // The rebuilt line is the real one with nothing changed.
        assert_eq!(shell_line(b"R", b"1"), STAT);

        // The same shell with other states of a live task.
        for state in [b"S", b"D", b"T", b"t", b"I", b"P", b"R"] {
            let live = shell_line(state, b"1");
            assert!(!group_has_ended(&live, 6305).expect("a real line"));
        }
    }

    #[test]
    fn an_ended_leader_with_no_other_thread_ends_the_task() {
        for state in [b"Z", b"X", b"x"] {
            let ended = shell_line(state, b"1");
            assert!(group_has_ended(&ended, 6305).expect("a real line"));
        }
    }

    #[test]
    fn an_ended_leader_with_other_threads_leaves_the_task() {
        for state in [b"Z", b"X", b"x"] {
            for threads in ["2", "8", "64"] {
                let leaderless = shell_line(state, threads.as_bytes());
                assert!(!group_has_ended(&leaderless, 6305).expect("a real line"));
            }
        }
    }

    #[test]
    fn a_line_without_the_fields_is_an_error_not_a_guess() {
        assert!(matches!(
            group_has_ended(b"6305 (head", 6305),
            Err(InspectError::Stat { pid: 6305, source: StatParseError::NoCommEnd })
        ));
        assert!(matches!(
            group_has_ended(b"6305 (head) R 6201", 6305),
            Err(InspectError::Stat {
                pid: 6305,
                source: StatParseError::BadField { field: "num_threads", reason: "not a number" }
            })
        ));
    }

    #[test]
    fn being_gone_is_decided_by_the_error_number_alone() {
        let gone = [
            libc::ESRCH,
            libc::ENOENT,
        ];
        for errno in gone {
            let read = InspectError::Read {
                pid: 42,
                file: "stat",
                source: io::Error::from_raw_os_error(errno),
            };
            let pidfd = InspectError::Pidfd {
                pid: 42,
                source: io::Error::from_raw_os_error(errno),
            };
            assert!(read.is_gone(), "{read}");
            assert!(pidfd.is_gone(), "{pidfd}");
        }
        let other = [
            libc::EACCES,
            libc::EPERM,
            libc::EMFILE,
            libc::EIO,
            libc::EINVAL,
        ];
        for errno in other {
            let read = InspectError::Read {
                pid: 42,
                file: "environ",
                source: io::Error::from_raw_os_error(errno),
            };
            assert!(!read.is_gone(), "{read}");
        }
        let malformed = InspectError::Stat {
            pid: 42,
            source: StatParseError::NoCommEnd,
        };
        let foreign = InspectError::PidMismatch {
            requested: 42,
            read: 43,
        };
        let legacy = InspectError::NoUnifiedCgroup { pid: 42 };
        for error in [&malformed, &foreign, &legacy] {
            assert!(!error.is_gone(), "{error}");
        }
        assert!(std::error::Error::source(&malformed).is_some());
        assert!(std::error::Error::source(&foreign).is_none());
        assert!(std::error::Error::source(&legacy).is_none());
    }

    #[test]
    fn unreadable_information_is_decided_by_the_error_number_alone() {
        for errno in [libc::EACCES, libc::EPERM, libc::ESRCH] {
            assert!(not_readable(&io::Error::from_raw_os_error(errno)));
        }
        for errno in [libc::ENOENT, libc::EIO, libc::EMFILE, libc::EINVAL] {
            assert!(!not_readable(&io::Error::from_raw_os_error(errno)));
        }
    }

    #[test]
    fn error_messages_name_the_pid_the_file_and_the_reason() {
        let error = InspectError::Read {
            pid: 42,
            file: "environ",
            source: io::Error::from_raw_os_error(libc::EMFILE),
        };
        assert_eq!(
            error.to_string(),
            "reading /proc/42/environ: Too many open files (os error 24)"
        );
        let error = InspectError::PidMismatch {
            requested: 42,
            read: 43,
        };
        assert_eq!(error.to_string(), "/proc/42 holds the task with pid 43");
        let error = InspectError::NoUnifiedCgroup { pid: 42 };
        assert_eq!(
            error.to_string(),
            "/proc/42/cgroup has no line for the unified hierarchy"
        );
    }

    #[test]
    fn this_process_is_inspected_without_privilege() {
        let meter = ReadMeter::new();
        let facts = inspect(std::process::id(), &meter, true)
            .expect("this process can be read")
            .expect("this process exists");
        assert_eq!(facts.task.pid, std::process::id());
        assert!(facts.task.start_ticks > 0);
        assert!(!facts.comm.is_empty() && facts.comm.len() <= 15);
        let program = std::env::current_exe().expect("the test binary has a path");
        assert_eq!(facts.exe.as_deref(), Some(executable(&program).as_str()));
        let own = std::fs::read("/proc/self/cgroup").unwrap();
        assert_eq!(facts.cgroup, unified_cgroup(&own).unwrap());
        assert!(facts.pidfd.is_some());
        assert!(facts.cmdline.is_some());
        // stat, cgroup, environ and cmdline: four files, and the
        // executable link is not one of them.
        assert_eq!(meter.reads(), 4);
    }

    #[test]
    fn inspecting_without_a_pid_file_descriptor_reads_the_same_files() {
        let meter = ReadMeter::new();
        let facts = inspect(std::process::id(), &meter, false)
            .expect("this process can be read")
            .expect("this process exists");
        assert!(facts.pidfd.is_none());
        assert_eq!(meter.reads(), 4);
    }

    #[test]
    fn an_inspection_reports_the_files_it_read() {
        let meter = ReadMeter::new();
        let (outcome, reads) = inspect_counted(std::process::id(), &meter, false);
        let facts = outcome
            .expect("this process can be read")
            .expect("this process exists");
        assert_eq!(facts.task.pid, std::process::id());
        // stat, cgroup, environ and cmdline: four files, and the executable
        // link is not one of them.
        assert_eq!(reads.files, 4);
        assert_eq!(reads.files, meter.reads());
        assert!(reads.environ);
        assert!(reads.cmdline);
        let wrapped = inspect(std::process::id(), &meter, false)
            .expect("this process can be read")
            .expect("this process exists");
        assert_eq!(wrapped.task, facts.task);
        assert_eq!(wrapped.comm, facts.comm);
        assert_eq!(wrapped.exe, facts.exe);
        assert_eq!(wrapped.cgroup, facts.cgroup);
        assert_eq!(wrapped.env, facts.env);
        assert_eq!(wrapped.cmdline, facts.cmdline);
        assert_eq!(wrapped.denied, facts.denied);
        assert!(wrapped.pidfd.is_none());
    }

    #[test]
    fn a_number_that_is_no_thread_group_has_no_facts() {
        let meter = ReadMeter::new();
        assert!(matches!(inspect(0, &meter, true), Ok(None)));
        assert!(matches!(inspect(u32::MAX, &meter, true), Ok(None)));
        assert!(matches!(inspect(i32::MAX as u32, &meter, true), Ok(None)));
        assert!(matches!(inspect(i32::MAX as u32, &meter, false), Ok(None)));
        assert_eq!(meter.reads(), 0, "nothing is read for a task that is not there");
    }

    proptest! {
        #[test]
        fn arbitrary_bytes_never_panic(
            text in proptest::collection::vec(any::<u8>(), 0..300),
            stat_line in proptest::collection::vec(any::<u8>(), 0..600),
        ) {
            let _ = unified_cgroup(&text);
            let _ = filter_environ(&text);
            let _ = command_line(&text);
            let _ = executable(Path::new(std::str::from_utf8(&text).unwrap_or("/x")));
            let _ = group_has_ended(&stat_line, 7);
        }

        #[test]
        fn every_environment_yields_only_whitelisted_names(
            text in proptest::collection::vec(any::<u8>(), 0..300),
        ) {
            let kept = filter_environ(&text);
            for name in kept.keys() {
                prop_assert!(KEPT_ENVIRONMENT.contains(&name.as_str()));
            }
        }

        #[test]
        fn a_command_line_never_keeps_a_zero_byte(
            text in proptest::collection::vec(any::<u8>(), 0..300),
        ) {
            if let Some(line) = command_line(&text) {
                prop_assert!(!line.contains('\0'));
                prop_assert!(!line.is_empty());
            } else {
                prop_assert!(text.iter().all(|&byte| byte == 0));
            }
        }
    }
}
