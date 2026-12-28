# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The Python package behind the Kleinia Workloads window.

The package is split in two layers. `model`, `fmt`, `catalogue`, `names`,
`timeline` and `backend` hold no Gtk code and run without a display;
`backend` uses only Gio and GLib. The widgets and pages that build the
window live in the modules next to this file and import this layer, never
the other way round.

Nothing here is imported eagerly: importing the package itself must stay
cheap enough for the command line launcher to print `--version` without a
D-Bus connection or a desktop lookup.
"""

__all__ = [
    "backend",
    "catalogue",
    "fmt",
    "i18n",
    "model",
    "names",
    "timeline",
]
