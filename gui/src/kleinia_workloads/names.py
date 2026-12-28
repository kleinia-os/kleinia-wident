# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""What to call a subject in the window.

A profile carries several identities, and the history carries the two that
were known when the subject first appeared. `display_name` reads whichever
of the two shapes it is given and picks the most specific name available:

1. the display name of the desktop entry named by ``identity.desktop_id``;
2. the display name of the desktop entry named by ``identity.flatpak_id``
   (a Flatpak app often has no desktop id of its own);
3. "Steam game" when the subject has a ``steam_appid``;
4. the file name of the first executable;
5. the unit, and "Unknown program" when even that is empty (a profile that
   was resolved without a running subject).

Desktop entries are looked up through Gio, which `names` imports only when
a lookup runs. The lookup itself is injectable: tests and the screenshot
runner pass a function, so the names of the window do not depend on which
desktop entries the machine happens to have.

The unit is shown as the daemon spells it. The ``user-<uid>/`` prefix and
the escaped ``app-*.scope`` name are not decoded back into a path: the
window is not a systemd client and must not pretend the unit is a file.
"""

from __future__ import annotations

import os
from typing import Any, Callable

from . import catalogue

Lookup = Callable[[str], "tuple[str, str | None] | None"]

__all__ = ["Lookup", "default_lookup", "display_name"]


def default_lookup(desktop_id: str) -> tuple[str, str | None] | None:
    """Resolve a desktop id through the installed desktop entries.

    Returns ``(display_name, icon_name)`` or ``None`` when no entry matches.
    Gio is imported here rather than at module import so the pure modules
    stay importable without Gio, and so a test never loads the desktop
    database unless it asks for the default lookup.
    """
    from gi.repository import Gio

    try:
        from gi.repository import GioUnix

        desktop_info = GioUnix.DesktopAppInfo
    except ImportError:
        desktop_info = Gio.DesktopAppInfo
    try:
        info = desktop_info.new(f"{desktop_id}.desktop")
    except TypeError:
        # PyGObject reports a constructor that returned NULL, which is what
        # "no desktop entry with this id" looks like, as a TypeError.
        return None
    if info is None:
        return None
    name = info.get_display_name() or info.get_name()
    if not name:
        return None
    icon = info.get_icon()
    icon_name = icon.to_string() if icon is not None else None
    return name, icon_name


def _parts(subject: Any) -> tuple[str | None, str | None, str | None, tuple[str, ...], str]:
    """The identity fields `display_name` needs, from either subject shape."""
    identity = getattr(subject, "identity", None)
    if identity is not None:
        exe = tuple(identity.exe)
        return (
            identity.desktop_id,
            identity.flatpak_id,
            identity.steam_appid,
            exe,
            subject.unit,
        )
    exe = getattr(subject, "exe", None)
    executables = (exe,) if isinstance(exe, str) and exe else ()
    return (
        getattr(subject, "desktop_id", None),
        None,
        None,
        executables,
        getattr(subject, "unit", ""),
    )


def display_name(subject: Any, lookup: Lookup | None = None) -> str:
    """The name of a `Profile` or a `HistorySubject`."""
    if lookup is None:
        lookup = default_lookup
    desktop_id, flatpak_id, steam_appid, executables, unit = _parts(subject)
    for candidate in (desktop_id, flatpak_id):
        if not candidate:
            continue
        found = lookup(candidate)
        if found:
            name = found[0]
            if name:
                return name
    if steam_appid:
        return catalogue.steam_game()
    for path in executables:
        name = os.path.basename(path)
        if name:
            return name
    if unit:
        return unit
    return catalogue.unknown_program()
