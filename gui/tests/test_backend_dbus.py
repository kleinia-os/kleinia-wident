# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""Tests of the D-Bus backend against a fake service on a private bus.

The bus is dbus-broker-launch socket-activated on a socket of the test's
own, as tests/lib/private-bus.sh does for the daemon; dbus-run-session is
the fallback. The fake ``io.kleinia.Wident`` object runs in a child
process, because a synchronous call to an object served by the calling
process on the same main context would wait for itself.

Nothing here touches the system bus. When neither bus tool exists the
tests are skipped, with the reason in the skip message.
"""

import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest
import warnings

warnings.filterwarnings(
    "ignore", category=DeprecationWarning, message=r".*asyncio\..*"
)

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

from kleinia_workloads import backend

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), os.pardir, os.pardir))
WORK = None
ADDRESS = None
BUS_PROCESS = None
HELPER = None
HELPER_LOG = None
CONNECTION = None

BUS_PY = """\
import os
import socket
import sys

listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
listener.bind(sys.argv[1])
listener.listen(64)
if listener.fileno() != 3:
    os.dup2(listener.fileno(), 3)
os.set_inheritable(3, True)
os.environ["LISTEN_FDS"] = "1"
os.environ["LISTEN_PID"] = str(os.getpid())
os.execvpe("dbus-broker-launch", ["dbus-broker-launch", "--scope", "user"], os.environ)
"""

HELPER_PY = '''\
import json
import sys
import threading

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

ADDRESS = sys.argv[1]
LOG = sys.argv[2]
BUS = "io.kleinia.Wident"
PATH = "/io/kleinia/Wident"
IFACE = "io.kleinia.Classify1"

PROFILE = {
    "schema": 2,
    "unit": "app-a.scope",
    "identity": {
        "launch": "user-app",
        "desktop_id": None,
        "desktop_categories": [],
        "flatpak_id": None,
        "steam_appid": None,
        "rpm": None,
        "exe": ["/usr/bin/example"],
        "exe_count": 1,
        "names": ["example"],
        "names_count": 1,
        "agent_class": None,
    },
    "attention": {"state": "focused", "fullscreen": False},
    "axes": {
        "cpu": {"value": "interactive", "confidence": 0.9, "source": "io.kleinia.core/focused-interactive", "stable_ms": 10},
        "io": {"value": "unknown", "confidence": 0.0, "source": None, "stable_ms": 0},
        "mem": {"value": "stable", "confidence": 0.5, "source": "io.kleinia.core/mem-stable", "stable_ms": 10},
    },
    "devices": {"gpu": None, "audio": None},
    "scenario": None,
    "stable_ms": 10,
    "evidence": [],
}

SYSTEM = {
    "schema": 2,
    "dominant": None,
    "focus": None,
    "subjects": 2,
    "tasks": 3,
    "sources": {"focus": {"health": "unavailable", "detail": "the extension is off"}},
    "rules": {"loaded": ["io.kleinia.core"], "rejected": [], "builtin_only": False},
}

HISTORY = {
    "schema": 2,
    "window_ms": 3600000,
    "now_ms": 1766931600000,
    "truncated": False,
    "system": [],
    "subjects": [],
}

STATE = {"reload": "deny", "history": "allow", "unit": "activating"}

CLASSIFY_XML = """
<node>
  <interface name="io.kleinia.Classify1">
    <method name="ListSubjects"><arg type="as" direction="out"/></method>
    <method name="GetProfile"><arg type="s" direction="in"/><arg type="s" direction="out"/></method>
    <method name="GetSystemState"><arg type="s" direction="out"/></method>
    <method name="ListScenarios"><arg type="a(ss)" direction="out"/></method>
    <method name="Resolve"><arg type="a{ss}" direction="in"/><arg type="s" direction="out"/></method>
    <method name="GetHistory"><arg type="u" direction="in"/><arg type="s" direction="out"/></method>
    <method name="Reload"/>
    <signal name="ProfileChanged"><arg type="s"/><arg type="s"/><arg type="t"/></signal>
    <signal name="SubjectRemoved"><arg type="s"/><arg type="t"/></signal>
    <signal name="SystemChanged"><arg type="s"/><arg type="t"/></signal>
  </interface>
</node>
"""

SYSTEMD_XML = """
<node>
  <interface name="org.freedesktop.systemd1.Manager">
    <method name="StartUnit">
      <arg type="s" direction="in"/>
      <arg type="s" direction="in"/>
      <arg type="o" direction="out"/>
    </method>
    <method name="GetUnit">
      <arg type="s" direction="in"/>
      <arg type="o" direction="out"/>
    </method>
  </interface>
  <interface name="org.freedesktop.systemd1.Unit">
    <property name="ActiveState" type="s" access="read"/>
  </interface>
</node>
"""

UNIT_PATH = "/org/freedesktop/systemd1/unit/kleinia_2dwidentd_2eservice"

connection = Gio.DBusConnection.new_for_address_sync(
    ADDRESS,
    Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
    | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION,
    None,
    None,
)


def reply(invocation, signature, value):
    invocation.return_value(GLib.Variant(signature, value))


def refuse(invocation, name, message):
    invocation.return_dbus_error(name, message)


def on_classify(conn, sender, path, interface, method, params, invocation):
    if method == "ListSubjects":
        reply(invocation, "(as)", (["app-a.scope", "app-b.scope"],))
    elif method == "GetProfile":
        unit = params.unpack()[0]
        if unit == "bad.scope":
            refuse(invocation, "org.freedesktop.DBus.Error.UnknownObject", "no such subject")
        else:
            reply(invocation, "(s)", (json.dumps(PROFILE),))
    elif method == "GetSystemState":
        reply(invocation, "(s)", (json.dumps(SYSTEM),))
    elif method == "ListScenarios":
        reply(invocation, "(a(ss))",
              ((("build", "io.kleinia.apps.dev"), ("game", "io.kleinia.core")),))
    elif method == "Resolve":
        keys = params.unpack()[0]
        if keys.get("comm") == "fail":
            refuse(invocation, "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired",
                   "interactive authorization required")
        else:
            reply(invocation, "(s)", (json.dumps(PROFILE),))
    elif method == "GetHistory":
        if STATE["history"] == "deny":
            refuse(invocation, "org.freedesktop.DBus.Error.AccessDenied",
                   "authorization required to read the history")
        else:
            reply(invocation, "(s)", (json.dumps(HISTORY),))
    elif method == "Reload":
        if STATE["reload"] == "allow":
            invocation.return_value(GLib.Variant("()", ()))
        elif STATE["reload"] == "cancel":
            refuse(invocation, "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired",
                   "interactive authorization required")
        else:
            refuse(invocation, "org.freedesktop.DBus.Error.AccessDenied",
                   "authorization required to reload the workload identification rules")
    else:
        refuse(invocation, "org.freedesktop.DBus.Error.UnknownMethod", "no such method")


def on_systemd(conn, sender, path, interface, method, params, invocation):
    if method == "StartUnit":
        unit, mode = params.unpack()
        flags = invocation.get_message().get_flags()
        interactive = bool(
            flags & Gio.DBusMessageFlags.ALLOW_INTERACTIVE_AUTHORIZATION
        )
        with open(LOG, "a", encoding="utf-8") as handle:
            handle.write(
                "started %s %s interactive=%s\\n" % (unit, mode, interactive)
            )
        reply(invocation, "(o)", ("/org/freedesktop/systemd1/job/1",))
    elif method == "GetUnit":
        unit = params.unpack()[0]
        if STATE["unit"] == "missing":
            refuse(invocation, "org.freedesktop.systemd1.NoSuchUnit",
                   "Unit %s not found." % unit)
        else:
            reply(invocation, "(o)", (UNIT_PATH,))
    else:
        refuse(invocation, "org.freedesktop.DBus.Error.UnknownMethod", "no such method")


def on_unit_property(conn, sender, path, interface, name):
    if name == "ActiveState":
        return GLib.Variant("s", STATE["unit"])
    return None


def on_unit_method(conn, sender, path, interface, method, params, invocation):
    refuse(invocation, "org.freedesktop.DBus.Error.UnknownMethod", "no such method")


classify = Gio.DBusNodeInfo.new_for_xml(CLASSIFY_XML).interfaces[0]
systemd_node = Gio.DBusNodeInfo.new_for_xml(SYSTEMD_XML)
systemd = systemd_node.interfaces[0]
unit = systemd_node.interfaces[1]
connection.register_object(PATH, classify, on_classify, None, None)
connection.register_object("/org/freedesktop/systemd1", systemd, on_systemd, None, None)
connection.register_object(UNIT_PATH, unit, on_unit_method, on_unit_property, None)


def own_name():
    Gio.bus_own_name_on_connection(connection, BUS, Gio.BusNameOwnerFlags.NONE, None, None)


own_name()
Gio.bus_own_name_on_connection(
    connection, "org.freedesktop.systemd1", Gio.BusNameOwnerFlags.NONE, None, None
)


def emit_profile():
    connection.emit_signal(None, PATH, IFACE, "ProfileChanged",
                           GLib.Variant("(sst)", ("app-a.scope", json.dumps(PROFILE), 1)))


def emit_removed():
    connection.emit_signal(None, PATH, IFACE, "SubjectRemoved",
                           GLib.Variant("(st)", ("app-b.scope", 2)))


def emit_system():
    connection.emit_signal(None, PATH, IFACE, "SystemChanged",
                           GLib.Variant("(st)", (json.dumps(SYSTEM), 3)))


def handle(command):
    if command == "emit-profile":
        emit_profile()
    elif command == "emit-removed":
        emit_removed()
    elif command == "emit-system":
        emit_system()
    elif command == "release-name":
        connection.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus",
                             "org.freedesktop.DBus", "ReleaseName",
                             GLib.Variant("(s)", (BUS,)), None,
                             Gio.DBusCallFlags.NONE, 2000, None)
    elif command == "own-name":
        own_name()
    elif command == "reload-allow":
        STATE["reload"] = "allow"
    elif command == "reload-cancel":
        STATE["reload"] = "cancel"
    elif command == "reload-deny":
        STATE["reload"] = "deny"
    elif command == "history-deny":
        STATE["history"] = "deny"
    elif command == "history-allow":
        STATE["history"] = "allow"
    elif command.startswith("unit-"):
        STATE["unit"] = command[len("unit-"):]
    return False


loop = GLib.MainLoop()


def read_stdin():
    for line in sys.stdin:
        command = line.strip()
        if not command:
            continue
        if command == "exit":
            GLib.idle_add(loop.quit)
            return
        GLib.idle_add(handle, command)


threading.Thread(target=read_stdin, daemon=True).start()
print("ready", flush=True)
loop.run()
'''


def _start_broker(directory):
    path = os.path.join(directory, "bus")
    script = os.path.join(directory, "bus.py")
    with open(script, "w", encoding="utf-8") as handle:
        handle.write(BUS_PY)
    process = subprocess.Popen(
        [sys.executable, script, path],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    address = f"unix:path={path}"
    deadline = time.monotonic() + 10.0
    while time.monotonic() < deadline:
        if process.poll() is not None:
            break
        try:
            probe = _connect(address)
        except GLib.Error:
            time.sleep(0.05)
            continue
        probe.close_sync(None)
        return process, address
    process.terminate()
    process.wait()
    return None, None


def _start_run_session(directory):
    process = subprocess.Popen(
        [
            "dbus-run-session",
            "--",
            "sh",
            "-c",
            'printf "%s\\n" "$DBUS_SESSION_BUS_ADDRESS"; sleep 120',
        ],
        stdout=subprocess.PIPE,
        text=True,
    )
    address = process.stdout.readline().strip()
    if not address:
        process.terminate()
        return None, None
    return process, address


def _connect(address):
    return Gio.DBusConnection.new_for_address_sync(
        address,
        Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
        | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION,
        None,
        None,
    )


def _name_has_owner(name):
    try:
        result = CONNECTION.call_sync(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameHasOwner",
            GLib.Variant("(s)", (name,)),
            None,
            Gio.DBusCallFlags.NONE,
            1_000,
            None,
        )
    except GLib.Error:
        return False
    return result.unpack()[0]


def pump(predicate, timeout=5.0):
    context = GLib.MainContext.default()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        while context.iteration(False):
            pass
        if predicate():
            return True
        time.sleep(0.005)
    return predicate()


def setUpModule():
    global WORK, ADDRESS, BUS_PROCESS, HELPER, HELPER_LOG, CONNECTION
    # GLib's main context override imports gi.events on every iteration, and
    # that import warns about the asyncio policy on Python 3.14; the warning
    # says nothing about this code. unittest installs its own filter before
    # the module is imported, so the filter has to be installed here again.
    warnings.filterwarnings(
        "ignore", category=DeprecationWarning, message=r".*asyncio\..*"
    )
    WORK = tempfile.mkdtemp(prefix="kleinia-workloads-dbus-")
    HELPER_LOG = os.path.join(WORK, "helper.log")
    if shutil.which("dbus-broker-launch"):
        BUS_PROCESS, ADDRESS = _start_broker(WORK)
    elif shutil.which("dbus-run-session"):
        BUS_PROCESS, ADDRESS = _start_run_session(WORK)
    else:
        shutil.rmtree(WORK, ignore_errors=True)
        raise unittest.SkipTest(
            "neither dbus-broker-launch nor dbus-run-session is installed; "
            "a private bus cannot be started"
        )
    if ADDRESS is None:
        shutil.rmtree(WORK, ignore_errors=True)
        BUS_PROCESS = None
        raise unittest.SkipTest("the private bus did not come up")
    CONNECTION = _connect(ADDRESS)
    helper = os.path.join(WORK, "helper.py")
    with open(helper, "w", encoding="utf-8") as handle:
        handle.write(HELPER_PY)
    environment = dict(os.environ, PYTHONWARNINGS="ignore::DeprecationWarning")
    HELPER = subprocess.Popen(
        [sys.executable, helper, ADDRESS, HELPER_LOG],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        env=environment,
    )
    if not pump(lambda: _name_has_owner("io.kleinia.Wident"), 10.0):
        tearDownModule()
        raise unittest.SkipTest("the fake service did not take its bus name")


def tearDownModule():
    global WORK, BUS_PROCESS, HELPER, CONNECTION
    if HELPER is not None:
        try:
            HELPER.stdin.write("exit\n")
            HELPER.stdin.flush()
        except (BrokenPipeError, ValueError):
            pass
        try:
            HELPER.wait(timeout=5)
        except subprocess.TimeoutExpired:
            HELPER.kill()
            HELPER.wait()
        for stream in (HELPER.stdin, HELPER.stdout):
            if stream is not None:
                stream.close()
        HELPER = None
    if CONNECTION is not None:
        try:
            CONNECTION.close_sync(None)
        except GLib.Error:
            pass
        CONNECTION = None
    if BUS_PROCESS is not None:
        BUS_PROCESS.terminate()
        try:
            BUS_PROCESS.wait(timeout=5)
        except subprocess.TimeoutExpired:
            BUS_PROCESS.kill()
            BUS_PROCESS.wait()
        BUS_PROCESS = None
    if WORK is not None:
        shutil.rmtree(WORK, ignore_errors=True)
        WORK = None


class DBusBackendTest(unittest.TestCase):
    def setUp(self):
        self.command("own-name")
        self.command("reload-deny")
        self.command("history-allow")
        self.command("unit-activating")
        if not pump(lambda: _name_has_owner("io.kleinia.Wident")):
            self.fail("the fake service is not on the bus")
        self.states = []
        self.changes = []
        self.instance = backend.DBusBackend(bus_address=ADDRESS)
        self.instance.connect(
            "connection-changed",
            lambda _obj, state, detail: self.states.append((state, detail)),
        )
        self.instance.connect(
            "changed", lambda _obj, kind, unit: self.changes.append((kind, unit))
        )
        self.instance.start()
        if not pump(lambda: "connected" in [state for state, _ in self.states]):
            self.fail(f"the backend did not connect: {self.states}")

    def tearDown(self):
        self.instance.stop()
        try:
            self.command("own-name")
        except (BrokenPipeError, ValueError):
            pass

    def command(self, line):
        assert HELPER is not None
        HELPER.stdin.write(line + "\n")
        HELPER.stdin.flush()

    def test_calls_are_parsed(self):
        self.assertEqual(self.instance.subjects(), ["app-a.scope", "app-b.scope"])
        profile = self.instance.profile("app-a.scope")
        self.assertEqual(profile.schema, 2)
        self.assertEqual(profile.unit, "app-a.scope")
        state = self.instance.system_state()
        self.assertEqual(state.subjects, 2)
        self.assertEqual(state.sources["focus"].health, "unavailable")
        self.assertEqual(
            self.instance.scenarios(),
            [("build", "io.kleinia.apps.dev"), ("game", "io.kleinia.core")],
        )
        resolved = self.instance.resolve({"comm": "cargo"})
        self.assertEqual(resolved.unit, "app-a.scope")
        history = self.instance.history()
        self.assertEqual(history.schema, 2)
        self.assertEqual(history.window_ms, 3_600_000)
        self.assertEqual(history.subjects, ())

    def test_changed_signals_are_forwarded(self):
        self.command("emit-profile")
        self.assertTrue(pump(lambda: self.changes == [("profile", "app-a.scope")]))
        self.command("emit-removed")
        self.assertTrue(
            pump(lambda: self.changes[-1] == ("subject-removed", "app-b.scope"))
        )
        self.command("emit-system")
        self.assertTrue(pump(lambda: self.changes[-1] == ("system", None)))
        self.assertEqual(
            self.changes,
            [
                ("profile", "app-a.scope"),
                ("subject-removed", "app-b.scope"),
                ("system", None),
            ],
        )

    def test_reload_denied_and_allowed(self):
        with self.assertRaises(backend.BackendError) as caught:
            self.instance.reload()
        self.assertEqual(caught.exception.kind, "denied")
        self.assertTrue(caught.exception.message.startswith("authorization required"))
        self.command("reload-cancel")
        with self.assertRaises(backend.BackendError) as caught:
            self.instance.reload()
        self.assertEqual(caught.exception.kind, "cancelled")
        self.command("reload-allow")
        self.assertIsNone(self.instance.reload())

    def test_history_denied(self):
        self.command("history-deny")
        with self.assertRaises(backend.BackendError) as caught:
            self.instance.history()
        self.assertEqual(caught.exception.kind, "denied")
        self.command("history-allow")
        self.assertEqual(self.instance.history().schema, 2)

    def test_unknown_subject_is_invalid(self):
        with self.assertRaises(backend.BackendError) as caught:
            self.instance.profile("bad.scope")
        self.assertEqual(caught.exception.kind, "invalid")

    def test_authorization_required_from_a_method_is_cancelled(self):
        with self.assertRaises(backend.BackendError) as caught:
            self.instance.resolve({"comm": "fail"})
        self.assertEqual(caught.exception.kind, "cancelled")

    def test_start_service_calls_systemd(self):
        self.assertFalse(os.path.exists(HELPER_LOG))
        self.instance.start_service()
        deadline = time.monotonic() + 5.0
        content = ""
        while time.monotonic() < deadline:
            if os.path.exists(HELPER_LOG):
                with open(HELPER_LOG, encoding="utf-8") as handle:
                    content = handle.read()
                if content:
                    break
            time.sleep(0.02)
        # The flag is what makes systemd pass the start to polkit when the
        # caller is not root; without it the call always fails with
        # InteractiveAuthorizationRequired.
        self.assertEqual(
            content, "started kleinia-widentd.service replace interactive=True\n"
        )

    def test_name_disappearance_reconnects(self):
        self.command("unit-activating")
        self.command("release-name")
        self.assertTrue(
            pump(lambda: self.states and self.states[-1][0] == "reconnecting")
        )
        self.assertIn("service", self.states[-1][1])
        self.command("own-name")
        self.assertTrue(pump(lambda: self.states[-1][0] == "connected"))

    def test_a_stopped_service_is_disconnected(self):
        self.command("unit-inactive")
        self.command("release-name")
        self.assertTrue(
            pump(lambda: self.states and self.states[-1][0] == "disconnected", 8.0)
        )
        self.assertEqual(
            self.states[-1],
            ("disconnected", "the workload identification service is not running"),
        )
        self.assertEqual(self.instance._recheck_id, 0)

    def test_a_failed_service_is_disconnected(self):
        self.command("unit-failed")
        self.command("release-name")
        self.assertTrue(
            pump(lambda: self.states and self.states[-1][0] == "disconnected", 8.0)
        )
        self.assertEqual(self.instance._recheck_id, 0)

    def test_a_restarting_service_is_rechecked(self):
        self.command("unit-activating")
        self.command("release-name")
        self.assertTrue(
            pump(lambda: self.states and self.states[-1][0] == "reconnecting")
        )
        self.assertTrue(pump(lambda: self.instance._recheck_id != 0))
        self.command("unit-inactive")
        self.assertTrue(pump(lambda: self.states[-1][0] == "disconnected", 8.0))
        self.assertEqual(
            self.states[-1][1], "the workload identification service is not running"
        )

    def test_a_unit_that_systemd_does_not_know_is_disconnected(self):
        self.command("unit-missing")
        self.command("release-name")
        self.assertTrue(
            pump(lambda: self.states and self.states[-1][0] == "disconnected", 8.0)
        )
        self.assertEqual(
            self.states[-1],
            ("disconnected", "the workload identification service is not running"),
        )

    def test_a_unit_that_is_active_stays_reconnecting(self):
        self.command("unit-active")
        self.command("release-name")
        self.assertTrue(
            pump(lambda: self.states and self.states[-1][0] == "reconnecting")
        )
        self.assertTrue(pump(lambda: self.instance._recheck_id != 0))
        first = self.instance._recheck_id
        # The timer asks systemd again; an active unit keeps the state and the
        # next timer running.
        self.assertTrue(
            pump(lambda: self.instance._recheck_id not in (0, first), 8.0)
        )
        self.assertNotIn("disconnected", [state for state, _ in self.states])
        self.assertEqual(self.states[-1][0], "reconnecting")

    def test_the_recheck_stops_when_the_name_comes_back(self):
        self.command("unit-activating")
        self.command("release-name")
        self.assertTrue(pump(lambda: self.instance._recheck_id != 0))
        self.command("own-name")
        self.assertTrue(pump(lambda: self.states[-1][0] == "connected"))
        self.assertEqual(self.instance._recheck_id, 0)
        seen = len(self.states)
        pump(lambda: False, 0.5)
        self.assertEqual([state for state, _ in self.states[seen:]], [])

    def test_calls_fail_when_the_name_is_gone(self):
        self.command("release-name")
        self.assertTrue(
            pump(lambda: self.states and self.states[-1][0] == "reconnecting")
        )
        with self.assertRaises(backend.BackendError) as caught:
            self.instance.subjects()
        self.assertEqual(caught.exception.kind, "unavailable")
        self.command("own-name")

    def test_stop_then_calls_are_unavailable(self):
        self.instance.stop()
        with self.assertRaises(backend.BackendError) as caught:
            self.instance.subjects()
        self.assertEqual(caught.exception.kind, "unavailable")
        self.instance.start()
        self.assertTrue(pump(lambda: self.states[-1][0] == "connected"))


class ConfigurationTest(unittest.TestCase):
    def test_unknown_bus_type_is_refused(self):
        with self.assertRaises(ValueError):
            backend.DBusBackend(bus_type="weird")

    def test_start_twice_is_refused(self):
        instance = backend.DBusBackend(bus_address=ADDRESS)
        instance.start()
        try:
            with self.assertRaises(backend.BackendError) as caught:
                instance.start()
            self.assertEqual(caught.exception.kind, "failed")
        finally:
            instance.stop()

    def test_not_started_is_unavailable(self):
        instance = backend.DBusBackend(bus_address=ADDRESS)
        with self.assertRaises(backend.BackendError) as caught:
            instance.subjects()
        self.assertEqual(caught.exception.kind, "unavailable")
        instance.stop()

    def test_local_timeout_maps_to_unavailable(self):
        error = GLib.Error.new_literal(
            Gio.DBusError.quark(), "Timeout was reached", Gio.DBusError.TIMEOUT
        )
        mapped = backend._map_error(error)
        self.assertEqual(mapped.kind, "unavailable")

    def test_access_denied_needs_the_authorization_prefix(self):
        error = GLib.Error.new_literal(
            Gio.DBusError.quark(),
            "GDBus.Error:org.freedesktop.DBus.Error.AccessDenied: not allowed",
            Gio.DBusError.ACCESS_DENIED,
        )
        self.assertEqual(backend._map_error(error).kind, "failed")
        error = GLib.Error.new_literal(
            Gio.DBusError.quark(),
            "GDBus.Error:org.freedesktop.DBus.Error.AccessDenied: "
            "authorization required to continue",
            Gio.DBusError.ACCESS_DENIED,
        )
        mapped = backend._map_error(error)
        self.assertEqual(mapped.kind, "denied")
        self.assertTrue(mapped.message.startswith("authorization required"))


if __name__ == "__main__":
    unittest.main()
