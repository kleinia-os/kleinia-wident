# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The detail page: one program, its evidence, its devices and its identity.

The page is pushed onto the window's `Adw.NavigationView`, so unlike the four
pages of the sidebar it is an `Adw.NavigationPage`; its child carries the
connection banner, the data view and the body of the page, which the window
wraps in the header bar with the back button. Its content — the sentence
with the attention phrase, the need strip, the evidence rows, the devices and
the identity — is built in a later round, so for now it names the unit it was
opened for and shows the empty state that says the page arrives later.
"""

from __future__ import annotations

import gi

gi.require_version("Adw", "1")
gi.require_version("Gtk", "4.0")

from gi.repository import Adw, Gtk

from ..i18n import _
from ..widgets import ConnectionBanner, DataView

__all__ = ["DetailPage"]


class DetailPage(Adw.NavigationPage):
    """One program, opened from the overview or the programs page."""

    name = "detail"
    icon_name = "system-run-symbolic"

    def __init__(self, ctx, unit: str, title: str | None = None) -> None:
        super().__init__(title=title or unit)
        self.ctx = ctx
        self.unit = unit
        self.banner = ConnectionBanner()
        self.banner.set_state(ctx.connection)
        self.view = DataView()
        self.view.set_vexpand(True)
        self.view.set_empty(
            _("This page is not built yet"),
            _("It arrives in a later build of the app."),
        )
        self.view.set_state(DataView.EMPTY)

        page = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        page.append(self.banner)
        page.append(self.view)
        toolbar = Adw.ToolbarView()
        toolbar.add_top_bar(Adw.HeaderBar())
        toolbar.set_content(page)
        self.set_child(toolbar)
