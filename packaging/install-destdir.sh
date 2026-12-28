#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
# Stage what `just package` packs under DESTDIR: the two programs, the
# systemd unit, the D-Bus bus policy, the rule packs with their schema, the
# Workloads GUI with its icons and desktop entry, and the compiled
# translations with the polkit action they feed.
#   DESTDIR=$PWD/build-out/stage PREFIX=/usr SYSCONFDIR=/etc ./packaging/install-destdir.sh
# Every input is required: a missing one aborts the staging with an explicit
# error rather than producing a silently incomplete package.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DESTDIR="${DESTDIR:-}"
PREFIX="${PREFIX:-/usr}"
SYSCONFDIR="${SYSCONFDIR:-/etc}"

die() { echo "install-destdir: ERROR: $*" >&2; exit 1; }
note() { echo "install-destdir:    $*" >&2; }

[ -n "$DESTDIR" ] || die "DESTDIR is empty; refusing to touch the live system (refusing an empty DESTDIR is intentional)."

# --- 1. programs (built by `just build`) ------------------------------------
for binary in widentd wident; do
    [ -x "$ROOT/build-out/$binary" ] || die "$ROOT/build-out/$binary is missing (run: just build)"
    install -D -m 0755 "$ROOT/build-out/$binary" "$DESTDIR$PREFIX/bin/$binary"
done

# --- 2. systemd unit and D-Bus bus policy -----------------------------------
install -D -m 0644 "$ROOT/dist/systemd/kleinia-widentd.service" \
    "$DESTDIR$PREFIX/lib/systemd/system/kleinia-widentd.service"
install -D -m 0644 "$ROOT/packaging/io.kleinia.Wident.conf" \
    "$DESTDIR$PREFIX/share/dbus-1/system.d/io.kleinia.Wident.conf"

# --- 3. rule packs: data, so every pack validates before it ships ----------
mkdir -p "$DESTDIR$PREFIX/lib/kleinia/wident/rules.d/schema"
for pack in "$ROOT"/rules.d/*.json; do
    install -m 0644 "$pack" "$DESTDIR$PREFIX/lib/kleinia/wident/rules.d/$(basename "$pack")"
done
install -m 0644 "$ROOT/rules.d/schema/rulepack.schema.json" \
    "$DESTDIR$PREFIX/lib/kleinia/wident/rules.d/schema/rulepack.schema.json"

# --- 4. the administrator's rules directory (empty, created on install) ----
mkdir -p "$DESTDIR$SYSCONFDIR/kleinia/wident/rules.d"

# --- 5. Workloads app (Python/PyGObject) ------------------------------------
# The launch layout: the package under <prefix>/share/kleinia-workloads/, the
# series colours beside it under data/, the launcher in <prefix>/bin. The
# launcher falls back to this tree when it does not run from the source tree.
gui="$ROOT/gui"
[ -d "$gui/src/kleinia_workloads" ] \
    || die "gui/src/kleinia_workloads is missing; the package ships the Workloads GUI"
share="$DESTDIR$PREFIX/share/kleinia-workloads"
mkdir -p "$share"
cp -a "$gui/src/kleinia_workloads" "$share/kleinia_workloads"
# a local test run leaves bytecode caches behind; they are not part of a package
find "$share/kleinia_workloads" -name '__pycache__' -type d -prune -exec rm -rf {} +
find "$share/kleinia_workloads" -name '*.pyc' -delete
find "$share/kleinia_workloads" -type f -exec chmod 0644 {} +
[ -f "$gui/data/series.json" ] \
    || die "gui/data/series.json is missing; the chart's series colours are a packaging input"
install -D -m 0644 "$gui/data/series.json" "$share/data/series.json"

[ -f "$gui/kleinia-workloads" ] \
    || die "gui/kleinia-workloads is missing; the package ships the launcher"
install -D -m 0755 "$gui/kleinia-workloads" "$DESTDIR$PREFIX/bin/kleinia-workloads"

[ -f "$gui/io.kleinia.Workloads.desktop.in" ] \
    || die "gui/io.kleinia.Workloads.desktop.in is missing; the package ships a desktop entry"
install -d "$DESTDIR$PREFIX/share/applications"
sed -e "s|@prefix@|$PREFIX|g" "$gui/io.kleinia.Workloads.desktop.in" \
    > "$DESTDIR$PREFIX/share/applications/io.kleinia.Workloads.desktop"
chmod 0644 "$DESTDIR$PREFIX/share/applications/io.kleinia.Workloads.desktop"

# both icons are required artwork, not optional extras
for icon in io.kleinia.Workloads.svg io.kleinia.Workloads-symbolic.svg; do
    [ -f "$gui/data/$icon" ] || die "gui/data/$icon is missing; the package ships both icons"
    install -D -m 0644 "$gui/data/$icon" \
        "$DESTDIR$PREFIX/share/icons/hicolor/scalable/apps/$icon"
done

[ -f "$gui/io.kleinia.Workloads.metainfo.xml" ] \
    || die "gui/io.kleinia.Workloads.metainfo.xml is missing; the package ships the AppStream data"
install -D -m 0644 "$gui/io.kleinia.Workloads.metainfo.xml" \
    "$DESTDIR$PREFIX/share/metainfo/io.kleinia.Workloads.metainfo.xml"

# --- 6. translations and the polkit action they feed -----------------------
# Both are build artifacts of gui/locale/po.sh; `just package` runs `compile`
# and `policy` before staging. Their absence is an error, not a reason to
# skip the locale tree.
built="$ROOT/build-out/locale"
staged_locales=""
while IFS= read -r lang; do
    mo="$built/$lang/LC_MESSAGES/io.kleinia.Workloads.mo"
    [ -f "$mo" ] \
        || die "$lang is listed in gui/locale/LINGUAS but $mo is missing (run: gui/locale/po.sh compile)"
    install -D -m 0644 "$mo" \
        "$DESTDIR$PREFIX/share/locale/$lang/LC_MESSAGES/io.kleinia.Workloads.mo"
    staged_locales="$staged_locales $lang"
done < <(sed -e 's/#.*//' -e 's/[[:space:]]//g' "$gui/locale/LINGUAS" | sed '/^$/d')
[ -n "$staged_locales" ] || die "gui/locale/LINGUAS names no language; the package ships zh_CN"

policy="$built/io.kleinia.wident.policy"
[ -f "$policy" ] \
    || die "$policy is missing (run: gui/locale/po.sh policy)"
install -D -m 0644 "$policy" \
    "$DESTDIR$PREFIX/share/polkit-1/actions/io.kleinia.wident.policy"

echo "install-destdir: staged under $DESTDIR (prefix $PREFIX); locales:$staged_locales"
