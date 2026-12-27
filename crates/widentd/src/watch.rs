// SPDX-License-Identifier: Apache-2.0
//! Following the users' rules directories.
//!
//! A rule pack below a user's data directory belongs to that user, who writes
//! it without asking anyone. The daemon therefore watches those directories
//! with `inotify`: a change makes the rule packs be read again, on the worker
//! thread, so that the loop that owns the core never reads a file.
//!
//! # What is watched
//!
//! The rules directory of every user who has a session, as
//! [`crate::rules::session_users`] lists them. The directories of the users
//! that come and go are not followed here: the loop that follows the sessions
//! tells the watcher when the session list changed, and the watcher lists the
//! users again at that moment.
//!
//! # A directory that does not exist yet
//!
//! A user's rules directory usually does not exist until the user makes one,
//! and a directory cannot be watched before it is there. The deepest
//! directory above it that exists is watched instead — `$HOME`, or
//! `$HOME/.local/share`, … — and only the event naming the component that
//! leads one step closer counts. When that component appears the watches are
//! placed again, one level deeper, until the rules directory itself is
//! watched; a rules directory that disappears is followed the same way
//! backwards. Nothing above the filesystem root is watched, so a home
//! directory that does not exist is reported rather than searched for from
//! `/`.
//!
//! # One reload for a burst
//!
//! Changes are folded: the first one of a burst sets a deadline
//! [`DEBOUNCE_US`] ahead, further ones move nothing, and the reload is asked
//! for once the deadline has passed. Nothing is lost by waiting, since the
//! reload reads everything from disk, and a program that writes a pack in
//! several steps — create, write, close, rename — is read once, after the
//! last step. Placing or dropping a watch is itself a change of the packs that
//! are in force, so it asks for a reload as well: a pack written between the
//! creation of its directory and the watch placed on it would otherwise be
//! missed.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use crate::log::{self, Level};

/// How long the changes of one burst are collected before the rule packs are
/// read again. A pack is a few kilobytes, so reading it twice is cheap; what
/// costs is the reading of a directory per keystroke of an editor writing a
/// file, which this interval keeps out.
const DEBOUNCE_US: u64 = 200_000;

/// What a rules directory reports: a pack that appears, is replaced or goes
/// away, and the directory itself being removed or moved. A pack is taken
/// when it is closed, so one that is still being written is never read
/// half-way.
const DIRECTORY_MASK: u32 = libc::IN_CLOSE_WRITE
    | libc::IN_MOVED_TO
    | libc::IN_MOVED_FROM
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF
    | libc::IN_ONLYDIR;

/// What a directory above a rules directory reports: the component that leads
/// to it appearing or disappearing, and the directory itself going away.
const STEP_MASK: u32 =
    libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_DELETE | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_ONLYDIR;

/// One directory the kernel reports about.
struct Watch {
    /// The descriptor the kernel gave the watch.
    wd: i32,
    /// The name of the component that leads one step closer to a rules
    /// directory, when the watched directory is above one; `None` when the
    /// watched directory is a rules directory itself.
    step: Option<OsString>,
}

/// One change the kernel reported.
struct Change {
    /// The watch it is about.
    wd: i32,
    /// What happened, as the `inotify` bits.
    mask: u32,
    /// The name inside the watched directory; empty when the change is about
    /// the directory itself.
    name: OsString,
}

/// The users' rules directories, as the kernel reports on them.
pub(crate) struct RulesWatch {
    inotify: OwnedFd,
    /// What is watched now, by directory.
    watches: BTreeMap<PathBuf, Watch>,
    /// The users whose rules directories are followed now.
    users: Vec<(u32, PathBuf)>,
    /// When the changes collected so far are to be handed to a reload.
    due_us: Option<u64>,
}

impl RulesWatch {
    /// A watcher over the rules directories of `users`.
    pub(crate) fn new(users: Vec<(u32, PathBuf)>) -> io::Result<Self> {
        // SAFETY: `inotify_init1` only creates a descriptor.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor that was just created is owned by this process
        // alone and is closed exactly once by `OwnedFd`.
        let inotify = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut watch = Self {
            inotify,
            watches: BTreeMap::new(),
            users,
            due_us: None,
        };
        watch.retarget();
        Ok(watch)
    }

    /// The descriptor that becomes readable when a watched directory
    /// changes.
    pub(crate) fn fd(&self) -> BorrowedFd<'_> {
        self.inotify.as_fd()
    }

    /// The users whose rules directories are followed now.
    pub(crate) fn users(&self) -> &[(u32, PathBuf)] {
        &self.users
    }

    /// Follows the rules directories of `users` from now on, in place of
    /// those followed so far, and asks for the packs to be read again: what
    /// a user who logged in or out may bring is not known before reading.
    pub(crate) fn set_users(&mut self, users: Vec<(u32, PathBuf)>, now_us: u64) {
        if users == self.users {
            return;
        }
        self.users = users;
        self.retarget();
        self.post(now_us);
    }

    /// Takes what the kernel reported, places the watches where the rules
    /// directories are now, and notes that the packs are to be read again.
    pub(crate) fn drain(&mut self, now_us: u64) -> io::Result<()> {
        let changes = read(&self.inotify)?;
        let mut changed = false;
        let by_wd: BTreeMap<i32, PathBuf> = self.watches.iter().map(|(path, watch)| (watch.wd, path.clone())).collect();
        for change in &changes {
            // The queue of the descriptor overflowed: what was dropped is not
            // known, so the directories are read as if everything changed.
            if change.wd < 0 {
                changed = true;
                continue;
            }
            let Some(path) = by_wd.get(&change.wd) else {
                // The watch was taken out while its changes were on their
                // way; they are about a directory that is no longer followed.
                continue;
            };
            let Some(watch) = self.watches.get(path) else {
                // The directory was taken out by an earlier change of this
                // batch.
                continue;
            };
            let interesting = match &watch.step {
                Some(step) => &change.name == step,
                None => true,
            };
            if !interesting {
                continue;
            }
            changed = true;
            if change.mask & (libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                // The directory is gone and the kernel dropped the watch;
                // only the table has to follow.
                self.watches.remove(path);
            }
        }
        if self.retarget() {
            changed = true;
        }
        if changed {
            self.post(now_us);
        }
        Ok(())
    }

    /// Whether the rule packs are to be read again now; `true` once per burst
    /// at most.
    pub(crate) fn take_reload(&mut self, now_us: u64) -> bool {
        match self.due_us {
            Some(due) if due <= now_us => {
                self.due_us = None;
                true
            }
            _ => false,
        }
    }

    /// When the changes collected so far are to be handed to a reload.
    pub(crate) fn due_us(&self) -> Option<u64> {
        self.due_us
    }

    /// Notes that a reload is to be asked for once the burst settles; a
    /// deadline that is already set stands, which is what folds a burst.
    fn post(&mut self, now_us: u64) {
        if self.due_us.is_none() {
            self.due_us = Some(now_us.saturating_add(DEBOUNCE_US));
        }
    }

    /// Places the watches where the rules directories are now; `true` when
    /// the set of watched directories or their roles changed.
    fn retarget(&mut self) -> bool {
        let mut wanted: BTreeMap<PathBuf, Option<OsString>> = BTreeMap::new();
        for (uid, dir) in &self.users {
            match watch_point(dir) {
                Some((path, step)) => {
                    wanted.insert(path, step);
                }
                None => log::log(
                    Level::Warning,
                    format_args!(
                        "the rules directory {} of user {uid} is not watched: no directory above it exists",
                        dir.display()
                    ),
                ),
            }
        }
        let mut changed = false;
        let stale: Vec<PathBuf> = self.watches.keys().filter(|path| !wanted.contains_key(*path)).cloned().collect();
        for path in stale {
            if let Some(watch) = self.watches.remove(&path) {
                // The kernel may have dropped the watch already; that is not
                // an error here.
                // SAFETY: the descriptor is open and the watch belongs to it.
                unsafe { libc::inotify_rm_watch(self.inotify.as_raw_fd(), watch.wd) };
                changed = true;
            }
        }
        for (path, step) in wanted {
            if let Some(watch) = self.watches.get(&path) {
                if watch.step == step {
                    continue;
                }
                // The same directory plays another role now: the watch is
                // placed again, with the mask the role asks for.
                if let Some(watch) = self.watches.remove(&path) {
                    // SAFETY: the descriptor is open and the watch belongs to
                    // it.
                    unsafe { libc::inotify_rm_watch(self.inotify.as_raw_fd(), watch.wd) };
                }
            }
            let mask = if step.is_none() { DIRECTORY_MASK } else { STEP_MASK };
            match add(&self.inotify, &path, mask) {
                Ok(wd) => {
                    self.watches.insert(path, Watch { wd, step });
                    changed = true;
                }
                // The directory vanished between the look and the watch; the
                // next change reports that and the watches are placed again.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => log::log_error(
                    Level::Warning,
                    &format!("the rules directory {} cannot be watched", path.display()),
                    &error,
                ),
            }
        }
        changed
    }
}

/// The directory to watch for `dir`, with the name that has to appear in it
/// when the directory is above `dir`. `None` when nothing but the filesystem
/// root exists above `dir`: watching the root would report the whole system
/// and still not say when a home directory that is not there appears.
fn watch_point(dir: &Path) -> Option<(PathBuf, Option<OsString>)> {
    if dir.is_dir() {
        return Some((dir.to_owned(), None));
    }
    let mut child = dir;
    while let Some(parent) = child.parent() {
        if parent.parent().is_none() {
            return None;
        }
        if parent.is_dir() {
            return Some((parent.to_owned(), child.file_name().map(OsString::from)));
        }
        child = parent;
    }
    None
}

/// Watches `path` for `mask`.
fn add(inotify: &OwnedFd, path: &Path, mask: u32) -> io::Result<i32> {
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the path holds a null byte"))?;
    // SAFETY: the descriptor is open and `name` is a NUL-terminated path.
    let wd = unsafe { libc::inotify_add_watch(inotify.as_raw_fd(), name.as_ptr(), mask) };
    if wd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(wd)
}

/// Every change the descriptor has for now. The descriptor does not block, so
/// a drained descriptor means no change is pending.
fn read(inotify: &OwnedFd) -> io::Result<Vec<Change>> {
    let mut changes = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        // SAFETY: the descriptor is open and `buffer` is writable for its
        // whole length.
        let count = unsafe { libc::read(inotify.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
        if count < 0 {
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::WouldBlock => return Ok(changes),
                io::ErrorKind::Interrupted => continue,
                _ => return Err(error),
            }
        }
        let count = count as usize;
        if count == 0 {
            return Ok(changes);
        }
        let header = std::mem::size_of::<libc::inotify_event>();
        let mut offset = 0usize;
        while offset + header <= count {
            // SAFETY: the event header lies within the bytes just read.
            let event = unsafe { std::ptr::read_unaligned(buffer.as_ptr().add(offset).cast::<libc::inotify_event>()) };
            let start = offset + header;
            let end = start + event.len as usize;
            if end > count {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "a change event is cut short"));
            }
            let name = &buffer[start..end];
            let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
            changes.push(Change {
                wd: event.wd,
                mask: event.mask,
                name: OsString::from_vec(name.to_vec()),
            });
            offset = end;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    use wident_core::Engine;
    use wident_model::{key, RejectedPack};
    use wident_providers::clock::monotonic_us;
    use wident_rules::{RuleSet, View};

    use super::*;

    /// How long a test waits for a change to be acted upon. A change that
    /// takes longer is a failure, not a slower run.
    const TIMEOUT: Duration = Duration::from_secs(3);
    /// How often the loop a test runs looks at the watcher.
    const TURN: Duration = Duration::from_millis(10);

    /// A private directory that removes itself.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "widentd-watch-test-{}-{tag}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("scratch directory is created");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        /// A directory of the scratch directory, made now.
        fn dir(&self, name: &str) -> PathBuf {
            let dir = self.0.join(name);
            std::fs::create_dir_all(&dir).expect("directory is created");
            dir
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A pack of a user's directory, naming the application `app`.
    fn pack(id: &str, app: &str) -> String {
        format!(
            r#"{{
                "schema": 1,
                "id": "{id}",
                "apps": [{{"id": "{app}", "match": {{"comm": "{app}"}}, "cpu": "interactive", "confidence": 0.9}}]
            }}"#
        )
    }

    /// A view of one unit of the user `uid`'s manager, with a name.
    fn user_subject(uid: u32, unit: &str, comm: &str) -> View {
        let mut view = View::new();
        view.set(key::UNIT, [unit]);
        view.set(
            key::CGROUP,
            [format!("/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/{unit}")],
        );
        view.set("comm", [comm]);
        view
    }

    /// The rules the daemon would be running: the packs of `users`, read the
    /// way the worker reads them.
    fn load(users: &[(u32, PathBuf)]) -> (RuleSet, Vec<RejectedPack>) {
        RuleSet::load_scoped(&[], users)
    }

    /// One turn of the daemon's loop, with the parts the worker and the
    /// thread that owns the core play: what the kernel reported is taken,
    /// and a reload the packs hold up to replaces the rules in force.
    fn turn(watch: &mut RulesWatch, engine: &mut Engine, users: &[(u32, PathBuf)]) -> usize {
        std::thread::sleep(TURN);
        watch.drain(monotonic_us()).expect("the changes are read");
        if !watch.take_reload(monotonic_us()) {
            return 0;
        }
        let (rules, rejected) = load(users);
        assert!(rejected.is_empty(), "the packs of the test are accepted: {rejected:?}");
        engine.replace_rules(monotonic_us(), rules);
        1
    }

    /// The number of turns until `settled` holds; panics when it never does.
    fn run_until(
        watch: &mut RulesWatch,
        engine: &mut Engine,
        users: &[(u32, PathBuf)],
        settled: impl Fn(&Engine) -> bool,
    ) -> (usize, Duration) {
        let start = Instant::now();
        let mut reloads = 0;
        while !settled(engine) {
            assert!(start.elapsed() < TIMEOUT, "nothing changed within {TIMEOUT:?}");
            reloads += turn(watch, engine, users);
        }
        (reloads, start.elapsed())
    }

    fn names(rules: &RuleSet, uid: u32, comm: &str) -> Option<String> {
        rules
            .match_name(&user_subject(uid, &format!("{comm}.scope"), comm))
            .winner
            .map(|hit| hit.reference)
    }

    #[test]
    fn a_pack_written_into_a_users_directory_is_in_force_and_its_removal_takes_it_out() {
        let scratch = Scratch::new("add-remove");
        let dir = scratch.dir("rules.d");
        let users = vec![(1000, dir.clone())];
        let mut watch = RulesWatch::new(users.clone()).expect("inotify");
        let mut engine = Engine::new(RuleSet::builtin().0);
        assert_eq!(names(engine.rules(), 1000, "editor"), None, "nothing names an editor yet");

        std::fs::write(dir.join("10-user.json"), pack("test.user", "editor")).expect("file is written");
        run_until(&mut watch, &mut engine, &users, |engine| names(engine.rules(), 1000, "editor").is_some());
        assert_eq!(
            names(engine.rules(), 1000, "editor").as_deref(),
            Some("test.user/editor"),
            "the pack written into the directory is in force"
        );

        std::fs::remove_file(dir.join("10-user.json")).expect("file is removed");
        run_until(&mut watch, &mut engine, &users, |engine| names(engine.rules(), 1000, "editor").is_none());
        assert_eq!(names(engine.rules(), 1000, "editor"), None, "the rule of the pack removed is gone");
    }

    #[test]
    fn a_rules_directory_made_after_the_start_is_found() {
        let scratch = Scratch::new("late");
        // Nothing of the path below the scratch directory exists when the
        // watcher starts: only the directory above the whole chain does.
        let dir = scratch.path().join("a").join("b").join("rules.d");
        let users = vec![(1000, dir.clone())];
        let mut watch = RulesWatch::new(users.clone()).expect("inotify");
        let mut engine = Engine::new(RuleSet::builtin().0);
        assert!(!watch.watches.contains_key(&dir), "nothing of the path is watched yet");

        std::fs::create_dir_all(&dir).expect("the directory is made");
        turn(&mut watch, &mut engine, &users);
        assert!(watch.watches.contains_key(&dir), "the directory made is watched: {:?}", watch.watches.keys());

        std::fs::write(dir.join("10-user.json"), pack("test.user", "editor")).expect("file is written");
        run_until(&mut watch, &mut engine, &users, |engine| names(engine.rules(), 1000, "editor").is_some());
        assert_eq!(
            names(engine.rules(), 1000, "editor").as_deref(),
            Some("test.user/editor"),
            "the pack written into the directory made later is in force"
        );
    }

    #[test]
    fn a_user_who_appears_is_followed_and_loaded_and_one_who_leaves_is_dropped() {
        let scratch = Scratch::new("sessions");
        let dir = scratch.dir("rules.d");
        std::fs::write(dir.join("10-user.json"), pack("test.user", "editor")).expect("file is written");
        // The daemon starts with nobody logged in, and the rule pack is there
        // already: only the session list says whether it is in force.
        let mut watch = RulesWatch::new(Vec::new()).expect("inotify");
        let mut engine = Engine::new(RuleSet::builtin().0);
        assert!(watch.watches.is_empty(), "nothing is watched without a session");

        let users = vec![(1000, dir.clone())];
        watch.set_users(users.clone(), monotonic_us());
        run_until(&mut watch, &mut engine, &users, |engine| names(engine.rules(), 1000, "editor").is_some());
        assert!(watch.watches.contains_key(&dir), "the rules directory of the user who appeared is watched");

        watch.set_users(Vec::new(), monotonic_us());
        run_until(&mut watch, &mut engine, &[], |engine| names(engine.rules(), 1000, "editor").is_none());
        assert!(watch.watches.is_empty(), "nothing is watched for a user who left");
        assert_eq!(names(engine.rules(), 1000, "editor"), None, "the packs of the user who left are gone");
    }

    #[test]
    fn a_burst_of_writes_is_read_once() {
        let scratch = Scratch::new("burst");
        let dir = scratch.dir("rules.d");
        let users = vec![(1000, dir.clone())];
        let mut watch = RulesWatch::new(users.clone()).expect("inotify");
        let mut engine = Engine::new(RuleSet::builtin().0);

        for _ in 0..5 {
            std::fs::write(dir.join("10-user.json"), pack("test.user", "editor")).expect("file is written");
        }
        let start = Instant::now();
        let mut reloads = 0;
        while start.elapsed() < Duration::from_secs(1) {
            reloads += turn(&mut watch, &mut engine, &users);
        }
        assert!(reloads >= 1, "the writes are noticed");
        assert!(reloads <= 2, "{reloads} reloads for one burst of writes");
        assert_eq!(names(engine.rules(), 1000, "editor").as_deref(), Some("test.user/editor"));
    }

    #[test]
    fn a_symbolic_link_in_a_users_directory_is_refused_with_its_reason() {
        let scratch = Scratch::new("symlink");
        let dir = scratch.dir("rules.d");
        let elsewhere = scratch.dir("elsewhere");
        let engine = Engine::new(RuleSet::builtin().0);
        let users = vec![(1000, dir.clone())];
        let mut watch = RulesWatch::new(users.clone()).expect("inotify");

        let linked = elsewhere.join("pack.json");
        std::fs::write(&linked, pack("test.linked", "editor")).expect("file is written");
        std::fs::write(dir.join("10-own.json"), pack("test.own", "player")).expect("file is written");
        std::os::unix::fs::symlink(&linked, dir.join("20-link.json")).expect("link is made");
        // The watcher folds the writes of a burst and asks for one reading
        // once they settle.
        let start = Instant::now();
        while !watch.take_reload(monotonic_us()) {
            assert!(start.elapsed() < TIMEOUT, "the change of the directory is not noticed within {TIMEOUT:?}");
            std::thread::sleep(TURN);
            watch.drain(monotonic_us()).expect("the changes are read");
        }

        // The link is a pack that is refused, and a reading with a refused
        // pack keeps the rule set in force: the directory is read, the pack
        // the link points at is not, and the refusal names the link.
        let (_rules, rejected) = load(&users);
        assert_eq!(rejected.len(), 1, "{rejected:?}");
        assert_eq!(rejected[0].path, dir.join("20-link.json").display().to_string());
        assert!(rejected[0].reason.contains("symbolic link"), "{rejected:?}");
        assert_eq!(names(engine.rules(), 1000, "player"), None, "nothing of the directory is in force");
        assert_eq!(names(engine.rules(), 1000, "editor"), None, "the pack the link points at is not read");
    }

    #[test]
    fn a_removed_rules_directory_takes_its_packs_out() {
        let scratch = Scratch::new("removed");
        let dir = scratch.dir("rules.d");
        let users = vec![(1000, dir.clone())];
        let mut watch = RulesWatch::new(users.clone()).expect("inotify");
        let mut engine = Engine::new(RuleSet::builtin().0);
        std::fs::write(dir.join("10-user.json"), pack("test.user", "editor")).expect("file is written");
        run_until(&mut watch, &mut engine, &users, |engine| names(engine.rules(), 1000, "editor").is_some());

        std::fs::remove_dir_all(&dir).expect("directory is removed");
        run_until(&mut watch, &mut engine, &users, |engine| names(engine.rules(), 1000, "editor").is_none());
        assert_eq!(names(engine.rules(), 1000, "editor"), None, "the rules of the directory removed are gone");
        assert!(!watch.watches.contains_key(&dir), "the directory removed is no longer watched");
        assert_eq!(watch.users(), users.as_slice(), "the user is followed still: the session did not end");
    }

    #[test]
    fn the_watch_climbs_to_the_first_directory_that_exists() {
        let scratch = Scratch::new("climb");
        let dir = scratch.path().join("a").join("b").join("rules.d");
        assert_eq!(
            watch_point(&dir),
            Some((scratch.path().to_owned(), Some(OsString::from("a")))),
            "the scratch directory is watched, for the component that leads to the rules directory"
        );
        std::fs::create_dir_all(scratch.path().join("a")).expect("directory is made");
        assert_eq!(
            watch_point(&dir),
            Some((scratch.path().join("a"), Some(OsString::from("b")))),
            "one level deeper once it exists"
        );
        assert_eq!(
            watch_point(Path::new("/no-such-home/.local/share/rules.d")),
            None,
            "a path below nothing but the root is not watched"
        );
    }
}
