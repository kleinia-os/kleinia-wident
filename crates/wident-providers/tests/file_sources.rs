// SPDX-License-Identifier: Apache-2.0
//! The sources that answer what an application is: desktop entries, the
//! RPM that owns a file, and the agents published on agentfs.
//!
//! Every input is synthetic. Desktop files, Flatpak installation files and
//! mount tables live below `tests/fixtures/`; everything else is written
//! into a directory below `/tmp` that the test creates and removes again,
//! and `rpm` is a `/bin/sh` script that answers like the program, the shape
//! of its output taken from below `tests/fixtures/rpm/`. The tests whose
//! names start with `the_host` read the machine they run on instead: its
//! desktop files and its mount table. The real `rpm` is asked only by a test
//! that is ignored, because the build host has no `rpm`.

use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use wident_model::{AgentClass, AgentInfo, DesktopEntry};

mod common;
use common::skip_if;
use wident_providers::acb::{
    parse_members, parse_mounts, parse_status, read_agents, mount_point, AcbError, AgentStatus,
    MembersFault, StatusFault, MEMBERS_LIMIT,
};
use wident_providers::desktop::{
    parse_desktop_entry, parse_installation_file, DesktopError, DesktopIndex, ParsedEntry,
    DESKTOP_LIMIT,
};
use wident_providers::fs::{ReadMeter, SMALL_LIMIT};
use wident_providers::rpm::{RpmError, RpmLookup, BATCH_MAX, MAX_TIMEOUT};

/// A directory below `/tmp` that exists for one test and is removed when
/// the guard is dropped, also when the test fails.
struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let path = PathBuf::from(format!("/tmp/wident-providers-{}-{label}", std::process::id()));
        match fs::remove_dir_all(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("leftover scratch directory cannot be removed: {error}"),
        }
        fs::create_dir(&path).expect("the scratch directory is created");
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

/// Taken by every test that writes a program and by every test that starts
/// a process, for as long as it does either.
///
/// The tests run in parallel threads of one process, and `fork` copies the
/// descriptors of the whole process. A fake that one thread is still
/// writing when another thread forks stays open for writing in the forked
/// child until that child has exec'd, and a program that is open for
/// writing cannot be exec'd: the call fails with `Text file busy`. Without
/// the lock that happened now and then to the fake that was written first.
static PROGRAMS: Mutex<()> = Mutex::new(());

/// Waits until no other test writes a program or starts a process.
fn one_at_a_time() -> MutexGuard<'static, ()> {
    PROGRAMS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Path of a fixture of this test.
fn fixture(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(relative)
}

fn fixture_bytes(relative: &str) -> Vec<u8> {
    fs::read(fixture(relative)).expect("the fixture exists")
}

fn entry(desktop_id: &str, categories: &[&str], workload: Option<&str>) -> DesktopEntry {
    DesktopEntry {
        desktop_id: desktop_id.to_owned(),
        categories: list(categories),
        workload: workload.map(str::to_owned),
    }
}

/// The strings of the literals, for comparisons.
fn list(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

/// The categories the index has for `id`; `None` when it has no entry.
fn categories_of(index: &DesktopIndex, desktop_id: &str) -> Option<Vec<String>> {
    index.lookup(desktop_id).map(|found| found.categories)
}

/// A desktop entry of `Type=Application` with these categories.
fn application(categories: &str) -> String {
    format!("[Desktop Entry]\nType=Application\nCategories={categories};\n")
}

// ---- desktop entries ------------------------------------------------------

/// An index over the fixture directories: the user directory of the
/// fixtures first, then the named directories below `tests/fixtures/desktop`.
fn fixture_index(system: &[&str]) -> (DesktopIndex, Arc<ReadMeter>) {
    let meter = Arc::new(ReadMeter::new());
    let data_dirs = system.iter().map(|name| fixture(&format!("desktop/{name}"))).collect();
    let index = DesktopIndex::open(
        Some(fixture("desktop/home")),
        Some(data_dirs),
        Arc::clone(&meter),
    )
    .expect("the index opens");
    (index, meter)
}

/// Creates an `applications` directory with the given desktop files, named
/// by their path below it, and opens an index over it alone.
fn index_over_files(scratch: &Scratch, files: &[(&str, &str)]) -> (DesktopIndex, Arc<ReadMeter>) {
    let home = scratch.path().join("home");
    fs::create_dir_all(home.join("applications")).expect("applications directory");
    for (name, text) in files {
        let path = home.join("applications").join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("subdirectory of applications");
        }
        fs::write(path, text).expect("desktop file");
    }
    let meter = Arc::new(ReadMeter::new());
    let index = DesktopIndex::open(Some(home), Some(Vec::new()), Arc::clone(&meter))
        .expect("the index opens");
    (index, meter)
}

#[test]
fn the_user_directory_outranks_the_system_directories() {
    let (index, _) = fixture_index(&["system-a", "system-b"]);
    assert_eq!(
        index.lookup("org.example.Home"),
        Some(entry("org.example.Home", &["Utility", "X-Home"], Some("build")))
    );
    assert_eq!(
        index.lookup("org.example.OnlyHome"),
        Some(entry("org.example.OnlyHome", &["Office", "X-Only-Home"], Some("video-call")))
    );
}

#[test]
fn system_directories_are_searched_in_order() {
    let (index, _) = fixture_index(&["system-a", "system-b"]);
    assert_eq!(categories_of(&index, "org.example.Both"), Some(list(&["X-Both-A"])));
    assert_eq!(categories_of(&index, "org.example.First"), Some(list(&["X-First"])));
    assert_eq!(categories_of(&index, "org.example.Second"), Some(list(&["X-Second"])));

    let (reversed, _) = fixture_index(&["system-b", "system-a"]);
    assert_eq!(categories_of(&reversed, "org.example.Both"), Some(list(&["X-Both-B"])));
}

#[test]
fn a_flatpak_export_is_searched_like_a_data_directory() {
    let (index, _) = fixture_index(&["system-a", "system-b", "flatpak/exports/share"]);
    assert_eq!(
        index.lookup("org.example.Flatpak"),
        Some(entry("org.example.Flatpak", &["X-Flatpak"], Some("game")))
    );
}

#[test]
fn a_dash_in_an_id_may_stand_for_a_directory_separator() {
    let (index, _) = fixture_index(&["system-a"]);
    // kde4/org.example.Nested.desktop.
    assert_eq!(
        index.lookup("kde4-org.example.Nested"),
        Some(entry("kde4-org.example.Nested", &["X-Nested-One"], None))
    );
    // Two dashes at once: org.example/tools/Nested.desktop.
    assert_eq!(
        index.lookup("org.example-tools-Nested"),
        Some(entry("org.example-tools-Nested", &["X-Nested-Two"], None))
    );
    // The file is looked up under its literal name first, so the entry
    // under that name wins over the one in the directory.
    assert_eq!(
        index.lookup("org.example-Ambiguous"),
        Some(entry("org.example-Ambiguous", &["X-Literal"], None))
    );
    // Only the entry in the directory exists.
    assert_eq!(
        index.lookup("org.example-OnlyExpanded"),
        Some(entry("org.example-OnlyExpanded", &["X-Only-Expanded"], None))
    );
}

#[test]
fn the_earlier_directory_wins_over_every_candidate_of_a_later_one() {
    let (index, _) = fixture_index(&["system-a"]);
    // The user directory has the entry in a directory, the system
    // directory under the literal name: the user directory wins.
    assert_eq!(
        index.lookup("kde4-org.example.Cross"),
        Some(entry("kde4-org.example.Cross", &["X-Home-Nested"], None))
    );
}

#[test]
fn only_entries_of_type_application_count() {
    let (index, _) = fixture_index(&[]);
    for absent in [
        "org.example.Link",
        "org.example.NoType",
        "org.example.OtherGroup",
        "org.example.Case",
        "org.example.Invalid",
        "org.example.Empty",
    ] {
        assert_eq!(index.lookup(absent), None, "{absent} is not an application");
    }
    assert_eq!(index.lookup("org.example.NotInstalled"), None);
}

#[test]
fn a_desktop_file_is_read_as_loosely_as_real_files_need() {
    let (index, _) = fixture_index(&[]);
    // Byte-order mark, line breaks of another system, comments, blank
    // lines, spaces around keys and values, and a repeated key.
    assert_eq!(
        index.lookup("org.example.Quirky"),
        Some(entry("org.example.Quirky", &["Utility", "X-Quirky"], None))
    );
    // The workload is taken from the entry's group only.
    assert_eq!(
        index.lookup("org.example.NoWorkload"),
        Some(entry("org.example.NoWorkload", &["Utility"], None))
    );
    assert_eq!(
        index.lookup("org.example.EmptyWorkload"),
        Some(entry("org.example.EmptyWorkload", &["Utility"], None))
    );
}

#[test]
fn parse_desktop_entry_needs_the_group_and_the_type() {
    assert_eq!(parse_desktop_entry(b""), None);
    assert_eq!(parse_desktop_entry(b"[Desktop Entry]\nCategories=Utility;\n"), None);
    assert_eq!(parse_desktop_entry(b"[Other]\nType=Application\nCategories=Utility;\n"), None);
    assert_eq!(parse_desktop_entry(b"Type=Application\nCategories=Utility;\n"), None);
    assert_eq!(parse_desktop_entry(b"\xff\xfe"), None);
    // A key before the first group belongs to none and is not read.
    assert_eq!(
        parse_desktop_entry(
            b"Categories=Before;\n[Desktop Entry]\nType=Application\nCategories=Utility;\n\
              X-Kleinia-Workload= \n"
        ),
        Some(ParsedEntry { categories: list(&["Utility"]), workload: None })
    );
    // A line that is neither a header nor a key does not end the group.
    assert_eq!(
        parse_desktop_entry(b"[Desktop Entry]\nnonsense\nType=Application\nCategories=A;;B;\n"),
        Some(ParsedEntry { categories: list(&["A", "B"]), workload: None })
    );
    // The entry's group may come back and is then read as one.
    assert_eq!(
        parse_desktop_entry(
            b"[Desktop Entry]\nType=Application\n[Other]\nType=Link\n[Desktop Entry]\n\
              Categories=Back;\n"
        ),
        Some(ParsedEntry { categories: list(&["Back"]), workload: None })
    );
}

#[test]
fn an_id_cannot_leave_the_search_directories() {
    let scratch = Scratch::new("desktop-outside");
    // A desktop file one level above the `applications` directory, where a
    // relative id with `..` would lead.
    fs::create_dir_all(scratch.path().join("home/applications")).expect("applications directory");
    let outside = scratch.path().join("secret.desktop");
    fs::write(&outside, "[Desktop Entry]\nType=Application\nCategories=X-Secret;\n").expect("bait");
    let meter = Arc::new(ReadMeter::new());
    let index = DesktopIndex::open(
        Some(scratch.path().join("home")),
        Some(Vec::new()),
        Arc::clone(&meter),
    )
    .expect("the index opens");

    for id in [
        "",
        "..",
        "../secret",
        "../../secret",
        "/secret",
        "/etc/passwd",
        "org.example/./Home",
        "org.example/../secret",
        "kde4-",
        "-kde4",
        "a--b",
        "x\0y",
    ] {
        assert_eq!(index.lookup(id), None, "{id:?}");
    }
    assert_eq!(meter.snapshot(), (0, 0), "nothing was read for a refused id");
}

#[test]
fn a_found_entry_is_read_once() {
    let (index, meter) = fixture_index(&[]);
    assert_eq!(meter.reads(), 0);
    let first = index.lookup("org.example.Home");
    assert_eq!(first.is_some(), true);
    let size = fs::metadata(fixture("desktop/home/applications/org.example.Home.desktop"))
        .expect("the file")
        .len();
    assert_eq!(meter.snapshot(), (1, size));
    for _ in 0..5 {
        assert_eq!(index.lookup("org.example.Home"), first);
    }
    assert_eq!(meter.reads(), 1);
}

/// Fails to compile when a type stops being shareable between threads.
fn assert_shared<T: Send + Sync>() {}

#[test]
fn lookups_from_many_threads_agree_and_read_each_file_once() {
    assert_shared::<DesktopIndex>();
    assert_shared::<RpmLookup>();
    let (index, meter) = fixture_index(&["system-a", "system-b"]);
    let index = Arc::new(index);
    let ids = [
        "org.example.Home",
        "org.example.Both",
        "org.example.First",
        "org.example.Second",
        "org.example.Quirky",
    ];
    let workers: Vec<_> = (0..8)
        .map(|_| {
            let index = Arc::clone(&index);
            thread::spawn(move || ids.iter().map(|id| index.lookup(id)).collect::<Vec<_>>())
        })
        .collect();
    let answers: Vec<Vec<Option<DesktopEntry>>> =
        workers.into_iter().map(|worker| worker.join().expect("a worker")).collect();
    for answer in &answers {
        assert_eq!(answer, &answers[0]);
        assert!(answer.iter().all(Option::is_some));
    }
    // Threads that miss the cache at the same moment may read the same
    // file more than once, but no more often than there are threads.
    let reads = meter.reads();
    assert!(reads >= ids.len() as u64 && reads <= 8 * ids.len() as u64, "{reads} reads");
}

#[test]
fn an_entry_that_is_not_installed_is_looked_up_again() {
    let scratch = Scratch::new("desktop-installed-later");
    let (index, _) = index_over_files(&scratch, &[]);
    assert_eq!(index.lookup("org.example.Late"), None);

    let file = scratch.path().join("home/applications/org.example.Late.desktop");
    fs::write(&file, "[Desktop Entry]\nType=Application\nCategories=X-Late;\n").expect("installed");
    assert_eq!(
        index.lookup("org.example.Late"),
        Some(entry("org.example.Late", &["X-Late"], None))
    );
}

#[test]
fn a_found_entry_stays_as_it_was_read() {
    let scratch = Scratch::new("desktop-changed-later");
    let file = "org.example.Changed.desktop";
    let (index, _) = index_over_files(&scratch, &[(file, &application("X-Before"))]);
    assert_eq!(categories_of(&index, "org.example.Changed"), Some(list(&["X-Before"])));

    fs::write(
        scratch.path().join("home/applications").join(file),
        application("X-After"),
    )
    .expect("upgraded");
    assert_eq!(categories_of(&index, "org.example.Changed"), Some(list(&["X-Before"])));
}

#[test]
fn a_file_at_or_over_the_limit_is_skipped() {
    let scratch = Scratch::new("desktop-oversized");
    let mut text = String::from("[Desktop Entry]\nType=Application\nCategories=X-Too-Big;\n");
    while text.len() < DESKTOP_LIMIT {
        text.push_str("# padding padding padding padding padding padding\n");
    }
    let (index, meter) = index_over_files(&scratch, &[("org.example.Big.desktop", &text)]);
    assert_eq!(index.lookup("org.example.Big"), None);
    assert_eq!(meter.snapshot(), (1, DESKTOP_LIMIT as u64));
    assert!(meter.bytes() < text.len() as u64, "the file was cut at the limit");
}

#[test]
fn search_directories_are_deduplicated_and_ordered() {
    let home = fixture("desktop/home");
    let system_a = fixture("desktop/system-a");
    let system_b = fixture("desktop/system-b");
    let meter = Arc::new(ReadMeter::new());
    let index = DesktopIndex::open(
        Some(home.clone()),
        Some(vec![
            system_a.clone(),
            system_a.join("."),
            PathBuf::from(format!("{}/", system_a.display())),
            system_b.clone(),
            home.clone(),
        ]),
        Arc::clone(&meter),
    )
    .expect("the index opens");
    let dirs = index.search_dirs();
    assert_eq!(
        &dirs[..3],
        [
            home.join("applications"),
            system_a.join("applications"),
            system_b.join("applications"),
        ]
        .as_slice()
    );
    // The fixed Flatpak installations follow, in Flatpak's own order.
    assert_eq!(
        &dirs[3..6],
        [
            PathBuf::from("/var/lib/flatpak/exports/share/applications"),
            PathBuf::from("/usr/local/lib/flatpak/exports/share/applications"),
            PathBuf::from("/usr/lib/flatpak/exports/share/applications"),
        ]
        .as_slice()
    );
    assert_eq!(dirs.len(), dirs.iter().collect::<std::collections::BTreeSet<_>>().len());
}

/// Environment of the child process that runs one case of
/// `defaults_come_from_the_environment`; its value names the case.
const DEFAULTS_CASE: &str = "WIDENT_DESKTOP_DEFAULTS_CASE";

/// The home directory the cases give the child.
const HOME: &str = "/home/example.user";

/// The `applications` directory of that home.
const USER_APPLICATIONS: &str = "/home/example.user/.local/share/applications";

/// The `applications` directories of the two default system data
/// directories.
const SYSTEM: [&str; 2] = ["/usr/local/share/applications", "/usr/share/applications"];

/// One case of `defaults_come_from_the_environment`.
struct DefaultsCase {
    /// Name the child is told by [`DEFAULTS_CASE`].
    name: &'static str,
    /// Variables set in the child once the three variables of the rules
    /// were removed from its environment.
    variables: &'static [(&'static str, &'static str)],
    /// The directories the index must start with.
    leading: Vec<PathBuf>,
}

fn case(
    name: &'static str,
    variables: &'static [(&'static str, &'static str)],
    leading: &[&str],
) -> DefaultsCase {
    DefaultsCase {
        name,
        variables,
        leading: leading.iter().map(PathBuf::from).collect(),
    }
}

fn defaults_cases() -> Vec<DefaultsCase> {
    vec![
        case("home", &[("HOME", HOME)], &[USER_APPLICATIONS, SYSTEM[0], SYSTEM[1]]),
        case(
            "xdg-home",
            &[("HOME", HOME), ("XDG_DATA_HOME", "/var/lib/example-data")],
            &["/var/lib/example-data/applications", SYSTEM[0], SYSTEM[1]],
        ),
        case(
            "empty-xdg-home",
            &[("HOME", HOME), ("XDG_DATA_HOME", "")],
            &[USER_APPLICATIONS, SYSTEM[0], SYSTEM[1]],
        ),
        case(
            "xdg-dirs",
            &[("HOME", HOME), ("XDG_DATA_DIRS", "/opt/a::relative:/usr/share:")],
            &[USER_APPLICATIONS, "/opt/a/applications", SYSTEM[1]],
        ),
        case(
            "relative",
            &[("HOME", "relative/home"), ("XDG_DATA_HOME", "relative/data")],
            &SYSTEM,
        ),
        case("nothing", &[], &SYSTEM),
    ]
}

/// The environment of a process cannot be changed for one test only, so
/// every case runs in a child copy of this test program.
#[test]
fn defaults_come_from_the_environment() {
    if let Ok(name) = std::env::var(DEFAULTS_CASE) {
        let case = defaults_cases()
            .into_iter()
            .find(|case| case.name == name)
            .expect("the case exists");
        let index =
            DesktopIndex::open(None, None, Arc::new(ReadMeter::new())).expect("the index opens");
        assert_eq!(&index.search_dirs()[..case.leading.len()], case.leading.as_slice());
        return;
    }
    // Starting the children forks, which the tests that write a fake must
    // not be doing at the same time.
    let _turn = one_at_a_time();
    for case in defaults_cases() {
        let mut child =
            Command::new(std::env::current_exe().expect("the test program has a path"));
        child
            .args(["--exact", "defaults_come_from_the_environment"])
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_DATA_DIRS")
            .env_remove("HOME")
            .env(DEFAULTS_CASE, case.name)
            .envs(case.variables.iter().copied());
        let output = child.output().expect("the child runs");
        assert!(
            output.status.success(),
            "case {} failed:\n{}\n{}",
            case.name,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn installation_files_name_their_directories() {
    assert_eq!(
        parse_installation_file(&fixture("flatpak/extra.ini"), &fixture_bytes("flatpak/extra.ini"))
            .expect("extra.ini"),
        [PathBuf::from("/mnt/extra/flatpak")]
    );
    assert_eq!(
        parse_installation_file(&fixture("flatpak/two.ini"), &fixture_bytes("flatpak/two.ini"))
            .expect("two.ini"),
        [PathBuf::from("/opt/flatpak-one"), PathBuf::from("/opt/flatpak-two")]
    );
}

#[test]
fn a_broken_installation_file_names_its_line() {
    let cases = [
        ("flatpak/no-path.ini", 1, "the installation names no Path"),
        ("flatpak/relative.ini", 2, "Path is empty or not absolute"),
        ("flatpak/stray-line.ini", 3, "neither a group header nor a key"),
        ("flatpak/key-before-group.ini", 1, "a key outside every group"),
        ("flatpak/not-utf8.ini", 2, "not valid UTF-8"),
    ];
    for (name, line, reason) in cases {
        let path = fixture(name);
        let error = parse_installation_file(&path, &fixture_bytes(name)).expect_err(name);
        assert!(
            matches!(&error, DesktopError::Malformed { line: at, reason: why, .. }
                if *at == line && *why == reason),
            "{name}: {error}"
        );
        assert_eq!(error.to_string(), format!("{}:{line}: {reason}", path.display()));
    }
}

/// What a reader who assumes a well-formed file takes from it. It is kept
/// apart from the module on purpose, to be a second opinion on the files
/// the host has installed.
fn naive_entry(desktop_id: &str, text: &[u8]) -> Option<DesktopEntry> {
    let text = String::from_utf8(text.to_vec()).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut inside = false;
    let mut kind = None;
    let mut categories = None;
    let mut workload = None;
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r').trim();
        if line.starts_with('[') {
            inside = line == "[Desktop Entry]";
            continue;
        }
        if !inside {
            continue;
        }
        if let Some(value) = line.strip_prefix("Type=") {
            kind = Some(value.trim());
        }
        if let Some(value) = line.strip_prefix("Categories=") {
            categories = Some(value.trim());
        }
        if let Some(value) = line.strip_prefix("X-Kleinia-Workload=") {
            workload = Some(Some(value.trim()));
        }
    }
    (kind == Some("Application")).then(|| DesktopEntry {
        desktop_id: desktop_id.to_owned(),
        categories: categories
            .unwrap_or("")
            .split(';')
            .filter(|category| !category.is_empty())
            .map(str::to_owned)
            .collect(),
        workload: workload.flatten().filter(|value| !value.is_empty()).map(str::to_owned),
    })
}

/// The first desktop files of the host, by name, are read and must agree
/// with a second, simpler reading of the same files.
#[test]
fn the_host_system_directory_is_read() {
    let directory = Path::new("/usr/share/applications");
    let mut names: Vec<String> = fs::read_dir(directory)
        .expect("the host has /usr/share/applications")
        .map(|entry| entry.expect("an entry").file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".desktop"))
        .collect();
    assert!(!names.is_empty(), "the host has desktop files to read");
    names.sort();
    names.truncate(8);

    let meter = Arc::new(ReadMeter::new());
    let index = DesktopIndex::open(
        Some(PathBuf::from("/nonexistent/data-home")),
        Some(vec![PathBuf::from("/usr/share")]),
        Arc::clone(&meter),
    )
    .expect("the index opens");
    for name in &names {
        let id = name.trim_end_matches(".desktop");
        let text = fs::read(directory.join(name)).expect("the desktop file");
        assert_eq!(index.lookup(id), naive_entry(id, &text), "{name}");
    }
    assert_eq!(meter.reads(), names.len() as u64, "every file was read exactly once");
}

proptest! {
    #![proptest_config(ProptestConfig::with_failure_persistence(FileFailurePersistence::Off))]

    /// A file placed under any of the spellings of an id is found by it.
    #[test]
    fn every_spelling_of_an_id_is_found(
        pieces in prop::collection::vec("[A-Za-z0-9._]{1,6}", 1..=4),
    ) {
        prop_assume!(pieces.iter().all(|piece| piece != "." && piece != ".."));
        let scratch = Scratch::new("desktop-spelling");
        let id = pieces.join("-");
        // One spelling for every way of turning the dashes between the
        // pieces into separators.
        for chosen in 0..(1usize << pieces.len() - 1) {
            let mut spelling = String::new();
            for (number, piece) in pieces.iter().enumerate() {
                spelling.push_str(piece);
                if number + 1 < pieces.len() {
                    spelling.push(if chosen & (1 << number) != 0 { '/' } else { '-' });
                }
            }
            let file = scratch
                .path()
                .join(format!("home-{chosen}/applications/{spelling}.desktop"));
            fs::create_dir_all(file.parent().expect("a directory"))
                .expect("applications directory");
            fs::write(&file, format!("[Desktop Entry]\nType=Application\nCategories=X-{chosen};\n"))
                .expect("desktop file");
            let index = DesktopIndex::open(
                Some(scratch.path().join(format!("home-{chosen}"))),
                Some(Vec::new()),
                Arc::new(ReadMeter::new()),
            )
            .expect("the index opens");
            assert_eq!(
                index.lookup(&id),
                Some(entry(&id, &[&format!("X-{chosen}")], None)),
                "file {spelling:?}"
            );
        }
    }
}

// ---- agentfs --------------------------------------------------------------

/// A `status` file as the kernel writes it.
fn status(name: &str, class: &str, state: &str, members: u32) -> String {
    format!(
        "aid: 7\nname: {name}\nclass: {class}\nstate: {state}\ncaps: 0x1\nmembers: {members}\n\
         queued_requests: 0\nqueued_events: 0\ndropped_events: 0\n\
         created_ns: 1234567890\nowner_uid: 1000\n"
    )
}

/// Writes the two files of one agent below `root`.
fn agent(root: &Path, name: &str, status: &str, members: &str) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).expect("the agent directory");
    fs::write(dir.join("status"), status).expect("status");
    fs::write(dir.join("members"), members).expect("members");
}

/// The agent and the fault of a `status` error; any other error fails the
/// test.
fn status_fault(error: AcbError) -> (Option<String>, StatusFault) {
    let AcbError::Status { agent, fault } = error else {
        panic!("not a status error: {error}");
    };
    (agent, fault)
}

/// The agent, the line and the fault of a `members` error; any other error
/// fails the test.
fn members_fault(error: AcbError) -> (Option<String>, usize, MembersFault) {
    let AcbError::Members { agent, line, fault } = error else {
        panic!("not a members error: {error}");
    };
    (agent, line, fault)
}

#[test]
fn a_status_file_gives_name_class_state_and_member_count() {
    let parsed = parse_status(&fixture_bytes("agentfs/status-app.txt")).expect("status of an app");
    assert_eq!(
        parsed,
        AgentStatus {
            name: "org.example.agent".to_owned(),
            class: AgentClass::App,
            running: true,
            member_count: 3,
        }
    );
    let dead = fixture_bytes("agentfs/status-sys-dead.txt");
    let system = parse_status(&dead).expect("status of a system agent");
    assert_eq!(system.name, "sys.exampled");
    assert_eq!(system.class, AgentClass::Sys);
    assert_eq!(system.running, false);
    assert_eq!(system.member_count, 0);
}

#[test]
fn a_faulty_status_file_names_what_is_wrong() {
    let full = status("org.example.agent", "app", "running", 1);
    let cases: [(&str, Vec<u8>, StatusFault); 8] = [
        ("not utf-8", b"name: \xff\n".to_vec(), StatusFault::NotUtf8),
        (
            "no separator",
            format!("{full}nonsense\n").into_bytes(),
            StatusFault::BadLine { line: 12 },
        ),
        (
            "no key",
            format!("{full}: value\n").into_bytes(),
            StatusFault::BadLine { line: 12 },
        ),
        (
            "repeated",
            format!("{full}state: dead\n").into_bytes(),
            StatusFault::Duplicate { key: "state", line: 12 },
        ),
        (
            "missing",
            full.replace("class: app\n", "").into_bytes(),
            StatusFault::Missing { key: "class" },
        ),
        (
            "empty name",
            status("", "app", "running", 1).into_bytes(),
            StatusFault::BadValue { key: "name", line: 2, text: String::new() },
        ),
        (
            "unknown class",
            status("a", "daemon", "running", 1).into_bytes(),
            StatusFault::BadValue { key: "class", line: 3, text: "daemon".to_owned() },
        ),
        (
            "unknown state",
            status("a", "sys", "zombie", 1).into_bytes(),
            StatusFault::BadValue { key: "state", line: 4, text: "zombie".to_owned() },
        ),
    ];
    for (what, text, fault) in cases {
        let error = parse_status(&text).expect_err(what);
        assert_eq!(status_fault(error), (None, fault.clone()), "{what}");
        assert_eq!(
            parse_status(&text).expect_err(what).to_string(),
            format!("status: {fault}"),
            "{what}"
        );
    }
    let count = status("a", "sys", "running", 1).replace("members: 1", "members: many");
    assert_eq!(
        status_fault(parse_status(count.as_bytes()).expect_err("a count that is not a number")),
        (None, StatusFault::BadValue { key: "members", line: 6, text: "many".to_owned() })
    );
    // A key the kernel adds later does not make the file unreadable.
    let extended = format!("{full}future: 1\n");
    assert_eq!(parse_status(extended.as_bytes()).expect("an added key").name, "org.example.agent");
}

#[test]
fn a_members_file_gives_the_pids() {
    let members = fixture_bytes("agentfs/members.txt");
    assert_eq!(parse_members(&members).expect("members"), [4242, 5, 77]);
    assert_eq!(parse_members(b"").expect("no members"), Vec::<u32>::new());
    // No line break after the last member, and a blank line in between.
    assert_eq!(parse_members(b"1\ta\n\n2\tb").expect("members"), [1, 2]);
}

#[test]
fn a_line_break_inside_a_process_name_does_not_add_a_member() {
    // The process name of pid 5 is "nautilus\ntoday": its second line
    // begins with a word, not with a pid and a tab.
    let broken = b"4242\twork\n5\tnautilus\ntoday\n77\tthree\ttabs\n";
    assert_eq!(parse_members(broken).expect("members"), [4242, 5, 77]);
    // A process name that ends in a line break leaves an empty line.
    assert_eq!(parse_members(b"4242\twork\n\n5\tname\n").expect("members"), [4242, 5]);
}

#[test]
fn a_faulty_members_file_names_its_line() {
    let error = parse_members(b"work\n4242\twork\n").expect_err("text before the first member");
    assert_eq!(error.to_string(), "members, line 1: text before the first member");
    assert_eq!(members_fault(error), (None, 1, MembersFault::BeforeFirstMember));

    let error = parse_members(b"4294967296\twork\n").expect_err("a number too large for a pid");
    assert_eq!(members_fault(error), (None, 1, MembersFault::BadPid));

    let error = parse_members(b"4242\twor\0k\n").expect_err("a NUL byte");
    assert_eq!(members_fault(error), (None, 1, MembersFault::NulByte));
}

#[test]
fn only_a_file_system_that_vanished_under_the_read_is_gone() {
    let absent = || std::io::Error::from_raw_os_error(libc::ENOENT);
    let denied = || std::io::Error::from_raw_os_error(libc::EACCES);
    let root = PathBuf::from("/agent");
    let status = root.join("org.example.agent/status");
    assert!(
        AcbError::List { path: root.clone(), source: absent() }.is_gone(),
        "the mount point is gone"
    );
    assert!(
        AcbError::Read { path: status.clone(), source: absent() }.is_gone(),
        "the agent is gone"
    );
    assert!(
        !AcbError::List { path: root.clone(), source: denied() }.is_gone(),
        "not allowed to list"
    );
    assert!(
        !AcbError::Read { path: status.clone(), source: denied() }.is_gone(),
        "not allowed to read"
    );
    assert!(!AcbError::TooLarge { path: status, limit: 1 }.is_gone());
    assert!(!AcbError::Status { agent: None, fault: StatusFault::NotUtf8 }.is_gone());
    assert!(!AcbError::Members { agent: None, line: 1, fault: MembersFault::NulByte }.is_gone());
    assert!(!AcbError::MountLine { line: 1, reason: "fewer than three fields" }.is_gone());
    assert!(!AcbError::MultipleMounts { mounts: Vec::new() }.is_gone());

    // Read end to end: a mount point that is not there.
    let scratch = Scratch::new("acb-gone");
    let error = read_agents(&scratch.path().join("agent"), &ReadMeter::new())
        .expect_err("no mount point");
    assert!(error.is_gone(), "{error}");
}

#[test]
fn the_mount_table_is_searched_for_agentfs() {
    let table = fixture_bytes("agentfs/mounts-agentfs.txt");
    assert_eq!(parse_mounts(&table).expect("table"), Some(PathBuf::from("/agent")));
    // Blanks, a tab and a backslash in a mount point are escaped in the
    // table and come back as the bytes they stand for.
    assert_eq!(
        parse_mounts(&fixture_bytes("agentfs/mounts-escaped.txt")).expect("table"),
        Some(PathBuf::from("/mnt/agent fs"))
    );
    let tab = PathBuf::from(std::ffi::OsString::from_vec(b"/run/agent\\x\ty".to_vec()));
    assert_eq!(
        parse_mounts(&fixture_bytes("agentfs/mounts-tab-backslash.txt")).expect("table"),
        Some(tab)
    );
    assert_eq!(parse_mounts(&fixture_bytes("agentfs/mounts-plain.txt")).expect("table"), None);
    assert_eq!(parse_mounts(b"").expect("an empty table"), None);
    // No line break after the last line.
    assert_eq!(
        parse_mounts(b"agentfs /agent agentfs rw 0 0").expect("table"),
        Some(PathBuf::from("/agent"))
    );
}

#[test]
fn a_mount_table_that_does_not_add_up_is_an_error() {
    let error = parse_mounts(&fixture_bytes("agentfs/mounts-twice.txt"))
        .expect_err("mounted twice");
    assert!(
        matches!(&error, AcbError::MultipleMounts { mounts }
            if *mounts == [PathBuf::from("/agent"), PathBuf::from("/other/agent")]),
        "{error}"
    );
    assert_eq!(error.to_string(), "agentfs is mounted more than once, /agent, /other/agent");

    let error = parse_mounts(&fixture_bytes("agentfs/mounts-short-line.txt"))
        .expect_err("a short line");
    assert!(
        matches!(&error, AcbError::MountLine { line: 2, reason: "fewer than three fields" }),
        "{error}"
    );

    let error = parse_mounts(&fixture_bytes("agentfs/mounts-bad-escape.txt"))
        .expect_err("a broken escape");
    assert!(matches!(&error, AcbError::MountLine { line: 1, .. }), "{error}");
}

/// The host has no agentfs; in a virtual machine that has, the answer must
/// agree with what the mount table says.
#[test]
fn the_host_mount_table_is_read() {
    let meter = ReadMeter::new();
    let found = mount_point(&meter).expect("the mount table reads");
    assert_eq!(meter.reads(), 1);
    let table = fs::read_to_string("/proc/self/mounts").expect("the mount table");
    let mounted = table.lines().any(|line| line.split(' ').nth(2) == Some("agentfs"));
    assert_eq!(found.is_some(), mounted, "{found:?}");
    if let Some(point) = found {
        assert!(point.is_dir(), "{} is the root of the file system", point.display());
    }
}

#[test]
fn a_tree_lists_the_running_agents_by_name() {
    let scratch = Scratch::new("acb-tree");
    let root = scratch.path();
    agent(root, "sys.exampled", &status("sys.exampled", "sys", "running", 1), "1\tinit\textra\n");
    agent(
        root,
        "org.example.zapp",
        &status("org.example.zapp", "app", "running", 3),
        "4242\twork\n5\tnautilus\n77\tthree\ttabs\n",
    );
    agent(root, "org.example.dead", &status("org.example.dead", "app", "dead", 0), "");
    // Unpublished between the listing and the read of its status.
    fs::create_dir(root.join("org.example.gone")).expect("an emptied directory");
    // Unpublished between the read of its status and that of its members.
    let half = root.join("org.example.half");
    fs::create_dir(&half).expect("a half emptied directory");
    fs::write(half.join("status"), status("org.example.half", "app", "running", 1))
        .expect("status");
    // Listed, but no agent.
    fs::write(root.join("org.example.file"), "not a directory\n").expect("a plain file");

    let meter = ReadMeter::new();
    assert_eq!(
        read_agents(root, &meter).expect("the tree reads"),
        [
            AgentInfo {
                name: "org.example.zapp".to_owned(),
                class: AgentClass::App,
                pids: vec![4242, 5, 77],
            },
            AgentInfo { name: "sys.exampled".to_owned(), class: AgentClass::Sys, pids: vec![1] },
        ]
    );
    // The status of the four agents that have one, then the members of the
    // two that run.
    assert_eq!(meter.reads(), 6);
}

#[test]
fn a_faulty_file_names_its_agent() {
    let scratch = Scratch::new("acb-faults");

    let status_root = scratch.path().join("status-root");
    let without_class =
        status("org.example.bad-status", "app", "running", 0).replace("class: app\n", "");
    agent(&status_root, "org.example.bad-status", &without_class, "");
    let error =
        read_agents(&status_root, &ReadMeter::new()).expect_err("a status without a class");
    assert_eq!(error.to_string(), "status of agent \"org.example.bad-status\": class is missing");
    assert_eq!(
        status_fault(error),
        (Some("org.example.bad-status".to_owned()), StatusFault::Missing { key: "class" })
    );

    let members_root = scratch.path().join("members-root");
    let running = status("org.example.bad-members", "sys", "running", 1);
    agent(&members_root, "org.example.bad-members", &running, "work\n");
    let error =
        read_agents(&members_root, &ReadMeter::new()).expect_err("members that start with text");
    assert_eq!(
        error.to_string(),
        "members of agent \"org.example.bad-members\", line 1: text before the first member"
    );
    assert_eq!(
        members_fault(error),
        (Some("org.example.bad-members".to_owned()), 1, MembersFault::BeforeFirstMember)
    );
}

#[test]
fn a_root_that_cannot_be_listed_is_an_error() {
    let scratch = Scratch::new("acb-root");
    let file = scratch.path().join("file");
    fs::write(&file, "not a directory\n").expect("a plain file");
    for root in [scratch.path().join("absent"), file.clone()] {
        let error = read_agents(&root, &ReadMeter::new()).expect_err("no tree there");
        let AcbError::List { path, .. } = &error else {
            panic!("not a listing error: {error}");
        };
        assert_eq!(path, &root);
        let expected = format!("cannot list {}: ", root.display());
        assert!(error.to_string().starts_with(&expected), "{error}");
    }
}

#[test]
fn a_file_that_cannot_be_read_whole_is_an_error() {
    let scratch = Scratch::new("acb-oversized");

    let status_root = scratch.path().join("status-root");
    let mut long = status("org.example.long-status", "app", "running", 0);
    while long.len() < SMALL_LIMIT {
        long.push_str("future: 0\n");
    }
    agent(&status_root, "org.example.long-status", &long, "");
    let error = read_agents(&status_root, &ReadMeter::new())
        .expect_err("a status that never ends");
    assert!(
        matches!(&error, AcbError::TooLarge { path, limit }
            if path == &status_root.join("org.example.long-status/status")
                && *limit == SMALL_LIMIT),
        "{error}"
    );

    let members_root = scratch.path().join("members-root");
    let line = "4194304\tname\n";
    let mut many = line.repeat(MEMBERS_LIMIT / line.len() + 1);
    many.truncate(MEMBERS_LIMIT);
    let running = status("org.example.long-members", "app", "running", 0);
    agent(&members_root, "org.example.long-members", &running, &many);
    let error = read_agents(&members_root, &ReadMeter::new())
        .expect_err("more members than the limit holds");
    assert!(
        matches!(&error, AcbError::TooLarge { path, limit }
            if path == &members_root.join("org.example.long-members/members")
                && *limit == MEMBERS_LIMIT),
        "{error}"
    );
}

fn continues_into_a_member(comm: &str) -> bool {
    comm.match_indices('\n').any(|(at, _)| {
        let after = &comm[at + 1..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        digits > 0 && after.as_bytes().get(digits) == Some(&b'\t')
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_failure_persistence(FileFailurePersistence::Off))]

    /// Whatever a process name contains, its pid is read back — with the
    /// one exception the format allows: a line break followed by a number
    /// and a tab reads as another member.
    #[test]
    fn members_are_read_back_whatever_a_process_name_contains(
        members in prop::collection::vec(("[1-9][0-9]{0,6}", "[a-z \t\n19]{0,8}"), 0..24),
    ) {
        prop_assume!(members.iter().all(|(_, comm)| !continues_into_a_member(comm)));
        let text: String = members.iter().map(|(pid, comm)| format!("{pid}\t{comm}\n")).collect();
        let pids: Vec<u32> = members.iter().map(|(pid, _)| pid.parse().expect("digits")).collect();
        prop_assert_eq!(parse_members(text.as_bytes()).expect("members parse"), pids);
    }

    /// A status file written like the kernel writes it reads back as it
    /// was written.
    #[test]
    fn a_status_file_reads_back_as_it_was_written(
        name in "[A-Za-z0-9._-]{1,20}",
        class in prop_oneof![Just("sys"), Just("app")],
        state in prop_oneof![Just("running"), Just("dead")],
        members in any::<u32>(),
    ) {
        let expected = AgentStatus {
            name: name.clone(),
            class: if class == "sys" { AgentClass::Sys } else { AgentClass::App },
            running: state == "running",
            member_count: members,
        };
        let written = status(&name, class, state, members);
        prop_assert_eq!(parse_status(written.as_bytes()).expect("status parses"), expected);
    }
}

// ---- RPM ------------------------------------------------------------------

/// Drops the options, up to and including `--`, so that only the paths are
/// left. It opens the body of every fake.
const SKIP_OPTIONS: &str = "while [ \"$1\" != -- ] && [ -n \"$1\" ]; do shift; done\nshift\n";

/// Every fake writes `pkg-<basename of the path>` for an owned path.
const OWNED: &str = "for p in \"$@\"; do printf 'pkg-%s\\n' \"$(basename \"$p\")\"; done\n";

/// Records what it was asked: its arguments, its environment and the
/// number of paths of every run.
const LOGGER: &str = r#"dir=$(dirname "$0")
printf '%s\n' "$@" >> "$dir/arguments"
env > "$dir/environment"
"#;

/// Appends the number of paths of one run to `sizes` in the directory of
/// the fake.
const LOG_SIZE: &str = "echo \"$#\" >> \"$dir/sizes\"\n";

/// Writes its own pid and that of a background process, then never ends.
const HANG: &str = r#"dir=$(dirname "$0")
sleep 60 &
echo $! > "$dir/background"
echo $$ > "$dir/main"
exec sleep 60
"#;

/// An executable `/bin/sh` script in the scratch directory.
fn program<S: AsRef<str>>(scratch: &Scratch, name: &str, body: S) -> PathBuf {
    let path = scratch.path().join(name);
    fs::write(&path, format!("#!/bin/sh\n{}", body.as_ref())).expect("the fake rpm is written");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
        .expect("the fake rpm is executable");
    path
}

/// A lookup that asks a fake `rpm` made of `body` and gives it time to
/// answer.
fn lookup_of(scratch: &Scratch, name: &str, body: impl AsRef<str>) -> RpmLookup {
    RpmLookup::new(program(scratch, name, body), Duration::from_secs(5))
}

/// A lookup that asks a copy of the script at a path below
/// `tests/fixtures/`. A script there replays what the real `rpm` writes for
/// one shape of answer, so that the recorded output of the program lives in
/// the repository instead of in a string literal.
fn fixture_lookup(scratch: &Scratch, name: &str, relative: &str) -> RpmLookup {
    let path = scratch.path().join(name);
    fs::copy(fixture(relative), &path).expect("the fixture script is copied");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
        .expect("the fixture script is executable");
    RpmLookup::new(path, Duration::from_secs(5))
}

/// What a fake `rpm` wrote into a file of the scratch directory.
fn recorded(scratch: &Scratch, file: &str) -> String {
    fs::read_to_string(scratch.path().join(file)).expect("the fake wrote the file")
}

/// `/usr/bin/org.example.<name>` for every name.
fn paths(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| format!("/usr/bin/org.example.{name}")).collect()
}

/// What a fake answers for `/usr/bin/org.example.<name>`.
fn owned(names: &[&str]) -> Vec<Option<String>> {
    names.iter().map(|name| Some(format!("pkg-org.example.{name}"))).collect()
}

/// Whether an environment recorded by a fake holds nothing but what
/// `/bin/sh` adds when it starts the script. The program is started with an
/// empty environment, but its interpreter is a shell, which exports a few
/// variables of its own before the first line runs.
fn inherits_nothing(environment: &str) -> bool {
    environment
        .lines()
        .filter_map(|line| line.split_once('='))
        .all(|(name, _)| ["OLDPWD", "PWD", "SHLVL", "_"].contains(&name))
}

/// The number in a file the fake `rpm` wrote.
fn pid_of(scratch: &Scratch, file: &str) -> u32 {
    fs::read_to_string(scratch.path().join(file))
        .expect("the fake wrote its pid")
        .trim()
        .parse()
        .expect("a pid")
}

fn process_present(pid: u32) -> bool {
    fs::metadata(format!("/proc/{pid}")).is_ok()
}

/// Waits for a process to be gone. It is killed before the test fails, so
/// that a failed assertion does not leave it running.
fn wait_until_gone(pid: u32, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while process_present(pid) {
        if Instant::now() >= deadline {
            // SAFETY: `kill` only sends a signal to the named process.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
            panic!("{what} {pid} is still running");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn every_path_owned_answers_the_package() {
    let _turn = one_at_a_time();
    let scratch = Scratch::new("rpm-all-owned");
    let lookup = lookup_of(&scratch, "rpm", format!("{SKIP_OPTIONS}{OWNED}"));
    assert_eq!(
        lookup.owners_of(&paths(&["tool-a", "tool-b"])).expect("the answers"),
        owned(&["tool-a", "tool-b"])
    );
}

#[test]
fn unowned_and_missing_paths_answer_none_in_the_order_asked() {
    let _turn = one_at_a_time();
    let scratch = Scratch::new("rpm-some-unowned");
    let lookup = fixture_lookup(&scratch, "rpm", "rpm/answer.sh");
    let names = ["tool-a", "unowned", "tool-b", "missing", "tool-c"];
    assert_eq!(
        lookup.owners_of(&paths(&names)).expect("the answers"),
        vec![
            Some("pkg-org.example.tool-a".to_owned()),
            None,
            Some("pkg-org.example.tool-b".to_owned()),
            None,
            Some("pkg-org.example.tool-c".to_owned()),
        ]
    );
}

#[test]
fn a_lone_unowned_path_and_a_lone_missing_path_answer_none() {
    let _turn = one_at_a_time();
    let scratch = Scratch::new("rpm-lone-unowned");
    let lookup = fixture_lookup(&scratch, "rpm", "rpm/answer.sh");

    // The unowned sentence alone on standard output, which is what rpm
    // writes when no path of the batch is owned.
    assert_eq!(lookup.owners_of(&paths(&["unowned"])).expect("the answer"), vec![None]);
    // The diagnostic alone on standard error, for a path that is not there.
    assert_eq!(lookup.owners_of(&paths(&["missing"])).expect("the answer"), vec![None]);
}

#[test]
fn output_that_does_not_account_for_the_paths_is_an_error() {
    let _turn = one_at_a_time();
    let scratch = Scratch::new("rpm-accounting");
    let names = ["tool-a", "tool-b"];

    // Two answers for one path.
    let two = format!("{SKIP_OPTIONS}printf 'pkg-a\\npkg-b\\n'\n");
    let lookup = lookup_of(&scratch, "flood", two);
    let error = lookup.owners_of(&paths(&names[..1])).expect_err("too many answers");
    assert!(
        matches!(error, RpmError::Count { first: 0, asked: 1, answered: 2, unowned: 0 }),
        "{error}"
    );

    // No answer and no diagnostic.
    let lookup = lookup_of(&scratch, "silent", format!("{SKIP_OPTIONS}exit 0\n"));
    let error = lookup.owners_of(&paths(&names)).expect_err("no answer at all");
    assert!(
        matches!(error, RpmError::Count { first: 0, asked: 2, answered: 0, unowned: 0 }),
        "{error}"
    );

    // A path answered on standard output and named on standard error.
    let body = format!(
        "{SKIP_OPTIONS}printf 'pkg-a\\npkg-b\\n'\n\
         printf 'error: file %s: No such file or directory\\n' \"$1\" >&2\n"
    );
    let lookup = lookup_of(&scratch, "both-sides", body);
    let error = lookup.owners_of(&paths(&names)).expect_err("answered and failed");
    assert!(
        matches!(error, RpmError::Count { first: 0, asked: 2, answered: 2, unowned: 1 }),
        "{error}"
    );

    // A path answered with a package name and with the unowned sentence.
    let body = format!(
        "{SKIP_OPTIONS}printf 'pkg-a\\n'\n\
         printf 'file %s is not owned by any package\\n' \"$1\"\n"
    );
    let lookup = lookup_of(&scratch, "owned-and-unowned", body);
    let error = lookup.owners_of(&paths(&names[..1])).expect_err("answered twice");
    assert!(
        matches!(error, RpmError::Count { first: 0, asked: 1, answered: 1, unowned: 1 }),
        "{error}"
    );
}

#[test]
fn a_diagnostic_that_names_no_asked_path_is_an_error() {
    let _turn = one_at_a_time();
    const DIAGNOSTIC: &str = "error: cannot open Packages index: No such file or directory";
    let scratch = Scratch::new("rpm-stray-stderr");
    let body = format!("{SKIP_OPTIONS}printf '{DIAGNOSTIC}\\n' >&2\nexit 1\n");
    let lookup = lookup_of(&scratch, "rpm", body);
    let error = lookup.owners_of(&paths(&["tool-a"])).expect_err("a failed query");
    assert!(
        matches!(&error, RpmError::StderrLine { line: 1, reason, text }
            if *reason == "names none of the paths asked" && text == DIAGNOSTIC),
        "{error}"
    );
}

#[test]
fn a_line_on_stdout_that_is_no_package_name_is_an_error() {
    let _turn = one_at_a_time();
    const SENTENCE: &str = "not owned by any package";
    let scratch = Scratch::new("rpm-bad-owner");

    let lookup = lookup_of(&scratch, "words", format!("{SKIP_OPTIONS}printf '{SENTENCE}\\n'\n"));
    let error = lookup.owners_of(&paths(&["tool-a"])).expect_err("a sentence for a package");
    assert!(
        matches!(&error, RpmError::BadOwner { line: 1, text } if text == SENTENCE),
        "{error}"
    );

    let lookup = lookup_of(&scratch, "empty", format!("{SKIP_OPTIONS}printf '\\n'\n"));
    let error = lookup.owners_of(&paths(&["tool-a"])).expect_err("an empty line for a package");
    assert!(matches!(&error, RpmError::BadOwner { line: 1, text } if text.is_empty()), "{error}");

    let lookup = lookup_of(&scratch, "cut", format!("{SKIP_OPTIONS}printf 'pkg-x'\n"));
    let error = lookup.owners_of(&paths(&["tool-a"])).expect_err("no final line break");
    assert!(matches!(error, RpmError::Unterminated), "{error}");

    // The unowned sentence about a path that was not asked, which is not an
    // answer to the question.
    let other = "file /usr/bin/org.example.other is not owned by any package";
    let lookup = lookup_of(&scratch, "other", format!("{SKIP_OPTIONS}printf '{other}\\n'\n"));
    let error = lookup.owners_of(&paths(&["tool-a"])).expect_err("a path that was not asked");
    assert!(
        matches!(&error, RpmError::BadOwner { line: 1, text } if text == other),
        "{error}"
    );
}

#[test]
fn a_program_that_runs_too_long_is_killed_with_its_group() {
    let _turn = one_at_a_time();
    let scratch = Scratch::new("rpm-hang");
    let lookup = RpmLookup::new(program(&scratch, "rpm", HANG), Duration::from_secs(1));
    let started = Instant::now();
    let error = lookup.owners_of(&paths(&["tool-a"])).expect_err("it never answers");
    let elapsed = started.elapsed();
    assert!(
        matches!(&error, RpmError::TimedOut { timeout, first: 0, count: 1 }
            if *timeout == Duration::from_secs(1)),
        "{error}"
    );
    assert!(elapsed >= Duration::from_secs(1) && elapsed < Duration::from_secs(5), "{elapsed:?}");

    // The process was waited for: not even a zombie is left.
    assert!(!process_present(pid_of(&scratch, "main")));
    // The process group was killed as a whole. The background process is
    // reaped by init, which may take a moment.
    wait_until_gone(pid_of(&scratch, "background"), "the background process");
}

#[test]
fn a_program_that_floods_its_output_is_stopped() {
    let _turn = one_at_a_time();
    let scratch = Scratch::new("rpm-flood");
    let lookup = lookup_of(&scratch, "rpm", format!("{SKIP_OPTIONS}yes pkg-x | head -n 200000\n"));
    let error = lookup.owners_of(&paths(&["tool-a"])).expect_err("it never stops writing");
    assert!(
        matches!(error, RpmError::OutputTooLarge { stream: "standard output", limit: 1_048_576 }),
        "{error}"
    );
}

#[test]
fn a_program_that_dies_from_a_signal_is_an_error() {
    let _turn = one_at_a_time();
    let scratch = Scratch::new("rpm-signal");
    let lookup = lookup_of(&scratch, "rpm", "kill -TERM $$\n");
    let error = lookup.owners_of(&paths(&["tool-a", "tool-b"])).expect_err("it dies");
    assert!(matches!(error, RpmError::Signaled { signal: 15, first: 0 }), "{error}");
}

#[test]
fn a_missing_program_is_reported_as_such() {
    let _turn = one_at_a_time();
    let program = PathBuf::from("/nonexistent/bin/rpm");
    let lookup = RpmLookup::new(program.clone(), Duration::from_secs(5));
    let error = lookup.owners_of(&paths(&["tool-a"])).expect_err("there is no program");
    assert!(
        matches!(&error, RpmError::ProgramMissing { program: asked } if asked == &program),
        "{error}"
    );
    assert_eq!(error.to_string(), "the RPM program /nonexistent/bin/rpm does not exist");
}

#[test]
fn many_paths_are_asked_in_batches() {
    let _turn = one_at_a_time();
    let scratch = Scratch::new("rpm-batches");
    let lookup = lookup_of(&scratch, "rpm", format!("{LOGGER}{SKIP_OPTIONS}{LOG_SIZE}{OWNED}"));
    let names: Vec<String> = (0..=BATCH_MAX * 2).map(|number| format!("tool-{number}")).collect();
    let owners = lookup.owners_of(&names).expect("the answers");
    assert_eq!(owners.len(), BATCH_MAX * 2 + 1);
    assert!(owners.iter().all(Option::is_some), "every path is owned in this scenario");
    assert_eq!(recorded(&scratch, "sizes"), format!("{}\n{}\n1\n", BATCH_MAX, BATCH_MAX));
    assert!(inherits_nothing(&recorded(&scratch, "environment")));
}

#[test]
fn the_program_is_asked_with_the_documented_arguments_and_nothing_of_the_environment() {
    let _turn = one_at_a_time();
    let scratch = Scratch::new("rpm-arguments");
    let lookup = lookup_of(&scratch, "rpm", format!("{LOGGER}{SKIP_OPTIONS}{OWNED}"));
    let paths = paths(&["tool-a", "tool-b"]);
    assert_eq!(lookup.owners_of(&paths).expect("the answers"), owned(&["tool-a", "tool-b"]));
    let expected: Vec<String> = ["-qf", "--qf", "%{NAME}\\n", "--"]
        .iter()
        .map(|argument| (*argument).to_owned())
        .chain(paths.iter().cloned())
        .collect();
    assert_eq!(recorded(&scratch, "arguments").lines().collect::<Vec<_>>(), expected);
    // The test process has variables that would leak, so the check below
    // has something to find.
    let own: String = std::env::vars_os()
        .map(|(name, value)| {
            format!("{}={}\n", name.to_string_lossy(), value.to_string_lossy())
        })
        .collect();
    assert!(!inherits_nothing(&own));
    let environment = recorded(&scratch, "environment");
    assert!(inherits_nothing(&environment), "{environment}");
}

#[test]
fn nothing_is_asked_for_nothing() {
    let _turn = one_at_a_time();
    let scratch = Scratch::new("rpm-nothing");
    let lookup = lookup_of(&scratch, "rpm", format!("{LOGGER}{SKIP_OPTIONS}{OWNED}"));
    assert_eq!(lookup.owners_of(&[]).expect("nothing to answer"), Vec::<Option<String>>::new());
    assert!(!scratch.path().join("arguments").exists(), "no program was started");
}

#[test]
fn a_path_with_a_nul_byte_is_refused_before_anything_is_started() {
    let _turn = one_at_a_time();
    let scratch = Scratch::new("rpm-nul-path");
    let lookup = lookup_of(&scratch, "rpm", format!("{LOGGER}{SKIP_OPTIONS}{OWNED}"));
    let input = ["/usr/bin/ok".to_owned(), "/usr/bin/bad\0path".to_owned()];
    let error = lookup.owners_of(&input).expect_err("a path with a NUL byte");
    assert!(matches!(error, RpmError::BadPath { index: 1 }), "{error}");
    assert!(!scratch.path().join("arguments").exists(), "no program was started");
}

#[test]
fn the_same_path_twice_is_one_question() {
    let _turn = one_at_a_time();
    let scratch = Scratch::new("rpm-twice");
    let lookup = lookup_of(&scratch, "rpm", format!("{LOGGER}{SKIP_OPTIONS}{LOG_SIZE}{OWNED}"));
    let path = "/usr/bin/org.example.tool".to_owned();
    assert_eq!(
        lookup.owners_of(&[path.clone(), path]).expect("the answers"),
        vec![Some("pkg-org.example.tool".to_owned()); 2]
    );
    assert_eq!(recorded(&scratch, "sizes"), "1\n");
}

#[test]
fn the_timeout_is_capped() {
    let program = PathBuf::from("/usr/bin/rpm");
    assert_eq!(
        RpmLookup::new(program.clone(), Duration::from_secs(60)).timeout(),
        MAX_TIMEOUT
    );
    assert_eq!(MAX_TIMEOUT, Duration::from_secs(10));
    let quarter = Duration::from_millis(250);
    assert_eq!(RpmLookup::new(program, quarter).timeout(), quarter);
}

/// The real `rpm`, on a machine that has one. The build host has none.
#[test]
#[ignore = "the host has no rpm"]
fn the_host_rpm_answers() {
    // A machine without rpm has nothing to ask; the test is skipped there
    // rather than failed, and says so.
    skip_if!(!Path::new("/usr/bin/rpm").exists(), "/usr/bin/rpm is not installed");
    let _turn = one_at_a_time();
    let lookup = RpmLookup::new(PathBuf::from("/usr/bin/rpm"), Duration::from_secs(10));
    let owners = lookup
        .owners_of(&[
            "/usr/bin/rpm".to_owned(),
            "/proc/self/no-such-file".to_owned(),
            "/tmp".to_owned(),
        ])
        .expect("rpm answers");
    assert_eq!(owners.len(), 3);
    assert_eq!(owners[0].as_deref(), Some("rpm"));
    assert_eq!(owners[1], None, "a path that does not exist is not owned");
    assert_eq!(owners[2], None, "no package owns /tmp");
}
