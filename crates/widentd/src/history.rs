// SPDX-License-Identifier: Apache-2.0
//! The history the daemon keeps of the last hour.
//!
//! A subject's published scenario and attention, and the system-wide
//! scenario, are turned into segments: one segment per stretch of time
//! during which the published values stayed the same. A segment opens when
//! a value is first published, closes when a different value is published
//! at the same moment, and the segment that is still open ends at the time
//! of the query.
//!
//! # Where the history is written
//!
//! [`crate::runtime::announce`] writes it, right where it puts the
//! `ProfileChanged`, `SubjectRemoved` and `SystemChanged` signals on the
//! bus: a value that was announced is a value that was recorded, and one
//! that was not announced is neither. A daemon that serves on no bus keeps
//! the history all the same; nothing can read it then, but the code path
//! stays one.
//!
//! # Time
//!
//! Segments carry wall-clock milliseconds (Unix epoch), not the monotonic
//! microseconds everything else in the daemon uses: the history is read by
//! a client that draws it against its own clock. The clock is behind
//! [`Wall`] so that a test can move time by hand.
//!
//! # Bounds
//!
//! What is kept is bounded: [`SEGMENTS`] segments in all, [`SUBJECTS`]
//! subjects, [`SUBJECT_SEGMENTS`] segments of one subject. A subject that
//! ended earliest is dropped whole first, then the oldest segment of the
//! longest history, so that a daemon that ran for a week costs no more than
//! one that ran for an hour. The segment that is still open is the present
//! and is never dropped; the whole history is then marked truncated.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use wident_model::{Attention, History, HistorySubject, Profile, SubjectSegment, SystemSegment, SystemState};

use crate::runtime::lock;

/// The shortest window `GetHistory` answers.
pub const MIN_WINDOW_MS: u64 = 60_000;
/// The longest window `GetHistory` answers: one hour.
pub const MAX_WINDOW_MS: u64 = 3_600_000;
/// How many segments are kept at most, system-wide track included.
pub const SEGMENTS: usize = 8192;
/// How many segments of one subject are kept at most.
pub const SUBJECT_SEGMENTS: usize = 512;
/// How many subjects are kept at most.
pub const SUBJECTS: usize = 256;

/// A wall clock: milliseconds since the Unix epoch.
pub trait Wall: Send + Sync {
    /// Milliseconds since the Unix epoch now.
    fn now_ms(&self) -> u64;
}

/// The system's wall clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct WallClock;

impl Wall for WallClock {
    fn now_ms(&self) -> u64 {
        wall_ms()
    }
}

/// Milliseconds since the Unix epoch now.
fn wall_ms() -> u64 {
    // SAFETY: `clock_gettime` only writes into the provided structure.
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_REALTIME, &mut now);
    }
    now.tv_sec as u64 * 1_000 + now.tv_nsec as u64 / 1_000_000
}

/// The value a system-wide segment was opened with.
struct SystemOpen {
    start_ms: u64,
    scenario: Option<String>,
    unit: Option<String>,
}

/// The value a subject's segment was opened with.
struct SubjectOpen {
    start_ms: u64,
    scenario: Option<String>,
    focused: bool,
}

/// What is known about one subject, live or ended.
struct SubjectRecord {
    desktop_id: Option<String>,
    exe: Option<String>,
    live: bool,
    /// Closed segments, oldest first.
    segments: Vec<SubjectSegment>,
    open: Option<SubjectOpen>,
}

impl SubjectRecord {
    /// How many segments the subject holds, the open one included.
    fn len(&self) -> usize {
        self.segments.len() + usize::from(self.open.is_some())
    }

    /// When the subject's history ends: the end of its last closed segment,
    /// or 0 for a subject that has none.
    fn ended_ms(&self) -> u64 {
        self.segments.last().map_or(0, |segment| segment.end_ms)
    }
}

/// The system-wide track.
#[derive(Default)]
struct SystemTrack {
    segments: Vec<SystemSegment>,
    open: Option<SystemOpen>,
}

/// The history of the last hour.
pub struct Log {
    wall: Arc<dyn Wall>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    system: SystemTrack,
    subjects: BTreeMap<String, SubjectRecord>,
    truncated: bool,
}

impl Log {
    /// An empty history on `wall`.
    pub fn new(wall: Arc<dyn Wall>) -> Self {
        Self {
            wall,
            state: Mutex::new(State::default()),
        }
    }

    /// Wall-clock milliseconds since the Unix epoch, as this history sees
    /// them.
    pub fn now_ms(&self) -> u64 {
        self.wall.now_ms()
    }

    /// Records a published profile. The first profile of a subject opens a
    /// segment; every later profile whose scenario or attention differs
    /// closes the open segment and opens the next one. Publishing the same
    /// values again leaves the open segment alone.
    ///
    /// The names a subject is listed under are the first ones it is known
    /// by, not necessarily those of its first profile: a subject that was
    /// already running when the daemon started is published once before its
    /// identity has been resolved, so a `desktop_id` or an `exe` that is
    /// still `None` is filled in by the first later profile that carries
    /// one. A name that is already known is never replaced: an application
    /// does not change its id, and a subject that ends keeps the name it
    /// was known by.
    pub fn profile(&self, unit: &str, profile: &Profile) {
        let now = self.wall.now_ms();
        let scenario = profile.scenario.clone();
        let focused = profile.attention.state == Attention::Focused;
        let desktop_id = profile.identity.desktop_id.clone();
        let exe = profile.identity.exe.first().map(|exe| executable_name(exe));
        let mut state = lock(&self.state);
        let record = state.subjects.entry(unit.to_owned()).or_insert_with(|| SubjectRecord {
            desktop_id: desktop_id.clone(),
            exe: exe.clone(),
            live: true,
            segments: Vec::new(),
            open: None,
        });
        record.live = true;
        if record.desktop_id.is_none() {
            record.desktop_id = desktop_id;
        }
        if record.exe.is_none() {
            record.exe = exe;
        }
        let unchanged = record
            .open
            .as_ref()
            .is_some_and(|open| open.scenario == scenario && open.focused == focused);
        if !unchanged {
            if let Some(open) = record.open.take() {
                record.segments.push(SubjectSegment {
                    start_ms: open.start_ms,
                    end_ms: now.max(open.start_ms),
                    scenario: open.scenario,
                    focused: open.focused,
                });
            }
            record.open = Some(SubjectOpen { start_ms: now, scenario, focused });
        }
        enforce(&mut state);
    }

    /// Records that a subject ended. Its open segment closes at that moment
    /// and the subject stays in the history as an ended one.
    pub fn removed(&self, unit: &str) {
        let now = self.wall.now_ms();
        let mut state = lock(&self.state);
        if let Some(record) = state.subjects.get_mut(unit) {
            record.live = false;
            if let Some(open) = record.open.take() {
                record.segments.push(SubjectSegment {
                    start_ms: open.start_ms,
                    end_ms: now.max(open.start_ms),
                    scenario: open.scenario,
                    focused: open.focused,
                });
            }
        }
        enforce(&mut state);
    }

    /// Records the system-wide state that was just published. The track
    /// follows the dominant scenario and the subject it was taken from; with
    /// no dominant scenario both are `null`.
    pub fn system(&self, state: &SystemState) {
        let now = self.wall.now_ms();
        let (scenario, unit) = match &state.dominant {
            Some(dominant) => (Some(dominant.scenario.clone()), Some(dominant.unit.clone())),
            None => (None, None),
        };
        let mut held = lock(&self.state);
        let unchanged = held
            .system
            .open
            .as_ref()
            .is_some_and(|open| open.scenario == scenario && open.unit == unit);
        if !unchanged {
            if let Some(open) = held.system.open.take() {
                SystemTrack::close(&mut held.system, open, now);
            }
            held.system.open = Some(SystemOpen { start_ms: now, scenario, unit });
        }
        enforce(&mut held);
    }

    /// The history of the last `window_ms` milliseconds, clipped to the
    /// window and ended at the moment of the query.
    pub fn history(&self, window_ms: u64) -> History {
        let now = self.wall.now_ms();
        let window_ms = window_ms.clamp(MIN_WINDOW_MS, MAX_WINDOW_MS);
        let start = now.saturating_sub(window_ms);
        let state = lock(&self.state);
        let mut system: Vec<SystemSegment> = state
            .system
            .segments
            .iter()
            .filter_map(|segment| clip_system(segment, start, now))
            .collect();
        if let Some(open) = &state.system.open {
            let segment = SystemSegment {
                start_ms: open.start_ms,
                end_ms: now,
                scenario: open.scenario.clone(),
                unit: open.unit.clone(),
            };
            system.extend(clip_system(&segment, start, now));
        }
        let mut subjects = Vec::new();
        for (unit, record) in &state.subjects {
            let mut segments: Vec<SubjectSegment> = record
                .segments
                .iter()
                .filter_map(|segment| clip_subject(segment, start, now))
                .collect();
            if let Some(open) = &record.open {
                let segment = SubjectSegment {
                    start_ms: open.start_ms,
                    end_ms: now,
                    scenario: open.scenario.clone(),
                    focused: open.focused,
                };
                segments.extend(clip_subject(&segment, start, now));
            }
            // A subject whose whole history lies before the window is not
            // listed at all.
            if segments.is_empty() {
                continue;
            }
            subjects.push(HistorySubject {
                unit: unit.clone(),
                desktop_id: record.desktop_id.clone(),
                exe: record.exe.clone(),
                live: record.live,
                segments,
            });
        }
        History {
            schema: wident_model::SCHEMA_VERSION,
            window_ms,
            now_ms: now,
            truncated: state.truncated,
            system,
            subjects,
        }
    }
}

impl SystemTrack {
    /// Closes `open` at `now` and keeps it.
    fn close(track: &mut SystemTrack, open: SystemOpen, now: u64) {
        track.segments.push(SystemSegment {
            start_ms: open.start_ms,
            end_ms: now.max(open.start_ms),
            scenario: open.scenario,
            unit: open.unit,
        });
    }
}

/// The file name of an executable path. A path without one is kept as it
/// is, since there is nothing better to show.
fn executable_name(executable: &str) -> String {
    std::path::Path::new(executable)
        .file_name()
        .map_or_else(|| executable.to_owned(), |name| name.to_string_lossy().into_owned())
}

/// One system-wide segment, clipped to `[start, now]`; `None` when it lies
/// outside.
fn clip_system(segment: &SystemSegment, start: u64, now: u64) -> Option<SystemSegment> {
    let (from, to) = clip(segment.start_ms, segment.end_ms, start, now)?;
    Some(SystemSegment {
        start_ms: from,
        end_ms: to,
        scenario: segment.scenario.clone(),
        unit: segment.unit.clone(),
    })
}

/// One subject segment, clipped to `[start, now]`; `None` when it lies
/// outside.
fn clip_subject(segment: &SubjectSegment, start: u64, now: u64) -> Option<SubjectSegment> {
    let (from, to) = clip(segment.start_ms, segment.end_ms, start, now)?;
    Some(SubjectSegment {
        start_ms: from,
        end_ms: to,
        scenario: segment.scenario.clone(),
        focused: segment.focused,
    })
}

/// The part of `[from, to]` inside `[start, now]`.
fn clip(from: u64, to: u64, start: u64, now: u64) -> Option<(u64, u64)> {
    let from = from.max(start);
    let to = to.min(now);
    (to > from).then_some((from, to))
}

/// Drops what is over the caps and marks the history truncated when it did.
///
/// Ended subjects go whole, the one that ended earliest first: their
/// history is the furthest from the window. What is still over is taken
/// from the oldest closed segment of any subject, then from the system-wide
/// track, so that every subject keeps its recent past. A segment that is
/// still open is the present and is never dropped.
fn enforce(state: &mut State) {
    let mut dropped = false;
    for record in state.subjects.values_mut() {
        // The open segment is one of the segments a subject may show, so it
        // is counted against the subject's share.
        let kept = SUBJECT_SEGMENTS.saturating_sub(usize::from(record.open.is_some()));
        if record.segments.len() > kept {
            let excess = record.segments.len() - kept;
            record.segments.drain(..excess);
            dropped = true;
        }
    }
    while state.subjects.len() > SUBJECTS || total(state) > SEGMENTS {
        let ended = state
            .subjects
            .iter()
            .filter(|(_, record)| !record.live)
            .min_by_key(|(_, record)| record.ended_ms())
            .map(|(unit, _)| unit.clone());
        match ended {
            Some(unit) => {
                state.subjects.remove(&unit);
                dropped = true;
            }
            None => break,
        }
    }
    while total(state) > SEGMENTS {
        let oldest = state
            .subjects
            .iter()
            .filter(|(_, record)| !record.segments.is_empty())
            .min_by_key(|(_, record)| record.segments[0].start_ms)
            .map(|(unit, _)| unit.clone());
        if let Some(unit) = oldest {
            if let Some(record) = state.subjects.get_mut(&unit) {
                record.segments.remove(0);
            }
            dropped = true;
        } else if state.system.segments.len() > 1 {
            state.system.segments.remove(0);
            dropped = true;
        } else {
            break;
        }
    }
    if dropped {
        state.truncated = true;
    }
}

/// How many segments `state` holds, open ones included.
fn total(state: &State) -> usize {
    let subjects: usize = state.subjects.values().map(SubjectRecord::len).sum();
    subjects + state.system.segments.len() + usize::from(state.system.open.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use wident_model::{Axes, AxisState, Devices, Dominant, Identity, RuleStatus, SCHEMA_VERSION};

    /// A wall clock that moves only when the test moves it.
    struct TestWall(AtomicU64);

    impl Wall for TestWall {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    /// An empty history on a clock the test moves, and the clock.
    fn history() -> (Arc<TestWall>, Log) {
        let wall = Arc::new(TestWall(AtomicU64::new(0)));
        (wall.clone(), Log::new(wall))
    }

    fn unknown_axis<T>() -> AxisState<T> {
        AxisState {
            value: None,
            confidence: 0.0,
            source: None,
            stable_ms: 0,
        }
    }

    /// A profile of `unit` with `scenario` and `attention`.
    fn profile(unit: &str, scenario: Option<&str>, attention: Attention) -> Profile {
        Profile {
            schema: SCHEMA_VERSION,
            unit: unit.to_owned(),
            identity: Identity {
                launch: None,
                desktop_id: None,
                desktop_categories: Vec::new(),
                flatpak_id: None,
                steam_appid: None,
                rpm: None,
                exe: Vec::new(),
                exe_count: 0,
                names: Vec::new(),
                names_count: 0,
                agent_class: None,
            },
            attention: wident_model::AttentionState {
                state: attention,
                fullscreen: false,
            },
            axes: Axes {
                cpu: unknown_axis(),
                io: unknown_axis(),
                mem: unknown_axis(),
            },
            devices: Devices {
                gpu: None,
                audio: None,
            },
            scenario: scenario.map(str::to_owned),
            stable_ms: 0,
            evidence: Vec::new(),
            revision: 1,
            cgroup: None,
        }
    }

    /// A system-wide state with `dominant` and nothing else.
    fn system_state(dominant: Option<(&str, &str)>) -> SystemState {
        SystemState {
            schema: SCHEMA_VERSION,
            dominant: dominant.map(|(scenario, unit)| Dominant {
                scenario: scenario.to_owned(),
                unit: unit.to_owned(),
                stable_ms: 0,
            }),
            focus: None,
            subjects: 0,
            tasks: 0,
            sources: BTreeMap::new(),
            rules: RuleStatus {
                loaded: Vec::new(),
                rejected: Vec::new(),
                builtin_only: true,
            },
            revision: 1,
        }
    }

    #[test]
    fn a_subject_opens_a_segment_and_a_different_value_closes_it() {
        let (wall, log) = history();
        wall.0.store(1_000_000, Ordering::Relaxed);
        log.profile("u", &profile("u", Some("build"), Attention::Focused));
        wall.0.store(1_060_000, Ordering::Relaxed);
        log.profile("u", &profile("u", Some("build"), Attention::Focused));
        wall.0.store(1_120_000, Ordering::Relaxed);
        log.profile("u", &profile("u", None, Attention::Background));
        wall.0.store(1_180_000, Ordering::Relaxed);
        let history = log.history(3_600_000);
        assert_eq!(history.window_ms, 3_600_000);
        assert_eq!(history.now_ms, 1_180_000);
        assert!(!history.truncated);
        assert_eq!(history.subjects.len(), 1);
        let subject = &history.subjects[0];
        assert_eq!(subject.unit, "u");
        assert!(subject.live);
        assert_eq!(
            subject.segments,
            [
                SubjectSegment {
                    start_ms: 1_000_000,
                    end_ms: 1_120_000,
                    scenario: Some("build".to_owned()),
                    focused: true,
                },
                SubjectSegment {
                    start_ms: 1_120_000,
                    end_ms: 1_180_000,
                    scenario: None,
                    focused: false,
                },
            ]
        );
    }

    #[test]
    fn the_same_value_published_again_stays_one_segment() {
        let (wall, log) = history();
        for step in 0..10 {
            wall.0.store(1_000_000 + step * 1_000, Ordering::Relaxed);
            log.profile("u", &profile("u", Some("build"), Attention::Focused));
        }
        wall.0.store(1_010_000, Ordering::Relaxed);
        let history = log.history(3_600_000);
        assert_eq!(
            history.subjects[0].segments,
            [SubjectSegment {
                start_ms: 1_000_000,
                end_ms: 1_010_000,
                scenario: Some("build".to_owned()),
                focused: true,
            }]
        );
    }

    #[test]
    fn unknown_attention_counts_as_not_focused() {
        let (wall, log) = history();
        wall.0.store(1_000, Ordering::Relaxed);
        log.profile("u", &profile("u", None, Attention::Unknown));
        wall.0.store(2_000, Ordering::Relaxed);
        assert!(!log.history(60_000).subjects[0].segments[0].focused);
    }

    #[test]
    fn a_removed_subject_closes_its_segment_and_stays_as_an_ended_one() {
        let (wall, log) = history();
        wall.0.store(1_000_000, Ordering::Relaxed);
        log.profile("u", &profile("u", Some("game"), Attention::Focused));
        wall.0.store(1_100_000, Ordering::Relaxed);
        log.removed("u");
        wall.0.store(1_200_000, Ordering::Relaxed);
        let history = log.history(3_600_000);
        assert_eq!(history.subjects.len(), 1, "an ended subject stays");
        let subject = &history.subjects[0];
        assert!(!subject.live);
        assert_eq!(subject.segments.len(), 1);
        assert_eq!(subject.segments[0].end_ms, 1_100_000);
    }

    #[test]
    fn removing_an_unknown_subject_changes_nothing() {
        let (wall, log) = history();
        wall.0.store(1_000, Ordering::Relaxed);
        log.removed("nobody");
        let history = log.history(60_000);
        assert!(history.subjects.is_empty());
        assert!(history.system.is_empty());
    }

    #[test]
    fn the_system_track_follows_the_dominant_scenario() {
        let (wall, log) = history();
        wall.0.store(1_000_000, Ordering::Relaxed);
        log.system(&system_state(None));
        wall.0.store(1_100_000, Ordering::Relaxed);
        log.system(&system_state(Some(("build", "a.scope"))));
        wall.0.store(1_200_000, Ordering::Relaxed);
        log.system(&system_state(Some(("build", "a.scope"))));
        wall.0.store(1_300_000, Ordering::Relaxed);
        log.system(&system_state(Some(("game", "b.scope"))));
        wall.0.store(1_400_000, Ordering::Relaxed);
        let history = log.history(3_600_000);
        assert_eq!(
            history.system,
            [
                SystemSegment {
                    start_ms: 1_000_000,
                    end_ms: 1_100_000,
                    scenario: None,
                    unit: None,
                },
                SystemSegment {
                    start_ms: 1_100_000,
                    end_ms: 1_300_000,
                    scenario: Some("build".to_owned()),
                    unit: Some("a.scope".to_owned()),
                },
                SystemSegment {
                    start_ms: 1_300_000,
                    end_ms: 1_400_000,
                    scenario: Some("game".to_owned()),
                    unit: Some("b.scope".to_owned()),
                },
            ]
        );
    }

    #[test]
    fn the_window_is_clamped_to_one_minute_and_one_hour() {
        let (wall, log) = history();
        wall.0.store(10_000_000, Ordering::Relaxed);
        assert_eq!(log.history(0).window_ms, MIN_WINDOW_MS);
        assert_eq!(log.history(1_000).window_ms, 60_000);
        assert_eq!(log.history(3_600_000).window_ms, 3_600_000);
        assert_eq!(log.history(60_000_000).window_ms, MAX_WINDOW_MS);
    }

    #[test]
    fn segments_are_clipped_to_the_window_and_what_lies_outside_is_left_out() {
        let (wall, log) = history();
        wall.0.store(1_000_000, Ordering::Relaxed);
        log.profile("long", &profile("long", Some("build"), Attention::Focused));
        log.profile("gone", &profile("gone", Some("game"), Attention::Focused));
        wall.0.store(1_050_000, Ordering::Relaxed);
        log.removed("gone");
        wall.0.store(1_200_000, Ordering::Relaxed);
        log.profile("long", &profile("long", Some("build"), Attention::Focused));
        let history = log.history(MIN_WINDOW_MS);
        assert_eq!(history.subjects.len(), 1, "a subject whose history ended before the window is not listed");
        let subject = &history.subjects[0];
        assert_eq!(subject.unit, "long");
        assert_eq!(subject.segments.len(), 1);
        assert_eq!(subject.segments[0].start_ms, 1_140_000, "clipped to the start of the window");
        assert_eq!(subject.segments[0].end_ms, 1_200_000, "the open segment ends now");
    }

    #[test]
    fn one_subject_keeps_no_more_than_its_share_of_segments() {
        let (wall, log) = history();
        for step in 0..600u64 {
            wall.0.store(1_000_000 + step * 1_000, Ordering::Relaxed);
            let scenario = if step % 2 == 0 { "build" } else { "game" };
            log.profile("u", &profile("u", Some(scenario), Attention::Focused));
        }
        wall.0.store(1_600_000, Ordering::Relaxed);
        let history = log.history(3_600_000);
        assert!(history.truncated);
        assert_eq!(history.subjects[0].segments.len(), SUBJECT_SEGMENTS);
        assert_eq!(history.subjects[0].segments.last().expect("a segment").end_ms, 1_600_000);
    }

    #[test]
    fn the_subject_that_ended_earliest_is_dropped_first() {
        let (wall, log) = history();
        for index in 0..=SUBJECTS {
            wall.0.store(1_000_000 + index as u64 * 1_000, Ordering::Relaxed);
            let unit = format!("u-{index:03}");
            log.profile(&unit, &profile(&unit, Some("build"), Attention::Focused));
            wall.0.store(1_000_500 + index as u64 * 1_000, Ordering::Relaxed);
            log.removed(&unit);
        }
        wall.0.store(2_000_000, Ordering::Relaxed);
        let history = log.history(3_600_000);
        assert!(history.truncated);
        assert_eq!(history.subjects.len(), SUBJECTS, "the subjects are bounded");
        assert!(
            !history.subjects.iter().any(|subject| subject.unit == "u-000"),
            "the subject that ended earliest is gone"
        );
    }

    #[test]
    fn the_whole_history_keeps_no_more_than_its_share_of_segments() {
        let (wall, log) = history();
        let subjects = 17u64;
        for step in 0..500u64 {
            for index in 0..subjects {
                wall.0.store(1_000_000 + step * 1_000 + index, Ordering::Relaxed);
                let unit = format!("u-{index:02}");
                let scenario = if step % 2 == 0 { "build" } else { "game" };
                log.profile(&unit, &profile(&unit, Some(scenario), Attention::Focused));
            }
        }
        wall.0.store(2_000_000, Ordering::Relaxed);
        let history = log.history(3_600_000);
        assert!(history.truncated);
        let kept: usize = history.subjects.iter().map(|subject| subject.segments.len()).sum();
        assert!(kept <= SEGMENTS, "{kept} segments are over the cap of {SEGMENTS}");
        assert_eq!(history.subjects.len(), subjects as usize, "every subject keeps its recent past");
        for subject in &history.subjects {
            assert!(!subject.segments.is_empty(), "{} lost its whole history", subject.unit);
        }
    }

    #[test]
    fn a_subject_takes_the_identity_it_learns_later() {
        let (wall, log) = history();
        wall.0.store(1_000, Ordering::Relaxed);
        log.profile("u", &profile("u", Some("build"), Attention::Focused));
        let mut known = profile("u", Some("build"), Attention::Focused);
        known.identity.desktop_id = Some("org.gnome.Console".to_owned());
        known.identity.exe = vec!["/usr/bin/cargo".to_owned()];
        wall.0.store(2_000, Ordering::Relaxed);
        log.profile("u", &known);
        let subject = &log.history(60_000).subjects[0];
        assert_eq!(subject.desktop_id.as_deref(), Some("org.gnome.Console"));
        assert_eq!(subject.exe.as_deref(), Some("cargo"), "the file name of the first executable");
    }

    #[test]
    fn a_subject_keeps_the_first_identity_it_is_known_by() {
        let (wall, log) = history();
        let mut first = profile("u", Some("build"), Attention::Focused);
        first.identity.desktop_id = Some("org.gnome.Console".to_owned());
        first.identity.exe = vec!["/usr/bin/cargo".to_owned()];
        wall.0.store(1_000, Ordering::Relaxed);
        log.profile("u", &first);
        let mut later = profile("u", Some("game"), Attention::Focused);
        later.identity.desktop_id = Some("org.example.Other".to_owned());
        later.identity.exe = vec!["/usr/bin/other".to_owned()];
        wall.0.store(2_000, Ordering::Relaxed);
        log.profile("u", &later);
        let subject = &log.history(60_000).subjects[0];
        assert_eq!(subject.desktop_id.as_deref(), Some("org.gnome.Console"));
        assert_eq!(subject.exe.as_deref(), Some("cargo"), "the file name, as first known");
    }

    #[test]
    fn an_ended_subject_keeps_the_identity_it_was_known_by() {
        let (wall, log) = history();
        let mut known = profile("u", Some("build"), Attention::Focused);
        known.identity.desktop_id = Some("org.gnome.Console".to_owned());
        known.identity.exe = vec!["/usr/bin/cargo".to_owned()];
        wall.0.store(1_000, Ordering::Relaxed);
        log.profile("u", &known);
        wall.0.store(2_000, Ordering::Relaxed);
        log.removed("u");
        let subject = &log.history(60_000).subjects[0];
        assert!(!subject.live);
        assert_eq!(subject.desktop_id.as_deref(), Some("org.gnome.Console"));
        assert_eq!(subject.exe.as_deref(), Some("cargo"));
    }

    #[test]
    fn a_subject_without_names_is_listed_without_them() {
        let (wall, log) = history();
        wall.0.store(1_000, Ordering::Relaxed);
        log.profile("u", &profile("u", None, Attention::Background));
        wall.0.store(2_000, Ordering::Relaxed);
        let subject = &log.history(60_000).subjects[0];
        assert!(subject.desktop_id.is_none());
        assert!(subject.exe.is_none());
    }

    #[test]
    fn the_history_round_trips_through_json_and_keeps_the_field_order() {
        let (wall, log) = history();
        wall.0.store(1_000_000, Ordering::Relaxed);
        log.system(&system_state(Some(("build", "a.scope"))));
        let mut profile = profile("u", Some("build"), Attention::Focused);
        profile.identity.desktop_id = Some("org.gnome.Console".to_owned());
        profile.identity.exe = vec!["/usr/bin/cargo".to_owned()];
        log.profile("u", &profile);
        wall.0.store(1_060_000, Ordering::Relaxed);
        let history = log.history(3_600_000);
        let text = serde_json::to_string(&history).expect("the history encodes");
        assert!(
            text.starts_with("{\"schema\":3,\"window_ms\":3600000,\"now_ms\":1060000,\"truncated\":false,\"system\":["),
            "{text}"
        );
        let back: History = serde_json::from_str(&text).expect("the history decodes");
        assert_eq!(back, history);
        assert_eq!(history.schema, SCHEMA_VERSION);
    }
}
