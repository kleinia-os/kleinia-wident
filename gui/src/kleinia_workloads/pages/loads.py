# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The programs page: every tracked subject, what it does and what it needs.

The page is registered and navigable; its content — the grouped table of
subjects with the search bar and the rows that open the detail page — is
built in a later round, so for now it shows the empty state that says so.
"""

from __future__ import annotations

from . import PlaceholderPage

__all__ = ["LoadsPage"]


class LoadsPage(PlaceholderPage):
    """The list of every program the service identifies."""

    name = "loads"
    title = "Loads"
    icon_name = "system-run-symbolic"

    def command_line(self) -> str:
        return "wident show"
