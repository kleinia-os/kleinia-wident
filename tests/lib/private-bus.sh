#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
#
# private-bus.sh — a session bus of the test's own, for a daemon that is to
# serve where nothing else listens. It is sourced, not run:
#
#   source tests/lib/private-bus.sh
#   private_bus_start "$WORK" || ...
#
# The bus is taken from the first of these that works:
#   1. dbus-broker-launch         socket-activated, on a socket of ours
#   2. python3 Gio.TestDBus       a session bus GLib starts, which is a
#                                 dbus-daemon of its own
# dbus-broker-launch is the one to prefer wherever it runs, but it opens the
# systemd journal as it starts (launcher_open_journal), so on a machine
# without a journal socket — a container with no systemd — it exits fatally.
# A broker that did not come up is therefore not the end of the attempt: when
# dbus-daemon and python3-gi are there, the bus is started by Gio.TestDBus
# instead, and a line on the error stream says which one was taken and why.
#
# private_bus_start leaves the bus's address in ADDR and the process to end
# it with in BUS_PID. It returns 1 when neither can be started on this
# machine, and 2 when one was chosen but did not come up; what it said is
# then in <workdir>/broker.log or <workdir>/testdbus.log. The caller ends
# the bus: `kill -TERM "$BUS_PID"`, then waits for it.

BUS_PID=""
ADDR=""

# Whether the bus at $ADDR answers a call.
private_bus_answers()
{
    [ -n "$ADDR" ] &&
        busctl --address="$ADDR" call org.freedesktop.DBus /org/freedesktop/DBus \
            org.freedesktop.DBus ListNames >/dev/null 2>&1
}

# Whether a bus of the caller's own can be started by Gio.TestDBus, which
# needs the Gio typelib and the dbus-daemon it launches.
private_bus_can_testdbus()
{
    python3 -c 'import gi; gi.require_version("Gio", "2.0")' >/dev/null 2>&1 &&
        { command -v dbus-daemon >/dev/null 2>&1 || [ -x /usr/libexec/dbus-daemon ]; }
}

# private_bus_wait — wait for the bus started last to answer, and say only
# whether it did; the caller decides what a bus that never came up means.
# The process of the bus is watched as well: one that exited will not answer
# later, and waiting the whole timeout for it would only hide the reason.
private_bus_wait()
{
    local i
    for i in $(seq 1 80); do
        private_bus_answers && return 0
        kill -0 "$BUS_PID" 2>/dev/null || break
        sleep 0.1
    done
    return 1
}

# private_bus_stop — end the bus started last and forget its address.
private_bus_stop()
{
    [ -n "$BUS_PID" ] && kill -TERM "$BUS_PID" 2>/dev/null
    [ -n "$BUS_PID" ] && wait "$BUS_PID" 2>/dev/null
    BUS_PID=""
    ADDR=""
}

# A socket-activated dbus-broker on <workdir>/bus. The listening socket has
# to be file descriptor 3 of the launcher and LISTEN_PID its own pid, so
# python3 makes the socket and becomes the launcher without changing pid.
private_bus_start_broker()
{
    local work="$1"
    export GIO_USE_VFS=local
    python3 - "$work/bus" >"$work/broker.log" 2>&1 <<'LISTENER' &
import os, socket, sys

listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
listener.bind(sys.argv[1])
listener.listen(64)
if listener.fileno() != 3:
    os.dup2(listener.fileno(), 3)
os.set_inheritable(3, True)
environment = dict(os.environ, LISTEN_FDS="1", LISTEN_PID=str(os.getpid()))
os.execvpe("dbus-broker-launch", ["dbus-broker-launch", "--scope", "user"], environment)
LISTENER
    BUS_PID=$!
    ADDR="unix:path=$work/bus"
}

# A session bus that GLib starts on <workdir>/; its address is written to
# <workdir>/testdbus.address, and it stays up until it is ended.
private_bus_start_testdbus()
{
    local work="$1" i
    python3 - "$work/testdbus.address" >"$work/testdbus.log" 2>&1 <<'STARTER' &
import sys
import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib
bus = Gio.TestDBus()
bus.up()
with open(sys.argv[1], "w") as address:
    address.write(bus.get_bus_address())
GLib.MainLoop().run()
STARTER
    BUS_PID=$!
    for i in $(seq 1 50); do
        ADDR="$(cat "$work/testdbus.address" 2>/dev/null || true)"
        [ -n "$ADDR" ] && break
        sleep 0.1
    done
}

private_bus_start()
{
    local work="$1"
    if command -v dbus-broker-launch >/dev/null 2>&1 && command -v python3 >/dev/null 2>&1; then
        private_bus_start_broker "$work"
        if private_bus_wait; then
            return 0
        fi
        private_bus_stop
        if ! private_bus_can_testdbus; then
            return 2
        fi
        echo "private-bus: dbus-broker-launch did not come up here (it opens the systemd journal, which this machine does not have); using a dbus-daemon of our own through Gio.TestDBus instead" >&2
    fi
    private_bus_can_testdbus || return 1
    private_bus_start_testdbus "$work"
    private_bus_wait || return 2
    return 0
}
