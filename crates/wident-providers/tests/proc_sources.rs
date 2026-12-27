// SPDX-License-Identifier: Apache-2.0
//! Integration and live tests of the sources that read processes: the
//! process-events connector, pid file descriptors, `/proc/<pid>` and the
//! info of DRM descriptors.
//!
//! The tests that need no privilege and nothing from the machine run with
//! every `cargo test`. The others are ignored and say why. They run with
//! `cargo test -p wident-providers --test proc_sources -- --ignored --nocapture`.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod common;
use common::skip_if;

use wident_providers::drm;
use wident_providers::pidfd::{PidfdWatch, WatchId};
use wident_providers::procconn::{Connector, ProcEvent};
use wident_providers::procfs::{inspect, inspect_counted};
use wident_providers::{ReadMeter, monotonic_us};

/// The variables that are kept of an environment.
const KEPT: [(&str, &str); 12] = [
    ("SteamAppId", "440"),
    ("SteamGameId", "440"),
    ("FLATPAK_ID", "org.example.Game"),
    ("GAMEMODERUNEXEC", "/usr/bin/game --token hunter2"),
    ("container", "podman"),
    ("podman_runtime", "/usr/bin/crun"),
    ("UMU_ID", "umu-1091500"),
    ("GAMEID", "umu-1091500"),
    ("STORE", "steam"),
    ("HEROIC_APP_NAME", "Cyberpunk 2077"),
    ("HEROIC_APP_SOURCE", "gog"),
    ("LUTRIS_GAME_UUID", "2f2e8ae4-1d6e-4a0f-9e4c-3c6a1d2b9f10"),
];

/// Where `sleep` of this system is.
fn sleep_path() -> &'static str {
    for path in ["/bin/sleep", "/usr/bin/sleep"] {
        if Path::new(path).exists() {
            return path;
        }
    }
    panic!("no sleep program was found");
}

/// A `sleep` process a test may end whenever it likes. It is ended and
/// waited for when the guard goes away, whatever became of the test.
struct Sleeper(Child);

impl Sleeper {
    /// One that would run for half a minute, with only `variables` in its
    /// environment. The variables are passed in the order given, the way
    /// `execve` receives them.
    fn start(variables: &[(&str, &str)]) -> Self {
        let mut command = Command::new(sleep_path());
        command
            .arg("30")
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (name, value) in variables {
            command.env(name, value);
        }
        Self(command.spawn().expect("sleep can be started"))
    }

    fn pid(&self) -> u32 {
        self.0.id()
    }

    /// Ends the process and waits until it is reaped.
    fn end(&mut self) {
        self.0.kill().expect("sleep can be killed");
        self.0.wait().expect("sleep can be waited for");
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// State and number of threads as `/proc/<pid>/stat` states them, or `None`
/// while the file cannot be read or understood.
fn task_state(pid: u32) -> Option<(u8, u32)> {
    let text = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let close = text.iter().rposition(|&byte| byte == b')')?;
    let mut fields = std::str::from_utf8(&text[close + 1..]).ok()?.split_ascii_whitespace();
    let state = fields.next()?.as_bytes().first().copied()?;
    let threads = fields.nth(16)?.parse().ok()?;
    Some((state, threads))
}

/// Waits until the task is a zombie with at least `threads` threads of its
/// group still counted, for at most five seconds, and says whether it got
/// there.
fn wait_until_zombie(pid: u32, threads: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let is_zombie =
            task_state(pid).is_some_and(|(state, count)| state == b'Z' && count >= threads);
        if is_zombie || Instant::now() >= deadline {
            return is_zombie;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Reads a task of this user until its command line is there, for at most
/// five seconds, and gives the last read with its meter. For a moment during
/// its `execve` a task has its new name and its new command line already and
/// its environment not yet, so the loop waits for the command line as the
/// sign that the exec is over. The environment is not waited for here: the
/// inspection itself reads it again while it comes back empty, for a short
/// bounded while, so the environment of the read that is returned is the one
/// the task was started with.
fn inspected_after_exec(pid: u32) -> (wident_providers::procfs::TaskFacts, ReadMeter) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let meter = ReadMeter::new();
        let facts = inspect(pid, &meter, false)
            .expect("a task of this user can be read")
            .expect("the task exists");
        if facts.cmdline.is_some() || Instant::now() >= deadline {
            return (facts, meter);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Calls `drain` until it returns something, for at most five seconds.
fn ended_eventually(watch: &mut PidfdWatch) -> Vec<WatchId> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let ended = watch.drain().expect("draining works");
        if !ended.is_empty() || Instant::now() >= deadline {
            return ended;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Reads the connector until `done` holds for what was read since the call
/// began, for at most ten seconds, and gives what was read.
fn collect(connector: &mut Connector, done: impl Fn(&[ProcEvent]) -> bool) -> Vec<ProcEvent> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut events = connector.drain().expect("the connector decodes what it read");
    while !done(&events) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let mut waiting = libc::pollfd {
            fd: connector.fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `waiting` is one `pollfd` that lives for the call, as the
        // count says, and the call only writes into it.
        let ready = unsafe { libc::poll(&mut waiting, 1, remaining.as_millis() as libc::c_int) };
        if ready == 0 {
            panic!("nothing more arrived within ten seconds; read so far: {events:?}");
        }
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            panic!("waiting for the connector: {error}");
        }
        events.extend(connector.drain().expect("the connector decodes what it read"));
    }
    events
}

fn is_exec_of(event: &ProcEvent, pid: u32) -> bool {
    matches!(event, ProcEvent::Exec { pid: seen, .. } if *seen == pid)
}

fn is_exit_of(event: &ProcEvent, pid: u32) -> bool {
    matches!(event, ProcEvent::Exit { pid: seen, .. } if *seen == pid)
}

#[test]
fn the_environment_of_a_child_keeps_only_the_kept_variables() {
    let mut variables: Vec<(&str, &str)> = vec![
        ("HOME", "/home/nobody"),
        ("PATH", "/usr/bin"),
        ("LD_PRELOAD", "/tmp/evil.so"),
        ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
        ("XDG_RUNTIME_DIR", "/run/user/1000"),
    ];
    variables.extend(KEPT);
    let child = Sleeper::start(&variables);

    let (facts, meter) = inspected_after_exec(child.pid());
    assert_eq!(facts.task.pid, child.pid());
    assert!(facts.task.start_ticks > 0);
    assert_eq!(facts.comm, "sleep");
    assert_eq!(
        Path::new(facts.exe.as_deref().expect("sleep has an executable")).file_name(),
        Some(OsStr::new("sleep"))
    );
    assert_eq!(facts.cmdline.as_deref(), Some(format!("{} 30", sleep_path()).as_str()));
    let kept: BTreeMap<String, String> = KEPT
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    assert_eq!(facts.env, kept, "nothing else of the environment is kept");
    assert!(facts.pidfd.is_none(), "no pid file descriptor was asked for");
    // stat, cgroup, environ and cmdline: four files, and the executable
    // link is not one of them. The environment is read again while it comes
    // back empty, so a read that caught the exec costs a few more, at most
    // one for each of the eight times the environment is read.
    let reads = meter.reads();
    assert!(
        (4..=11).contains(&reads),
        "stat, cgroup, environ and cmdline, the environment read at most eight times: {reads}"
    );
}

#[test]
fn a_launcher_variable_set_to_nothing_is_kept_as_empty_text() {
    // The environment is cut down by name only: an entry whose value is
    // empty stays, as it does for every other kept variable, and it is the
    // identity layer that makes no id of it. `GAMEID` is kept verbatim
    // whatever it names; whether it names an umu id is decided there too.
    // An environment of empty values is a non-empty environment, so the
    // inspection does not wait for it either: the read reports it as it is.
    let child = Sleeper::start(&[("UMU_ID", ""), ("STORE", ""), ("GAMEID", "570"), ("HOME", "/home/nobody")]);
    let (facts, _) = inspected_after_exec(child.pid());
    assert_eq!(
        facts.env,
        BTreeMap::from([
            ("UMU_ID".to_owned(), String::new()),
            ("STORE".to_owned(), String::new()),
            ("GAMEID".to_owned(), "570".to_owned()),
        ])
    );
}

#[test]
fn a_task_without_an_environment_is_read_again_a_bounded_number_of_times() {
    // A process can really have no environment, and that cannot be told
    // apart from one whose environment the kernel has not written yet: the
    // environment is read eight times at most, and the read that comes last
    // is the answer.
    let child = Sleeper::start(&[]);
    let meter = ReadMeter::new();
    let (outcome, reads) = inspect_counted(child.pid(), &meter, false);
    let facts = outcome
        .expect("a task of this user can be read")
        .expect("the task exists");
    assert!(facts.env.is_empty(), "{:?}", facts.env);
    // stat, cgroup and cmdline once, the environment eight times.
    assert_eq!(reads.files, 11);
    assert_eq!(meter.reads(), reads.files);
    assert!(reads.environ && reads.cmdline);
}

#[test]
fn another_users_task_is_reported_without_what_may_not_be_read() {
    // Process 1 belongs to root. Its stat line and its cgroup are readable
    // by everyone; its executable and its environment only by root.
    // SAFETY: the call takes nothing and only returns a number.
    let is_root = unsafe { libc::geteuid() } == 0;
    let meter = ReadMeter::new();
    let facts = inspect(1, &meter, false)
        .expect("process 1 is read")
        .expect("process 1 exists");
    assert_eq!(facts.task.pid, 1);
    assert!(!facts.comm.is_empty());
    assert!(!facts.cgroup.is_empty());
    if is_root {
        // Root reads the environment; a container's init may well carry
        // `container`, which is one of the kept variables.
        assert!(facts.exe.is_some(), "root reads the executable of another user's task");
        assert!(facts.cmdline.is_some(), "root reads the command line of another user's task");
    } else {
        assert_eq!(facts.exe, None, "another user's executable is not read");
        assert!(
            facts.env.is_empty(),
            "without the right to inspect the task nothing of its environment is kept: {:?}",
            facts.env.keys().collect::<Vec<_>>()
        );
    }
}

#[test]
#[ignore = "needs root: reads the executable and the command line of a task of another user"]
fn root_reads_another_users_task_completely() {
    // Not root, nothing to read of anybody else's: skipped, and said so.
    // SAFETY: the call takes nothing and only returns a number.
    skip_if!(unsafe { libc::geteuid() } != 0, "this test needs root");
    let meter = ReadMeter::new();
    let facts = inspect(1, &meter, true)
        .expect("process 1 is read")
        .expect("process 1 exists");
    let executable = facts.exe.expect("root reads the executable");
    assert!(
        Path::new(&executable).exists(),
        "the executable of process 1 is {executable:?}"
    );
    let cmdline = facts.cmdline.expect("root reads the command line");
    assert!(!cmdline.is_empty());
    assert!(facts.pidfd.is_some());
    // The environment was read: the call would have failed on any error
    // other than a missing right, which root does not lack.
    assert_eq!(meter.reads(), 4);
}

#[test]
fn a_task_whose_thread_group_ended_is_not_inspected() {
    // The process ends by itself and is a zombie until it is waited for.
    let mut child = Command::new(sleep_path())
        .arg("0.1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("sleep can be started");
    assert!(wait_until_zombie(child.id(), 1), "the process ended");
    let stat = format!("/proc/{}/stat", child.id());
    assert!(Path::new(&stat).exists(), "and was not reaped");

    let meter = ReadMeter::new();
    assert!(
        matches!(inspect(child.id(), &meter, true), Ok(None)),
        "a task whose thread group ended is not a task any more"
    );
    assert!(
        matches!(inspect(child.id(), &meter, false), Ok(None)),
        "with and without a pid file descriptor"
    );
    child.wait().expect("the zombie can be reaped");
}

#[test]
fn a_task_that_was_reaped_is_not_inspected() {
    let mut child = Sleeper::start(&[]);
    let pid = child.pid();
    let meter = ReadMeter::new();
    let alive = inspect(pid, &meter, false)
        .expect("a task of this user can be read")
        .expect("the task exists");
    assert_eq!(alive.task.pid, pid);

    child.end();
    let after = inspect(pid, &meter, true).expect("reading goes on without the task");
    match after {
        None => {}
        Some(facts) if facts.task.start_ticks != alive.task.start_ticks => {
            // The pid number was handed to a new thread group, which only
            // happens once the kernel's pid counter has wrapped around.
            eprintln!("pid {pid} was handed on to a new thread group: nothing was verified");
        }
        Some(facts) => panic!("a reaped task is not a task any more: {facts:?}"),
    }
}

#[test]
fn a_task_without_drm_descriptors_has_no_counters() {
    let meter = ReadMeter::new();
    let now = monotonic_us();
    let found = drm::discover(std::process::id(), &meter, now).expect("own descriptor table");
    assert_eq!(found.pid, std::process::id());
    assert!(found.fds.is_empty());
    assert_eq!(found.scanned_us, now);
    assert!(matches!(
        drm::sample(std::process::id(), &found, &meter),
        Ok(None)
    ));
    assert_eq!(meter.reads(), 0, "nothing is read without a DRM descriptor");
}

#[test]
fn a_descriptor_number_that_now_belongs_to_something_else_gives_no_counters() {
    // What a scan found for a descriptor is stale once the task closed it
    // and gave its number to something that is no DRM descriptor.
    let not_drm = File::open("/dev/null").expect("/dev/null opens");
    let stale = drm::DrmFds {
        pid: std::process::id(),
        fds: vec![drm::DrmFd {
            fd: not_drm.as_raw_fd() as u32,
            client: Some(3035),
        }],
        scanned_us: 0,
    };
    let meter = ReadMeter::new();
    assert!(
        matches!(
            drm::sample(std::process::id(), &stale, &meter),
            Ok(None)
        ),
        "the task no longer holds a DRM descriptor"
    );
    assert_eq!(
        meter.reads(), 1,
        "the info of the descriptor was read to find that out"
    );
}

#[test]
fn a_descriptor_that_was_closed_gives_no_counters() {
    let stale = drm::DrmFds {
        pid: std::process::id(),
        fds: vec![drm::DrmFd {
            fd: 1_000_000,
            client: Some(1),
        }],
        scanned_us: 0,
    };
    let meter = ReadMeter::new();
    assert!(matches!(
        drm::sample(std::process::id(), &stale, &meter),
        Ok(None)
    ));
}

#[test]
#[ignore = "needs a DRM render node this user may open"]
fn a_render_node_of_this_process_is_counted() {
    let node = ["/dev/dri/renderD128", "/dev/dri/renderD129", "/dev/dri/renderD130"]
        .into_iter()
        .find_map(|path| File::open(path).ok());
    skip_if!(node.is_none(), "no DRM render node this user may open");
    let node = node.expect("a render node this user may open");
    let node_fd = node.as_raw_fd();
    eprintln!("render node open as descriptor {node_fd}");

    let meter = ReadMeter::new();
    let found = drm::discover(std::process::id(), &meter, monotonic_us())
        .expect("own descriptor table");
    assert_eq!(found.fds.len(), 1, "{:?}", found.fds);
    assert_eq!(found.fds[0].fd, node_fd as u32);
    assert!(
        found.fds[0].client.is_some(),
        "the driver states the client: {:?}",
        found.fds[0]
    );
    let counters = drm::sample(std::process::id(), &found, &meter)
        .expect("the info of the descriptor is read")
        .expect("the descriptor is there");
    assert!(counters.render.capacity >= 1);
    assert!(counters.decode.capacity >= 1);
    assert!(counters.compute.capacity >= 1);
    eprintln!("counters of this process on the render node: {counters:?}");

    drop(node);
    assert!(
        matches!(drm::sample(std::process::id(), &found, &meter), Ok(None)),
        "a closed descriptor is left out"
    );
}

#[test]
#[ignore = "needs python3: starts a thread group whose leader ends before its other threads"]
fn a_leader_that_ended_while_its_threads_live_on_is_still_a_task() {
    // The interpreter starts a thread and ends its own, the leader's, with
    // `pthread_exit`. The thread group lives on for three seconds.
    const PROGRAM: &str = r#"
import ctypes, os, threading, time
threading.Thread(target=lambda: time.sleep(3), daemon=True).start()
print(os.getpid(), flush=True)
ctypes.CDLL("libc.so.6").pthread_exit(None)
"#;
    let mut child = Command::new("python3")
        .args(["-I", "-c", PROGRAM])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .expect("python3 can be started");
    // Only the first line is read: the pipe stays open until the whole
    // thread group has ended.
    let mut line = String::new();
    BufReader::new(child.stdout.take().expect("stdout is piped"))
        .read_line(&mut line)
        .expect("the process reports its pid");
    let pid: u32 = line.trim().parse().expect("the first line is the pid");
    assert!(
        wait_until_zombie(pid, 2),
        "the leader ended and its thread is still there: {:?}",
        task_state(pid)
    );

    let meter = ReadMeter::new();
    let facts = inspect(pid, &meter, true)
        .expect("a task of this user can be read")
        .expect("a thread group that lives on is a task");
    assert_eq!(facts.task.pid, pid);
    assert!(!facts.comm.is_empty());
    assert!(!facts.cgroup.is_empty());
    assert_eq!(facts.exe, None, "the leader's executable link is gone");
    assert!(facts.env.is_empty(), "the leader's environment is gone");
    assert_eq!(facts.cmdline, None, "the leader's command line is gone");
    let pidfd = facts.pidfd.expect("a pid file descriptor was asked for");

    // The descriptor does not say the group ended while the thread lives.
    let mut watch = PidfdWatch::new().expect("epoll instance");
    let id = watch
        .watch(pid)
        .expect("the thread group exists")
        .expect("the thread group exists");
    assert!(watch.drain().expect("draining works").is_empty());
    drop(pidfd);

    child.wait().expect("the thread group ends by itself");
    assert_eq!(ended_eventually(&mut watch), vec![id]);
}

#[test]
#[ignore = "needs an exec limit above one mebibyte of environment, which a stack limit of at least 8 MiB gives"]
fn an_environment_longer_than_one_mebibyte_is_cut() {
    // Nine variables of 120000 bytes come before `SteamAppId`: together
    // more than the mebibyte that is read. The variables are passed in the
    // order given, so the six that matter come last.
    let big = "x".repeat(120_000);
    let mut variables: Vec<(String, String)> = (0..9)
        .map(|index| (format!("BIG{index}"), big.clone()))
        .collect();
    variables.push(("SteamAppId".to_owned(), "440".to_owned()));
    let variables: Vec<(&str, &str)> = variables
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();

    // The control: the same with small variables keeps the last one.
    let small: Vec<(&str, &str)> = vec![("BIG", "small"), ("SteamAppId", "440")];
    let control = Sleeper::start(&small);
    let meter = ReadMeter::new();
    let facts = inspect(control.pid(), &meter, false)
        .expect("a task of this user can be read")
        .expect("the task exists");
    assert_eq!(
        facts.env.get("SteamAppId").map(String::as_str),
        Some("440"),
        "within the mebibyte a variable is kept"
    );

    let child = Sleeper::start(&variables);
    let meter = ReadMeter::new();
    let facts = inspect(child.pid(), &meter, false)
        .expect("a task of this user can be read")
        .expect("the task exists");
    assert!(
        facts.env.is_empty(),
        "beyond the mebibyte nothing is seen: {:?}",
        facts.env.keys().collect::<Vec<_>>()
    );
    assert_eq!(facts.comm, "sleep", "the task itself is reported");
}

#[test]
#[ignore = "listens to the process events of the whole machine and needs the connector outside a container"]
fn exec_and_exit_of_a_child_arrive_through_the_connector() {
    let mut connector = Connector::subscribe()
        .expect("this machine accepts a subscription to its process events");
    let first = connector.drain().expect("the connector reads");
    assert!(
        first
            .iter()
            .any(|event| matches!(event, ProcEvent::Acknowledged { .. })),
        "the kernel's answer to the listen request: {first:?}"
    );
    assert!(
        first.iter().all(|event| !matches!(event, ProcEvent::Resync {})),
        "nothing was lost before the first read: {first:?}"
    );

    let before_us = monotonic_us();
    let mut child = Sleeper::start(&[]);
    let pid = child.pid();
    let mut events = collect(&mut connector, |events| {
        events.iter().any(|event| is_exec_of(event, pid))
    });
    // The child stays alive until its exec was seen, so that the exit
    // cannot overtake it.
    child.end();
    events.extend(collect(&mut connector, |events| {
        events.iter().any(|event| is_exit_of(event, pid))
    }));
    let after_us = monotonic_us();

    let fork = events
        .iter()
        .position(|event| matches!(event, ProcEvent::Fork { child: seen, .. } if *seen == pid))
        .expect("the fork of the child was announced");
    let exec = events.iter().position(|event| is_exec_of(event, pid)).unwrap();
    let exit = events.iter().position(|event| is_exit_of(event, pid)).unwrap();
    assert!(fork < exec && exec < exit, "fork, exec and exit in that order: {events:?}");

    let ProcEvent::Fork { parent, child_is_thread, at_us: fork_us, .. } = events[fork] else {
        unreachable!("found above")
    };
    assert_eq!(parent, std::process::id());
    assert!(!child_is_thread);
    let ProcEvent::Exec { at_us: exec_us, .. } = events[exec] else {
        unreachable!("found above")
    };
    let ProcEvent::Exit { tid, at_us: exit_us, .. } = events[exit] else {
        unreachable!("found above")
    };
    assert_eq!(tid, pid, "the leader was the last thread of its group");
    // The timestamps are the kernel's, on the same clock as the daemon's.
    assert!(before_us <= fork_us, "{before_us} {fork_us}");
    assert!(fork_us <= exec_us && exec_us <= exit_us, "{fork_us} {exec_us} {exit_us}");
    assert!(exit_us <= after_us, "{exit_us} {after_us}");
}

#[test]
#[ignore = "starts hundreds of processes to overflow the receive queue of the connector"]
fn a_full_receive_queue_surfaces_as_a_resync() {
    let mut connector = Connector::subscribe()
        .expect("this machine accepts a subscription to its process events");
    let mut rcvbuf: libc::c_int = 0;
    let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `rcvbuf` is an `int` that lives for the call and `length`
    // says how large it is; the call writes into both.
    let got = unsafe {
        libc::getsockopt(
            connector.fd().as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &mut rcvbuf as *mut libc::c_int as *mut libc::c_void,
            &mut length,
        )
    };
    assert_eq!(got, 0);
    // Each start is a fork, an exec and an exit: three datagrams of well
    // under a kibibyte each. Far more than the queue holds are started.
    let starts = (rcvbuf as usize / 700).clamp(600, 30_000);
    eprintln!("receive buffer {rcvbuf} bytes: starting {starts} processes");
    connector.drain().expect("the answer to the listen request is read");

    let mut started = std::collections::BTreeSet::new();
    for _ in 0..starts {
        let mut child = Command::new("/bin/true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("true can be started");
        started.insert(child.id());
        child.wait().expect("true ends at once");
    }

    let events = connector.drain().expect("every datagram the kernel kept decodes");
    assert!(
        events.iter().any(|event| matches!(event, ProcEvent::Resync {})),
        "a full receive queue is reported as lost messages: {} events",
        events.len()
    );
    let mut seen_exec = 0;
    for event in &events {
        match event {
            ProcEvent::Fork { child, .. } => assert!(*child > 0),
            ProcEvent::Exec { pid, .. } => {
                assert!(*pid > 0);
                if started.contains(pid) {
                    seen_exec += 1;
                }
            }
            ProcEvent::Exit { pid, tid, .. } => assert!(*pid > 0 && *tid > 0),
            ProcEvent::Acknowledged { .. } | ProcEvent::Resync {} => {}
        }
    }
    assert!(seen_exec > 0, "the kept datagrams are the start of the storm");
    eprintln!(
        "{} datagrams kept, {} of them the exec of a started process",
        events.len(),
        seen_exec
    );

    // The connector goes on working after the loss.
    let child = Sleeper::start(&[]);
    let pid = child.pid();
    let events = collect(&mut connector, |events| {
        events
            .iter()
            .any(|event| is_exec_of(event, pid))
    });
    assert!(events.iter().any(|event| is_exec_of(event, pid)));
}
