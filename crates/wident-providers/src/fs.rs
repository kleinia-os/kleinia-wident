// SPDX-License-Identifier: Apache-2.0
//! Counted file reads.
//!
//! Every byte a source reads from the system goes through a [`ReadMeter`],
//! so that “how much does the daemon cost” is answered from its own
//! bookkeeping and can be crossed against what a tracing tool sees.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// The largest read a source makes of a single small kernel file. The cgroup
/// and pressure files are a few hundred bytes; a task list of a large cgroup
/// is a few kilobytes.
pub const SMALL_LIMIT: usize = 64 * 1024;

/// Counts the file reads and bytes read through it. The counters may be read
/// from another thread while reads are in progress.
#[derive(Debug, Default)]
pub struct ReadMeter {
    reads: AtomicU64,
    bytes: AtomicU64,
}

impl ReadMeter {
    /// A meter at zero.
    pub const fn new() -> Self {
        Self {
            reads: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        }
    }

    /// Reads at most `limit` bytes of a file and counts one read plus the
    /// number of bytes returned. A file that cannot be opened is an error and
    /// is not counted.
    pub fn read(&self, path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
        let mut file = File::open(path)?;
        let mut buffer = Vec::with_capacity(1024);
        let mut limited = (&mut file).take(limit as u64);
        let read = limited.read_to_end(&mut buffer)?;
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(read as u64, Ordering::Relaxed);
        Ok(buffer)
    }

    /// Reads a whole small kernel file.
    pub fn read_small(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        self.read(path, SMALL_LIMIT)
    }

    /// Reads a file the caller has opened through the returned reader,
    /// counting one read when the reader is made and every byte as it is
    /// delivered. Nothing is buffered here, so a caller that reads a file in
    /// pieces pays for the pieces it holds and not for the whole file.
    pub fn stream<R: Read>(&self, file: R) -> Metered<'_, R> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        Metered { inner: file, meter: self }
    }

    /// Files read so far.
    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// Bytes read so far.
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Both counters, for a before-and-after difference around one command.
    pub fn snapshot(&self) -> (u64, u64) {
        (self.reads(), self.bytes())
    }
}

/// A reader that counts what it delivers through a [`ReadMeter`], made by
/// [`ReadMeter::stream`]. A read of the meter counts once, however many
/// pieces the file is delivered in.
#[derive(Debug)]
pub struct Metered<'a, R> {
    inner: R,
    meter: &'a ReadMeter,
}

impl<R: Read> Read for Metered<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.meter.bytes.fetch_add(read as u64, Ordering::Relaxed);
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_are_counted_and_cut_at_the_limit() {
        let meter = ReadMeter::new();
        let path = Path::new("/proc/self/status");
        let whole = meter.read_small(path).expect("status is readable");
        assert!(!whole.is_empty());
        assert_eq!(meter.snapshot(), (1, whole.len() as u64));

        let cut = meter.read(path, 10).expect("status is readable");
        assert_eq!(cut.len(), 10);
        assert_eq!(meter.snapshot(), (2, whole.len() as u64 + 10));

        assert_eq!(meter.snapshot(), (meter.reads(), meter.bytes()));
    }

    #[test]
    fn a_missing_file_is_an_error_and_not_a_read() {
        let meter = ReadMeter::new();
        let error = meter.read_small(Path::new("/proc/self/no-such-file")).expect_err("absent");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(meter.snapshot(), (0, 0));
    }

    #[test]
    fn a_directory_is_reported_as_unreadable_not_empty() {
        let meter = ReadMeter::new();
        assert!(meter.read_small(Path::new("/proc/self/fd")).is_err());
        assert_eq!(meter.snapshot(), (0, 0));
    }

    #[test]
    fn a_streamed_file_is_counted_as_one_read_and_every_byte_of_it() {
        let meter = ReadMeter::new();
        let file = std::fs::File::open("/proc/self/status").expect("status is readable");
        let mut reader = meter.stream(file);
        let mut text = Vec::new();
        let mut piece = [0u8; 16];
        loop {
            let read = reader.read(&mut piece).expect("status is readable");
            if read == 0 {
                break;
            }
            text.extend_from_slice(&piece[..read]);
        }
        assert!(!text.is_empty());
        assert_eq!(meter.snapshot(), (1, text.len() as u64));
    }
}
