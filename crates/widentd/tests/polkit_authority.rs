// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 The Kleinia Authors
//! The daemon asks polkit with the arguments `CheckAuthorization` declares.
//!
//! A stand-in for the polkit authority is served on a session bus of the
//! test's own, under the name and at the path polkit is reached by. Its
//! `CheckAuthorization` names the parameters strictly as polkit does, so
//! zbus refuses a body of any other shape with `InvalidArgs` before the
//! stand-in is entered: a request built in the wrong shape fails here just
//! as it fails against a real polkit authority.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zbus::zvariant::{OwnedValue, Value};

/// Where the polkit authority lives.
const AUTHORITY_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
/// The name the polkit authority is reached by.
const AUTHORITY_NAME: &str = "org.freedesktop.PolicyKit1";

/// What the stand-in was asked, as `(subject kind, bus name)`.
#[derive(Default)]
struct Seen {
    subject: Mutex<Option<(String, String)>>,
}

/// The stand-in for the polkit authority.
struct Authority {
    seen: Arc<Seen>,
}

#[zbus::interface(name = "org.freedesktop.PolicyKit1.Authority")]
impl Authority {
    /// `CheckAuthorization` as polkit declares it:
    /// `((sa{sv})sa{ss}us) → (bba{ss})`. The subject is a structure whose
    /// kind is `"system-bus-name"` and whose details name the caller's bus
    /// name under `"name"`. The stand-in authorizes and records the subject.
    fn check_authorization(
        &self,
        subject: (String, HashMap<String, OwnedValue>),
        _action_id: String,
        _details: HashMap<String, String>,
        _flags: u32,
        _cancellation_id: String,
    ) -> (bool, bool, HashMap<String, String>) {
        let (kind, details) = subject;
        let name = details
            .get("name")
            .and_then(|value| match &**value {
                Value::Str(text) => Some(text.as_str().to_owned()),
                _ => None,
            })
            .unwrap_or_default();
        *self
            .seen
            .subject
            .lock()
            .expect("the record is not poisoned") = Some((kind, name));
        (true, false, HashMap::new())
    }
}

/// A session bus of the test's own, ended when the test ends.
struct PrivateBus {
    child: Child,
    address: String,
    work: Option<PathBuf>,
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(work) = &self.work {
            let _ = fs::remove_dir_all(work);
        }
    }
}

/// A session bus this machine can start, or `None` when it can start none.
///
/// The first of these that works is used:
///
/// 1. `dbus-daemon --session`, which prints the address of the bus it
///    serves once it is up;
/// 2. `dbus-broker-launch`, which is socket-activated: the listening socket
///    is handed to it as file descriptor 3, with `LISTEN_FDS` and
///    `LISTEN_PID` set by the shell that execs it;
/// 3. `Gio.TestDBus` through `python3` with PyGObject, which is the fallback
///    the shell tests of this repository use as well.
fn private_bus() -> Option<PrivateBus> {
    start_dbus_daemon()
        .or_else(start_broker)
        .or_else(start_test_dbus)
}

/// Waits until the bus at `address` answers, for a few seconds at most.
fn wait_until_ready(address: &str) -> bool {
    let ready = || {
        zbus::block_on(async {
            zbus::connection::Builder::address(address)
                .ok()?
                .build()
                .await
                .ok()
        })
        .is_some()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if ready() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Ends a bus that did not come up, so that its process does not linger.
fn abandon(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// The first line a child prints on its standard output.
fn first_line(child: &mut Child) -> Option<String> {
    let stdout = child.stdout.take()?;
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).ok()?;
    let line = line.trim().to_owned();
    if line.is_empty() {
        None
    } else {
        Some(line)
    }
}

/// Whether `name` is a program on the path.
fn on_path(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|directory| directory.join(name).is_file())
}

/// `dbus-daemon --session`, kept in the foreground so that the child is the
/// bus itself.
fn start_dbus_daemon() -> Option<PrivateBus> {
    if !on_path("dbus-daemon") {
        return None;
    }
    let mut child = Command::new("dbus-daemon")
        .args(["--session", "--print-address=1", "--nofork"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let Some(address) = first_line(&mut child) else {
        abandon(&mut child);
        return None;
    };
    if !wait_until_ready(&address) {
        abandon(&mut child);
        return None;
    }
    Some(PrivateBus {
        child,
        address,
        work: None,
    })
}

/// A socket-activated `dbus-broker-launch` on a socket of ours. The
/// listening socket has to be file descriptor 3 of the launcher and
/// `LISTEN_PID` its own pid, so a shell takes the socket over with `exec`
/// and the launcher keeps the shell's pid.
fn start_broker() -> Option<PrivateBus> {
    if !on_path("dbus-broker-launch") {
        return None;
    }
    let work = std::env::temp_dir().join(format!("wident-polkit-authority-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work).ok()?;
    let socket = work.join("bus");
    let listener = UnixListener::bind(&socket).ok()?;
    let raw = listener.as_raw_fd();
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            "exec env LISTEN_FDS=1 LISTEN_PID=$$ dbus-broker-launch --scope user",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: the child only moves the listening socket to descriptor 3 and
    // clears its close-on-exec flag before it becomes the launcher.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(raw, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().ok()?;
    drop(listener);
    let address = format!("unix:path={}", socket.display());
    if !wait_until_ready(&address) {
        abandon(&mut child);
        let _ = fs::remove_dir_all(&work);
        return None;
    }
    Some(PrivateBus {
        child,
        address,
        work: Some(work),
    })
}

/// A session bus that GLib starts and prints the address of.
fn start_test_dbus() -> Option<PrivateBus> {
    const STARTER: &str = "\
import gi
gi.require_version('Gio', '2.0')
from gi.repository import Gio, GLib
bus = Gio.TestDBus()
bus.up()
print(bus.get_bus_address(), flush=True)
GLib.MainLoop().run()
";
    let probe = Command::new("python3")
        .args(["-c", "import gi; gi.require_version('Gio', '2.0')"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?;
    if !probe.success() {
        return None;
    }
    let mut child = Command::new("python3")
        .args(["-c", STARTER])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let Some(address) = first_line(&mut child) else {
        abandon(&mut child);
        return None;
    };
    if !wait_until_ready(&address) {
        abandon(&mut child);
        return None;
    }
    Some(PrivateBus {
        child,
        address,
        work: None,
    })
}

#[test]
fn the_authority_receives_the_subject_as_the_structure_polkit_declares() {
    let Some(bus) = private_bus() else {
        eprintln!("SKIP: no private session bus (needs dbus-daemon, dbus-broker-launch, or python3 with PyGObject)");
        return;
    };
    let seen = Arc::new(Seen::default());
    let stand_in = Authority { seen: seen.clone() };
    let verdict = zbus::block_on(async {
        let connection = zbus::connection::Builder::address(bus.address.as_str())
            .expect("the address of the private bus is valid")
            .build()
            .await
            .expect("the private bus accepts a connection");
        connection
            .object_server()
            .at(AUTHORITY_PATH, stand_in)
            .await
            .expect("the stand-in serves polkit's path");
        connection
            .request_name(AUTHORITY_NAME)
            .await
            .expect("the stand-in takes polkit's name");
        widentd::dbus::ask_polkit(&connection, ":1.42").await
    });
    assert_eq!(
        verdict,
        Ok(true),
        "the stand-in authorizes, so the daemon reads a consent"
    );
    let (kind, name) = seen
        .subject
        .lock()
        .expect("the record is not poisoned")
        .clone()
        .expect("the stand-in was asked");
    assert_eq!(
        kind, "system-bus-name",
        "the subject is a bus name, as polkit declares"
    );
    assert_eq!(
        name, ":1.42",
        "the subject names the caller the daemon asked about"
    );
}
