// SPDX-License-Identifier: Apache-2.0
//! RPM database: the package that owns a file.
//!
//! The database is asked through the `rpm` program, which makes this the
//! one source that starts a process. One process answers many paths at
//! once, in the order asked, and every line it writes names the path it
//! answers. A path that a package owns is answered on standard output with
//! the name of that package. A path that exists but belongs to no package
//! is answered on standard output with `file <path> is not owned by any
//! package`. A path that cannot be looked up at all, such as one that does
//! not exist, is named on standard error as `error: file <path>: <reason>`.
//! The program exits with the number of paths it did not answer with a
//! package name, so its exit code alone says nothing about whether the
//! query worked.
//!
//! The two streams are matched against the paths asked, and the answer is
//! trusted only when the accounting closes: every path is either answered
//! with a package name or named by one of the two diagnostics, and nothing
//! else was printed. Anything else — a line that belongs to no path, more
//! answers than paths, a program that died from a signal or did not finish
//! in time — is an error, so that a query that failed cannot read as a path
//! that no package owns.
//!
//! The program runs in a process group of its own and with an empty
//! environment. A program that has not finished when its timeout is up is
//! killed together with its group, and every program started here is
//! waited for before the call returns, so that nothing is left behind.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::time::Duration;

use crate::clock::monotonic_us;
use crate::pidfd::open_pidfd;

/// Longest time one `rpm` process is given. A longer timeout asked for is
/// cut to this, so a hung program delays one lookup by at most this much
/// per batch.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(10);

/// Paths handed to one `rpm` process.
pub const BATCH_MAX: usize = 500;

/// Most bytes read from one output stream of one `rpm` process before it
/// is stopped. Five hundred package names or diagnostics are a few
/// kilobytes.
const OUTPUT_LIMIT: usize = 1024 * 1024;

/// Size of one read from an output stream.
const READ_CHUNK: usize = 64 * 1024;

/// What `rpm` is told to print for every path it resolves: the package
/// name and a line break, which `rpm` expands itself.
const QUERY_FORMAT: &str = "%{NAME}\\n";

/// Names of the two output streams, for errors.
const STREAMS: [&str; 2] = ["standard output", "standard error"];

/// Why the owner of a path could not be determined. A path that no package
/// owns is not an error: it is a `None` in the answer.
#[derive(Debug)]
pub enum RpmError {
    /// The program does not exist, so the source cannot be used on this
    /// system at all.
    ProgramMissing {
        /// The program that was asked for.
        program: PathBuf,
    },
    /// A system call made for one batch failed: starting the program,
    /// watching it, reading what it wrote or stopping it.
    Io {
        /// What was being done.
        operation: &'static str,
        /// The error.
        source: io::Error,
    },
    /// A path contains a NUL byte, which cannot be passed to a program.
    BadPath {
        /// Position of the path in the input.
        index: usize,
    },
    /// The program had not finished when its timeout was up and was
    /// killed.
    TimedOut {
        /// The timeout that was in force.
        timeout: Duration,
        /// Position of the first path of the batch in the input.
        first: usize,
        /// Paths in the batch.
        count: usize,
    },
    /// The program wrote more bytes than the limit on one stream and was
    /// killed.
    OutputTooLarge {
        /// The stream.
        stream: &'static str,
        /// The limit in bytes.
        limit: usize,
    },
    /// The program died from a signal instead of exiting.
    Signaled {
        /// Number of the signal.
        signal: i32,
        /// Position of the first path of the batch in the input.
        first: usize,
    },
    /// A line on standard error does not name exactly one of the paths
    /// asked.
    StderrLine {
        /// Line, counted from `1`.
        line: usize,
        /// How the line fails to name one path.
        reason: &'static str,
        /// The line, as far as it is text.
        text: String,
    },
    /// The last line on standard output has no line break, so the output
    /// was cut off.
    Unterminated,
    /// A line on standard output is not a package name.
    BadOwner {
        /// Line, counted from `1`.
        line: usize,
        /// The line, as far as it is text.
        text: String,
    },
    /// Standard output and standard error together do not account for
    /// every path asked exactly once.
    Count {
        /// Position of the first path of the batch in the input.
        first: usize,
        /// Distinct paths in the batch.
        asked: usize,
        /// Lines on standard output.
        answered: usize,
        /// Paths named on standard error.
        unowned: usize,
    },
}

impl fmt::Display for RpmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProgramMissing { program } => {
                write!(f, "the RPM program {} does not exist", program.display())
            }
            Self::Io { operation, source } => write!(f, "{operation}: {source}"),
            Self::BadPath { index } => {
                write!(f, "the path at position {index} contains a NUL byte")
            }
            Self::TimedOut { timeout, first, count } => write!(
                f,
                "rpm was killed after {} ms without answering the {count} paths from \
                 position {first}",
                timeout.as_millis()
            ),
            Self::OutputTooLarge { stream, limit } => {
                write!(f, "rpm wrote more than {limit} bytes on {stream} and was killed")
            }
            Self::Signaled { signal, first } => write!(
                f,
                "rpm died from signal {signal} while answering the batch at position {first}"
            ),
            Self::StderrLine { line, reason, text } => {
                write!(f, "line {line} of rpm's standard error {reason}: {text:?}")
            }
            Self::Unterminated => {
                f.write_str("the last line of rpm's standard output has no line break")
            }
            Self::BadOwner { line, text } => write!(
                f,
                "line {line} of rpm's standard output is not a package name: {text:?}"
            ),
            Self::Count { first, asked, answered, unowned } => write!(
                f,
                "rpm answered {answered} and named {unowned} of {asked} paths, which does \
                 not account for every path (batch at position {first})"
            ),
        }
    }
}

impl std::error::Error for RpmError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::ProgramMissing { .. }
            | Self::BadPath { .. }
            | Self::TimedOut { .. }
            | Self::OutputTooLarge { .. }
            | Self::Signaled { .. }
            | Self::StderrLine { .. }
            | Self::Unterminated
            | Self::BadOwner { .. }
            | Self::Count { .. } => None,
        }
    }
}

/// Asks the RPM database which package owns a file.
#[derive(Debug, Clone)]
pub struct RpmLookup {
    program: PathBuf,
    timeout: Duration,
}

impl RpmLookup {
    /// Asks through `program` and gives every process it starts at most
    /// `timeout`; a longer time is cut to [`MAX_TIMEOUT`].
    pub fn new(program: PathBuf, timeout: Duration) -> Self {
        Self { program, timeout: timeout.min(MAX_TIMEOUT) }
    }

    /// The time one `rpm` process is given.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// For every path, in the order given, the name of the package that
    /// owns it, or `None` when no package owns it.
    ///
    /// Every path is asked once, however often it is in the input. The
    /// paths are asked in batches of at most [`BATCH_MAX`], each with its
    /// own `rpm` process and its own [`RpmLookup::timeout`]. An empty input
    /// starts nothing. The answer of a batch is returned whole or not at
    /// all: when one batch fails, nothing of the call is.
    pub fn owners_of(&self, paths: &[String]) -> Result<Vec<Option<String>>, RpmError> {
        if let Some(index) = paths.iter().position(|path| path.contains('\0')) {
            return Err(RpmError::BadPath { index });
        }
        let mut distinct: Vec<&str> = Vec::with_capacity(paths.len());
        // Position in the input of the first occurrence of every path, for
        // errors.
        let mut position: Vec<usize> = Vec::with_capacity(paths.len());
        let mut number: HashMap<&str, usize> = HashMap::with_capacity(paths.len());
        for (index, path) in paths.iter().enumerate() {
            if !number.contains_key(path.as_str()) {
                number.insert(path.as_str(), distinct.len());
                distinct.push(path.as_str());
                position.push(index);
            }
        }
        let mut answers: Vec<Option<String>> = Vec::with_capacity(distinct.len());
        let mut start = 0;
        while start < distinct.len() {
            let end = (start + BATCH_MAX).min(distinct.len());
            let batch = &distinct[start..end];
            let output = self.run(batch, position[start], batch.len())?;
            answers.extend(assign(batch, &output, position[start])?);
            start = end;
        }
        Ok(paths
            .iter()
            .map(|path| answers[number[path.as_str()]].clone())
            .collect())
    }

    /// Starts one `rpm` process for a batch and returns what it wrote once
    /// it has exited and been waited for. `first` is the position of the
    /// first path of the batch in the input; with `count` it locates the
    /// batch for errors.
    fn run(&self, batch: &[&str], first: usize, count: usize) -> Result<Output, RpmError> {
        let mut command = Command::new(&self.program);
        command
            .args(["-qf", "--qf", QUERY_FORMAT, "--"])
            .args(batch)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut running = Running::start(&self.program, &mut command)?;
        let stdout = running.child.stdout.take();
        let stderr = running.child.stderr.take();
        let (stdout, stderr) = match (stdout, stderr) {
            (Some(stdout), Some(stderr)) => (stdout, stderr),
            _ => {
                return Err(RpmError::Io {
                    operation: "taking over the output of rpm",
                    source: io::Error::other("the pipes requested before the start are missing"),
                })
            }
        };
        for stream in [stdout.as_raw_fd(), stderr.as_raw_fd()] {
            nonblocking(stream)
                .map_err(|source| RpmError::Io { operation: "reading the output of rpm", source })?;
        }
        self.collect(&mut running, &stdout, &stderr, first, count)
    }

    /// Reads both streams of a running process until each has ended and the
    /// process has exited, and then waits for it. None of the three may
    /// come later than the timeout: a process still running, or whose
    /// streams are still open, is stopped when the deadline passes.
    fn collect(
        &self,
        running: &mut Running,
        stdout: &ChildStdout,
        stderr: &ChildStderr,
        first: usize,
        count: usize,
    ) -> Result<Output, RpmError> {
        let streams = [stdout.as_fd(), stderr.as_fd()];
        let raw = [stdout.as_raw_fd(), stderr.as_raw_fd()];
        let mut buffers = [Vec::new(), Vec::new()];
        let mut drained = [false; 2];
        let mut exited = false;
        let mut chunk = vec![0u8; READ_CHUNK];
        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(3);
        let deadline = monotonic_us() + self.timeout.as_micros() as u64;
        while !drained[0] || !drained[1] || !exited {
            if monotonic_us() >= deadline {
                running.stop()?;
                return Err(RpmError::TimedOut { timeout: self.timeout, first, count });
            }
            fds.clear();
            for stream in 0..2 {
                if !drained[stream] {
                    fds.push(libc::pollfd { fd: raw[stream], events: libc::POLLIN, revents: 0 });
                }
            }
            if !exited {
                fds.push(libc::pollfd {
                    fd: running.exit.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            if poll(&mut fds, remaining_ms(deadline))
                .map_err(|source| RpmError::Io { operation: "waiting for rpm", source })?
                == 0
            {
                continue;
            }
            for fd in &fds {
                if fd.revents == 0 {
                    continue;
                }
                let Some(stream) = (0..2).find(|stream| raw[*stream] == fd.fd) else {
                    exited = true;
                    continue;
                };
                let read = read_more(streams[stream], &mut buffers[stream], &mut chunk);
                let ended = read.map_err(|source| {
                    RpmError::Io { operation: "reading the output of rpm", source }
                })?;
                drained[stream] = ended;
                if buffers[stream].len() > OUTPUT_LIMIT {
                    running.stop()?;
                    return Err(RpmError::OutputTooLarge {
                        stream: STREAMS[stream],
                        limit: OUTPUT_LIMIT,
                    });
                }
            }
        }
        let status = running.wait()?;
        if libc::WIFSIGNALED(status) {
            return Err(RpmError::Signaled { signal: libc::WTERMSIG(status), first });
        }
        if !libc::WIFEXITED(status) {
            return Err(RpmError::Io {
                operation: "waiting for rpm",
                source: io::Error::other(format!("the process ended with raw status {status}")),
            });
        }
        let [stdout, stderr] = buffers;
        Ok(Output { stdout, stderr })
    }
}

/// What one `rpm` process wrote before it exited.
struct Output {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Matches the output of one `rpm` process with the distinct paths it was
/// asked. `first` locates the batch in the input for errors.
///
/// Exactly one line accounts for each path. On standard error a line must
/// name exactly one of the paths asked, as `file <path>: <reason>`, with or
/// without rpm's `error: ` prefix; that path cannot be looked up at all, so
/// it is not owned by any package. On standard output a line is either the
/// name of the package that owns a path — letters, digits and `.`, `+`,
/// `-`, `_` — or rpm's `file <path> is not owned by any package`, which
/// says that the path exists and that no package owns it. Both streams
/// answer in the order of the paths asked, so the package names belong to
/// the paths that no diagnostic named, in the order of both.
fn assign(batch: &[&str], output: &Output, first: usize) -> Result<Vec<Option<String>>, RpmError> {
    let mut unowned = vec![false; batch.len()];
    for (index, line) in lines(&output.stderr).into_iter().enumerate() {
        let text = excerpt(line);
        let named: Vec<usize> = batch
            .iter()
            .enumerate()
            .filter(|(_, path)| names(&text, path))
            .map(|(index, _)| index)
            .collect();
        let reason = match named.len() {
            1 => {
                unowned[named[0]] = true;
                continue;
            }
            0 => "names none of the paths asked",
            _ => "names more than one of the paths asked",
        };
        return Err(RpmError::StderrLine { line: index + 1, reason, text });
    }

    // Empty output is whole; output that ends without a line break was cut
    // off, since the query format ends every line with one.
    if !output.stdout.is_empty() && !output.stdout.ends_with(b"\n") {
        return Err(RpmError::Unterminated);
    }
    let mut answered: Vec<&str> = Vec::new();
    for (index, line) in lines(&output.stdout).into_iter().enumerate() {
        let diagnostic = std::str::from_utf8(line).ok().filter(|text| text.starts_with("file "));
        if let Some(text) = diagnostic {
            let named: Vec<usize> = batch
                .iter()
                .enumerate()
                .filter(|(_, path)| not_owned(text, path))
                .map(|(index, _)| index)
                .collect();
            if let &[one] = &named[..] {
                unowned[one] = true;
                continue;
            }
        }
        match package_name(line) {
            Some(name) => answered.push(name),
            None => return Err(RpmError::BadOwner { line: index + 1, text: excerpt(line) }),
        }
    }
    let failed = unowned.iter().filter(|unowned| **unowned).count();
    if answered.len() + failed != batch.len() {
        return Err(RpmError::Count {
            first,
            asked: batch.len(),
            answered: answered.len(),
            unowned: failed,
        });
    }

    let mut next = 0;
    let mut owners = Vec::with_capacity(batch.len());
    for unowned in unowned {
        if unowned {
            owners.push(None);
        } else {
            owners.push(Some(answered[next].to_owned()));
            next += 1;
        }
    }
    Ok(owners)
}

/// The lines of a stream. A line break at the very end ends the last line;
/// it does not start an empty one.
fn lines(stream: &[u8]) -> Vec<&[u8]> {
    let mut lines: Vec<&[u8]> = stream.split(|&byte| byte == b'\n').collect();
    if lines.last() == Some(&&[][..]) {
        lines.pop();
    }
    lines
}

/// The beginning of a line as text, for an error message: cut to a bounded
/// length and with bytes that are not UTF-8 replaced.
fn excerpt(line: &[u8]) -> String {
    String::from_utf8_lossy(&line[..line.len().min(160)]).into_owned()
}

/// Whether a line on standard error is rpm's diagnostic for `path`: `file
/// <path>: <reason>`, with or without the `error: ` prefix rpm writes.
fn names(line: &str, path: &str) -> bool {
    let diagnostic = line.strip_prefix("error: ").unwrap_or(line);
    diagnostic
        .strip_prefix("file ")
        .and_then(|rest| rest.strip_prefix(path))
        .is_some_and(|tail| tail.starts_with(": "))
}

/// Whether a line on standard output is rpm's diagnostic for `path`: `file
/// <path> is not owned by any package`. The sentence carries no colon and
/// no `error: ` prefix, which is what tells it apart from the diagnostic of
/// standard error and from a package name.
fn not_owned(line: &str, path: &str) -> bool {
    line.strip_prefix("file ")
        .and_then(|rest| rest.strip_prefix(path))
        .is_some_and(|tail| tail == " is not owned by any package")
}

/// The line as a package name: letters, digits and `.`, `+`, `-`, `_`, at
/// least one character and nothing else.
fn package_name(line: &[u8]) -> Option<&str> {
    let name = std::str::from_utf8(line).ok()?;
    let allowed =
        |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-' | b'_');
    (!name.is_empty() && name.bytes().all(allowed)).then_some(name)
}

/// An `rpm` process that has been started and not waited for yet.
struct Running {
    child: Child,
    /// Readable once the process has exited.
    exit: OwnedFd,
    waited: bool,
}

impl Running {
    /// Starts the program and opens a descriptor that reports its exit.
    /// When that descriptor cannot be opened the process is stopped before
    /// the error is returned.
    fn start(program: &Path, command: &mut Command) -> Result<Self, RpmError> {
        let child = command.spawn().map_err(|source| match source.kind() {
            io::ErrorKind::NotFound => RpmError::ProgramMissing { program: program.to_owned() },
            _ => RpmError::Io { operation: "starting rpm", source },
        })?;
        let exit = match open_pidfd(child.id()) {
            Ok(exit) => exit,
            Err(source) => {
                abandon(child);
                return Err(RpmError::Io { operation: "watching rpm", source });
            }
        };
        Ok(Self { child, exit, waited: false })
    }

    /// Kills the process and its process group and waits for it. Used for
    /// a process that has overrun; a process that has already exited is
    /// only waited for.
    fn stop(&mut self) -> Result<(), RpmError> {
        let pid = self.child.id() as libc::pid_t;
        // The group first, which takes every process rpm may have started,
        // then rpm itself, in case it left its group. A target that is gone
        // already is not an error: the process has exited by itself.
        for target in [-pid, pid] {
            // SAFETY: `kill` only sends a signal to the named process or
            // process group.
            if unsafe { libc::kill(target, libc::SIGKILL) } < 0 {
                let source = io::Error::last_os_error();
                if source.kind() != io::ErrorKind::NotFound {
                    return Err(RpmError::Io { operation: "stopping rpm", source });
                }
            }
        }
        let mut fds = [libc::pollfd {
            fd: self.exit.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        poll(&mut fds, -1)
            .map_err(|source| RpmError::Io { operation: "waiting for rpm to stop", source })?;
        self.wait().map(|_| ())
    }

    /// Waits for the process and returns the raw status of its end: exited
    /// or killed by a signal, as `waitpid` reports it.
    fn wait(&mut self) -> Result<i32, RpmError> {
        let mut status = 0;
        loop {
            // SAFETY: `waitpid` only writes the status of the child.
            if unsafe { libc::waitpid(self.child.id() as libc::pid_t, &mut status, 0) } >= 0 {
                break;
            }
            let source = io::Error::last_os_error();
            if source.kind() != io::ErrorKind::Interrupted {
                return Err(RpmError::Io { operation: "waiting for rpm", source });
            }
        }
        self.waited = true;
        Ok(status)
    }
}

impl Drop for Running {
    /// Stops and waits for a process that is still running when the lookup
    /// gives up on it, so that no error path leaves a process or a zombie
    /// behind. A destructor cannot report anything; the lookup reports its
    /// own error.
    fn drop(&mut self) {
        if !self.waited {
            let _ = self.stop();
        }
    }
}

/// Kills a process that could not be watched and waits for it, as well as
/// that goes: the caller reports why it was given up on.
fn abandon(mut child: Child) {
    let pid = child.id() as libc::pid_t;
    for target in [-pid, pid] {
        // SAFETY: `kill` only sends a signal to the named process or
        // process group. Its result is not looked at: the lookup reports
        // the error that made it give up on the process, and nothing can
        // be done here if the signal does not arrive.
        let _ = unsafe { libc::kill(target, libc::SIGKILL) };
    }
    // The signal cannot be blocked, so the wait ends once the process is
    // gone; its result is not looked at for the same reason.
    let _ = child.wait();
}

/// Makes a descriptor refuse to block: a read returns an error of kind
/// [`io::ErrorKind::WouldBlock`] instead of waiting for data.
fn nonblocking(stream: libc::c_int) -> io::Result<()> {
    // SAFETY: `fcntl` with `F_GETFL` and `F_SETFL` only reads and sets the
    // status flags of the descriptor.
    unsafe {
        let flags = libc::fcntl(stream, libc::F_GETFL);
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(stream, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Waits for the descriptors to report an event, for at most `timeout_ms`
/// milliseconds, or without a limit when it is negative. A signal that
/// interrupts the wait is not an error: the wait starts over.
fn poll(fds: &mut [libc::pollfd], timeout_ms: i32) -> io::Result<i32> {
    loop {
        // SAFETY: `fds` and its length describe the array for the duration
        // of the call.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if ready >= 0 {
            return Ok(ready);
        }
        let source = io::Error::last_os_error();
        if source.kind() != io::ErrorKind::Interrupted {
            return Err(source);
        }
    }
}

/// Milliseconds until `deadline_us`, a microsecond value of the monotonic
/// clock, rounded up so that a wait that ends without an event means the
/// deadline has passed.
fn remaining_ms(deadline_us: u64) -> i32 {
    deadline_us
        .saturating_sub(monotonic_us())
        .div_ceil(1000)
        .min(i32::MAX as u64) as i32
}

/// Reads what the stream holds into `buffer` until nothing is left to read
/// now. `Ok(true)` when the stream has ended, `Ok(false)` when more may
/// come.
fn read_more(stream: BorrowedFd<'_>, buffer: &mut Vec<u8>, chunk: &mut [u8]) -> io::Result<bool> {
    loop {
        // SAFETY: `read` writes at most `chunk.len()` bytes into the slice.
        let count =
            unsafe { libc::read(stream.as_raw_fd(), chunk.as_mut_ptr().cast(), chunk.len()) };
        if count > 0 {
            buffer.extend_from_slice(&chunk[..count as usize]);
            continue;
        }
        if count == 0 {
            return Ok(true);
        }
        let source = io::Error::last_os_error();
        match source.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(false),
            _ => return Err(source),
        }
    }
}
