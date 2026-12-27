// SPDX-License-Identifier: Apache-2.0
//! What a replay got right, how fast, and how steadily.
//!
//! Everything is measured on labelled time only. For every labelled interval
//! and every labelled lane, the time is cut at each moment the subject's
//! published state changed, and three figures are read from the pieces:
//!
//! * accuracy: the share of the interval during which the published value is
//!   the truth;
//! * settled: the same over the part of the interval that follows the first
//!   moment the truth was published. Recognition takes a moment, and what
//!   a rule is answerable for is that it is right from then on, not that it
//!   was right before it could be;
//! * latency: from the start of the interval to the first moment the truth
//!   is published. An interval in which it already was published at the
//!   start is counted as immediate and has no latency to measure, so that
//!   the percentiles say how fast a change is recognised; an interval in
//!   which it never is is a miss;
//! * flips: how often the lane's published value changed after it first
//!   became the truth. A change of another lane is not a flip.
//!
//! A lane that asserts `unknown` is right exactly while nothing is published
//! for it, and a subject nothing was published for yet counts as `unknown`.

use std::collections::BTreeMap;
use std::fmt;

use serde::Serialize;
use wident_model::{Attention, CpuNeed, IoNeed, MemNeed, Profile};

use crate::labels::{IdentityTruth, Interval, Labels, Origin, Truth};

/// The part of a profile the figures are computed from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    /// Launch class as published; `None` when not known.
    pub launch: Option<wident_model::Launch>,
    /// Desktop-entry id as published; `None` when there is none.
    pub desktop_id: Option<String>,
    /// Flatpak application id as published; `None` when there is none.
    pub flatpak_id: Option<String>,
    /// Attention as published; `Unknown` means nothing is known.
    pub attention: Attention,
    /// CPU need as published; `None` is `unknown`.
    pub cpu: Option<CpuNeed>,
    /// IO need as published; `None` is `unknown`.
    pub io: Option<IoNeed>,
    /// Page-cache need as published; `None` is `unknown`.
    pub mem: Option<MemNeed>,
    /// Scenario as published; `None` is none.
    pub scenario: Option<String>,
}

impl Published {
    /// Takes the part of a profile the figures are computed from.
    pub fn of(profile: &Profile) -> Self {
        Self {
            launch: profile.identity.launch,
            desktop_id: profile.identity.desktop_id.clone(),
            flatpak_id: profile.identity.flatpak_id.clone(),
            attention: profile.attention.state,
            cpu: profile.axes.cpu.value,
            io: profile.axes.io.value,
            mem: profile.axes.mem.value,
            scenario: profile.scenario.clone(),
        }
    }

    /// What a subject nothing was published for publishes: every lane
    /// unknown. The daemon answers for a subject it has no profile of
    /// exactly this way, so an interval that asserts abstention meets it.
    pub fn nothing() -> Self {
        Self {
            launch: None,
            desktop_id: None,
            flatpak_id: None,
            attention: Attention::Unknown,
            cpu: None,
            io: None,
            mem: None,
            scenario: None,
        }
    }

    /// Whether this is what every lane `interval` labels says: the launch
    /// class, the desktop-entry id and the flatpak id of the identity, the
    /// attention, the three axes and the scenario. Lanes the interval does
    /// not label never speak against it.
    pub fn meets(&self, interval: &Interval) -> bool {
        interval.identity.launch.accepts(self.launch.as_ref())
            && interval.identity.desktop_id.accepts(self.desktop_id.as_ref())
            && interval.identity.flatpak_id.accepts(self.flatpak_id.as_ref())
            && interval.attention.accepts(self.attention().as_ref())
            && interval.cpu.accepts(self.cpu.as_ref())
            && interval.io.accepts(self.io.as_ref())
            && interval.mem.accepts(self.mem.as_ref())
            && interval.scenario.accepts(self.scenario.as_ref())
    }

    fn attention(&self) -> Option<Attention> {
        (self.attention != Attention::Unknown).then_some(self.attention)
    }
}

/// What was published for one subject, with the time each state started.
/// Before the first state nothing was published for the subject, and a
/// state of `None` marks the subject's end: from there nothing is
/// published for it either, until a coming-back begins a new state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubjectTimeline {
    /// States in time order, each with the monotonic microsecond it
    /// started; `None` is the moment the subject was taken away.
    pub states: Vec<(u64, Option<Published>)>,
}

impl SubjectTimeline {
    /// The state in force at `at_us`; `None` before the first one, after
    /// the subject was taken away, and in the gap of a subject that came
    /// back under the same name.
    pub fn at(&self, at_us: u64) -> Option<&Published> {
        let index = self.states.partition_point(|(since, _)| *since <= at_us);
        index.checked_sub(1).and_then(|index| self.states[index].1.as_ref())
    }

    /// The moments inside `(from, to)` at which what was published
    /// changed: a state began, or the subject was taken away.
    pub fn changes(&self, from: u64, to: u64) -> impl Iterator<Item = u64> + '_ {
        self.states.iter().map(|(since, _)| *since).filter(move |since| *since > from && *since < to)
    }
}

/// What a replay published, for every subject.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Timeline {
    /// Time of the first record of the trace; labels count from here.
    pub base_us: u64,
    /// Time of the last record of the trace.
    pub end_us: u64,
    /// Per subject.
    pub subjects: BTreeMap<String, SubjectTimeline>,
}

/// A share of time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Ratio {
    /// Time that counts as correct.
    pub correct_us: u64,
    /// Time that counts at all.
    pub total_us: u64,
}

impl Ratio {
    /// The share as a number from 0 to 1; `None` when nothing counts.
    pub fn fraction(&self) -> Option<f64> {
        (self.total_us > 0).then(|| self.correct_us as f64 / self.total_us as f64)
    }

    fn add(&mut self, correct_us: u64, total_us: u64) {
        self.correct_us += correct_us;
        self.total_us += total_us;
    }
}

impl fmt::Display for Ratio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.fraction() {
            Some(share) => write!(f, "{:.2}% of {} ms", share * 100.0, self.total_us / 1_000),
            None => write!(f, "no labelled time"),
        }
    }
}

/// How fast the truth was published.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Latency {
    /// Intervals in which the truth was published at the start already;
    /// they have no latency.
    pub immediate: usize,
    /// Intervals in which the truth was published after the start.
    pub transitions: usize,
    /// Intervals in which it never was.
    pub misses: usize,
    /// The latency of every transition, in microseconds, sorted.
    pub measured_us: Vec<u64>,
}

impl Latency {
    /// The median latency in milliseconds; `None` when nothing was measured.
    pub fn p50_ms(&self) -> Option<f64> {
        self.percentile_ms(0.50)
    }

    /// The 95th percentile latency in milliseconds; `None` when nothing was
    /// measured.
    pub fn p95_ms(&self) -> Option<f64> {
        self.percentile_ms(0.95)
    }

    /// The largest latency in milliseconds; `None` when nothing was measured.
    pub fn max_ms(&self) -> Option<f64> {
        self.measured_us.last().map(|us| *us as f64 / 1_000.0)
    }

    /// A nearest-rank percentile of the measured latencies, in milliseconds;
    /// `None` when nothing was measured.
    pub fn percentile_ms(&self, share: f64) -> Option<f64> {
        let count = self.measured_us.len();
        if count == 0 {
            return None;
        }
        let rank = ((share * count as f64).ceil() as usize).clamp(1, count);
        Some(self.measured_us[rank - 1] as f64 / 1_000.0)
    }

    fn absorb(&mut self, other: &Latency) {
        self.immediate += other.immediate;
        self.transitions += other.transitions;
        self.misses += other.misses;
        self.measured_us.extend_from_slice(&other.measured_us);
    }
}

/// How steadily the truth stayed published.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Flips {
    /// Labelled intervals of the lane.
    pub intervals: usize,
    /// The largest number of flips in one interval.
    pub max: u32,
    /// Intervals with more than one flip.
    pub over_one: usize,
}

impl Flips {
    fn absorb(&mut self, other: &Flips) {
        self.intervals += other.intervals;
        self.max = self.max.max(other.max);
        self.over_one += other.over_one;
    }
}

/// The figures of one lane.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LaneFigures {
    /// Share of labelled time that was correct.
    pub accuracy: Ratio,
    /// Share of the labelled time after the first correct publication that
    /// was correct.
    pub settled: Ratio,
    /// Share of labelled time during which the lane was right and nothing
    /// was published for it, i.e. a correct abstention.
    pub abstain: Ratio,
    /// How fast the truth was published.
    pub latency: Latency,
    /// How steadily it stayed published.
    pub flips: Flips,
}

/// One pass line and whether it held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Verdict {
    /// Name of the pass line.
    pub name: String,
    /// Whether it held.
    pub passed: bool,
    /// The figure and the line it is held against.
    pub detail: String,
}

/// All figures of one replay against one set of labels.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Metrics {
    /// Figures per lane, by lane name.
    pub lanes: BTreeMap<String, LaneFigures>,
    /// Identity as a whole: the time in which every labelled identity lane
    /// was right at once, over the time any of them was labelled.
    pub identity: Ratio,
    /// Latency over every identity and attention lane that asserts a value.
    pub identity_latency: Latency,
    /// Latency over every behaviour lane that asserts a value.
    pub behaviour_latency: Latency,
    /// Flips over every lane.
    pub flips: Flips,
    /// How many profiles were published over all subjects: one when a
    /// subject appears, and one for every published value that changed.
    pub publications: usize,
    /// The pass lines.
    pub verdicts: Vec<Verdict>,
}

/// The pass lines.
pub mod line {
    /// Identity must be at least this correct.
    pub const IDENTITY: f64 = 0.99;
    /// A lane read from behaviour must be at least this correct.
    pub const BEHAVIOR: f64 = 0.90;
    /// Once a scenario a name rule covers was recognised it has to stay
    /// this correct.
    pub const NAME_SCENARIO: f64 = 1.0;
    /// The 95th percentile of the latency of the identity and attention
    /// lanes must not exceed this, in milliseconds. What a subject is is
    /// seen from what the machine already knows about it, so a slow answer
    /// here is never justified.
    pub const LATENCY_IDENTITY_P95_MS: f64 = 500.0;
    /// The 95th percentile of the latency of the behaviour lanes must not
    /// exceed this, in milliseconds. An answer read from behaviour follows
    /// from what the subject has been doing: a scenario concludes after a
    /// dwell of its own (1000 ms), and a rate needs a history to establish
    /// itself (400 ms at the longest sampling interval), with room to
    /// spare on top of both.
    pub const LATENCY_BEHAVIOUR_P95_MS: f64 = 1500.0;
    /// At most this many flips per labelled interval.
    pub const FLIPS: u32 = 1;
}

/// The lane names used in the report.
pub mod lane {
    /// Launch class.
    pub const LAUNCH: &str = "identity.launch";
    /// Desktop-entry id.
    pub const DESKTOP_ID: &str = "identity.desktop_id";
    /// Flatpak application id.
    pub const FLATPAK_ID: &str = "identity.flatpak_id";
    /// Attention.
    pub const ATTENTION: &str = "attention";
    /// CPU need.
    pub const CPU: &str = "cpu";
    /// IO need.
    pub const IO: &str = "io";
    /// Page-cache need.
    pub const MEM: &str = "mem";
    /// A scenario a name rule covers.
    pub const SCENARIO_NAME: &str = "scenario.name";
    /// A scenario only behaviour reveals.
    pub const SCENARIO_BEHAVIOR: &str = "scenario.behavior";
}

/// What one labelled interval of one lane amounted to.
struct LaneSample {
    correct_us: u64,
    settled_correct_us: u64,
    settled_us: u64,
    abstained_us: u64,
    first_correct_us: Option<u64>,
    flips: u32,
}

impl LaneSample {
    /// Records the sample under `figures`.
    ///
    /// Only a lane that asserts a value has a latency: abstaining correctly
    /// is not a transition to measure, and neither is a truth that was
    /// published before the interval began.
    fn record(self, from_us: u64, total_us: u64, asserts_value: bool, figures: &mut LaneFigures) {
        figures.accuracy.add(self.correct_us, total_us);
        figures.settled.add(self.settled_correct_us, self.settled_us);
        figures.abstain.add(self.abstained_us, total_us);
        figures.flips.intervals += 1;
        figures.flips.max = figures.flips.max.max(self.flips);
        figures.flips.over_one += usize::from(self.flips > 1);
        if !asserts_value {
            return;
        }
        match self.first_correct_us {
            Some(at) => {
                let latency = at.saturating_sub(from_us);
                if latency == 0 {
                    figures.latency.immediate += 1;
                } else {
                    figures.latency.transitions += 1;
                    figures.latency.measured_us.push(latency);
                }
            }
            None => figures.latency.misses += 1,
        }
    }
}

/// Measures one lane over one interval.
///
/// `truth` must not be unlabelled. `get` reads the lane; `None` inside the
/// result is `unknown`, and no published state at all also counts as
/// `unknown`.
fn measure<T: Clone + PartialEq>(
    subject: &SubjectTimeline,
    from: u64,
    to: u64,
    truth: &Truth<T>,
    get: impl Fn(&Published) -> Option<T>,
) -> LaneSample {
    let mut sample = LaneSample {
        correct_us: 0,
        settled_correct_us: 0,
        settled_us: 0,
        abstained_us: 0,
        first_correct_us: None,
        flips: 0,
    };
    let mut edges: Vec<u64> = Vec::with_capacity(subject.states.len() + 2);
    edges.push(from);
    edges.extend(subject.changes(from, to));
    edges.push(to);
    let mut previous: Option<Option<T>> = None;
    for pair in edges.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        let value: Option<T> = subject.at(start).and_then(&get);
        if sample.first_correct_us.is_some() && previous.as_ref().is_some_and(|last| *last != value) {
            sample.flips += 1;
        }
        previous = Some(value.clone());
        let accepted = truth.accepts(value.as_ref());
        if accepted {
            sample.correct_us += end - start;
            sample.first_correct_us.get_or_insert(start);
            if value.is_none() {
                sample.abstained_us += end - start;
            }
        }
        // From the moment the truth is first published, the lane is answerable for staying right: the piece it was first right in counts from its start.
        if sample.first_correct_us.is_some() {
            sample.settled_us += end - start;
            if accepted {
                sample.settled_correct_us += end - start;
            }
        }
    }
    sample
}

/// Measures the identity as a whole over one interval: correct only while
/// every labelled identity lane is right at once.
fn measure_identity(subject: &SubjectTimeline, from: u64, to: u64, truth: &IdentityTruth) -> (u64, u64) {
    let right = |state: Option<&Published>| {
        let launch = state.and_then(|state| state.launch);
        let desktop = state.and_then(|state| state.desktop_id.clone());
        let flatpak = state.and_then(|state| state.flatpak_id.clone());
        truth.launch.accepts(launch.as_ref())
            && truth.desktop_id.accepts(desktop.as_ref())
            && truth.flatpak_id.accepts(flatpak.as_ref())
    };
    let mut edges: Vec<u64> = Vec::with_capacity(subject.states.len() + 2);
    edges.push(from);
    edges.extend(subject.changes(from, to));
    edges.push(to);
    let mut correct_us = 0;
    for pair in edges.windows(2) {
        if right(subject.at(pair[0])) {
            correct_us += pair[1] - pair[0];
        }
    }
    (correct_us, to - from)
}

fn figures<'a>(lanes: &'a mut BTreeMap<String, LaneFigures>, name: &str) -> &'a mut LaneFigures {
    lanes.entry(name.to_owned()).or_default()
}

/// Computes every figure of a replay against its labels.
pub fn evaluate(timeline: &Timeline, labels: &Labels) -> Metrics {
    let mut metrics = Metrics::default();
    let unpublished = SubjectTimeline::default();
    for interval in &labels.labels {
        let subject = timeline.subjects.get(&interval.unit).unwrap_or(&unpublished);
        let from = timeline.base_us + interval.from_us();
        let to = timeline.base_us + interval.to_us();
        let total = to - from;

        let identity = &interval.identity;
        if identity.launch != Truth::Unlabeled {
            let sample = measure(subject, from, to, &identity.launch, |state| state.launch);
            sample.record(from, total, identity.launch.value().is_some(), figures(&mut metrics.lanes, lane::LAUNCH));
        }
        if identity.desktop_id != Truth::Unlabeled {
            let sample = measure(subject, from, to, &identity.desktop_id, |state| state.desktop_id.clone());
            sample.record(from, total, identity.desktop_id.value().is_some(), figures(&mut metrics.lanes, lane::DESKTOP_ID));
        }
        if identity.flatpak_id != Truth::Unlabeled {
            let sample = measure(subject, from, to, &identity.flatpak_id, |state| state.flatpak_id.clone());
            sample.record(from, total, identity.flatpak_id.value().is_some(), figures(&mut metrics.lanes, lane::FLATPAK_ID));
        }
        let labelled_identity = [
            identity.launch != Truth::Unlabeled,
            identity.desktop_id != Truth::Unlabeled,
            identity.flatpak_id != Truth::Unlabeled,
        ]
        .into_iter()
        .any(|labelled| labelled);
        if labelled_identity {
            let (correct_us, total_us) = measure_identity(subject, from, to, identity);
            metrics.identity.add(correct_us, total_us);
        }

        if interval.attention != Truth::Unlabeled {
            let sample = measure(subject, from, to, &interval.attention, |state| state.attention());
            sample.record(from, total, interval.attention.value().is_some(), figures(&mut metrics.lanes, lane::ATTENTION));
        }
        if interval.cpu != Truth::Unlabeled {
            let sample = measure(subject, from, to, &interval.cpu, |state| state.cpu);
            sample.record(from, total, interval.cpu.value().is_some(), figures(&mut metrics.lanes, lane::CPU));
        }
        if interval.io != Truth::Unlabeled {
            let sample = measure(subject, from, to, &interval.io, |state| state.io);
            sample.record(from, total, interval.io.value().is_some(), figures(&mut metrics.lanes, lane::IO));
        }
        if interval.mem != Truth::Unlabeled {
            let sample = measure(subject, from, to, &interval.mem, |state| state.mem);
            sample.record(from, total, interval.mem.value().is_some(), figures(&mut metrics.lanes, lane::MEM));
        }
        if interval.scenario != Truth::Unlabeled {
            let name = match interval.scenario_origin() {
                Origin::Name => lane::SCENARIO_NAME,
                Origin::Behavior => lane::SCENARIO_BEHAVIOR,
            };
            let sample = measure(subject, from, to, &interval.scenario, |state| state.scenario.clone());
            sample.record(from, total, interval.scenario.value().is_some(), figures(&mut metrics.lanes, name));
        }
    }

    for (name, figures) in metrics.lanes.iter_mut() {
        figures.latency.measured_us.sort_unstable();
        // The identity and attention lanes answer from what the machine
        // knows already; the behaviour lanes answer from what the subject
        // has been doing. The two are held to different latencies, so
        // their measurements are kept apart.
        let latency = match name.as_str() {
            lane::LAUNCH | lane::DESKTOP_ID | lane::FLATPAK_ID | lane::ATTENTION => &mut metrics.identity_latency,
            _ => &mut metrics.behaviour_latency,
        };
        latency.absorb(&figures.latency);
        metrics.flips.absorb(&figures.flips);
    }
    metrics.publications = timeline.subjects.values().map(|subject| subject.states.len()).sum();
    metrics.identity_latency.measured_us.sort_unstable();
    metrics.behaviour_latency.measured_us.sort_unstable();
    metrics.verdicts = verdicts(&metrics);
    metrics
}

impl Metrics {
    /// Whether every pass line held.
    pub fn passed(&self) -> bool {
        self.verdicts.iter().all(|verdict| verdict.passed)
    }

    /// The whole report as JSON.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self)
            .unwrap_or_else(|error| serde_json::Value::String(format!("cannot be serialised: {error}")))
    }
}

impl fmt::Display for Metrics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let millis = |ms: Option<f64>| ms.map_or("-".to_owned(), |ms| format!("{ms:.0}"));
        let share = |ratio: &Ratio| match ratio.fraction() {
            Some(share) => format!("{:.1}%", share * 100.0),
            None => "-".to_owned(),
        };
        writeln!(f, "lane                 accuracy  settled  abstain  p50 ms  p95 ms  flips  >1")?;
        for (name, lane) in &self.lanes {
            writeln!(
                f,
                "{:<20} {:>8}  {:>7}  {:>7}  {:>6}  {:>6}  {:>5}  {}",
                name,
                share(&lane.accuracy),
                share(&lane.settled),
                share(&lane.abstain),
                millis(lane.latency.p50_ms()),
                millis(lane.latency.p95_ms()),
                lane.flips.max,
                lane.flips.over_one
            )?;
        }
        writeln!(f, "identity overall      {:>8}  ({} ms labelled)", share(&self.identity), self.identity.total_us / 1_000)?;
        for (group, latency) in [("identity", &self.identity_latency), ("behaviour", &self.behaviour_latency)] {
            writeln!(
                f,
                "latency {group}: {} immediate, {} transitions, {} misses; p95 {} ms",
                latency.immediate,
                latency.transitions,
                latency.misses,
                millis(latency.p95_ms())
            )?;
        }
        for verdict in &self.verdicts {
            writeln!(f, "[{}] {}: {}", if verdict.passed { "PASS" } else { "FAIL" }, verdict.name, verdict.detail)?;
        }
        Ok(())
    }
}

/// The pass lines applied to the figures.
fn verdicts(metrics: &Metrics) -> Vec<Verdict> {
    let accuracy = |name: &str, ratio: &Ratio, minimum: f64| Verdict {
        name: name.to_owned(),
        passed: ratio.fraction().is_none_or(|share| share >= minimum),
        detail: format!("{ratio} against at least {minimum:.2}"),
    };
    let mut verdicts = vec![accuracy("identity", &metrics.identity, line::IDENTITY)];
    // A scenario a name rule covers has to be right always once it was
    // recognised, and it has to be recognised in every interval.
    if let Some(lane) = metrics.lanes.get(lane::SCENARIO_NAME) {
        verdicts.push(Verdict {
            name: "scenario from a name rule".to_owned(),
            passed: lane.latency.misses == 0 && lane.settled.fraction().is_none_or(|share| share == line::NAME_SCENARIO),
            detail: format!(
                "{} correct once first published, against {}; {} misses",
                lane.settled,
                line::NAME_SCENARIO,
                lane.latency.misses
            ),
        });
    }
    for (name, lane_name, minimum) in [
        ("scenario from behaviour", lane::SCENARIO_BEHAVIOR, line::BEHAVIOR),
        ("attention", lane::ATTENTION, line::BEHAVIOR),
        ("cpu", lane::CPU, line::BEHAVIOR),
        ("io", lane::IO, line::BEHAVIOR),
        ("mem", lane::MEM, line::BEHAVIOR),
    ] {
        if let Some(lane) = metrics.lanes.get(lane_name) {
            verdicts.push(accuracy(name, &lane.accuracy, minimum));
        }
    }
    verdicts.push(Verdict {
        name: "identity latency".to_owned(),
        passed: metrics.identity_latency.misses == 0
            && metrics.identity_latency.p95_ms().is_none_or(|ms| ms <= line::LATENCY_IDENTITY_P95_MS),
        detail: format!(
            "p95 {} ms against at most {} ms, {} misses",
            metrics.identity_latency.p95_ms().map_or("-".to_owned(), |ms| format!("{ms:.0}")),
            line::LATENCY_IDENTITY_P95_MS as u64,
            metrics.identity_latency.misses
        ),
    });
    verdicts.push(Verdict {
        name: "behaviour latency".to_owned(),
        passed: metrics.behaviour_latency.misses == 0
            && metrics.behaviour_latency.p95_ms().is_none_or(|ms| ms <= line::LATENCY_BEHAVIOUR_P95_MS),
        detail: format!(
            "p95 {} ms against at most {} ms, {} misses",
            metrics.behaviour_latency.p95_ms().map_or("-".to_owned(), |ms| format!("{ms:.0}")),
            line::LATENCY_BEHAVIOUR_P95_MS as u64,
            metrics.behaviour_latency.misses
        ),
    });
    verdicts.push(Verdict {
        name: "flips".to_owned(),
        passed: metrics.flips.max <= line::FLIPS,
        detail: format!("largest {} against at most {} per interval", metrics.flips.max, line::FLIPS),
    });
    verdicts
}

#[cfg(test)]
mod tests {
    use super::*;
    use wident_model::Launch;

    fn state(launch: Launch, cpu: CpuNeed, scenario: Option<&str>) -> Published {
        Published {
            launch: Some(launch),
            desktop_id: None,
            flatpak_id: None,
            attention: Attention::Unknown,
            cpu: Some(cpu),
            io: None,
            mem: None,
            scenario: scenario.map(str::to_owned),
        }
    }

    fn labels(text: &str) -> Labels {
        let path = crate::scratch::path("labels.json");
        std::fs::write(&path, text).expect("written");
        let labels = Labels::load(&path).expect("valid labels");
        let _ = std::fs::remove_file(&path);
        labels
    }

    #[test]
    fn a_lane_that_is_right_from_the_start_is_immediate_and_exact() {
        let timeline = Timeline {
            base_us: 1_000_000,
            end_us: 2_000_000,
            subjects: [(
                "a".to_owned(),
                SubjectTimeline { states: vec![(1_000_000, Some(state(Launch::UserApp, CpuNeed::Interactive, Some("game"))))] },
            )]
            .into_iter()
            .collect(),
        };
        let labels = labels(
            r#"{"schema":1,"trace":"t","labels":[{"unit":"a","from_ms":0,"to_ms":1000,
                "identity":{"launch":"user-app"},"cpu":"interactive","scenario":"game","origin":"name"}]}"#,
        );
        let metrics = evaluate(&timeline, &labels);
        assert_eq!(metrics.lanes[lane::CPU].accuracy.fraction(), Some(1.0));
        assert_eq!(metrics.lanes[lane::CPU].latency.immediate, 1);
        assert!(metrics.lanes[lane::CPU].latency.measured_us.is_empty());
        assert_eq!(metrics.lanes[lane::CPU].flips, Flips { intervals: 1, max: 0, over_one: 0 });
        assert_eq!(metrics.identity.fraction(), Some(1.0));
        assert!(metrics.passed(), "{metrics}");
    }

    #[test]
    fn a_late_answer_costs_accuracy_and_counts_as_latency() {
        // Until 1000 ms nothing is known and nothing is published. The truth
        // changes at 1000 ms; it is published at 1450 ms.
        let mut nothing = state(Launch::UserApp, CpuNeed::Idle, None);
        nothing.cpu = None;
        let timeline = Timeline {
            base_us: 0,
            end_us: 3_000_000,
            subjects: [(
                "a".to_owned(),
                SubjectTimeline {
                    states: vec![
                        (0, Some(nothing)),
                        (1_450_000, Some(state(Launch::UserApp, CpuNeed::Interactive, Some("game")))),
                    ],
                },
            )]
            .into_iter()
            .collect(),
        };
        let labels = labels(
            r#"{"schema":1,"trace":"t","labels":[
                {"unit":"a","from_ms":0,"to_ms":1000,"cpu":"unknown"},
                {"unit":"a","from_ms":1000,"to_ms":2000,"cpu":"interactive","scenario":"game","origin":"name"}]}"#,
        );
        let metrics = evaluate(&timeline, &labels);
        let cpu = &metrics.lanes[lane::CPU];
        assert_eq!(cpu.accuracy.fraction(), Some(0.775));
        assert_eq!(cpu.abstain.fraction(), Some(0.5), "the first interval abstained, which was right");
        assert_eq!(cpu.settled.fraction(), Some(1.0), "right from the moment it was recognised");
        assert_eq!(metrics.lanes[lane::SCENARIO_NAME].settled.fraction(), Some(1.0));
        assert_eq!((cpu.latency.immediate, cpu.latency.transitions, cpu.latency.misses), (0, 1, 0), "an abstention has no latency");
        assert_eq!(cpu.latency.measured_us, [450_000]);
        assert_eq!(cpu.latency.p95_ms(), Some(450.0));
        let game = &metrics.lanes[lane::SCENARIO_NAME];
        assert_eq!(game.accuracy.fraction(), Some(0.55));
        assert_eq!(game.abstain.fraction(), Some(0.0), "no scenario was published, but the truth was one");
        let verdict = |name: &str| metrics.verdicts.iter().find(|verdict| verdict.name == name).expect(name);
        assert!(verdict("behaviour latency").passed, "{}", verdict("behaviour latency").detail);
        assert!(verdict("identity latency").passed, "no identity lane is labelled, so there is nothing to judge");
        assert!(!verdict("cpu").passed, "{}", verdict("cpu").detail);
    }

    #[test]
    fn flips_count_only_the_lane_itself_and_only_after_settling() {
        // Scenario settles at 300 ms, flips away at 600 ms and back at 700 ms.
        let timeline = Timeline {
            base_us: 0,
            end_us: 1_000_000,
            subjects: [(
                "a".to_owned(),
                SubjectTimeline {
                    states: vec![
                        (0, Some(state(Launch::UserApp, CpuNeed::Interactive, None))),
                        (200_000, Some(state(Launch::SystemService, CpuNeed::Interactive, None))),
                        (300_000, Some(state(Launch::SystemService, CpuNeed::Interactive, Some("build")))),
                        (600_000, Some(state(Launch::SystemService, CpuNeed::Throughput, Some("batch-compute")))),
                        (700_000, Some(state(Launch::SystemService, CpuNeed::Interactive, Some("build")))),
                    ],
                },
            )]
            .into_iter()
            .collect(),
        };
        let labels = labels(
            r#"{"schema":1,"trace":"t","labels":[{"unit":"a","from_ms":0,"to_ms":1000,
                "identity":{"launch":"system-service"},"cpu":"interactive","scenario":"build","origin":"name"}]}"#,
        );
        let metrics = evaluate(&timeline, &labels);
        assert_eq!(metrics.lanes[lane::SCENARIO_NAME].flips, Flips { intervals: 1, max: 2, over_one: 1 });
        // Of the 700 ms after it was first recognised it was right for
        // 600: it was away from 600 to 700.
        assert_eq!(metrics.lanes[lane::SCENARIO_NAME].settled.fraction(), Some(600.0 / 700.0));
        assert!(
            !metrics.verdicts.iter().find(|verdict| verdict.name == "scenario from a name rule").expect("the line").passed,
            "a scenario a name rule covers may not be wrong once it was recognised"
        );
        assert_eq!(metrics.lanes[lane::LAUNCH].settled.fraction(), Some(1.0));
        // cpu left at 600 ms and came back at 700 ms: two changes.
        assert_eq!(metrics.lanes[lane::CPU].flips.max, 2);
        // The launch changed before the interval's truth could settle? No:
        // it was wrong only until 200 ms, which is the latency, not a flip.
        assert_eq!(metrics.lanes[lane::LAUNCH].flips.max, 0);
        assert_eq!(metrics.lanes[lane::LAUNCH].latency.measured_us, [200_000]);
        assert!(!metrics.passed(), "two flips in one interval break the pass line");
    }

    #[test]
    fn an_answer_that_never_comes_is_a_miss() {
        let timeline = Timeline {
            base_us: 0,
            end_us: 1_000_000,
            subjects: [(
                "a".to_owned(),
                SubjectTimeline { states: vec![(0, Some(state(Launch::UserApp, CpuNeed::Background, None)))] },
            )]
            .into_iter()
            .collect(),
        };
        let labels = labels(
            r#"{"schema":1,"trace":"t","labels":[{"unit":"a","from_ms":0,"to_ms":1000,"cpu":"realtime","io":"latency"}]}"#,
        );
        let metrics = evaluate(&timeline, &labels);
        assert_eq!(metrics.lanes[lane::CPU].accuracy.fraction(), Some(0.0));
        assert_eq!(metrics.lanes[lane::CPU].latency.misses, 1);
        assert!(metrics.lanes[lane::CPU].latency.p95_ms().is_none());
        // A subject nothing was published for yet is `unknown`, which is
        // not the labelled latency.
        assert_eq!(metrics.lanes[lane::IO].latency.misses, 1);
        let verdict = |name: &str| metrics.verdicts.iter().find(|verdict| verdict.name == name).expect(name);
        assert!(!verdict("behaviour latency").passed, "{}", verdict("behaviour latency").detail);
        assert!(!metrics.passed());
    }

    #[test]
    fn an_identity_answer_past_its_line_fails_it_alone() {
        // The truth is there from the start for cpu, but the launch class
        // is only published at 900 ms: over the identity line of 500 ms,
        // under the behaviour line of 1500 ms.
        let mut late_launch = state(Launch::UserApp, CpuNeed::Interactive, None);
        late_launch.launch = None;
        let timeline = Timeline {
            base_us: 0,
            end_us: 3_000_000,
            subjects: [(
                "a".to_owned(),
                SubjectTimeline { states: vec![(0, Some(late_launch)), (900_000, Some(state(Launch::UserApp, CpuNeed::Interactive, None)))] },
            )]
            .into_iter()
            .collect(),
        };
        let labels = labels(
            r#"{"schema":1,"trace":"t","labels":[{"unit":"a","from_ms":0,"to_ms":3000,
                "identity":{"launch":"user-app"},"cpu":"interactive"}]}"#,
        );
        let metrics = evaluate(&timeline, &labels);
        let verdict = |name: &str| metrics.verdicts.iter().find(|verdict| verdict.name == name).expect(name);
        assert!(!verdict("identity latency").passed, "{}", verdict("identity latency").detail);
        assert!(verdict("behaviour latency").passed, "{}", verdict("behaviour latency").detail);
        assert_eq!(metrics.identity_latency.measured_us, [900_000]);
        assert!(metrics.behaviour_latency.measured_us.is_empty(), "cpu was published at the start");
    }

    #[test]
    fn a_behaviour_answer_past_its_line_fails_it_alone() {
        // The launch class is there from the start, but cpu is only
        // published at 1600 ms: under the identity line of 500 ms, over
        // the behaviour line of 1500 ms.
        let mut late_cpu = state(Launch::UserApp, CpuNeed::Interactive, None);
        late_cpu.cpu = None;
        let timeline = Timeline {
            base_us: 0,
            end_us: 3_000_000,
            subjects: [(
                "a".to_owned(),
                SubjectTimeline { states: vec![(0, Some(late_cpu)), (1_600_000, Some(state(Launch::UserApp, CpuNeed::Interactive, None)))] },
            )]
            .into_iter()
            .collect(),
        };
        let labels = labels(
            r#"{"schema":1,"trace":"t","labels":[{"unit":"a","from_ms":0,"to_ms":3000,
                "identity":{"launch":"user-app"},"cpu":"interactive"}]}"#,
        );
        let metrics = evaluate(&timeline, &labels);
        let verdict = |name: &str| metrics.verdicts.iter().find(|verdict| verdict.name == name).expect(name);
        assert!(verdict("identity latency").passed, "{}", verdict("identity latency").detail);
        assert!(!verdict("behaviour latency").passed, "{}", verdict("behaviour latency").detail);
        assert!(metrics.identity_latency.measured_us.is_empty(), "the launch was published at the start");
        assert_eq!(metrics.behaviour_latency.measured_us, [1_600_000]);
    }

    #[test]
    fn identity_as_a_whole_needs_every_labelled_lane_right_at_once() {
        let mut first = state(Launch::UserApp, CpuNeed::Idle, None);
        first.desktop_id = Some("org.example.Wrong".to_owned());
        let mut second = first.clone();
        second.launch = Some(Launch::Flatpak);
        let mut third = second.clone();
        third.desktop_id = Some("org.example.Right".to_owned());
        let timeline = Timeline {
            base_us: 0,
            end_us: 1_000_000,
            subjects: [(
                "a".to_owned(),
                SubjectTimeline { states: vec![(0, Some(first)), (200_000, Some(second)), (500_000, Some(third))] },
            )]
            .into_iter()
            .collect(),
        };
        let labels = labels(
            r#"{"schema":1,"trace":"t","labels":[{"unit":"a","from_ms":0,"to_ms":1000,
                "identity":{"launch":"flatpak","desktop_id":"org.example.Right"}}]}"#,
        );
        let metrics = evaluate(&timeline, &labels);
        assert_eq!(metrics.identity.fraction(), Some(0.5));
        assert_eq!(metrics.lanes[lane::LAUNCH].accuracy.fraction(), Some(0.8));
        assert_eq!(metrics.lanes[lane::DESKTOP_ID].accuracy.fraction(), Some(0.5));
    }

    #[test]
    fn a_subject_that_ended_publishes_nothing_any_more() {
        // The subject ends at 1500 ms: from there nothing is in force,
        // which the interval after counts as the abstention it is, and
        // which is no flip of the lane that was right until then.
        let timeline = Timeline {
            base_us: 0,
            end_us: 3_000_000,
            subjects: [(
                "a".to_owned(),
                SubjectTimeline { states: vec![(0, Some(state(Launch::UserApp, CpuNeed::Throughput, None))), (1_500_000, None)] },
            )]
            .into_iter()
            .collect(),
        };
        let labels = labels(
            r#"{"schema":1,"trace":"t","labels":[
                {"unit":"a","from_ms":0,"to_ms":1500,"cpu":"throughput"},
                {"unit":"a","from_ms":1500,"to_ms":3000,"cpu":"unknown"}]}"#,
        );
        let metrics = evaluate(&timeline, &labels);
        let cpu = &metrics.lanes[lane::CPU];
        assert_eq!(cpu.accuracy.fraction(), Some(1.0), "right until the end, abstaining after it");
        assert_eq!(cpu.abstain.fraction(), Some(0.5), "half the labelled time was a correct abstention");
        assert_eq!(cpu.flips, Flips { intervals: 2, max: 0, over_one: 0 }, "a subject ending is no flip of a lane");
        let verdict = |name: &str| metrics.verdicts.iter().find(|verdict| verdict.name == name).expect(name);
        assert!(verdict("behaviour latency").passed, "{}", verdict("behaviour latency").detail);
        assert!(metrics.passed(), "{metrics}");
    }

    #[test]
    fn a_published_state_meets_the_lanes_an_interval_labels() {
        let labelled = labels(
            r#"{"schema":1,"trace":"t","labels":[{"unit":"a","from_ms":0,"to_ms":1000,
                "identity":{"launch":"user-app"},"attention":"unknown","cpu":"interactive","scenario":"unknown"}]}"#,
        );
        let interval = &labelled.labels[0];
        let mut published = state(Launch::UserApp, CpuNeed::Interactive, None);
        assert!(published.meets(interval), "the io and mem lanes are not labelled and never speak against it");
        published.cpu = Some(CpuNeed::Idle);
        assert!(!published.meets(interval));
        assert!(!Published::nothing().meets(interval), "nothing published has no launch class");
        let quiet = labels(
            r#"{"schema":1,"trace":"t","labels":[{"unit":"a","from_ms":0,"to_ms":1000,
                "identity":{"launch":"unknown"},"attention":"unknown","cpu":"unknown","scenario":"unknown"}]}"#,
        );
        assert!(Published::nothing().meets(&quiet.labels[0]), "an abstention is met by nothing published");
        assert!(!Published::nothing().meets(interval));
    }

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let latency = |values: &[u64]| Latency {
            immediate: 0,
            transitions: values.len(),
            misses: 0,
            measured_us: values.to_vec(),
        };
        let even = latency(&[10, 20, 30, 40]);
        assert_eq!(even.p50_ms(), Some(0.02));
        assert_eq!(even.p95_ms(), Some(0.04));
        assert_eq!(even.max_ms(), Some(0.04));
        assert_eq!(even.percentile_ms(0.25), Some(0.01));
        assert_eq!(Latency::default().p95_ms(), None);
        assert_eq!(latency(&[500_000]).p95_ms(), Some(500.0));
    }
}
