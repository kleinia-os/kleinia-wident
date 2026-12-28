# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The rules page: what the rules would recognize a program as.

The page is registered and navigable; its content — the Try it card, the
user rule packs and the loaded system packs with the Reload action — is
built in a later round, so for now it shows the empty state that says so.
"""

from __future__ import annotations

from . import PlaceholderPage

__all__ = ["RulesPage"]


class RulesPage(PlaceholderPage):
    """The rule packs and the Try it card."""

    name = "rules"
    title = "Rules"
    icon_name = "document-properties-symbolic"

    def command_line(self) -> str:
        return "wident reload"
