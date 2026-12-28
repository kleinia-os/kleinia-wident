# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The vocabulary of the window: scenes, rule packs, lane values, reasons.

Everything the user reads about identification lives here as a gettext
message id, wrapped in `_` or `ngettext` on the line that returns it. The
tables are rebuilt on every call rather than translated once at import:
switching the language at run time (``--locale``, the screenshot runner)
must change what these functions return, and `i18n._` reads the catalogue
that is installed at call time.

An id this build has no text for is returned unchanged: a rule pack can
declare a scene or a pack the window was not built with, and showing the
raw id is better than hiding the subject. The icon of an unknown scene is
``None``; the caller falls back to a generic symbolic icon.

The series index of a scene is fixed by the design of the chart: build is
the first series (which follows the system accent colour), audio playback
the second, games and video calls the third, everything else "other".
"""

from __future__ import annotations

from dataclasses import dataclass

from .i18n import _, ngettext

SCENES: tuple[str, ...] = (
    "video-call",
    "game",
    "video-playback",
    "audio-playback",
    "build",
    "inference",
    "backup-transfer",
    "batch-compute",
    "virtual-machine",
)

PACKS: tuple[str, ...] = (
    "io.kleinia.core",
    "io.kleinia.apps.dev",
    "io.kleinia.apps.games",
    "io.kleinia.apps.launchers",
    "io.kleinia.apps.system",
)

_ICONS: dict[str, str] = {
    "video-call": "camera-video-symbolic",
    "game": "applications-games-symbolic",
    "video-playback": "video-x-generic-symbolic",
    "audio-playback": "audio-x-generic-symbolic",
    "build": "applications-engineering-symbolic",
    "inference": "network-server-symbolic",
    "backup-transfer": "folder-download-symbolic",
    "batch-compute": "system-run-symbolic",
    "virtual-machine": "computer-symbolic",
}

_SERIES: dict[str, int] = {
    "build": 1,
    "audio-playback": 2,
    "game": 3,
    "video-call": 3,
}


@dataclass(frozen=True)
class Scene:
    """One scene, translated."""

    code: str
    name: str
    description: str
    icon: str | None


def _scene_names() -> dict[str, str]:
    return {
        "video-call": _("Video call"),
        "game": _("Games"),
        "video-playback": _("Video playback"),
        "audio-playback": _("Audio playback"),
        "build": _("Compilation"),
        "inference": _("Local inference"),
        "backup-transfer": _("Backup and transfer"),
        "batch-compute": _("Batch computing"),
        "virtual-machine": _("Virtual machines"),
    }


def _scene_descriptions() -> dict[str, str]:
    return {
        "video-call": _("Call apps that are capturing audio"),
        "game": _("Launched by Steam or similar launchers, or fullscreen with heavy GPU use"),
        "video-playback": _("Decoding video, or a player is producing sound"),
        "audio-playback": _("A music app is playing"),
        "build": _("Build tools such as make, ninja and cargo"),
        "inference": _("ollama, vLLM, llama.cpp and the like"),
        "backup-transfer": _("rsync, dd, cp, tar and the like"),
        "batch-compute": _("Background programs using several CPU cores at once"),
        "virtual-machine": _("QEMU / KVM virtual machines"),
    }


def _scene_phrases() -> dict[str, str]:
    return {
        "video-call": _("You are on a video call"),
        "game": _("You are playing a game"),
        "video-playback": _("You are watching video"),
        "audio-playback": _("You are listening to music"),
        "build": _("You are compiling code"),
        "inference": _("You are running a local model"),
        "backup-transfer": _("You are backing up files"),
        "batch-compute": _("You are running batch jobs"),
        "virtual-machine": _("You are using a virtual machine"),
    }


def _pack_names() -> dict[str, str]:
    return {
        "io.kleinia.core": _("Core rules"),
        "io.kleinia.apps.dev": _("Developer tools"),
        "io.kleinia.apps.games": _("Games"),
        "io.kleinia.apps.launchers": _("Game launchers"),
        "io.kleinia.apps.system": _("System and agents"),
    }


def _pack_descriptions() -> dict[str, str]:
    """The purpose line of each known pack except the core pack.

    The core pack declares the fallback rules instead of a set of programs,
    so its line counts the scenes it declares and is built by
    `pack_description` rather than listed here.
    """
    return {
        "io.kleinia.apps.dev": _("Compiling, local inference, backup and transfer"),
        "io.kleinia.apps.games": _("Steam, GameMode and desktop games"),
        "io.kleinia.apps.launchers": _("UMU, Heroic and Lutris"),
        "io.kleinia.apps.system": _("Virtual machines, system agents and app agents"),
    }


def _cpu_names() -> dict[str, str]:
    return {
        "interactive": _("Interactive"),
        "throughput": _("Throughput"),
        "background": _("Background"),
        "idle": _("Idle"),
        "realtime": _("Realtime"),
    }


def _io_names() -> dict[str, str]:
    return {
        "latency": _("Low latency"),
        "mixed": _("Mixed"),
        "stream-read": _("Sequential read"),
        "stream-write": _("Sequential write"),
        "none": _("Almost none"),
    }


def _mem_names() -> dict[str, str]:
    return {
        "stable": _("Steady"),
        "streaming": _("Caching"),
        "growing": _("Growing"),
    }


def _rule_reasons() -> dict[str, str]:
    return {
        "io.kleinia.core/video-call": _("A call app that is capturing audio"),
        "io.kleinia.core/audio-playback": _("A music app that is playing"),
        "io.kleinia.core/video-playback": _("A player is decoding video or producing sound"),
        "io.kleinia.core/game": _("A game is running in the foreground"),
        "io.kleinia.apps.games/steam-game": _("A game launched by Steam"),
        "io.kleinia.apps.dev/build": _("Build tools such as make, ninja or cargo are running"),
        "io.kleinia.apps.dev/backup-transfer": _("A transfer tool such as rsync is running"),
        "io.kleinia.core/cpu-background": _("Running in the background on one core"),
        "io.kleinia.core/cpu-idle": _("Barely using the CPU"),
        "io.kleinia.core/mem-growing": _("Memory use is growing fast"),
        "io.kleinia.core/io-stream-read": _("Reading sequentially in bulk"),
        "io.kleinia.core/io-latency": _("Light reading and writing"),
        "io.kleinia.core/focused-interactive": _("The window is in front"),
        "io.kleinia.core/visible-interactive": _("The window is visible"),
        "io.kleinia.core/batch-compute": _("Several cores are busy in the background"),
        "io.kleinia.core/batch-multicore": _("Several cores are busy at once"),
        "io.kleinia.core/io-none": _("Almost no disk traffic"),
        "io.kleinia.core/io-stream-write": _("Writing sequentially in bulk"),
        "io.kleinia.core/io-random-latency": _("Reading and writing at random"),
        "io.kleinia.core/io-mixed": _("Reading and writing heavily in both directions"),
        "io.kleinia.core/io-pressure-latency": _("The disks are under pressure"),
        "io.kleinia.core/mem-streaming": _("Streaming data through memory"),
        "io.kleinia.core/mem-stable": _("Memory use is steady"),
        "io.kleinia.core/interactive": _("Light work that must stay responsive"),
        "io.kleinia.core/realtime": _("Work that must run without delay"),
        "io.kleinia.core/throughput": _("Work that can use several cores"),
        "io.kleinia.core/build": _("Compiling, with a core kept free for input"),
        "io.kleinia.core/background": _("Background work on a single core"),
        "io.kleinia.core/stream-read": _("A long sequential read"),
        "io.kleinia.core/stream-write": _("A long sequential write"),
        "io.kleinia.apps.dev/build-tools": _("Build tools such as make, ninja or cargo are running"),
        "io.kleinia.apps.dev/inference": _("A local model is answering"),
        "io.kleinia.apps.dev/inference-engines": _("An inference engine such as ollama is running"),
        "io.kleinia.apps.dev/transfer-tools": _("A transfer tool such as rsync is running"),
        "io.kleinia.apps.games/gamemoderun": _("A game is running through GameMode"),
        "io.kleinia.apps.games/desktop-game": _("A desktop game is running"),
        "io.kleinia.apps.launchers/umu-game": _("A game launched through UMU"),
        "io.kleinia.apps.launchers/heroic-game": _("A game launched by Heroic"),
        "io.kleinia.apps.launchers/lutris-game": _("A game launched by Lutris"),
        "io.kleinia.apps.system/virtual-machine": _("A virtual machine is running"),
        "io.kleinia.apps.system/sys-agent": _("A system agent is working in the background"),
        "io.kleinia.apps.system/app-agent": _("An app agent is working in the background"),
    }


def scenes() -> tuple[Scene, ...]:
    """Every declared scene, in the order the design lists them."""
    names = _scene_names()
    descriptions = _scene_descriptions()
    return tuple(
        Scene(
            code=code,
            name=names[code],
            description=descriptions[code],
            icon=_ICONS[code],
        )
        for code in SCENES
    )


def scene_name(scenario: str) -> str:
    """The name of ``scenario``, or the raw id when it is unknown."""
    return _scene_names().get(scenario, scenario)


def scene_description(scenario: str) -> str:
    """What ``scenario`` means, or an empty string for an unknown id."""
    return _scene_descriptions().get(scenario, "")


def scene_phrase(scenario: str) -> str | None:
    """The sentence that says the user is doing ``scenario``, if known."""
    return _scene_phrases().get(scenario)


def scene_icon(scenario: str) -> str | None:
    """The symbolic icon of ``scenario``; ``None`` when it is unknown."""
    return _ICONS.get(scenario)


def scene_codes() -> tuple[str, ...]:
    """The declared scene ids, in design order."""
    return SCENES


def series_index(scenario: str | None) -> int | None:
    """The chart series of ``scenario``: 1, 2, 3, or ``None`` for "other"."""
    if scenario is None:
        return None
    return _SERIES.get(scenario)


def pack_name(pack: str) -> str:
    """The name of a rule pack, or the raw id when it is unknown."""
    return _pack_names().get(pack, pack)


def pack_description(pack: str, scenes: int) -> str | None:
    """The purpose line of a rule pack, or ``None`` when it is unknown.

    ``scenes`` is the number of scenes the daemon reports for the pack. The
    core pack declares the fallback rules and no programs of its own, so its
    line says how many scenes come with those rules; the other known packs
    name the programs they cover. An unknown pack has no line and the caller
    keeps the plain scene count.
    """
    if pack == "io.kleinia.core":
        return ngettext(
            "{n} scene and the fallback rules",
            "{n} scenes and the fallback rules",
            scenes,
        ).format(n=scenes)
    return _pack_descriptions().get(pack)


def lane_name(axis: str, value: str | None) -> str:
    """The display name of one lane value.

    ``value`` of ``None`` (the axis' ``unknown`` sentinel) and the literal
    ``unknown`` both give "Unknown". An axis value this build does not know
    is returned verbatim. ``axis`` is one of ``cpu``, ``io`` and ``mem``; a
    different axis name raises `ValueError`, since that is a programming
    error and not data.
    """
    if value is None or value == "unknown":
        return _("Unknown")
    if axis == "cpu":
        return _cpu_names().get(value, value)
    if axis == "io":
        return _io_names().get(value, value)
    if axis == "mem":
        return _mem_names().get(value, value)
    raise ValueError(f"unknown need axis {axis!r}")


def rule_reason(rule: str) -> str:
    """The sentence behind a rule id, or the id itself when unknown."""
    return _rule_reasons().get(rule, rule)


def steam_game() -> str:
    """The name shown for a subject known only by its Steam app id."""
    return _("Steam game")


def system_track_name() -> str:
    """The label of the first row of the chart, the system-wide track."""
    return _("Scenes")


def unknown_program() -> str:
    """The name shown when a subject has no identity to name it by."""
    return _("Unknown program")
