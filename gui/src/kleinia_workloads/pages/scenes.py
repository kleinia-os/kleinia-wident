# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The scenes page: every scene the rules declare and what runs in it.

The page is registered and navigable; its content — the grid of scene cards
with the programs that are happening right now — is built in a later round,
so for now it shows the empty state that says so.
"""

from __future__ import annotations

from . import PlaceholderPage

__all__ = ["ScenesPage"]


class ScenesPage(PlaceholderPage):
    """The declared scenes and the programs that are in them."""

    name = "scenes"
    title = "Scenes"
    icon_name = "starred-symbolic"

    def command_line(self) -> str:
        return "wident scenarios"
