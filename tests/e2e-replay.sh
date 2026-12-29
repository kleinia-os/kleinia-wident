#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
#
# e2e-replay.sh — end-to-end test of the replay mode on a private bus.
#
# The daemon replays a recorded trace and serves what it concludes on a
# bus of its own. Nothing of the system is touched: a replay reads no
# cgroup and registers no trigger.
#
# A private bus is taken from the first of these that works:
#   1. dbus-broker-launch         socket-activated, on a socket of ours
#   2. python3 Gio.TestDBus       a session bus GLib starts, which is a
#                                 dbus-daemon of its own
# dbus-broker-launch opens the systemd journal as it starts, so on a machine
# with no journal socket (a container without systemd) it dies at once. The
# script then starts the bus with Gio.TestDBus and prints which one it took,
# so that the fallback is never mistaken for the broker having worked.
# If neither is there the script prints SKIPPED and exits 0.
#
# The trace is tests/traces/s2-build: a build in a login session, labelled.
# The signals are counted by what busctl monitor sees on the bus. gdbus
# monitor is not used for that: told a well-known name, it drops what the
# owner of the name sends before it has resolved the name, which is most
# of what a replay publishes.
# The tool is $WIDENT, else the one `just build` put into ./build-out/.
#
# Usage: tests/e2e-replay.sh

set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WIDENT="${WIDENT:-$ROOT/build-out/wident}"
TRACE="$ROOT/tests/traces/s2-build.jsonl"
LABELS="$ROOT/tests/traces/s2-build.labels.json"
INVALID="$ROOT/tests/fixtures/rules/invalid/unknown-axis-value.json"

WORK="$(mktemp -d /tmp/wident-e2e-XXXXXX)"
BUS_PID=""
DAEMON_PID=""
MONITOR_PID=""
ADDR=""
PASS=0
FAIL=0

cleanup()
{
    [ -n "$DAEMON_PID" ] && kill "$DAEMON_PID" 2>/dev/null
    [ -n "$DAEMON_PID" ] && wait "$DAEMON_PID" 2>/dev/null
    [ -n "$MONITOR_PID" ] && kill "$MONITOR_PID" 2>/dev/null
    [ -n "$BUS_PID" ] && kill -TERM "$BUS_PID" 2>/dev/null
    [ -n "$BUS_PID" ] && wait "$BUS_PID" 2>/dev/null
    rm -rf "$WORK"
}
trap cleanup EXIT

ok()   { echo "ok:   $*"; PASS=$((PASS + 1)); }
fail() { echo "FAIL: $*"; FAIL=$((FAIL + 1)); }

# check <desc> <cmd...> — the command must succeed.
check()
{
    local desc="$1"; shift
    if "$@" >"$WORK/out" 2>&1; then
        ok "$desc"
    else
        fail "$desc: $(head -n 2 "$WORK/out" | tr '\n' ' ')"
    fi
}

# check_py <desc> <program> — the program is python3 and reads nothing; it
# exits 0 when all is as it should be, and says what is not otherwise.
check_py()
{
    local desc="$1" program="$2"
    if python3 -I -c "$program" >"$WORK/out" 2>&1; then
        ok "$desc"
    else
        fail "$desc: $(head -n 3 "$WORK/out" | tr '\n' ' ')"
    fi
}

# ---------------- the private bus ----------------

source "$ROOT/tests/lib/private-bus.sh"

# A bus of the test's own, or nothing more to do here.
select_bus()
{
    private_bus_start "$WORK"
    case $? in
        0) return 0 ;;
        1)
            echo "e2e-replay: SKIPPED — no private session bus available (dbus-broker-launch, or python3 Gio.TestDBus with dbus-daemon)"
            exit 0
            ;;
    esac
    echo "e2e-replay: the private bus did not come up:"
    cat "$WORK/broker.log" "$WORK/testdbus.log" 2>/dev/null
    exit 1
}

# ---------------- the daemon ----------------

# wait_named — the daemon took its name and answers.
wait_named()
{
    local i
    for i in $(seq 1 100); do
        if "$WIDENT" show --bus-address="$ADDR" >/dev/null 2>&1; then
            return 0
        fi
        kill -0 "$DAEMON_PID" 2>/dev/null || return 1
        sleep 0.05
    done
    return 1
}

# start_replay <trace> — serves a replay of the trace, with a monitor on
# the bus that sees every signal from the moment before it starts.
start_replay()
{
    # No daemon of a replay before may still be on the bus: it would answer
    # in the place of the one started here.
    if busctl --address="$ADDR" --no-pager list 2>/dev/null | grep -qwx 'io.kleinia.Wident'; then
        fail "the name io.kleinia.Wident is taken before the replay starts: a daemon of an earlier replay is still running"
        return 1
    fi
    rm -f "$WORK/monitor.log"
    busctl --address="$ADDR" monitor io.kleinia.Wident >"$WORK/monitor.log" 2>&1 &
    MONITOR_PID=$!
    # The monitor has to be on the bus before the daemon says anything.
    sleep 0.3
    "$WIDENT" replay "$1" --serve="$ADDR" --rules-dir "$WORK/rules" >"$WORK/daemon.log" 2>&1 &
    DAEMON_PID=$!
    if ! wait_named; then
        fail "the daemon took its name on the bus"
        echo "---- daemon log ----"
        cat "$WORK/daemon.log"
        return 1
    fi
    ok "the daemon took its name on the bus"
}

# stop_replay — ends the daemon by SIGTERM and wants it to exit by itself.
stop_replay()
{
    [ -n "$DAEMON_PID" ] || return 0
    local status=0
    if kill -TERM "$DAEMON_PID" 2>/dev/null; then
        wait "$DAEMON_PID" 2>/dev/null || status=$?
    fi
    DAEMON_PID=""
    [ -n "$MONITOR_PID" ] && kill "$MONITOR_PID" 2>/dev/null
    wait "$MONITOR_PID" 2>/dev/null
    MONITOR_PID=""
    [ "$status" -eq 0 ]
}

# ---------------- the checks ----------------

run_checks()
{
    # The rule packs of the repository, and one that must be refused.
    mkdir -p "$WORK/rules"
    cp "$ROOT"/rules.d/*.json "$WORK/rules/"
    cp "$INVALID" "$WORK/rules/zz-invalid.json"

    # --- 1. the whole trace, served ---------------------------------
    start_replay "$TRACE" || return 1

    check_py "a pack that must be refused is refused, and said so" "
import json, subprocess, sys
stats = json.loads(subprocess.run(['$WIDENT', 'stats', '--json', '--bus-address', '$ADDR'], capture_output=True, text=True, check=True).stdout)
rejected = stats['rejected_rulepacks']
sys.exit(f'the refused packs are {rejected}' if not any('invalid.unknown-axis-value' in text for text in rejected) else 0)
"

    check_py "Resolve gives a Steam game its profile from its id alone" "
import json, subprocess, sys
profile = json.loads(subprocess.run(['$WIDENT', 'resolve', '--bus-address', '$ADDR', 'steam_appid=730'], capture_output=True, text=True, check=True).stdout)
wrong = []
if profile['scenario'] != 'game':
    wrong.append('the scenario is ' + str(profile['scenario']))
if profile['axes']['cpu']['value'] != 'interactive':
    wrong.append('cpu is ' + str(profile['axes']['cpu']['value']))
sys.exit('; '.join(wrong) if wrong else 0)
"
    stop_replay || fail "the replay of the whole trace ended cleanly on SIGTERM"

    # --- 2. every labelled interval, at its middle -------------------
    # A replay of the trace cut at that moment ends there: what it serves
    # is what was published at the middle of the interval. What the daemon
    # should be serving at a cut is the set of units that appeared before
    # it and were not removed again; an interval outside the life of its
    # subject is an abstention the check can still make, but if at no cut
    # a subject is served at all, the ListSubjects check would prove
    # nothing over the whole trace, and the cutting refuses that.
    check_py "the trace is cut at the middle of every labelled interval" "
import json, sys
with open('$TRACE') as lines:
    records = lines.readlines()
first = json.loads(records[0])['t']
labels = json.load(open('$LABELS'))
wrong = []
served_at_some_cut = False
all_labels = labels['labels']

def subject_id(event):
    # The trace names a manager as the bus does (user@1000); the daemon
    # names a subject as its identifier does (user-1000).
    manager, unit = event['manager'], event['unit']
    if manager.startswith('user@'):
        return 'user-' + manager[len('user@'):] + '/' + unit
    return manager + '/' + unit

for index, label in enumerate(all_labels):
    middle = first + (label['from_ms'] + label['to_ms']) * 500
    cut = sum(1 for line in records if json.loads(line)['t'] <= middle)
    with open(f'$WORK/cut{index}.jsonl', 'w') as out:
        out.writelines(records[:cut])
    with open(f'$WORK/label{index}.json', 'w') as out:
        json.dump(label, out)
    # The replay of the cut sees only what came before it, so its labels
    # are the intervals that began before it as well.
    labels['trace'] = f'cut{index}.jsonl'
    labels['labels'] = all_labels[:index + 1]
    with open(f'$WORK/cut{index}.labels.json', 'w') as out:
        json.dump(labels, out)
    appeared, removed = set(), set()
    for line in records[:cut]:
        event = json.loads(line)['e']
        if event['kind'] == 'unit_appeared':
            appeared.add(subject_id(event))
        elif event['kind'] == 'unit_removed':
            removed.add(subject_id(event))
    units = sorted(appeared - removed)
    with open(f'$WORK/cut{index}.units.json', 'w') as out:
        json.dump(units, out)
    served_at_some_cut = served_at_some_cut or bool(units)
    if not 0 < cut < len(records):
        wrong.append(f'interval {index} falls on record {cut} of {len(records)}')
if not served_at_some_cut:
    wrong.append('at no cut is a subject served: the ListSubjects check would prove nothing over this trace')
sys.exit('; '.join(wrong) if wrong else 0)
"
    intervals="$(python3 -I -c "import json; print(len(json.load(open('$LABELS'))['labels']))")"
    interval=0
    while [ "$interval" -lt "$intervals" ]; do
        start_replay "$WORK/cut$interval.jsonl" || return 1

        check_py "ListSubjects gives exactly the units the trace had at the cut of interval $interval" "
import json, subprocess, sys
shown = json.loads(subprocess.run(['$WIDENT', 'show', '--json', '--bus-address', '$ADDR'], capture_output=True, text=True, check=True).stdout)
# For a single subject the tool answers with the profile alone; for more
# than one, with one entry per subject. Both carry the unit.
entries = shown if isinstance(shown, list) else [shown]
units = sorted(entry['unit'] for entry in entries)
expected = json.load(open('$WORK/cut$interval.units.json'))
sys.exit(f'ListSubjects gives {units}, the cut of the trace has {expected}' if units != expected else 0)
"

        check_py "the profile at the middle of labelled interval $interval says what the label says" "
import json, subprocess, sys
label = json.load(open('$WORK/label$interval.json'))
if label['unit'] not in json.load(open('$WORK/cut$interval.units.json')):
    # Nothing may be served for a subject the cut of the trace does not
    # have: that is the abstention the label asserts.
    served = subprocess.run(['$WIDENT', 'show', '--json', '--bus-address', '$ADDR', label['unit']], capture_output=True, text=True)
    sys.exit('the daemon serves ' + label['unit'] + ', which the cut of the trace does not have' if served.returncode == 0 else 0)
profile = json.loads(subprocess.run(['$WIDENT', 'show', '--json', '--bus-address', '$ADDR', label['unit']], capture_output=True, text=True, check=True).stdout)
wrong = []
for lane in ('cpu', 'io', 'mem'):
    if lane in label and profile['axes'][lane]['value'] != label[lane]:
        wrong.append(lane + ' is ' + str(profile['axes'][lane]['value']) + ', not ' + label[lane])
if 'scenario' in label and profile['scenario'] != label['scenario']:
    wrong.append('scenario is ' + str(profile['scenario']) + ', not ' + label['scenario'])
if label.get('identity', {}).get('launch') and profile['identity']['launch'] != label['identity']['launch']:
    wrong.append('launch is ' + str(profile['identity']['launch']))
if 'attention' in label and profile['attention']['state'] != label['attention']:
    wrong.append('attention is ' + str(profile['attention']['state']))
sys.exit('; '.join(wrong) if wrong else 0)
"

        # --- 3. quiet once the replay is over -------------------------
        # A replay whose clock has run out has nothing to wait for. The
        # voluntary context switches of the thread that owns the core say
        # whether it woke: a daemon that still holds a timer wakes within
        # the second, and the two readings differ.
        check_py "the daemon does not wake once the replay of interval $interval is over" "
import json, subprocess, time, sys
def switches():
    stats = json.loads(subprocess.run(['$WIDENT', 'stats', '--json', '--bus-address', '$ADDR'], capture_output=True, text=True, check=True).stdout)
    return stats['voluntary_ctxt_switches']
before = switches()
time.sleep(1.0)
after = switches()
sys.exit(f'the core woke {after - before} times in the second after the replay' if before != after else 0)
"

        # --- 4. the signals ------------------------------------------
        # The monitor saw this replay whole; what it counted is compared
        # with what the core publishes in a replay of the same records,
        # taken against the shipped packs: the pack that must be refused
        # is the served daemon's business above, not the measured
        # replay's. The replay's own pass lines are judged: a measurement
        # that breaks one of them fails here too.
        check_py "ProfileChanged is emitted once per published change in the replay of interval $interval, whose pass lines hold" "
import json, subprocess, sys
with open('$WORK/monitor.log') as seen:
    count = sum(1 for line in seen if 'Member=ProfileChanged' in line)
replayed = subprocess.run(['$WIDENT', 'replay', '$WORK/cut$interval.jsonl', '--rules-dir', '$ROOT/rules.d', '--metrics', '--labels', '$WORK/cut$interval.labels.json', '--json'], capture_output=True, text=True)
if replayed.returncode != 0:
    sys.exit('the replay breaks a pass line: ' + replayed.stderr.strip())
metrics = json.loads(replayed.stdout)
if count != metrics['publications']:
    sys.exit(f'{count} signals against {metrics[\"publications\"]} publications')
"

        # --- 5. the interface ----------------------------------------
        # What the daemon answers to Introspect, against what is frozen:
        # the names of the methods, the signals and the properties of
        # io.kleinia.Classify1, whatever their annotations and argument
        # lists spell. Once is enough, on the first replay.
        if [ "$interval" -eq 0 ]; then
            check_py "the interface at /io/kleinia/Wident is the one frozen in tests/expected/introspect.xml" "
import subprocess, sys, xml.etree.ElementTree as ET
def names(text):
    interface = next(node for node in ET.fromstring(text).findall('interface') if node.get('name') == 'io.kleinia.Classify1')
    return (
        sorted(member.get('name') for member in interface.findall('method')),
        sorted(member.get('name') for member in interface.findall('signal')),
        sorted(member.get('name') for member in interface.findall('property')),
    )
served = subprocess.run(['gdbus', 'introspect', '--xml', '--address', '$ADDR',
                         '--dest', 'io.kleinia.Wident', '--object-path', '/io/kleinia/Wident'],
                        capture_output=True, text=True, check=True).stdout
with open('$ROOT/tests/expected/introspect.xml') as frozen:
    wrong = [f'{what} differ: frozen {there}, served {here}'
             for what, there, here in zip(('methods', 'signals', 'properties'),
                                          names(frozen.read()), names(served))
             if there != here]
sys.exit('; '.join(wrong) if wrong else 0)
"
        fi
        stop_replay || fail "the replay of interval $interval ended cleanly on SIGTERM"
        interval=$((interval + 1))
    done

    # --- 6. the image builds the runnable stage last ------------------
    # podman builds the stages in the order of the file and tags the last
    # one, so the runnable runtime stage has to come after the artifacts
    # stage that only carries the RPM.
    check "the last stage of dist/Containerfile is runtime" awk '
        toupper($0) ~ /^[[:space:]]*FROM/ {
            name = ""
            for (i = 1; i < NF; i++) if (toupper($i) == "AS") name = $(i + 1)
        }
        END {
            if (name != "runtime") {
                printf "the last FROM stage is named %s\n", (name == "" ? "nothing" : name) > "/dev/stderr"
                exit 1
            }
        }
    ' "$ROOT/dist/Containerfile"

    check_py "no process of the daemon is left" "
import os, subprocess, sys
found = subprocess.run(['pgrep', '-f', 'wident replay .*$ADDR'], capture_output=True, text=True).stdout.split()
left = [pid for pid in found if int(pid) != os.getpid() and int(pid) != os.getppid()]
sys.exit(f'left: {left}' if left else 0)
"
}

# ---------------- main ----------------

if [ ! -x "$WIDENT" ]; then
    echo "e2e-replay: $WIDENT is not there; build it first (just build)"
    exit 1
fi
if ! command -v busctl >/dev/null 2>&1; then
    echo "e2e-replay: SKIPPED — no busctl to watch the bus with"
    exit 0
fi
if ! command -v gdbus >/dev/null 2>&1; then
    echo "e2e-replay: gdbus is not there; the check of the bus interface has to have it" >&2
    exit 1
fi
select_bus
echo "e2e-replay: bus = $ADDR"
run_checks
echo
echo "e2e-replay: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
