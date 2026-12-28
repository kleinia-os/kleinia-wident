# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
"""The chart of the past hour: rows, their segments and the axis ticks.

`build_timeline` turns a `History` into what the chart draws. Coordinates
are normalised to the window: every segment carries ``x`` and ``width`` in
``0.0..1.0``, so the widget multiplies by whatever width it was allocated
and needs no knowledge of the window. The window is the requested span
ending at the ``now_ms`` the caller passes.

Rows: the first is always the system-wide scenario track, the rest are
subjects. Subjects are grouped by attention (focused, visible, background,
then everything else), and inside a group by how long they had a scenario
in the window, longest first, then by name. A subject that is no longer
tracked is only shown when it had a scenario inside the window; a tracked
one is shown even when nothing was recognized. At most eight subject rows
are kept, so the chart stays readable.

Segments are merged when they touch and agree on scenario and focus, then
clipped to the window. A segment with no scenario is drawn as the "other"
series and has no label; the caller may still draw it as a gap.

The last interval of a still-tracked subject is open: the daemon closes an
interval only when what it describes changes, so the open one ends exactly
at the snapshot's ``now_ms``. Such an interval keeps running until the next
snapshot closes it, and its end therefore follows the caller's clock.

`summary` is the accessible description of the whole chart: one sentence
per scenario, by total time. The tick labels are wall clock times at the
five positions of the chart; the last one is "Now", because the right edge
of the chart is the present.
"""

from __future__ import annotations

from dataclasses import dataclass, replace
from typing import Any, Mapping

from .i18n import _
from .names import display_name
from .model import History, HistorySegment, SystemSegment

MAX_SUBJECT_ROWS = 8
_TICK_POSITIONS = (0.0, 0.25, 0.5, 0.75, 1.0)
_ATTENTION_ORDER = {"focused": 0, "visible": 1, "background": 2}
_ATTENTION_FALLBACK = 3


@dataclass(frozen=True)
class Segment:
    """One drawn interval of a row."""

    start_ms: int
    end_ms: int
    x: float
    width: float
    scenario: str | None
    series: int | None
    focused: bool
    label: str | None


@dataclass(frozen=True)
class TimelineRow:
    """One row of the chart; ``unit`` is ``None`` for the system track."""

    unit: str | None
    name: str
    live: bool
    attention: str
    segments: tuple[Segment, ...]
    total_ms: int


@dataclass(frozen=True)
class Tick:
    """One tick of the time axis."""

    x: float
    label: str
    is_now: bool


@dataclass(frozen=True)
class Timeline:
    """Everything the chart needs, independent of the widget size."""

    rows: tuple[TimelineRow, ...]
    ticks: tuple[Tick, ...]
    window_ms: int


def _merge_history_segments(segments: tuple[HistorySegment, ...]) -> list[HistorySegment]:
    merged: list[HistorySegment] = []
    for segment in segments:
        if (
            merged
            and merged[-1].scenario == segment.scenario
            and merged[-1].focused == segment.focused
            and merged[-1].end_ms >= segment.start_ms
        ):
            last = merged[-1]
            merged[-1] = replace(last, end_ms=max(last.end_ms, segment.end_ms))
        else:
            merged.append(segment)
    return merged


def _merge_system_segments(segments: tuple[SystemSegment, ...]) -> list[SystemSegment]:
    merged: list[SystemSegment] = []
    for segment in segments:
        if (
            merged
            and merged[-1].scenario == segment.scenario
            and merged[-1].unit == segment.unit
            and merged[-1].end_ms >= segment.start_ms
        ):
            last = merged[-1]
            merged[-1] = replace(last, end_ms=max(last.end_ms, segment.end_ms))
        else:
            merged.append(segment)
    return merged


def _open_interval(
    segments: tuple[Any, ...], snapshot_now_ms: int, now_ms: int
) -> tuple[Any, ...]:
    """``segments`` with the interval still open at the snapshot stretched.

    The daemon writes the open interval of a subject, and the one of the
    system track, with ``end_ms`` equal to the snapshot's ``now_ms``. That
    interval is still running, so its end becomes the caller's ``now_ms``;
    every other interval keeps the end it was recorded with. A caller that
    hands an earlier ``now_ms`` than the snapshot does not shorten it.
    """
    if not segments:
        return segments
    last = segments[-1]
    if last.end_ms != snapshot_now_ms or now_ms <= last.end_ms:
        return segments
    return segments[:-1] + (replace(last, end_ms=now_ms),)


def _clip(start_ms: int, end_ms: int, start: int, end: int) -> tuple[int, int] | None:
    clipped_start = max(start_ms, start)
    clipped_end = min(end_ms, end)
    if clipped_end <= clipped_start:
        return None
    return clipped_start, clipped_end


def _segment(
    start_ms: int,
    end_ms: int,
    start: int,
    end: int,
    window_ms: int,
    scenario: str | None,
    focused: bool,
    catalogue: Any,
) -> Segment:
    return Segment(
        start_ms=start_ms,
        end_ms=end_ms,
        x=(start_ms - start) / window_ms,
        width=(end_ms - start_ms) / window_ms,
        scenario=scenario,
        series=catalogue.series_index(scenario),
        focused=focused,
        label=catalogue.scene_name(scenario) if scenario else None,
    )


def _attention_of(
    subject_unit: str,
    segments: tuple[HistorySegment, ...],
    now_ms: int,
    attention: Mapping[str, str] | None,
) -> tuple[int, str]:
    """The sort group of a subject and the attention state to show.

    The history records the focus flag per segment, so without a mapping
    only the segments that are still open at ``now_ms`` can say anything
    about the present; an interval that ended earlier in the hour must not
    make a subject look focused now.
    """
    if attention is not None and subject_unit in attention:
        state = attention[subject_unit]
        return _ATTENTION_ORDER.get(state, _ATTENTION_FALLBACK), state
    if any(segment.focused for segment in segments if segment.end_ms >= now_ms):
        return 0, "focused"
    return _ATTENTION_FALLBACK, "unknown"


def build_timeline(
    history: History,
    now_ms: int,
    formatter: Any,
    catalogue: Any,
    lookup: Any | None = None,
    attention: Mapping[str, str] | None = None,
) -> Timeline:
    """Build the chart from ``history`` as of ``now_ms``.

    ``now_ms`` is the right edge of the window, usually the wall clock the
    caller refreshes once a second; the history snapshot itself may be a
    little older. ``attention`` optionally maps a unit to the attention
    state the profiles currently publish, which is finer than what the
    history records (it cannot say "visible"); when a unit is missing, the
    focused flags of its segments decide, and everything else falls into
    the last group. ``lookup`` is passed on to `names.display_name`.

    The interval that is running at the snapshot keeps running as ``now_ms``
    advances. The daemon publishes an interval only when it changes and ends
    the open one at the snapshot's ``now_ms``, so a live subject whose last
    segment ends exactly there is still in that segment: its end is taken to
    be ``now_ms``, and it keeps growing until the next snapshot closes it and
    opens another. The system track follows the same rule, because it carries
    the scene of the subject in front. A subject that has already ended, and
    a subject whose last segment stopped before the snapshot, are never
    stretched, however far ``now_ms`` moves past them. Segment ends stay
    clipped to the window.
    """
    window_ms = history.window_ms
    start = now_ms - window_ms
    end = now_ms

    system_segments: list[Segment] = []
    for merged in _merge_system_segments(
        _open_interval(history.system, history.now_ms, now_ms)
    ):
        interval = _clip(merged.start_ms, merged.end_ms, start, end)
        if interval is None:
            continue
        system_segments.append(
            _segment(
                interval[0],
                interval[1],
                start,
                end,
                window_ms,
                merged.scenario,
                False,
                catalogue,
            )
        )
    rows: list[TimelineRow] = [
        TimelineRow(
            unit=None,
            name=catalogue.system_track_name(),
            live=True,
            attention="focused",
            segments=tuple(system_segments),
            total_ms=sum(
                segment.end_ms - segment.start_ms
                for segment in system_segments
                if segment.scenario is not None
            ),
        )
    ]

    subject_rows: list[tuple[int, int, str, TimelineRow]] = []
    for subject in history.subjects:
        recorded = subject.segments
        if subject.live:
            recorded = _open_interval(recorded, history.now_ms, now_ms)
        clipped: list[Segment] = []
        for merged in _merge_history_segments(recorded):
            interval = _clip(merged.start_ms, merged.end_ms, start, end)
            if interval is None:
                continue
            clipped.append(
                _segment(
                    interval[0],
                    interval[1],
                    start,
                    end,
                    window_ms,
                    merged.scenario,
                    merged.focused,
                    catalogue,
                )
            )
        total_ms = sum(
            segment.end_ms - segment.start_ms
            for segment in clipped
            if segment.scenario is not None
        )
        if not subject.live and total_ms == 0:
            continue
        group, state = _attention_of(subject.unit, recorded, now_ms, attention)
        row = TimelineRow(
            unit=subject.unit,
            name=display_name(subject, lookup),
            live=subject.live,
            attention=state,
            segments=tuple(clipped),
            total_ms=total_ms,
        )
        subject_rows.append((group, -total_ms, row.name.casefold(), row))

    subject_rows.sort(key=lambda item: (item[0], item[1], item[2]))
    rows.extend(item[3] for item in subject_rows[:MAX_SUBJECT_ROWS])

    ticks = tuple(
        Tick(
            x=position,
            label=(
                formatter.now_word()
                if index == len(_TICK_POSITIONS) - 1
                else formatter.clock(int(start + position * window_ms))
            ),
            is_now=index == len(_TICK_POSITIONS) - 1,
        )
        for index, position in enumerate(_TICK_POSITIONS)
    )
    return Timeline(rows=tuple(rows), ticks=ticks, window_ms=window_ms)


def summary(timeline: Timeline, formatter: Any, catalogue: Any) -> str:
    """The one-sentence description of the chart, for screen readers."""
    intervals: dict[str, list[tuple[int, int]]] = {}
    for row in timeline.rows:
        if row.unit is None:
            continue
        for segment in row.segments:
            if segment.scenario is None:
                continue
            intervals.setdefault(segment.scenario, []).append(
                (segment.start_ms, segment.end_ms)
            )
    totals: dict[str, int] = {}
    for scenario, spans in intervals.items():
        spans.sort()
        total = 0
        current_start, current_end = spans[0]
        for start_ms, end_ms in spans[1:]:
            if start_ms <= current_end:
                current_end = max(current_end, end_ms)
            else:
                total += current_end - current_start
                current_start, current_end = start_ms, end_ms
        total += current_end - current_start
        totals[scenario] = total
    if not totals:
        return _("Past hour: nothing was recognized")
    separator = formatter.list_separator()
    parts = [
        f"{catalogue.scene_name(scenario)} {formatter.minutes(round(ms / 60_000))}"
        for scenario, ms in sorted(
            totals.items(),
            key=lambda item: (-item[1], catalogue.scene_name(item[0]).casefold()),
        )
    ]
    return _("Past hour: {items}").format(items=separator.join(parts))
