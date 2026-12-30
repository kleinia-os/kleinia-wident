# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The values the workload identification service publishes.

Every class here mirrors one JSON object of the daemon's wire format; the
attribute names are the JSON keys and the tuple order is the order the
daemon serialises. The parsers reject anything that is not schema 3 with
`ModelError`, so a newer daemon shows up as an error in the window rather
than as silently missing data.

Enum-like fields (`attention.state`, `axes.*.value`, `evidence.kind`,
`sources.*.health`, `identity.launch`, `agent_class`) are plain strings.
A value this build does not know is kept verbatim; only the axis sentinel
``"unknown"`` is turned into ``None``, as the daemon's ``unknown_as_none``
serialiser does. That keeps the window usable when a rule pack names an
axis value this version was not built with.

Collections are tuples, mappings are read-only views: the values are
immutable snapshots, safe to hand to the window thread.
"""

from __future__ import annotations

import json
from dataclasses import dataclass
from types import MappingProxyType
from typing import Any, Mapping

SCHEMA_VERSION = 3

__all__ = [
    "SCHEMA_VERSION",
    "ModelError",
    "Attention",
    "AudioUsage",
    "Axis",
    "Axes",
    "Devices",
    "Dominant",
    "Evidence",
    "GpuUsage",
    "History",
    "HistorySegment",
    "HistorySubject",
    "Identity",
    "Profile",
    "RejectedPack",
    "RuleStatus",
    "SourceStatus",
    "SystemSegment",
    "SystemState",
    "parse_history",
    "parse_profile",
    "parse_system_state",
]


class ModelError(ValueError):
    """The published JSON does not have the shape this build understands."""


@dataclass(frozen=True)
class Evidence:
    """One entry of the reasoning behind a profile.

    `rule` is ``<pack id>/<rule id>``. `lanes` names the axes the rule
    contributed to; it is empty for a conflict entry naming the rule that
    lost.
    """

    kind: str
    rule: str
    confidence: float
    lanes: tuple[str, ...]


@dataclass(frozen=True)
class Axis:
    """The published conclusion about one need axis.

    `value` is ``None`` exactly when the daemon published the ``unknown``
    sentinel. `source` is ``<pack id>/<rule id>`` or ``None``.
    """

    value: str | None
    confidence: float
    source: str | None
    stable_ms: int


@dataclass(frozen=True)
class Axes:
    """The three need axes, in the fixed order cpu, io, mem."""

    cpu: Axis
    io: Axis
    mem: Axis


@dataclass(frozen=True)
class GpuUsage:
    """Fraction of time each GPU engine class was busy, 0.0 to 1.0."""

    render: float
    decode: float
    compute: float


@dataclass(frozen=True)
class AudioUsage:
    """The audio streams of one subject."""

    playback: bool
    capturing: bool
    roles: tuple[str, ...]


@dataclass(frozen=True)
class Devices:
    """Devices a subject uses; ``None`` while no source reports on them."""

    gpu: GpuUsage | None
    audio: AudioUsage | None


@dataclass(frozen=True)
class Attention:
    """Whether the user is looking at the subject."""

    state: str
    fullscreen: bool


@dataclass(frozen=True)
class Identity:
    """What a subject is."""

    launch: str | None
    desktop_id: str | None
    desktop_categories: tuple[str, ...]
    flatpak_id: str | None
    steam_appid: str | None
    rpm: str | None
    exe: tuple[str, ...]
    exe_count: int
    names: tuple[str, ...]
    names_count: int
    agent_class: str | None


@dataclass(frozen=True)
class Profile:
    """The published conclusion about one subject."""

    schema: int
    unit: str
    identity: Identity
    attention: Attention
    axes: Axes
    devices: Devices
    scenario: str | None
    stable_ms: int
    evidence: tuple[Evidence, ...]


@dataclass(frozen=True)
class Dominant:
    """The scenario that drives system-wide policy."""

    scenario: str
    unit: str
    stable_ms: int


@dataclass(frozen=True)
class SourceStatus:
    """Reported state of one signal source."""

    health: str
    detail: str


@dataclass(frozen=True)
class RejectedPack:
    """A rule pack that was refused."""

    pack: str
    path: str
    reason: str


@dataclass(frozen=True)
class RuleStatus:
    """The rule packs in effect."""

    loaded: tuple[str, ...]
    rejected: tuple[RejectedPack, ...]
    builtin_only: bool


@dataclass(frozen=True)
class SystemState:
    """System-wide state: the dominant scenario and the health of the parts."""

    schema: int
    dominant: Dominant | None
    focus: str | None
    subjects: int
    tasks: int
    sources: Mapping[str, SourceStatus]
    rules: RuleStatus


@dataclass(frozen=True)
class HistorySegment:
    """One scenario and focus interval of a subject."""

    start_ms: int
    end_ms: int
    scenario: str | None
    focused: bool


@dataclass(frozen=True)
class HistorySubject:
    """One subject of the history, with the intervals it was seen in."""

    unit: str
    desktop_id: str | None
    exe: str | None
    live: bool
    segments: tuple[HistorySegment, ...]


@dataclass(frozen=True)
class SystemSegment:
    """One interval of the system-wide scenario track."""

    start_ms: int
    end_ms: int
    scenario: str | None
    unit: str | None


@dataclass(frozen=True)
class History:
    """The last hour of scenarios, as `GetHistory` returns it.

    `window_ms` is the requested window after the daemon clamped it to
    ``[60_000, 3_600_000]``; `now_ms` is the wall clock at which the
    snapshot was taken; `truncated` says that the daemon dropped segments
    to stay inside its count limits.
    """

    schema: int
    window_ms: int
    now_ms: int
    truncated: bool
    system: tuple[SystemSegment, ...]
    subjects: tuple[HistorySubject, ...]


# --- reading helpers -------------------------------------------------------


def _field(name: str, path: str) -> str:
    return f"{path}.{name}" if path else name


def _object(value: Any, path: str) -> dict[str, Any]:
    if not isinstance(value, dict):
        raise ModelError(f"{path} is not a JSON object")
    return value


def _array(value: Any, path: str) -> list[Any]:
    if not isinstance(value, list):
        raise ModelError(f"{path} is not a JSON array")
    return value


def _get(obj: dict[str, Any], name: str, path: str) -> Any:
    if name not in obj:
        raise ModelError(f"{_field(name, path)} is missing")
    return obj[name]


def _string(obj: dict[str, Any], name: str, path: str, optional: bool = False) -> str | None:
    value = _get(obj, name, path)
    if value is None:
        if optional:
            return None
        raise ModelError(f"{_field(name, path)} is null")
    if not isinstance(value, str):
        raise ModelError(f"{_field(name, path)} is not a string")
    return value


def _unsigned(obj: dict[str, Any], name: str, path: str) -> int:
    value = _get(obj, name, path)
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        raise ModelError(f"{_field(name, path)} is not a non-negative integer")
    return value


def _number(obj: dict[str, Any], name: str, path: str) -> float:
    value = _get(obj, name, path)
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ModelError(f"{_field(name, path)} is not a number")
    return float(value)


def _boolean(obj: dict[str, Any], name: str, path: str) -> bool:
    value = _get(obj, name, path)
    if not isinstance(value, bool):
        raise ModelError(f"{_field(name, path)} is not a boolean")
    return value


def _strings(obj: dict[str, Any], name: str, path: str) -> tuple[str, ...]:
    items = _array(_get(obj, name, path), _field(name, path))
    for index, item in enumerate(items):
        if not isinstance(item, str):
            raise ModelError(f"{_field(name, path)}[{index}] is not a string")
    return tuple(items)


def _optional_object(
    obj: dict[str, Any], name: str, path: str
) -> dict[str, Any] | None:
    value = _get(obj, name, path)
    if value is None:
        return None
    return _object(value, _field(name, path))


def _load(text: str | bytes | bytearray, what: str) -> dict[str, Any]:
    if isinstance(text, (bytes, bytearray)):
        try:
            text = bytes(text).decode("utf-8")
        except UnicodeDecodeError as error:
            raise ModelError(f"{what} is not valid UTF-8: {error}") from error
    if not isinstance(text, str):
        raise ModelError(f"{what} is not a string")
    try:
        document = json.loads(text)
    except ValueError as error:
        raise ModelError(f"{what} is not valid JSON: {error}") from error
    return _object(document, what)


def _check_schema(obj: dict[str, Any], path: str) -> int:
    schema = _unsigned(obj, "schema", path)
    if schema != SCHEMA_VERSION:
        raise ModelError(f"{path}.schema is {schema}, this build speaks {SCHEMA_VERSION}")
    return schema


# --- profile ---------------------------------------------------------------


def _axis(obj: dict[str, Any], path: str) -> Axis:
    obj = _object(obj, path)
    value = _string(obj, "value", path, optional=True)
    if value == "unknown":
        value = None
    return Axis(
        value=value,
        confidence=_number(obj, "confidence", path),
        source=_string(obj, "source", path, optional=True),
        stable_ms=_unsigned(obj, "stable_ms", path),
    )


def _attention(obj: dict[str, Any], path: str) -> Attention:
    obj = _object(obj, path)
    return Attention(
        state=_string(obj, "state", path),
        fullscreen=_boolean(obj, "fullscreen", path),
    )


def _identity(obj: dict[str, Any], path: str) -> Identity:
    obj = _object(obj, path)
    return Identity(
        launch=_string(obj, "launch", path, optional=True),
        desktop_id=_string(obj, "desktop_id", path, optional=True),
        desktop_categories=_strings(obj, "desktop_categories", path),
        flatpak_id=_string(obj, "flatpak_id", path, optional=True),
        steam_appid=_string(obj, "steam_appid", path, optional=True),
        rpm=_string(obj, "rpm", path, optional=True),
        exe=_strings(obj, "exe", path),
        exe_count=_unsigned(obj, "exe_count", path),
        names=_strings(obj, "names", path),
        names_count=_unsigned(obj, "names_count", path),
        agent_class=_string(obj, "agent_class", path, optional=True),
    )


def _gpu(obj: dict[str, Any], path: str) -> GpuUsage:
    obj = _object(obj, path)
    return GpuUsage(
        render=_number(obj, "render", path),
        decode=_number(obj, "decode", path),
        compute=_number(obj, "compute", path),
    )


def _audio(obj: dict[str, Any], path: str) -> AudioUsage:
    obj = _object(obj, path)
    return AudioUsage(
        playback=_boolean(obj, "playback", path),
        capturing=_boolean(obj, "capturing", path),
        roles=_strings(obj, "roles", path),
    )


def _devices(obj: dict[str, Any], path: str) -> Devices:
    obj = _object(obj, path)
    gpu = _optional_object(obj, "gpu", path)
    audio = _optional_object(obj, "audio", path)
    return Devices(
        gpu=_gpu(gpu, _field("gpu", path)) if gpu is not None else None,
        audio=_audio(audio, _field("audio", path)) if audio is not None else None,
    )


def _evidence(obj: Any, path: str) -> Evidence:
    obj = _object(obj, path)
    return Evidence(
        kind=_string(obj, "kind", path),
        rule=_string(obj, "rule", path),
        confidence=_number(obj, "confidence", path),
        lanes=_strings(obj, "lanes", path),
    )


def profile_from_dict(document: dict[str, Any]) -> Profile:
    """Build a `Profile` from an already decoded JSON object."""
    document = _object(document, "profile")
    schema = _check_schema(document, "profile")
    identity = _object(_get(document, "identity", "profile"), "profile.identity")
    attention = _object(_get(document, "attention", "profile"), "profile.attention")
    axes = _object(_get(document, "axes", "profile"), "profile.axes")
    devices = _object(_get(document, "devices", "profile"), "profile.devices")
    evidence = _array(_get(document, "evidence", "profile"), "profile.evidence")
    return Profile(
        schema=schema,
        unit=_string(document, "unit", "profile"),
        identity=_identity(identity, "profile.identity"),
        attention=_attention(attention, "profile.attention"),
        axes=Axes(
            cpu=_axis(_get(axes, "cpu", "profile.axes"), "profile.axes.cpu"),
            io=_axis(_get(axes, "io", "profile.axes"), "profile.axes.io"),
            mem=_axis(_get(axes, "mem", "profile.axes"), "profile.axes.mem"),
        ),
        devices=_devices(devices, "profile.devices"),
        scenario=_string(document, "scenario", "profile", optional=True),
        stable_ms=_unsigned(document, "stable_ms", "profile"),
        evidence=tuple(
            _evidence(item, f"profile.evidence[{index}]")
            for index, item in enumerate(evidence)
        ),
    )


def parse_profile(text: str | bytes | bytearray) -> Profile:
    """Parse the JSON document `GetProfile` and `Resolve` return."""
    return profile_from_dict(_load(text, "profile"))


# --- system state ----------------------------------------------------------


def _dominant(obj: dict[str, Any], path: str) -> Dominant:
    obj = _object(obj, path)
    return Dominant(
        scenario=_string(obj, "scenario", path),
        unit=_string(obj, "unit", path),
        stable_ms=_unsigned(obj, "stable_ms", path),
    )


def _source(obj: dict[str, Any], path: str) -> SourceStatus:
    obj = _object(obj, path)
    return SourceStatus(
        health=_string(obj, "health", path),
        detail=_string(obj, "detail", path),
    )


def _rejected(obj: dict[str, Any], path: str) -> RejectedPack:
    obj = _object(obj, path)
    return RejectedPack(
        pack=_string(obj, "pack", path),
        path=_string(obj, "path", path),
        reason=_string(obj, "reason", path),
    )


def _rules(obj: dict[str, Any], path: str) -> RuleStatus:
    obj = _object(obj, path)
    rejected = _array(_get(obj, "rejected", path), _field("rejected", path))
    return RuleStatus(
        loaded=_strings(obj, "loaded", path),
        rejected=tuple(
            _rejected(item, f"{_field('rejected', path)}[{index}]")
            for index, item in enumerate(rejected)
        ),
        builtin_only=_boolean(obj, "builtin_only", path),
    )


def system_state_from_dict(document: dict[str, Any]) -> SystemState:
    """Build a `SystemState` from an already decoded JSON object."""
    document = _object(document, "system state")
    schema = _check_schema(document, "system state")
    dominant = _optional_object(document, "dominant", "system state")
    sources = _object(_get(document, "sources", "system state"), "system state.sources")
    rules = _object(_get(document, "rules", "system state"), "system state.rules")
    parsed_sources: dict[str, SourceStatus] = {}
    for name, value in sources.items():
        if not isinstance(name, str):
            raise ModelError("system state.sources has a non-string key")
        parsed_sources[name] = _source(value, f"system state.sources.{name}")
    return SystemState(
        schema=schema,
        dominant=(
            _dominant(dominant, "system state.dominant") if dominant is not None else None
        ),
        focus=_string(document, "focus", "system state", optional=True),
        subjects=_unsigned(document, "subjects", "system state"),
        tasks=_unsigned(document, "tasks", "system state"),
        sources=MappingProxyType(parsed_sources),
        rules=_rules(rules, "system state.rules"),
    )


def parse_system_state(text: str | bytes | bytearray) -> SystemState:
    """Parse the JSON document `GetSystemState` returns."""
    return system_state_from_dict(_load(text, "system state"))


# --- history ---------------------------------------------------------------


def _history_segment(obj: Any, path: str) -> HistorySegment:
    obj = _object(obj, path)
    start = _unsigned(obj, "start_ms", path)
    end = _unsigned(obj, "end_ms", path)
    if end < start:
        raise ModelError(f"{path}.end_ms is before start_ms")
    return HistorySegment(
        start_ms=start,
        end_ms=end,
        scenario=_string(obj, "scenario", path, optional=True),
        focused=_boolean(obj, "focused", path),
    )


def _history_subject(obj: Any, path: str) -> HistorySubject:
    obj = _object(obj, path)
    segments = _array(_get(obj, "segments", path), _field("segments", path))
    return HistorySubject(
        unit=_string(obj, "unit", path),
        desktop_id=_string(obj, "desktop_id", path, optional=True),
        exe=_string(obj, "exe", path, optional=True),
        live=_boolean(obj, "live", path),
        segments=tuple(
            _history_segment(item, f"{_field('segments', path)}[{index}]")
            for index, item in enumerate(segments)
        ),
    )


def _system_segment(obj: Any, path: str) -> SystemSegment:
    obj = _object(obj, path)
    start = _unsigned(obj, "start_ms", path)
    end = _unsigned(obj, "end_ms", path)
    if end < start:
        raise ModelError(f"{path}.end_ms is before start_ms")
    return SystemSegment(
        start_ms=start,
        end_ms=end,
        scenario=_string(obj, "scenario", path, optional=True),
        unit=_string(obj, "unit", path, optional=True),
    )


def history_from_dict(document: dict[str, Any]) -> History:
    """Build a `History` from an already decoded JSON object."""
    document = _object(document, "history")
    schema = _check_schema(document, "history")
    system = _array(_get(document, "system", "history"), "history.system")
    subjects = _array(_get(document, "subjects", "history"), "history.subjects")
    return History(
        schema=schema,
        window_ms=_unsigned(document, "window_ms", "history"),
        now_ms=_unsigned(document, "now_ms", "history"),
        truncated=_boolean(document, "truncated", "history"),
        system=tuple(
            _system_segment(item, f"history.system[{index}]")
            for index, item in enumerate(system)
        ),
        subjects=tuple(
            _history_subject(item, f"history.subjects[{index}]")
            for index, item in enumerate(subjects)
        ),
    )


def parse_history(text: str | bytes | bytearray) -> History:
    """Parse the JSON document `GetHistory` returns."""
    return history_from_dict(_load(text, "history"))
