# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The two implementations of the backend the window talks to.

`Backend` is the signal surface both share:

* ``connection-changed(state, detail)`` reports the state of the link to
  the service, with ``state`` in ``connecting``, ``connected``,
  ``reconnecting`` and ``disconnected``; ``detail`` is an English sentence
  for a log or a tooltip, empty when there is nothing to add.
  ``reconnecting`` promises that the link comes back by itself;
  ``disconnected`` says that nothing is listening and that the window has
  to offer to start the service. Both are reported as soon as the bus name
  of the service goes away, so `DBusBackend` asks systemd which of the two
  it is: the ``ActiveState`` of ``kleinia-widentd.service``. A unit that is
  ``inactive`` or ``failed``, or that systemd does not know
  (``org.freedesktop.systemd1.NoSuchUnit``), is ``disconnected``; a unit
  that is ``activating``, ``reloading``, ``deactivating`` or ``active``,
  that is, one that is on its way back or still running under another
  name, stays ``reconnecting`` and is asked again every five seconds until
  the name returns or the unit stops. While systemd cannot answer at all
  the state stays ``reconnecting``: a failure to ask must never read as a
  stopped service.
* ``changed(kind, unit)`` reports that something the window shows is stale:
  ``profile`` with the affected unit, ``subject-removed`` with the unit that
  went away, ``system`` with ``None``.

Every method is synchronous and is meant to be called on a worker thread,
never on the main loop: `DBusBackend` blocks in ``call_sync`` and
`MockBackend` may sleep on purpose. The signals are emitted on the thread
that produced them, so the window connects with a handler that marshals to
the main loop.

`DBusBackend` speaks ``io.kleinia.Classify1`` on the system bus (or on the
address given), and starts ``kleinia-widentd.service`` through systemd when
the service is not running. Failures are raised as `BackendError`, with the
kind the window reacts to; parsing the JSON of a reply is left to `model`,
so a schema mismatch surfaces as `ModelError` and not as a transport error.

`MockBackend` serves the scenes of the design prototype in-process. Its
data has the shape of the daemon's replies, it has the same signals and the
same errors, and every call sleeps for the configured delay, which is what
the ``slow`` scenario uses to exercise the loading states.
"""

from __future__ import annotations

import os
import time
from dataclasses import dataclass
from typing import Any, Callable

from gi.repository import Gio, GLib, GObject

from . import catalogue, model
from .i18n import _
from .model import History, Profile, SystemState

BUS_NAME = "io.kleinia.Wident"
OBJECT_PATH = "/io/kleinia/Wident"
INTERFACE = "io.kleinia.Classify1"
SERVICE_UNIT = "kleinia-widentd.service"

SYSTEMD_NAME = "org.freedesktop.systemd1"
SYSTEMD_PATH = "/org/freedesktop/systemd1"
SYSTEMD_INTERFACE = "org.freedesktop.systemd1.Manager"
UNIT_INTERFACE = "org.freedesktop.systemd1.Unit"
PROPERTIES_INTERFACE = "org.freedesktop.DBus.Properties"

_CALL_TIMEOUT_MS = 3_000
_RELOAD_TIMEOUT_MS = 120_000
# Starting a unit for a non-root user goes through polkit, which asks the user
# for their password in a dialog of its own. That dialog is only shown when the
# caller marks the call with ALLOW_INTERACTIVE_AUTHORIZATION, and the reply can
# take as long as the user takes to type, so this call must not use the 3 s
# timeout of the read-only methods.
_INTERACTIVE_TIMEOUT_MS = 120_000

# How long to wait before asking systemd again about a unit that is not
# running but is on its way back (``activating``, ``reloading``, ...).
_UNIT_RECHECK_S = 5

# The states of a unit that will not come back on its own: the service is
# stopped or its last start failed, and only the user can start it again.
_UNIT_STOPPED_STATES = frozenset({"inactive", "failed"})

_NOT_RUNNING_DETAIL = "the workload identification service is not running"


CONNECTION_STATES = ("connecting", "connected", "reconnecting", "disconnected")
CHANGE_KINDS = ("profile", "subject-removed", "system")

__all__ = [
    "Backend",
    "BackendError",
    "DBusBackend",
    "MockBackend",
    "CONNECTION_STATES",
    "CHANGE_KINDS",
]


class BackendError(Exception):
    """A backend call failed.

    ``kind`` is what the window reacts to: ``denied`` when the user is not
    allowed to do it, ``cancelled`` when the authorization dialog was
    dismissed, ``unavailable`` when the service cannot be reached,
    ``invalid`` when the request or the answer was malformed, ``failed``
    for everything else. ``message`` is an English sentence; ``detail`` is
    the payload the service sent, when there was one.
    """

    KINDS = frozenset({"denied", "cancelled", "unavailable", "invalid", "failed"})

    def __init__(self, kind: str, message: str, detail: str = "") -> None:
        if kind not in self.KINDS:
            raise ValueError(f"unknown error kind {kind!r}")
        super().__init__(message)
        self.kind = kind
        self.message = message
        self.detail = detail


class Backend(GObject.GObject):
    """The signal surface and the method set of a backend."""

    __gsignals__ = {
        "connection-changed": (GObject.SignalFlags.RUN_FIRST, None, (str, str)),
        "changed": (GObject.SignalFlags.RUN_FIRST, None, (str, object)),
    }

    def subjects(self) -> list[str]:
        """The units of the tracked subjects."""
        raise NotImplementedError

    def profile(self, unit: str) -> Profile:
        """The published profile of one subject."""
        raise NotImplementedError

    def system_state(self) -> SystemState:
        """The system-wide state."""
        raise NotImplementedError

    def scenarios(self) -> list[tuple[str, str]]:
        """Every declared scene and the pack that declares it."""
        raise NotImplementedError

    def resolve(self, keys: dict[str, str]) -> Profile:
        """The profile an identity would get from the current rules."""
        raise NotImplementedError

    def history(self, window_ms: int = 3_600_000) -> History:
        """The scenes of the last ``window_ms`` milliseconds."""
        raise NotImplementedError

    def reload(self) -> None:
        """Ask the service to reload its rule packs."""
        raise NotImplementedError

    def start_service(self) -> None:
        """Ask systemd to start the identification service."""
        raise NotImplementedError

    def start(self) -> None:
        """Open the connection and subscribe to the signals."""
        raise NotImplementedError

    def stop(self) -> None:
        """Drop the connection and its subscriptions."""
        raise NotImplementedError


# --- the real backend ------------------------------------------------------


def _remote_error_name(error: GLib.Error) -> str:
    try:
        if Gio.DBusError.is_remote_error(error):
            return Gio.DBusError.get_remote_error(error) or ""
    except (TypeError, AttributeError):
        pass
    return ""


def _error_payload(error: GLib.Error) -> str:
    """The message the service put in a remote error, without the prefix."""
    message = error.message
    prefix = "GDBus.Error:"
    if message.startswith(prefix):
        rest = message[len(prefix):]
        _, _, payload = rest.partition(": ")
        return payload or rest
    return message


def _map_error(error: GLib.Error) -> BackendError:
    """Turn a GLib error of a proxy call into the backend's vocabulary."""
    name = _remote_error_name(error)
    payload = _error_payload(error)
    if name == "org.freedesktop.DBus.Error.AccessDenied" and payload.startswith(
        "authorization required"
    ):
        return BackendError("denied", payload or "permission denied", payload)
    if name == "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired":
        return BackendError(
            "cancelled", payload or "authorization was not completed", payload
        )
    if name in {
        "org.freedesktop.DBus.Error.NameHasNoOwner",
        "org.freedesktop.DBus.Error.ServiceUnknown",
        "org.freedesktop.DBus.Error.Disconnected",
        "org.freedesktop.DBus.Error.NoReply",
        "org.freedesktop.DBus.Error.Timeout",
    } or error.matches(Gio.DBusError.quark(), Gio.DBusError.TIMEOUT):
        return BackendError("unavailable", payload or "the service is not reachable", payload)
    if "without an owner" in error.message:
        return BackendError(
            "unavailable", "the service is not running", error.message
        )
    if name in {
        "org.freedesktop.DBus.Error.InvalidArgs",
        "org.freedesktop.DBus.Error.UnknownObject",
        "org.freedesktop.DBus.Error.UnknownMethod",
        "org.freedesktop.DBus.Error.UnknownInterface",
        "org.freedesktop.DBus.Error.InvalidSignature",
    }:
        return BackendError("invalid", payload or "the request was refused", payload)
    return BackendError("failed", payload or error.message, payload)


class DBusBackend(Backend):
    """The backend that talks to ``io.kleinia.Wident`` over D-Bus."""

    def __init__(self, bus_address: str | None = None, bus_type: str = "system") -> None:
        super().__init__()
        if bus_type not in ("system", "session"):
            raise ValueError(f"unknown bus type {bus_type!r}")
        self._bus_address = bus_address
        self._bus_type = bus_type
        self._connection: Gio.DBusConnection | None = None
        self._proxy: Gio.DBusProxy | None = None
        self._systemd: Gio.DBusProxy | None = None
        self._watch_id = 0
        self._state = "disconnected"
        self._detail = ""
        self._ever_connected = False
        self._recheck_id = 0
        self._unit_query_in_flight = False

    def start(self) -> None:
        if self._connection is not None:
            raise BackendError("failed", "the backend already has a connection")
        self._emit_connection("connecting", "")
        try:
            self._connection = self._open_connection()
            self._proxy = Gio.DBusProxy.new_sync(
                self._connection,
                Gio.DBusProxyFlags.DO_NOT_LOAD_PROPERTIES
                | Gio.DBusProxyFlags.DO_NOT_AUTO_START,
                None,
                BUS_NAME,
                OBJECT_PATH,
                INTERFACE,
                None,
            )
        except GLib.Error as error:
            self.stop()
            self._emit_connection("disconnected", error.message)
            raise _map_error(error) from error
        self._proxy.connect("g-signal", self._on_signal)
        self._watch_id = Gio.bus_watch_name_on_connection(
            self._connection,
            BUS_NAME,
            Gio.BusNameWatcherFlags.NONE,
            self._on_name_appeared,
            self._on_name_vanished,
        )

    def stop(self) -> None:
        self._cancel_recheck()
        self._unit_query_in_flight = False
        if self._watch_id:
            Gio.bus_unwatch_name(self._watch_id)
            self._watch_id = 0
        if self._proxy is not None:
            self._proxy.disconnect_by_func(self._on_signal)
            self._proxy = None
        self._systemd = None
        self._connection = None
        self._state = "disconnected"
        self._detail = ""
        self._ever_connected = False

    def _open_connection(self) -> Gio.DBusConnection:
        if self._bus_address:
            flags = (
                Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
                | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION
            )
            return Gio.DBusConnection.new_for_address_sync(
                self._bus_address, flags, None, None
            )
        bus_type = Gio.BusType.SYSTEM if self._bus_type == "system" else Gio.BusType.SESSION
        return Gio.bus_get_sync(bus_type, None)

    def _emit_connection(self, state: str, detail: str) -> None:
        self._state = state
        self._detail = detail
        self.emit("connection-changed", state, detail)

    def _on_name_appeared(self, connection: Gio.DBusConnection, name: str, owner: str) -> None:
        self._cancel_recheck()
        self._unit_query_in_flight = False
        self._ever_connected = True
        self._emit_connection("connected", "")

    def _on_name_vanished(self, connection: Gio.DBusConnection, name: str) -> None:
        self._cancel_recheck()
        if not self._ever_connected:
            self._emit_connection("disconnected", _NOT_RUNNING_DETAIL)
            return
        # The link may be coming back on its own (a restart) or may be gone
        # for good (the user stopped the service). systemd knows which; until
        # it says ``inactive`` or ``failed`` the state stays ``reconnecting``.
        self._emit_connection(
            "reconnecting", "the workload identification service went away"
        )
        self._query_unit_state()

    # --- what systemd says about the unit ----------------------------------

    def _cancel_recheck(self) -> None:
        """Drop the timer that asks systemd again whether the unit is back."""
        if self._recheck_id:
            GLib.source_remove(self._recheck_id)
            self._recheck_id = 0

    def _schedule_recheck(self) -> None:
        """Ask systemd again in a few seconds, unless a timer already runs."""
        if self._recheck_id or self._connection is None:
            return
        self._recheck_id = GLib.timeout_add_seconds(
            _UNIT_RECHECK_S, self._on_recheck
        )

    def _on_recheck(self) -> bool:
        self._recheck_id = 0
        if self._state != "reconnecting":
            return GLib.SOURCE_REMOVE
        self._query_unit_state()
        return GLib.SOURCE_REMOVE

    def _query_unit_state(self) -> None:
        """Ask systemd for the ``ActiveState`` of the service unit.

        Every call here is asynchronous: the bus watch that calls this runs
        on the main loop, and a synchronous call to the bus from there would
        wait for a reply that the same loop has to deliver.
        """
        if self._unit_query_in_flight:
            return
        self._unit_query_in_flight = True
        if self._systemd is not None:
            self._ask_for_unit(self._systemd)
            return
        if self._connection is None:
            self._unit_state_unknown("the backend is not connected")
            return
        Gio.DBusProxy.new(
            self._connection,
            Gio.DBusProxyFlags.DO_NOT_LOAD_PROPERTIES,
            None,
            SYSTEMD_NAME,
            SYSTEMD_PATH,
            SYSTEMD_INTERFACE,
            None,
            self._on_manager_created,
        )

    def _on_manager_created(
        self, source: Any, result: Any, user_data: Any = None
    ) -> None:
        try:
            manager = Gio.DBusProxy.new_finish(result)
        except GLib.Error as error:
            self._unit_state_unknown(error.message)
            return
        if self._connection is None:
            self._unit_state_unknown("the backend is not connected")
            return
        if self._systemd is None:
            self._systemd = manager
        self._ask_for_unit(self._systemd)

    def _ask_for_unit(self, manager: Gio.DBusProxy) -> None:
        manager.call(
            "GetUnit",
            GLib.Variant("(s)", (SERVICE_UNIT,)),
            Gio.DBusCallFlags.NONE,
            _CALL_TIMEOUT_MS,
            None,
            self._on_unit_path,
        )

    def _on_unit_path(
        self, manager: Gio.DBusProxy, result: Any, user_data: Any = None
    ) -> None:
        try:
            unit_path = manager.call_finish(result).unpack()[0]
        except GLib.Error as error:
            if _remote_error_name(error) == "org.freedesktop.systemd1.NoSuchUnit":
                self._unit_state_stopped()
            else:
                self._unit_state_unknown(error.message)
            return
        if self._connection is None:
            self._unit_state_unknown("the backend is not connected")
            return
        self._connection.call(
            SYSTEMD_NAME,
            unit_path,
            PROPERTIES_INTERFACE,
            "Get",
            GLib.Variant("(ss)", (UNIT_INTERFACE, "ActiveState")),
            GLib.VariantType.new("(v)"),
            Gio.DBusCallFlags.NONE,
            _CALL_TIMEOUT_MS,
            None,
            self._on_active_state,
        )

    def _on_active_state(
        self, connection: Gio.DBusConnection, result: Any, user_data: Any = None
    ) -> None:
        try:
            reply = connection.call_finish(result)
        except GLib.Error as error:
            self._unit_state_unknown(error.message)
            return
        # PyGObject unwraps the variant of a ``(v)`` reply, so this is the
        # string itself rather than a `GLib.Variant` holding it.
        state = reply.unpack()[0]
        if state in _UNIT_STOPPED_STATES:
            self._unit_state_stopped()
        else:
            self._unit_state_running()

    def _unit_state_stopped(self) -> None:
        """The unit is not running and only the user can start it."""
        self._unit_query_in_flight = False
        if self._state != "reconnecting":
            return
        self._cancel_recheck()
        self._emit_connection("disconnected", _NOT_RUNNING_DETAIL)

    def _unit_state_running(self) -> None:
        """The unit is up or on its way back; keep waiting for its name."""
        self._unit_query_in_flight = False
        if self._state != "reconnecting":
            return
        self._schedule_recheck()

    def _unit_state_unknown(self, reason: str) -> None:
        """systemd could not be asked; that is not a stopped service."""
        self._unit_query_in_flight = False
        if self._state != "reconnecting" or self._connection is None:
            return
        detail = (
            f"systemd could not report the state of {SERVICE_UNIT}: {reason}"
        )
        if self._detail != detail:
            self._emit_connection("reconnecting", detail)
        self._schedule_recheck()

    def _on_signal(
        self,
        proxy: Gio.DBusProxy,
        sender: str,
        signal_name: str,
        parameters: GLib.Variant,
    ) -> None:
        if signal_name == "ProfileChanged":
            unit = parameters.unpack()[0]
            self.emit("changed", "profile", unit)
        elif signal_name == "SubjectRemoved":
            unit = parameters.unpack()[0]
            self.emit("changed", "subject-removed", unit)
        elif signal_name == "SystemChanged":
            self.emit("changed", "system", None)

    def _call(
        self,
        proxy: Gio.DBusProxy | None,
        method: str,
        parameters: GLib.Variant | None,
        timeout_ms: int,
        flags: Gio.DBusCallFlags = Gio.DBusCallFlags.NONE,
    ) -> GLib.Variant:
        if proxy is None or self._connection is None:
            raise BackendError(
                "unavailable", "the backend is not connected; call start() first"
            )
        try:
            return proxy.call_sync(method, parameters, flags, timeout_ms, None)
        except GLib.Error as error:
            raise _map_error(error) from error

    def _call_classify(
        self, method: str, parameters: GLib.Variant | None, timeout_ms: int = _CALL_TIMEOUT_MS
    ) -> GLib.Variant:
        return self._call(self._proxy, method, parameters, timeout_ms)

    def _manager(self) -> Gio.DBusProxy:
        if self._systemd is None:
            if self._connection is None:
                raise BackendError(
                    "unavailable", "the backend is not connected; call start() first"
                )
            self._systemd = Gio.DBusProxy.new_sync(
                self._connection,
                Gio.DBusProxyFlags.DO_NOT_LOAD_PROPERTIES,
                None,
                SYSTEMD_NAME,
                SYSTEMD_PATH,
                SYSTEMD_INTERFACE,
                None,
            )
        return self._systemd

    def subjects(self) -> list[str]:
        result = self._call_classify("ListSubjects", None)
        return list(result.unpack()[0])

    def profile(self, unit: str) -> Profile:
        result = self._call_classify("GetProfile", GLib.Variant("(s)", (unit,)))
        return model.parse_profile(result.unpack()[0])

    def system_state(self) -> SystemState:
        result = self._call_classify("GetSystemState", None)
        return model.parse_system_state(result.unpack()[0])

    def scenarios(self) -> list[tuple[str, str]]:
        result = self._call_classify("ListScenarios", None)
        return [(scenario, pack) for scenario, pack in result.unpack()[0]]

    def resolve(self, keys: dict[str, str]) -> Profile:
        result = self._call_classify("Resolve", GLib.Variant("(a{ss})", (keys,)))
        return model.parse_profile(result.unpack()[0])

    def history(self, window_ms: int = 3_600_000) -> History:
        result = self._call_classify("GetHistory", GLib.Variant("(u)", (window_ms,)))
        return model.parse_history(result.unpack()[0])

    def reload(self) -> None:
        self._call_classify("Reload", None, _RELOAD_TIMEOUT_MS)

    def start_service(self) -> None:
        """Ask systemd to start the service, letting polkit prompt if needed.

        Starting a system unit is a privileged action: systemd checks polkit,
        and for a non-root user polkit answers InteractiveAuthorizationRequired
        unless the caller sets ALLOW_INTERACTIVE_AUTHORIZATION on the message.
        With that flag systemd opens polkit's authentication dialog, so the call
        stays blocked until the user has typed their password, which is why it
        waits up to _INTERACTIVE_TIMEOUT_MS instead of the read timeout.
        """
        manager = self._manager()
        self._call(
            manager,
            "StartUnit",
            GLib.Variant("(ss)", (SERVICE_UNIT, "replace")),
            _INTERACTIVE_TIMEOUT_MS,
            Gio.DBusCallFlags.ALLOW_INTERACTIVE_AUTHORIZATION,
        )


# --- the mock backend -----------------------------------------------------

_CORE = "io.kleinia.core"
_DEV = "io.kleinia.apps.dev"
_GAMES = "io.kleinia.apps.games"
_SYSTEM = "io.kleinia.apps.system"


@dataclass(frozen=True)
class _Fixture:
    unit: str
    desktop_id: str | None
    categories: tuple[str, ...]
    exe: str
    scenario: str | None
    cpu: str
    io: str
    mem: str
    stable_ms: int
    evidence: tuple[tuple[str, str, float, tuple[str, ...]], ...]
    gpu: tuple[float, float, float] | None = None
    audio: tuple[bool, bool, tuple[str, ...]] | None = None


_FIXTURES: dict[str, _Fixture] = {
    "call": _Fixture(
        unit="app-org.jitsi.JitsiMeet.scope",
        desktop_id="org.jitsi.JitsiMeet",
        categories=("Network", "AudioVideo"),
        exe="jitsi-meet",
        scenario="video-call",
        cpu="interactive",
        io="latency",
        mem="stable",
        stable_ms=780_000,
        evidence=(("scenario", f"{_CORE}/video-call", 0.9, ("scenario", "cpu", "io")),),
        gpu=(0.2, 0.05, 0.0),
        audio=(True, True, ("Communication",)),
    ),
    "game": _Fixture(
        unit="app-steam-game.scope",
        desktop_id=None,
        categories=(),
        exe="game.x86_64",
        scenario="game",
        cpu="interactive",
        io="latency",
        mem="stable",
        stable_ms=2_040_000,
        evidence=(("name", f"{_GAMES}/steam-game", 0.95, ("scenario", "cpu", "io", "mem")),),
        gpu=(0.4, 0.0, 0.0),
        audio=(True, False, ("Game",)),
    ),
    "build": _Fixture(
        unit="app-org.gnome.Console-2.scope",
        desktop_id="org.gnome.Console",
        categories=("System", "TerminalEmulator"),
        exe="cargo",
        scenario="build",
        cpu="throughput",
        io="latency",
        mem="growing",
        stable_ms=160_000,
        evidence=(
            ("name", f"{_DEV}/build", 0.9, ("scenario", "cpu", "io")),
            ("fallback", f"{_CORE}/mem-growing", 0.7, ("mem",)),
        ),
        gpu=(0.0, 0.0, 0.0),
    ),
    "music": _Fixture(
        unit="app-org.gnome.Decibels.scope",
        desktop_id="org.gnome.Decibels",
        categories=("AudioVideo", "Audio"),
        exe="org.gnome.Decibels",
        scenario="audio-playback",
        cpu="background",
        io="none",
        mem="stable",
        stable_ms=2_160_000,
        evidence=(
            ("scenario", f"{_CORE}/audio-playback", 0.9, ("scenario",)),
            ("fallback", f"{_CORE}/cpu-background", 0.5, ("cpu",)),
        ),
        gpu=(0.0, 0.0, 0.0),
        audio=(True, False, ("Music",)),
    ),
    "files": _Fixture(
        unit="dbus-:1.2-org.gnome.Nautilus@0.service",
        desktop_id="org.gnome.Nautilus",
        categories=("Utility", "FileManager"),
        exe="nautilus",
        scenario=None,
        cpu="interactive",
        io="latency",
        mem="stable",
        stable_ms=720_000,
        evidence=(
            ("fallback", f"{_CORE}/visible-interactive", 0.45, ("cpu",)),
            ("fallback", f"{_CORE}/io-latency", 0.2, ("io",)),
        ),
        gpu=(0.0, 0.0, 0.0),
    ),
    "bak": _Fixture(
        unit="run-u214.service",
        desktop_id=None,
        categories=(),
        exe="rsync",
        scenario="backup-transfer",
        cpu="background",
        io="stream-read",
        mem="streaming",
        stable_ms=420_000,
        evidence=(
            ("name", f"{_DEV}/backup-transfer", 0.85, ("scenario", "cpu")),
            ("fallback", f"{_CORE}/io-stream-read", 0.7, ("io",)),
        ),
        gpu=(0.0, 0.0, 0.0),
    ),
    "gw": _Fixture(
        unit="llmgwd.service",
        desktop_id=None,
        categories=(),
        exe="llmgwd",
        scenario=None,
        cpu="idle",
        io="none",
        mem="stable",
        stable_ms=10_800_000,
        evidence=(("fallback", f"{_CORE}/cpu-idle", 0.9, ("cpu",)),),
        gpu=(0.0, 0.0, 0.0),
    ),
}

_SCENARIO_UNITS: dict[str, tuple[str, ...]] = {
    "call": ("call", "build", "music", "files", "bak", "gw"),
    "game": ("game", "build", "music", "files", "bak", "gw"),
    "build": ("build", "call", "music", "files", "bak", "gw"),
    "none": ("files", "music", "bak", "gw"),
    "empty": (),
}

_ATTENTION: dict[str, dict[str, str]] = {
    "call": {
        "call": "focused",
        "build": "visible",
        "music": "background",
        "files": "visible",
        "bak": "background",
        "gw": "background",
    },
    "game": {
        "game": "focused",
        "build": "visible",
        "music": "background",
        "files": "visible",
        "bak": "background",
        "gw": "background",
    },
    "build": {
        "build": "focused",
        "call": "background",
        "music": "background",
        "files": "visible",
        "bak": "background",
        "gw": "background",
    },
    "none": {
        "files": "focused",
        "music": "background",
        "bak": "background",
        "gw": "background",
    },
    "empty": {},
}

# Minutes into the hour, as the design's chart draws them. The values come
# from the prototype: start minute, end minute, and whether the subject had
# focus at the time.
_SEGMENTS: dict[str, dict[str, tuple[tuple[float, float, bool], ...]]] = {
    "call": {
        "call": ((47.0, 60.0, True),),
        "build": ((9.0, 30.0, True), (57.3, 60.0, False)),
        "music": ((24.0, 35.0, False), (35.0, 47.0, True), (47.0, 60.0, False)),
        "bak": ((53.0, 60.0, False),),
    },
    "game": {
        "game": ((26.0, 60.0, True),),
        "build": ((8.0, 22.0, True), (57.3, 60.0, False)),
        "music": ((24.0, 60.0, False),),
        "bak": ((53.0, 60.0, False),),
    },
    "build": {
        "build": ((36.0, 60.0, True),),
        "call": ((12.0, 30.0, True),),
        "music": ((24.0, 60.0, False),),
        "bak": ((53.0, 60.0, False),),
    },
    "none": {
        "build": ((22.0, 32.0, True),),
        "music": ((24.0, 60.0, False),),
        "bak": ((53.0, 60.0, False),),
    },
    "empty": {},
}

_LIVE: dict[str, frozenset[str]] = {
    "call": frozenset({"call", "build", "music", "bak"}),
    "game": frozenset({"game", "build", "music", "bak"}),
    "build": frozenset({"build", "call", "music", "bak"}),
    "none": frozenset({"music", "bak"}),
    "empty": frozenset(),
}

_MOCK_SCENARIOS = (
    "call",
    "game",
    "build",
    "none",
    "no-focus",
    "rule-error",
    "empty",
    "down",
    "slow",
)

_DECLARED_SCENES: tuple[tuple[str, str], ...] = (
    ("video-call", _CORE),
    ("game", _CORE),
    ("video-playback", _CORE),
    ("audio-playback", _CORE),
    ("batch-compute", _CORE),
    ("build", _DEV),
    ("inference", _DEV),
    ("backup-transfer", _DEV),
    ("virtual-machine", _SYSTEM),
)

_LOADED_PACKS = (_CORE, _DEV, _GAMES, "io.kleinia.apps.launchers", _SYSTEM)

# The directory the daemon reads the rule packs of the user from, and the
# pack that the ``rule-error`` scenario reports as refused. The path is real:
# the rules page lists a rejected pack only when it sits in that directory.
_USER_RULE_DIR = ("kleinia", "wident", "rules.d")
_RULE_ERROR_FILE = "my-tools.json"
_RULE_ERROR_REASON = "line 12: invalid regular expression"


def user_rule_dir() -> str:
    """The directory the user's own rule packs are read from."""
    return os.path.join(GLib.get_user_data_dir(), *_USER_RULE_DIR)


def _mock_display_names() -> dict[str, str]:
    """The names the mock scenes show, by unit.

    None of these subjects has a desktop entry on the machine the mock runs
    on, so `names.display_name` would fall back to the executable name; the
    mock carries the names the design shows and the pages ask it first. The
    table is built per call, because the names are translated.
    """
    return {
        "app-org.jitsi.JitsiMeet.scope": "Jitsi Meet",
        "app-steam-game.scope": catalogue.steam_game(),
        "app-org.gnome.Console-2.scope": "cargo build",
        "app-org.gnome.Decibels.scope": "Decibels",
        "dbus-:1.2-org.gnome.Nautilus@0.service": _("Files"),
        "run-u214.service": "rsync",
        "llmgwd.service": _("Model gateway"),
    }


def _profile_dict(fixture: _Fixture, attention: str) -> dict[str, Any]:
    return {
        "schema": model.SCHEMA_VERSION,
        "unit": fixture.unit,
        "identity": {
            "launch": "user-app",
            "desktop_id": fixture.desktop_id,
            "desktop_categories": list(fixture.categories),
            "flatpak_id": None,
            "steam_appid": None,
            "rpm": None,
            "exe": [fixture.exe],
            "exe_count": 1,
            "names": [fixture.exe],
            "names_count": 1,
            "agent_class": None,
        },
        "attention": {
            "state": attention,
            "fullscreen": fixture.scenario == "game" and attention == "focused",
        },
        "axes": {
            "cpu": {
                "value": fixture.cpu,
                "confidence": 0.9,
                "source": fixture.evidence[0][1] if fixture.evidence else None,
                "stable_ms": fixture.stable_ms,
            },
            "io": {
                "value": fixture.io,
                "confidence": 0.9,
                "source": fixture.evidence[0][1] if fixture.evidence else None,
                "stable_ms": fixture.stable_ms,
            },
            "mem": {
                "value": fixture.mem,
                "confidence": 0.5,
                "source": f"{_CORE}/mem-stable",
                "stable_ms": fixture.stable_ms,
            },
        },
        "devices": {
            "gpu": (
                {
                    "render": fixture.gpu[0],
                    "decode": fixture.gpu[1],
                    "compute": fixture.gpu[2],
                }
                if fixture.gpu is not None
                else None
            ),
            "audio": (
                {
                    "playback": fixture.audio[0],
                    "capturing": fixture.audio[1],
                    "roles": list(fixture.audio[2]),
                }
                if fixture.audio is not None
                else None
            ),
        },
        "scenario": fixture.scenario,
        "stable_ms": fixture.stable_ms,
        "evidence": [
            {
                "kind": kind,
                "rule": rule,
                "confidence": confidence,
                "lanes": list(lanes),
            }
            for kind, rule, confidence, lanes in fixture.evidence
        ],
    }


class MockBackend(Backend):
    """A backend that serves the design prototype's scenes in-process."""

    def __init__(
        self,
        scenario: str = "call",
        clock: Callable[[], float] | None = None,
        delay_s: float = 0.0,
    ) -> None:
        super().__init__()
        if scenario not in _MOCK_SCENARIOS:
            raise BackendError("invalid", f"unknown mock scenario {scenario!r}")
        if delay_s < 0:
            raise ValueError("delay_s is negative")
        self.scenario = scenario
        self._clock = clock if clock is not None else time.time
        self._delay_s = delay_s
        self._started = False
        self._service_running = False
        self._rejected = scenario == "rule-error"

    # -- the state of the mock ---------------------------------------------

    @property
    def display_names(self) -> dict[str, str]:
        """The name of each mock subject, by unit.

        The pages consult this before they fall back to `names.display_name`,
        which resolves installed desktop entries and would name these
        subjects after their executable.
        """
        return _mock_display_names()

    @property
    def desktop_names(self) -> dict[str, str]:
        """The same names by desktop id, for lookups that only get an id.

        The chart of the overview page resolves names through
        `names.display_name`, whose lookup receives the desktop id; this
        table lets that lookup answer with the mock's name. Subjects without
        a desktop id (a Steam game, a system service) are named by unit.
        """
        names = self.display_names
        return {
            fixture.desktop_id: names[fixture.unit]
            for fixture in _FIXTURES.values()
            if fixture.desktop_id and fixture.unit in names
        }

    def _now_ms(self) -> int:
        return int(self._clock() * 1_000)

    def _data_scenario(self) -> str:
        if self.scenario in ("call", "no-focus", "rule-error", "down", "slow"):
            return "call"
        return self.scenario

    def _delay(self) -> None:
        delay = self._delay_s
        if delay == 0.0 and self.scenario == "slow":
            delay = 1.5
        if delay > 0.0:
            time.sleep(delay)

    def _ready(self) -> None:
        if not self._started:
            raise BackendError("unavailable", "the mock backend has not been started")
        if self.scenario == "down" and not self._service_running:
            raise BackendError("unavailable", "the workload identification service is not running")

    def _attention_table(self) -> dict[str, str]:
        name = self._data_scenario()
        if self.scenario == "no-focus":
            return {fixture.unit: "unknown" for fixture in _FIXTURES.values()}
        return {
            _FIXTURES[key].unit: state
            for key, state in _ATTENTION[name].items()
        }

    def _units(self) -> tuple[str, ...]:
        return _SCENARIO_UNITS[self._data_scenario()]

    def _profiles(self) -> dict[str, Profile]:
        attention = self._attention_table()
        profiles: dict[str, Profile] = {}
        for key in self._units():
            fixture = _FIXTURES[key]
            state = attention.get(fixture.unit, "unknown")
            profiles[fixture.unit] = model.profile_from_dict(
                _profile_dict(fixture, state)
            )
        return profiles

    def _history(self, window_ms: int) -> History:
        window_ms = min(max(int(window_ms), 60_000), 3_600_000)
        now_ms = self._now_ms()
        start_ms = now_ms - window_ms
        name = self._data_scenario()
        focused_enabled = self.scenario != "no-focus"
        subjects: list[model.HistorySubject] = []
        system: list[model.SystemSegment] = []
        for key, spans in _SEGMENTS[name].items():
            fixture = _FIXTURES[key]
            segments: list[model.HistorySegment] = []
            for start_minute, end_minute, focused in spans:
                segment_start = start_ms + int(round(start_minute * window_ms / 60))
                segment_end = start_ms + int(round(end_minute * window_ms / 60))
                segment_start = max(segment_start, start_ms)
                segment_end = min(segment_end, now_ms)
                if segment_end <= segment_start:
                    continue
                segment_focused = focused and focused_enabled
                segments.append(
                    model.HistorySegment(
                        start_ms=segment_start,
                        end_ms=segment_end,
                        scenario=fixture.scenario,
                        focused=segment_focused,
                    )
                )
                if segment_focused and fixture.scenario is not None:
                    system.append(
                        model.SystemSegment(
                            start_ms=segment_start,
                            end_ms=segment_end,
                            scenario=fixture.scenario,
                            unit=fixture.unit,
                        )
                    )
            if not segments:
                continue
            subjects.append(
                model.HistorySubject(
                    unit=fixture.unit,
                    desktop_id=fixture.desktop_id,
                    exe=fixture.exe,
                    live=key in _LIVE[name],
                    segments=tuple(segments),
                )
            )
        return History(
            schema=model.SCHEMA_VERSION,
            window_ms=window_ms,
            now_ms=now_ms,
            truncated=False,
            system=tuple(system),
            subjects=tuple(subjects),
        )

    def _system_state(self) -> SystemState:
        name = self._data_scenario()
        attention = self._attention_table()
        focus_fixture: _Fixture | None = None
        for key in self._units():
            fixture = _FIXTURES[key]
            if attention.get(fixture.unit) == "focused":
                focus_fixture = fixture
                break
        dominant = None
        if focus_fixture is not None and focus_fixture.scenario is not None:
            dominant = model.Dominant(
                scenario=focus_fixture.scenario,
                unit=focus_fixture.unit,
                stable_ms=focus_fixture.stable_ms,
            )
        focus = focus_fixture.unit if focus_fixture is not None else None
        sources: dict[str, model.SourceStatus] = {
            "systemd": model.SourceStatus("ok", ""),
            "cgroup": model.SourceStatus("ok", ""),
            "pipewire": model.SourceStatus("ok", ""),
            "drm": model.SourceStatus("degraded", "no GPU is reported on this system"),
        }
        if self.scenario == "no-focus":
            sources["focus"] = model.SourceStatus(
                "unavailable", "the Shell extension is not enabled"
            )
        else:
            sources["focus"] = model.SourceStatus("ok", "")
        rejected = (
            (
                model.RejectedPack(
                    pack="my-tools",
                    path=os.path.join(user_rule_dir(), _RULE_ERROR_FILE),
                    reason=_RULE_ERROR_REASON,
                ),
            )
            if self._rejected
            else ()
        )
        return SystemState(
            schema=model.SCHEMA_VERSION,
            dominant=dominant,
            focus=focus,
            subjects=len(self._units()),
            tasks=len(self._units()) * 2,
            sources=sources,
            rules=model.RuleStatus(
                loaded=_LOADED_PACKS,
                rejected=rejected,
                builtin_only=False,
            ),
        )

    def _resolved(self, keys: dict[str, str]) -> Profile:
        scenario: str | None = None
        evidence: tuple[tuple[str, str, float, tuple[str, ...]], ...] = ()
        comm = keys.get("comm", "").strip().lower()
        if "comm" in keys:
            by_command = {
                "cargo": "build",
                "ninja": "build",
                "make": "build",
                "rustc": "build",
                "rsync": "backup-transfer",
                "tar": "backup-transfer",
                "ollama": "inference",
            }
            scenario = by_command.get(comm)
        elif "steam_appid" in keys:
            value = keys["steam_appid"].strip()
            if value.isdigit():
                scenario = None if value in {"365670", "280680", "431730"} else "game"
        if scenario is not None:
            pack = _GAMES if scenario == "game" else _DEV
            rule = f"{pack}/{scenario}"
            evidence = (("name", rule, 0.9, ("scenario", "cpu", "io")),)
        fixture = _Fixture(
            unit="",
            desktop_id=keys.get("desktop_id"),
            categories=(),
            exe=comm or keys.get("desktop_id") or "",
            scenario=scenario,
            cpu="interactive" if scenario is not None else "background",
            io="latency" if scenario is not None else "none",
            mem="stable",
            stable_ms=0,
            evidence=evidence,
        )
        return model.profile_from_dict(
            _profile_dict(fixture, "unknown")
        )

    # -- the backend surface ------------------------------------------------

    def start(self) -> None:
        self._started = True
        if self.scenario == "down":
            self.emit(
                "connection-changed",
                "disconnected",
                "the workload identification service is not running",
            )
        else:
            self.emit("connection-changed", "connected", "")

    def stop(self) -> None:
        self._started = False
        self._service_running = False

    def start_service(self) -> None:
        self._delay()
        if not self._started:
            raise BackendError("unavailable", "the mock backend has not been started")
        if self.scenario == "down":
            self._service_running = True
            self.emit("connection-changed", "connected", "")
            self.emit("changed", "system", None)

    def subjects(self) -> list[str]:
        self._delay()
        self._ready()
        return [fixture.unit for fixture in self._profiles().values()]

    def profile(self, unit: str) -> Profile:
        self._delay()
        self._ready()
        profiles = self._profiles()
        if unit not in profiles:
            raise BackendError("invalid", f"no subject {unit!r} is tracked")
        return profiles[unit]

    def system_state(self) -> SystemState:
        self._delay()
        self._ready()
        return self._system_state()

    def scenarios(self) -> list[tuple[str, str]]:
        self._delay()
        self._ready()
        return list(_DECLARED_SCENES)

    def resolve(self, keys: dict[str, str]) -> Profile:
        self._delay()
        self._ready()
        return self._resolved(keys)

    def history(self, window_ms: int = 3_600_000) -> History:
        self._delay()
        self._ready()
        return self._history(window_ms)

    def reload(self) -> None:
        self._delay()
        self._ready()
        if self._rejected:
            self._rejected = False
            self.emit("changed", "system", None)
