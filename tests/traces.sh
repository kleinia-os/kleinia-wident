#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
#
# traces.sh — replays every recorded trace and wants the profiles frozen in
# its expected file again, interval by interval.
#
#   tests/traces.sh [--metrics]
#
# A change to the rules or to the state machine must not change what a
# recorded session amounts to, unless it is meant to: then the expected
# file is captured again, by hand, after looking at what changed and why.
# Every labelled interval is compared — the profile at its middle, the
# abstention where nothing should be published, and that a settled interval
# does not change its mind — and the result of each is printed, so that a
# failure names the trace and the interval it belongs to.
#
# With --metrics each trace is also measured against its labels and the
# pass lines decide: a replay that breaks one of them fails here, even
# when the profiles are the ones frozen in the expected file. The latency
# is held to two lines: identity and attention answers within 500 ms,
# behaviour answers within 1500 ms, since those follow from what the
# subject has been doing and take longer by construction.
#
# The tool is $WIDENT, else the one `just build` put into ./build-out/.
#
# Every replay runs under a fence: at most 4 GiB of address space, a wall
# clock bound of two minutes with a hard kill five seconds after it, and a
# check at the end that no replay of these traces is left running.

set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WIDENT="${WIDENT:-$ROOT/build-out/wident}"
METRICS=no
[ "${1:-}" = "--metrics" ] && METRICS=yes

if [ ! -x "$WIDENT" ]; then
    echo "traces.sh: $WIDENT is not there; build it first (just build)"
    exit 1
fi

if ! ulimit -v 4194304; then
    echo "traces.sh: the memory of a replay cannot be bounded"
    exit 1
fi

WORK="$(mktemp -d /tmp/wident-traces-XXXXXX)"
trap 'rm -rf "$WORK"' EXIT

# report <labels> <stdout> <stderr> — one line per labelled interval, saying
# what the replay published there against what is frozen for it. A line that
# belongs to no interval — a difference of the file itself, or what the tool
# said on its error stream — follows as it is.
report()
{
    python3 -I -c '
import json, sys
labels = json.load(open(sys.argv[1]))
out = open(sys.argv[2]).read()
err = open(sys.argv[3]).read()
try:
    differences = json.loads(out) if out.strip() else []
except ValueError:
    differences = None
if differences is None:
    for line in (out + err).splitlines():
        print("    " + line)
else:
    found = {}
    for entry in differences:
        key, _, rest = entry.partition(": ")
        found.setdefault(key, rest)
    keys = set()
    for index, interval in enumerate(labels["labels"]):
        key = "%s @%dms" % (interval["unit"], (interval["from_ms"] + interval["to_ms"]) // 2)
        keys.add(key)
        print("    interval %d, %d-%d ms: %s" % (index, interval["from_ms"], interval["to_ms"], found.get(key, "as expected")))
    for entry in differences:
        if entry.partition(": ")[0] not in keys:
            print("    " + entry)
    for line in err.splitlines():
        print("    " + line)
' "$1" "$2" "$3"
}

passed=0
failed=0
for trace in "$ROOT"/tests/traces/*.jsonl; do
    name="$(basename "$trace" .jsonl)"
    labels="$ROOT/tests/traces/$name.labels.json"
    expected="$ROOT/tests/traces/$name.expected.json"
    echo "$name"
    if [ ! -f "$labels" ] || [ ! -f "$expected" ]; then
        echo "  FAIL: no labels file or no expected file"
        failed=$((failed + 1))
        continue
    fi
    good=yes
    if [ "$METRICS" = yes ]; then
        if timeout -k 5 120 "$WIDENT" replay "$trace" --rules-dir "$ROOT/rules.d" --metrics --labels "$labels" >"$WORK/metrics" 2>&1; then
            echo "  PASS: the pass lines hold"
        else
            echo "  FAIL: a pass line is broken"
            good=no
        fi
        grep -E '^\[(PASS|FAIL)\]|^latency' "$WORK/metrics" | sed 's/^/    /'
    fi
    if timeout -k 5 120 "$WIDENT" replay "$trace" --rules-dir "$ROOT/rules.d" --labels "$labels" \
        --expected "$expected" --json >"$WORK/differences" 2>"$WORK/differences.err"; then
        echo "  PASS: every interval is as expected"
    else
        echo "  FAIL: an interval is not as expected"
        good=no
    fi
    report "$labels" "$WORK/differences" "$WORK/differences.err"
    if [ "$good" = yes ]; then
        passed=$((passed + 1))
    else
        failed=$((failed + 1))
    fi
done

echo
echo "traces: $passed passed, $failed failed"
left="$(pgrep -f "wident replay .*$ROOT/tests/traces" || true)"
if [ -n "$left" ]; then
    echo "traces: a replay is still running: $left"
    exit 1
fi
[ "$failed" -eq 0 ]
