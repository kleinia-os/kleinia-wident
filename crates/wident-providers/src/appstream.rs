// SPDX-License-Identifier: Apache-2.0
//! AppStream catalogs: which published application an executable belongs to.
//!
//! A catalog is the metadata a distribution or Flatpak ships beside its
//! packages: one XML file, compressed or not, with a `<components>` root and
//! one `<component>` per application. Four things are read from a component,
//! and only from the ones that are its direct children:
//!
//! * `<launchable type="desktop-id">`, the desktop-entry id the application
//!   is installed under, with its `.desktop` suffix dropped;
//! * `<categories><category>`, the same category names a desktop file
//!   carries (`Game`, `Development`, `AudioVideo`, …);
//! * `<provides><binary>`, the executable names the application installs —
//!   plain file names, not paths;
//! * `<bundle type="flatpak">`, a Flatpak ref of the form
//!   `app/<application id>/<arch>/<branch>`, whose application id is what
//!   `flatpak run` takes.
//!
//! Everything else in a component — its `<id>`, names, summaries,
//! descriptions, screenshots, licenses, releases — is skipped. The id is not
//! a substitute for the launchable: it is a desktop-entry id for a desktop
//! application and something else entirely for a console application, an
//! addon or a codec, and the two cannot be told apart without the launchable
//! the index is looking for. A component that names no desktop-entry id
//! contributes no executable either, since an answer is the pair of a
//! desktop-entry id and the categories of its application, and half of that
//! is no answer.
//!
//! # What the index answers
//!
//! [`AppStreamIndex`] holds two tables, both built once when it is opened and
//! never read from a file again:
//!
//! * executable file name → the [`Application`] it belongs to, that is the
//!   desktop-entry id and the categories. This is how a subject whose unit
//!   name carries no desktop-entry id — a D-Bus activated application, say —
//!   is named after the program its tasks run.
//! * Flatpak application id → categories, for the Flatpak catalog of an
//!   installation.
//!
//! When two catalogs name the same executable or the same Flatpak
//! application, the first catalog in search order that does counts. Within
//! one directory the files are read in file name order, so the answer does
//! not depend on the order a directory happens to be listed in.
//!
//! # Where catalogs are read
//!
//! Two kinds of directory are searched. The catalog directories of the
//! distribution are named by the caller — a Fedora desktop has
//! `/usr/share/swcatalog/xml`, older systems `/usr/share/app-info/xmls`, and
//! no path of this kind is spelled out here — and the Flatpak installations
//! of the machine are derived: `/var/lib/flatpak/appstream` and the same
//! directory below the user data directory. Both layouts Flatpak has used
//! are read: `<base>/<remote>/<arch>/active/` and the older
//! `<base>/<arch>/active/`.
//!
//! A directory that does not exist is not an error: a machine without
//! AppStream, which is what a development host usually is, has no catalogs
//! and the index stays empty. Only regular files are opened, the open does
//! not follow a symbolic link, and the only files whose names end in `.xml`
//! or `.xml.gz` are read.
//!
//! # How a catalog is read
//!
//! A catalog is read as a stream. The file, or the decompressor in front of
//! it, is read in pieces of a few kilobytes, the document is parsed as the
//! pieces arrive, and a component is merged into the index the moment its
//! closing tag has been read. Nothing holds the document whole, so a catalog
//! costs the same whatever its size: the piece being parsed, the component
//! being read, and the keys of the entries the file has added, which are kept
//! only until the file has been read to its end.
//!
//! # Bounds
//!
//! A catalog file of [`Limits::file`] bytes or more is not read, and a
//! document that outgrows [`Limits::decompressed`] bytes is dropped while it
//! is being read: the bytes are counted as they are decompressed, so neither
//! a compressed nor an uncompressed catalog is ever held whole, and its size
//! after decompression is a count and not an allocation. A component names at
//! most [`Limits::binaries`] executables and [`Limits::categories`] categories
//! — the rest of such a list is cut off, since a component that long is not a
//! catalog entry but something the index has no use for. The defaults leave
//! room above what a Fedora desktop ships today: its main catalog is a 9 MiB
//! gzip of 33 MiB, and the Flatpak one a 12 MiB gzip of 54 MiB.
//!
//! A file that cannot be opened, read, decompressed or parsed does not stop
//! the index: it is recorded as a [`Fault`] with what went wrong, the entries
//! it had contributed by then are taken back out, and the remaining files are
//! read. The caller logs the faults; the index never pretends a catalog was
//! read that was not, and never keeps half of one.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::fs::ReadMeter;

/// Where Flatpak keeps the catalogs of its system installation.
const FLATPAK_SYSTEM: &str = "/var/lib/flatpak/appstream";

/// Where the catalogs of a user installation are, below the user data
/// directory.
const FLATPAK_USER: &str = "flatpak/appstream";

/// The user data directory below a home directory, which is
/// `$HOME/.local/share`: the desktop entries of a session are found there
/// too.
const DEFAULT_DATA_HOME: &str = ".local/share";

/// Largest catalog file that is read, in bytes. A file of this many bytes or
/// more is reported as a [`Fault`] and skipped.
pub const CATALOG_LIMIT: usize = 64 * 1024 * 1024;

/// Largest catalog after decompression, in bytes. A catalog that expands
/// further is reported as a [`Fault`] and dropped whole: what has been read
/// until then is half a catalog, and half a catalog answers with half the
/// executables of an application.
pub const DECOMPRESSED_LIMIT: usize = 192 * 1024 * 1024;

/// Most executables one component may name. A component that names more has
/// the rest cut off; 32 is far above what a desktop application installs.
pub const BINARIES_LIMIT: usize = 32;

/// Most categories one component may name. A component that names more has
/// the rest cut off; a desktop entry carries a handful.
pub const CATEGORIES_LIMIT: usize = 32;

/// The bounds a catalog is read under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Largest catalog file that is read, in bytes; a file of this many
    /// bytes or more is skipped.
    pub file: usize,
    /// Largest catalog after decompression, in bytes; a catalog that
    /// expands further is skipped.
    pub decompressed: usize,
    /// Most executables one component may name; the rest are cut off.
    pub binaries: usize,
    /// Most categories one component may name; the rest are cut off.
    pub categories: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            file: CATALOG_LIMIT,
            decompressed: DECOMPRESSED_LIMIT,
            binaries: BINARIES_LIMIT,
            categories: CATEGORIES_LIMIT,
        }
    }
}

/// What a catalog says about one application: the desktop entry it is
/// installed under and its categories, in catalog order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Application {
    /// Desktop-entry id without the `.desktop` suffix.
    pub desktop_id: String,
    /// `Categories` of the component, without the empty items.
    pub categories: Vec<String>,
}

/// A catalog file that could not be read, and why. A directory that could
/// not be listed is reported the same way, under the directory's path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    /// The file or directory.
    pub path: PathBuf,
    /// What went wrong, in words.
    pub problem: String,
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.problem)
    }
}

/// Applications by the file name of an executable, and Flatpak applications
/// by their application id.
///
/// The index is `Send` and `Sync` and answers from memory: it is built when
/// it is opened, from files that are read exactly once, and a lookup never
/// touches the file system. Catalogs change only when packages are
/// installed, so the daemon rebuilds the index when it reloads its rules and
/// not on any event.
#[derive(Debug, Default)]
pub struct AppStreamIndex {
    /// Executable file name → the application it belongs to.
    executables: BTreeMap<Box<str>, Application>,
    /// Flatpak application id → the categories of the application.
    flatpak: BTreeMap<Box<str>, Vec<String>>,
    /// Every directory searched, whether it exists or not, in the order it
    /// was searched.
    directories: Vec<PathBuf>,
    /// The catalog files that were read, in the order they were read.
    catalogs: Vec<PathBuf>,
    /// The files and directories that could not be read.
    problems: Vec<Fault>,
    /// Components that were read, from every catalog together.
    components: usize,
}

impl AppStreamIndex {
    /// Opens the index over `dirs` and the Flatpak installations of the
    /// machine, under [`Limits::default`].
    ///
    /// `dirs` are used exactly as given and in the order given: the caller
    /// names the catalog directories of the distribution, because where they
    /// are is a property of the system and not of this parser. The Flatpak
    /// directories are derived here: the system installation and the one
    /// below the user data directory, which is `XDG_DATA_HOME` when it is
    /// set, not empty and absolute, else `$HOME/.local/share` when `HOME` is
    /// set and absolute, else there is none.
    pub fn open(dirs: &[PathBuf], meter: Arc<ReadMeter>) -> Self {
        Self::open_with(dirs, meter, Limits::default())
    }

    /// [`AppStreamIndex::open`] under the bounds `limits`.
    pub fn open_with(dirs: &[PathBuf], meter: Arc<ReadMeter>, limits: Limits) -> Self {
        let mut index = Self::default();
        let mut catalogs = Vec::new();
        for dir in dirs {
            index.directories.push(dir.clone());
            index.collect_catalogs(dir, &mut catalogs);
        }
        let mut bases: Vec<PathBuf> = vec![PathBuf::from(FLATPAK_SYSTEM)];
        if let Some(home) = user_data_directory() {
            bases.push(home.join(FLATPAK_USER));
        }
        for base in bases {
            index.directories.push(base.clone());
            index.collect_flatpak(&base, &mut catalogs);
        }
        index.catalogs = catalogs;
        for path in index.catalogs.clone() {
            index.read_catalog(&path, &meter, limits);
        }
        index
    }

    /// The application the executable called `executable` belongs to, or
    /// `None` when no catalog names it. `executable` is a plain file name:
    /// a path with directories in it names no catalog entry.
    pub fn application_of(&self, executable: &str) -> Option<&Application> {
        self.executables.get(executable)
    }

    /// The categories of the Flatpak application `app_id`, or `None` when no
    /// catalog describes it.
    pub fn flatpak_categories(&self, app_id: &str) -> Option<&[String]> {
        self.flatpak.get(app_id).map(Vec::as_slice)
    }

    /// Every directory that was searched for catalogs, in order, whether it
    /// exists or not.
    pub fn directories(&self) -> &[PathBuf] {
        &self.directories
    }

    /// The catalog files that were read, in order.
    pub fn catalogs(&self) -> &[PathBuf] {
        &self.catalogs
    }

    /// The files and directories that could not be read, in the order they
    /// were met.
    pub fn problems(&self) -> &[Fault] {
        &self.problems
    }

    /// Components that were read, from every catalog together.
    pub fn components(&self) -> usize {
        self.components
    }

    /// The catalog files of `dir`, in file name order. A directory that
    /// cannot be listed is a [`Fault`]; one that does not exist is not.
    fn collect_catalogs(&mut self, dir: &Path, out: &mut Vec<PathBuf>) {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(error) => {
                self.problems.push(Fault {
                    path: dir.to_owned(),
                    problem: format!("the directory cannot be listed: {error}"),
                });
                return;
            }
        };
        let mut files = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    self.problems.push(Fault {
                        path: dir.to_owned(),
                        problem: format!("the directory cannot be listed: {error}"),
                    });
                    continue;
                }
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !(name.ends_with(".xml") || name.ends_with(".xml.gz")) {
                continue;
            }
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_file() => files.push(path),
                Ok(kind) if kind.is_symlink() => self.problems.push(Fault {
                    path,
                    problem: "is a symbolic link, which is not followed".to_owned(),
                }),
                Ok(_) => self.problems.push(Fault {
                    path,
                    problem: "is not a regular file".to_owned(),
                }),
                Err(error) => self.problems.push(Fault {
                    path,
                    problem: format!("cannot be examined: {error}"),
                }),
            }
        }
        files.sort();
        for path in files {
            if !out.contains(&path) {
                out.push(path);
            }
        }
    }

    /// The catalog files of one Flatpak installation directory: the active
    /// catalog of every remote and architecture below `base`, in both the
    /// layout with a remote directory and the older one without. A `base`
    /// that does not exist holds no installation.
    fn collect_flatpak(&mut self, base: &Path, out: &mut Vec<PathBuf>) {
        for child in self.directories_below(base) {
            let active = child.join("active");
            if is_directory(&active) {
                self.push_active(&active, out);
                continue;
            }
            for grandchild in self.directories_below(&child) {
                let active = grandchild.join("active");
                if is_directory(&active) {
                    self.push_active(&active, out);
                }
            }
        }
    }

    /// The active catalog of one Flatpak architecture directory, when it has
    /// one. The uncompressed catalog is preferred to the compressed one:
    /// both read the same document, and the compressed one costs a
    /// decompression of it.
    fn push_active(&mut self, active: &Path, out: &mut Vec<PathBuf>) {
        for name in ["appstream.xml", "appstream.xml.gz"] {
            let path = active.join(name);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    if !out.contains(&path) {
                        out.push(path);
                    }
                    return;
                }
                Ok(metadata) if metadata.is_symlink() => {
                    self.problems.push(Fault {
                        path,
                        problem: "is a symbolic link, which is not followed".to_owned(),
                    });
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => self.problems.push(Fault {
                    path,
                    problem: format!("cannot be examined: {error}"),
                }),
            }
        }
    }

    /// The directories directly below `dir`, without following symbolic
    /// links. A directory that does not exist has none.
    fn directories_below(&mut self, dir: &Path) -> Vec<PathBuf> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
            Err(error) => {
                self.problems.push(Fault {
                    path: dir.to_owned(),
                    problem: format!("the directory cannot be listed: {error}"),
                });
                return Vec::new();
            }
        };
        let mut directories = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            if matches!(entry.file_type(), Ok(kind) if kind.is_dir()) {
                directories.push(entry.path());
            }
        }
        directories.sort();
        directories
    }

    /// Reads one catalog and merges what it says. A file that cannot be read
    /// or parsed is recorded as a [`Fault`], and the index keeps what it had
    /// before the file: the entries the file contributed are taken back out.
    fn read_catalog(&mut self, path: &Path, meter: &ReadMeter, limits: Limits) {
        let mut added = Added::default();
        match read_catalog_file(path, meter, limits, self, &mut added) {
            Ok(components) => self.components += components,
            Err(problem) => {
                added.undo(self);
                self.problems.push(Fault {
                    path: path.to_owned(),
                    problem,
                });
            }
        }
    }

    /// Adds one component to the tables, noting the keys it added for the
    /// first time. An executable or a Flatpak application that an earlier
    /// component already answered keeps the earlier answer.
    fn merge(&mut self, component: Component, added: &mut Added) {
        let Some(desktop_id) = component.desktop_id else {
            return;
        };
        if let Some(application_id) = component.flatpak_application {
            let key: Box<str> = application_id.into_boxed_str();
            if !self.flatpak.contains_key(&*key) {
                self.flatpak.insert(key.clone(), component.categories.clone());
                added.flatpak.push(key);
            }
        }
        for binary in component.binaries {
            let key: Box<str> = binary.into_boxed_str();
            if !self.executables.contains_key(&*key) {
                self.executables.insert(
                    key.clone(),
                    Application {
                        desktop_id: desktop_id.clone(),
                        categories: component.categories.clone(),
                    },
                );
                added.executables.push(key);
            }
        }
    }
}

/// The user data directory of the calling process; `None` when the
/// environment names none.
fn user_data_directory() -> Option<PathBuf> {
    env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .and_then(absolute)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .and_then(absolute)
                .map(|home| home.join(DEFAULT_DATA_HOME))
        })
}

/// A directory named by the environment when it is absolute.
fn absolute(value: OsString) -> Option<PathBuf> {
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

/// Whether `path` is a directory. The directory components of a catalog path
/// are followed, because Flatpak keeps its active directory as a symbolic
/// link to a hashed one; the catalog file itself is opened without following
/// a symbolic link.
fn is_directory(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

/// What one component says, before it is merged into the index.
#[derive(Debug, Default)]
struct Component {
    /// `<launchable type="desktop-id">` without the `.desktop` suffix.
    desktop_id: Option<String>,
    /// Application id of `<bundle type="flatpak">`, when the ref names one.
    flatpak_application: Option<String>,
    /// `<categories><category>`, in catalog order, cut at the limit.
    categories: Vec<String>,
    /// `<provides><binary>`, in catalog order, cut at the limit.
    binaries: Vec<String>,
}

/// The entries one catalog added to the index, so that a catalog which turns
/// out not to be well formed can be taken back out: the index never keeps
/// half a catalog. Only the keys that were new are kept, and only until the
/// file has been read to its end.
#[derive(Debug, Default)]
struct Added {
    /// Executable names the catalog added.
    executables: Vec<Box<str>>,
    /// Flatpak application ids the catalog added.
    flatpak: Vec<Box<str>>,
}

impl Added {
    /// Removes what a catalog that was not read to its end added. A key that
    /// an earlier catalog answered is not in the list and keeps its answer.
    fn undo(self, index: &mut AppStreamIndex) {
        for key in self.executables {
            index.executables.remove(&*key);
        }
        for key in self.flatpak {
            index.flatpak.remove(&*key);
        }
    }
}

/// Reads one catalog file into `index`, noting what it adds in `added`.
///
/// The file is opened without following a symbolic link and must be a
/// regular file. A name ending in `.gz` is decompressed as it is read;
/// anything else is read as it is. Every failure — opening, reading,
/// decompressing, or a document that is not a well-formed AppStream catalog —
/// is the error string, which the caller records against the path.
fn read_catalog_file(
    path: &Path,
    meter: &ReadMeter,
    limits: Limits,
    index: &mut AppStreamIndex,
    added: &mut Added,
) -> Result<usize, String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|error| format!("cannot be opened: {error}"))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot be examined: {error}"))?;
    if !metadata.is_file() {
        return Err("is not a regular file".to_owned());
    }
    if metadata.len() >= limits.file as u64 {
        return Err(format!(
            "is {} bytes, at or above the {}-byte limit",
            metadata.len(),
            limits.file
        ));
    }
    let compressed = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".gz"));
    let file = meter.stream(file);
    let reader: Box<dyn Read> = if compressed {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    parse_catalog(reader, limits, index, added).map_err(|error| error.to_string())
}

/// Why a document could not be read to its end.
#[derive(Debug)]
enum ScanError {
    /// The document outgrew the decompressed limit, in bytes.
    TooLarge(usize),
    /// The bytes could not be read or decompressed.
    Io(io::Error),
}

/// Why a catalog was not read.
#[derive(Debug)]
enum CatalogError {
    /// The document outgrew the decompressed limit, in bytes.
    TooLarge(usize),
    /// The bytes could not be read or decompressed.
    Read(io::Error),
    /// The document is not a well-formed AppStream catalog.
    Malformed(CatalogFault),
}

impl From<ScanError> for CatalogError {
    fn from(error: ScanError) -> Self {
        match error {
            ScanError::TooLarge(limit) => Self::TooLarge(limit),
            ScanError::Io(error) => Self::Read(error),
        }
    }
}

impl From<CatalogFault> for CatalogError {
    fn from(fault: CatalogFault) -> Self {
        Self::Malformed(fault)
    }
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge(limit) => write!(f, "expands to more than the {limit}-byte limit"),
            Self::Read(error) => write!(f, "cannot be read: {error}"),
            Self::Malformed(fault) => fault.fmt(f),
        }
    }
}

/// The bytes of one catalog, read as they are needed.
///
/// The reader is read in [`READ_BUFFER`] pieces; nothing keeps more than the
/// piece being worked on, so a catalog costs the same whatever its size. The
/// bytes delivered are counted against the decompressed limit as they arrive,
/// and a document that outgrows it is refused there and then.
struct Source<R> {
    /// The file or the decompressor in front of it.
    reader: R,
    /// The piece being worked on.
    buffer: Vec<u8>,
    /// Where the bytes not yet consumed start in `buffer`.
    start: usize,
    /// Where the filled part of `buffer` ends.
    end: usize,
    /// Offset of `buffer[0]` in the document.
    base: usize,
    /// Bytes delivered so far.
    consumed: usize,
    /// Largest document accepted, in bytes.
    limit: usize,
}

/// How much of a catalog is held at once, in bytes. A tag is far smaller, and
/// a text run, a comment or a CDATA section is passed through as it arrives,
/// so this is all that is held besides the component being read.
const READ_BUFFER: usize = 16 * 1024;

impl<R: Read> Source<R> {
    fn new(reader: R, limit: usize) -> Self {
        Self {
            reader,
            buffer: vec![0; READ_BUFFER],
            start: 0,
            end: 0,
            base: 0,
            consumed: 0,
            limit,
        }
    }

    /// The offset of the next byte in the document.
    fn offset(&self) -> usize {
        self.base + self.start
    }

    /// Makes at least `want` bytes available, unless the document ends
    /// first. `want` never exceeds [`READ_BUFFER`].
    fn ensure(&mut self, want: usize) -> Result<(), ScanError> {
        if self.end - self.start >= want {
            return Ok(());
        }
        self.buffer.copy_within(self.start..self.end, 0);
        self.base += self.start;
        self.end -= self.start;
        self.start = 0;
        while self.end < want {
            let read = self
                .reader
                .read(&mut self.buffer[self.end..])
                .map_err(ScanError::Io)?;
            if read == 0 {
                break;
            }
            self.consumed += read;
            if self.consumed > self.limit {
                return Err(ScanError::TooLarge(self.limit));
            }
            self.end += read;
        }
        Ok(())
    }

    /// Whether the document goes on with `prefix`; false at its end and when
    /// less than `prefix` is left.
    fn starts_with(&mut self, prefix: &[u8]) -> Result<bool, ScanError> {
        self.ensure(prefix.len())?;
        Ok(self.buffer[self.start..self.end].starts_with(prefix))
    }

    /// Drops the next `count` bytes, which must be available.
    fn skip(&mut self, count: usize) {
        self.start += count;
    }

    /// Reads text up to the next `<`, which is left unread, and appends what
    /// it reads to `sink` when one is given. False at the end of the
    /// document; the text before it is still delivered.
    fn read_text(&mut self, mut sink: Option<&mut Vec<u8>>) -> Result<bool, ScanError> {
        loop {
            self.ensure(1)?;
            if self.start == self.end {
                return Ok(false);
            }
            let chunk = &self.buffer[self.start..self.end];
            match chunk.iter().position(|byte| *byte == b'<') {
                Some(at) => {
                    if let Some(sink) = sink.as_deref_mut() {
                        sink.extend_from_slice(&chunk[..at]);
                    }
                    self.start += at;
                    return Ok(true);
                }
                None => {
                    if let Some(sink) = sink.as_deref_mut() {
                        sink.extend_from_slice(chunk);
                    }
                    self.start = self.end;
                }
            }
        }
    }

    /// Reads up to `needle`, which is consumed and not appended; the bytes
    /// before it are appended to `sink` when one is given. False when the
    /// document ends before `needle`, which is never empty.
    ///
    /// Between two reads only as much as a needle could still begin in is
    /// kept, so a construct whose text is not wanted costs no memory at all,
    /// and one whose text is wanted costs that text and nothing more.
    fn read_until(&mut self, needle: &[u8], mut sink: Option<&mut Vec<u8>>) -> Result<bool, ScanError> {
        let keep = needle.len() - 1;
        let mut pending: Vec<u8> = Vec::new();
        loop {
            self.ensure(1)?;
            if self.start == self.end {
                return Ok(false);
            }
            let carried = pending.len();
            pending.extend_from_slice(&self.buffer[self.start..self.end]);
            if let Some(found) = find(&pending, needle) {
                let end = found + needle.len();
                if let Some(sink) = sink.as_deref_mut() {
                    sink.extend_from_slice(&pending[..found]);
                }
                self.start += end.saturating_sub(carried);
                return Ok(true);
            }
            self.start = self.end;
            if pending.len() > keep {
                let emit = pending.len() - keep;
                if let Some(sink) = sink.as_deref_mut() {
                    sink.extend_from_slice(&pending[..emit]);
                }
                pending.drain(..emit);
            }
        }
    }
}

/// Why a catalog is not a well-formed AppStream document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogFault {
    /// Byte offset in the decompressed document.
    pub offset: usize,
    /// What is wrong.
    pub reason: &'static str,
}

impl fmt::Display for CatalogFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "at byte {}: {}", self.offset, self.reason)
    }
}

/// The element a text run is being collected for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    DesktopId,
    FlatpakBundle,
    Category,
    Binary,
}

/// The leaf element whose text is being collected.
struct Leaf {
    /// The element's name.
    name: Vec<u8>,
    /// Depth of the element, which is the length of the open element stack
    /// while it is open.
    depth: usize,
    /// What to do with the text.
    target: Target,
    /// The text seen so far.
    text: Vec<u8>,
}

/// Takes the components out of an AppStream catalog and merges each of them
/// into `index` as it is closed.
///
/// The document must be UTF-8 XML with a `<components>` root, one
/// `<component>` per application, and the elements documented on the module
/// as direct children of a component. Comments, CDATA sections, processing
/// instructions and declarations are skipped; a text run is read literally
/// apart from the XML entities (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`
/// and the numeric references), which are decoded. Whitespace around a value
/// is not part of it.
///
/// The document is read from `reader` as it is parsed and never held whole:
/// what is in memory is the piece being parsed, the component being read, and
/// the keys `added` records for the entries the document has contributed.
/// Callers therefore take those entries back out when this returns an error.
///
/// A document that is not well formed — a tag or comment that is not
/// closed, an element that is closed inside another, a root that is not
/// `components` — is refused with the offset of the fault. Components that
/// are not closed at the end are dropped; the fault says so.
fn parse_catalog<R: Read>(
    reader: R,
    limits: Limits,
    index: &mut AppStreamIndex,
    added: &mut Added,
) -> Result<usize, CatalogError> {
    let mut source = Source::new(reader, limits.decompressed);
    let mut stack: Vec<Vec<u8>> = Vec::new();
    let mut current: Option<Component> = None;
    let mut leaf: Option<Leaf> = None;
    let mut body: Vec<u8> = Vec::new();
    let mut components = 0;
    let mut root_seen = false;
    loop {
        let collecting = match &mut leaf {
            Some(leaf) if stack.len() == leaf.depth => Some(&mut leaf.text),
            _ => None,
        };
        if !source.read_text(collecting)? {
            break;
        }
        let at = source.offset();
        if source.starts_with(b"<!--")? {
            source.skip(4);
            if !source.read_until(b"-->", None)? {
                return Err(fault(at, "a comment is not closed").into());
            }
            continue;
        }
        if source.starts_with(b"<![CDATA[")? {
            source.skip(9);
            let sink = match &mut leaf {
                Some(leaf) if stack.len() == leaf.depth => &mut leaf.text,
                _ => {
                    body.clear();
                    &mut body
                }
            };
            if !source.read_until(b"]]>", Some(sink))? {
                return Err(fault(at, "a CDATA section is not closed").into());
            }
            continue;
        }
        if source.starts_with(b"<?")? {
            source.skip(2);
            if !source.read_until(b"?>", None)? {
                return Err(fault(at, "a processing instruction is not closed").into());
            }
            continue;
        }
        if source.starts_with(b"<!")? {
            source.skip(2);
            if !source.read_until(b">", None)? {
                return Err(fault(at, "a declaration is not closed").into());
            }
            continue;
        }
        source.skip(1);
        body.clear();
        if !source.read_until(b">", Some(&mut body))? {
            return Err(fault(at, "a tag is not closed").into());
        }
        let after = source.offset();
        let inner = body.as_slice();
        if let Some(name) = inner.strip_prefix(b"/") {
            let name = trim(name);
            let Some(open) = stack.pop() else {
                return Err(fault(after, "an element is closed that was never open").into());
            };
            if open.as_slice() != name {
                return Err(fault(after, "an element is closed inside another").into());
            }
            if let Some(collected) = leaf.take() {
                if collected.name.as_slice() == name {
                    commit(collected, &mut current, limits);
                } else {
                    leaf = Some(collected);
                }
            }
            if name == b"component" {
                if let Some(component) = current.take() {
                    index.merge(component, added);
                    components += 1;
                }
            }
            continue;
        }
        let self_closing = trim(inner).ends_with(b"/");
        let tag = inner.strip_suffix(b"/").unwrap_or(inner);
        let name = element_name(tag);
        if name.is_empty() {
            return Err(fault(after, "a tag without a name").into());
        }
        if stack.is_empty() {
            if name != b"components" {
                return Err(fault(after, "the catalog does not begin with a components element").into());
            }
            root_seen = true;
        }
        if name == b"component" {
            if current.is_some() {
                return Err(fault(after, "a component is opened inside another").into());
            }
            current = Some(Component::default());
        } else if current.is_some() && !self_closing {
            if let Some(target) = target_of(name, stack.last().map(Vec::as_slice), tag) {
                leaf = Some(Leaf {
                    name: name.to_vec(),
                    depth: stack.len() + 1,
                    target,
                    text: Vec::new(),
                });
            }
        }
        if !self_closing {
            stack.push(name.to_vec());
        }
    }
    if !root_seen {
        return Err(CatalogFault {
            offset: 0,
            reason: "the catalog has no components element",
        }
        .into());
    }
    if !stack.is_empty() || current.is_some() {
        return Err(CatalogFault {
            offset: source.offset(),
            reason: "the catalog ends inside an element",
        }
        .into());
    }
    Ok(components)
}

/// What the text of `name`, opened directly below `parent`, is for; `None`
/// for an element the index does not read.
fn target_of(name: &[u8], parent: Option<&[u8]>, attributes: &[u8]) -> Option<Target> {
    match (parent, name) {
        (Some(b"component"), b"launchable") if attribute(attributes, b"type") == Some(b"desktop-id") => {
            Some(Target::DesktopId)
        }
        (Some(b"component"), b"bundle") if attribute(attributes, b"type") == Some(b"flatpak") => {
            Some(Target::FlatpakBundle)
        }
        (Some(b"categories"), b"category") => Some(Target::Category),
        (Some(b"provides"), b"binary") => Some(Target::Binary),
        _ => None,
    }
}

/// The text of one leaf element, taken into the component being read.
fn commit(leaf: Leaf, current: &mut Option<Component>, limits: Limits) {
    let Some(component) = current else {
        return;
    };
    let Some(value) = decode(&leaf.text) else {
        return;
    };
    let value = value.trim();
    if value.is_empty() {
        return;
    }
    match leaf.target {
        Target::DesktopId => {
            component.desktop_id = Some(value.strip_suffix(".desktop").unwrap_or(value).to_owned());
        }
        Target::FlatpakBundle => {
            component.flatpak_application = flatpak_application(value).map(str::to_owned);
        }
        Target::Category => push_capped(&mut component.categories, value, limits.categories),
        Target::Binary => push_capped(&mut component.binaries, value, limits.binaries),
    }
}

/// Pushes `value` unless the list is full.
fn push_capped(list: &mut Vec<String>, value: &str, limit: usize) {
    if list.len() < limit {
        list.push(value.to_owned());
    }
}

/// The application id of a Flatpak ref of the form
/// `app/<application id>/<arch>/<branch>`.
fn flatpak_application(reference: &str) -> Option<&str> {
    let rest = reference.strip_prefix("app/")?;
    let id = rest.split('/').next()?;
    (!id.is_empty()).then_some(id)
}

/// The name of an element in a tag body: everything up to the first
/// whitespace.
fn element_name(body: &[u8]) -> &[u8] {
    let end = body
        .iter()
        .position(|byte| byte.is_ascii_whitespace())
        .unwrap_or(body.len());
    trim(&body[..end])
}

/// The value of the attribute `name` in a tag body, when it has one. Both
/// `name="value"` and `name='value'` are read.
fn attribute<'a>(body: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let mut at = 0;
    while let Some(found) = find(&body[at..], name) {
        let begin = at + found;
        at = begin + name.len();
        // The name must be a whole attribute name.
        if begin > 0 && !body[begin - 1].is_ascii_whitespace() {
            continue;
        }
        let mut rest = &body[at..];
        rest = trim_start(rest);
        let Some(rest) = rest.strip_prefix(b"=") else {
            continue;
        };
        let rest = trim_start(rest);
        let Some(quote) = rest.first() else {
            return None;
        };
        if *quote != b'"' && *quote != b'\'' {
            continue;
        }
        let value = &rest[1..];
        let end = value.iter().position(|byte| *byte == *quote)?;
        return Some(&value[..end]);
    }
    None
}

/// The position of the first occurrence of `needle` in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// `value` without the whitespace at either end.
fn trim(value: &[u8]) -> &[u8] {
    trim_end(trim_start(value))
}

fn trim_start(value: &[u8]) -> &[u8] {
    let start = value
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(value.len());
    &value[start..]
}

fn trim_end(value: &[u8]) -> &[u8] {
    let end = value
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(0, |at| at + 1);
    &value[..end]
}

/// `text` as a string with the XML entities decoded; `None` when the bytes or
/// a reference in them are not valid UTF-8.
fn decode(text: &[u8]) -> Option<String> {
    if !text.contains(&b'&') {
        return std::str::from_utf8(text).ok().map(str::to_owned);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(found) = rest.iter().position(|byte| *byte == b'&') {
        out.push_str(std::str::from_utf8(&rest[..found]).ok()?);
        let tail = &rest[found + 1..];
        let end = tail.iter().position(|byte| *byte == b';')?;
        let reference = &tail[..end];
        let character = match reference {
            b"amp" => '&',
            b"lt" => '<',
            b"gt" => '>',
            b"quot" => '"',
            b"apos" => '\'',
            _ => {
                let number = reference.strip_prefix(b"#")?;
                let (digits, radix) = match number.strip_prefix(b"x") {
                    Some(hex) => (hex, 16),
                    None => (number, 10),
                };
                let value = u32::from_str_radix(std::str::from_utf8(digits).ok()?, radix).ok()?;
                char::from_u32(value)?
            }
        };
        out.push(character);
        rest = &tail[end + 1..];
    }
    out.push_str(std::str::from_utf8(rest).ok()?);
    Some(out)
}

/// A fault at `offset`.
fn fault(offset: usize, reason: &'static str) -> CatalogFault {
    CatalogFault { offset, reason }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory below `/tmp` that exists for one test and is removed when
    /// the guard is dropped, also when the test fails.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let path = PathBuf::from(format!("/tmp/wident-appstream-{}-{label}", std::process::id()));
            match fs::remove_dir_all(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => panic!("leftover scratch directory cannot be removed: {error}"),
            }
            fs::create_dir_all(&path).expect("the scratch directory is created");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn active(base: &Path, remote: Option<&str>, name: &str) -> PathBuf {
        let dir = match remote {
            Some(remote) => base.join(remote).join("x86_64"),
            None => base.join("x86_64"),
        };
        let dir = dir.join("active");
        fs::create_dir_all(&dir).expect("the active directory is created");
        let path = dir.join(name);
        fs::write(&path, "").expect("the catalog is written");
        path
    }

    /// Both layouts Flatpak has used are read, and the directory that is not
    /// the active one is not. Flatpak keeps the active directory of an
    /// architecture as a symbolic link to a hashed one, which is followed.
    #[test]
    fn the_active_catalogs_of_both_flatpak_layouts_are_found() {
        let scratch = Scratch::new("flatpak-layouts");
        let base = scratch.path();
        let with_remote = active(base, Some("flathub"), "appstream.xml");
        let hashed = base.join("x86_64/0123456789abcdef");
        fs::create_dir_all(&hashed).expect("the hashed directory is created");
        let older = hashed.join("appstream.xml.gz");
        fs::write(&older, "").expect("the catalog is written");
        std::os::unix::fs::symlink("0123456789abcdef", base.join("x86_64/active")).expect("the link is made");
        fs::create_dir_all(base.join("flathub/x86_64/previous")).expect("an inactive directory");
        fs::write(base.join("flathub/x86_64/previous/appstream.xml"), "").expect("an inactive catalog");

        let mut index = AppStreamIndex::default();
        let mut catalogs = Vec::new();
        index.collect_flatpak(base, &mut catalogs);
        assert_eq!(
            catalogs,
            [with_remote, base.join("x86_64/active/appstream.xml.gz")],
            "the catalog is named through the active link"
        );
        assert!(index.problems().is_empty(), "{:?}", index.problems());
        assert_eq!(older.file_name(), Some(std::ffi::OsStr::new("appstream.xml.gz")));
    }

    /// The uncompressed catalog of an active directory stands for the same
    /// document as the compressed one and is read instead of it.
    #[test]
    fn the_uncompressed_catalog_of_an_active_directory_is_preferred() {
        let scratch = Scratch::new("flatpak-kinds");
        let base = scratch.path();
        let plain = active(base, Some("flathub"), "appstream.xml");
        fs::write(base.join("flathub/x86_64/active/appstream.xml.gz"), "").expect("the compressed catalog");

        let mut index = AppStreamIndex::default();
        let mut catalogs = Vec::new();
        index.collect_flatpak(base, &mut catalogs);
        assert_eq!(catalogs, [plain]);
        assert!(index.problems().is_empty(), "{:?}", index.problems());
    }

    /// A reader that hands out at most `piece` bytes at a time, so that every
    /// tag, text run and entity can be split across two reads.
    struct Dribble<'a> {
        data: &'a [u8],
        piece: usize,
    }

    impl Read for Dribble<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = buffer.len().min(self.piece).min(self.data.len());
            buffer[..count].copy_from_slice(&self.data[..count]);
            self.data = &self.data[count..];
            Ok(count)
        }
    }

    /// A document that arrives in pieces is parsed as one that arrives whole:
    /// the text of a leaf, a tag, a comment, a CDATA section and a character
    /// reference each span two reads for some of these pieces.
    #[test]
    fn a_catalog_that_arrives_in_pieces_is_parsed() {
        let text = br#"<?xml version="1.0" encoding="UTF-8"?>
<!-- a comment with > and &lt; in it -->
<components version="0.8">
<component type="desktop">
<name><![CDATA[A <b> & c]]></name>
<description><p>text with a > and an &lt; entity</p></description>
<launchable type="desktop-id">a.desktop</launchable>
<categories><category>Game</category><category>Action</category></categories>
<provides><binary>a-bin</binary><binary>a&#45;bin-two</binary></provides>
<bundle type="flatpak">app/org.example.A/x86_64/stable</bundle>
</component>
</components>
"#;
        for piece in [1, 2, 3, 5, 7, 11, 64] {
            let mut index = AppStreamIndex::default();
            let mut added = Added::default();
            let components = parse_catalog(Dribble { data: text, piece }, Limits::default(), &mut index, &mut added)
                .expect("the catalog parses whatever the size of the pieces");
            assert_eq!(components, 1, "one component for pieces of {piece}");
            let application = index.application_of("a-bin").expect("the component names its executable");
            assert_eq!(application.desktop_id, "a", "for pieces of {piece}");
            assert_eq!(application.categories, ["Game", "Action"], "for pieces of {piece}");
            assert_eq!(
                index.application_of("a-bin-two").map(|application| &*application.desktop_id),
                Some("a"),
                "a character reference is decoded across pieces of {piece}"
            );
            assert_eq!(
                index.flatpak_categories("org.example.A").map(<[String]>::to_vec),
                Some(vec!["Game".to_owned(), "Action".to_owned()]),
                "for pieces of {piece}"
            );
        }
    }
}
