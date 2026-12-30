// SPDX-License-Identifier: Apache-2.0
//! Profiles frozen at the middle of every labelled interval, and how
//! steadily each interval held.
//!
//! An `expected.json` holds, for each labelled interval of one trace, the
//! profile the core had published at the middle of the interval, and `null`
//! for an interval in the middle of which nothing was published: abstaining
//! is a conclusion too, and freezing it catches a replay that starts
//! answering where it should have stayed silent. It is captured once from a
//! replay that was checked against the labels by hand, and from then on it
//! catches regressions: a replay must publish the same profiles again. It
//! proves nothing about correctness; the labels do.
//!
//! An interval that asserts a value is held to one more line: once the
//! replay has said what the labels say, the profile may change no more often
//! than [`line::FLIPS`] times before the interval ends. The profile at the
//! middle of the interval alone cannot see a replay that lands on the right
//! answer and then wanders off it, since what it publishes in between is
//! exactly what is forgotten.
//!
//! Not everything of a profile is compared, only what two replays of the
//! same trace must agree on. Left out are the parts that follow from the
//! exact history rather than from the conclusion: `stable_ms` and
//! `evidence`; the confidence and the `stable_ms` of each axis; the
//! executable and process-name lists of the identity with their counts;
//! and the GPU utilisation figures, of which only whether an engine class
//! is busy at all remains.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use wident_model::Profile;

use crate::labels::{Interval, Labels, Truth};
use crate::metrics::{line, Published};
use crate::replay::Replay;

/// The frozen profiles of one trace.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Expected {
    /// Format version; only 1 exists.
    pub schema: u32,
    /// File name of the trace.
    pub trace: String,
    /// The profile at the middle of a labelled interval, by the key
    /// [`key`] gives for it; `null` when nothing was published for the
    /// subject at that moment, which is the abstention to compare against.
    pub profiles: BTreeMap<String, Option<Profile>>,
    /// How often the published profile changed inside a labelled interval
    /// after it had first said what the labels say, by the key [`key`] gives
    /// for it. Only intervals that assert a value have an entry.
    ///
    /// Not part of the file: the steady replay of a trace is measured on
    /// every comparison, since what a replay may not do is drift, while an
    /// expected file records what it should publish, not how often it may
    /// change its mind.
    #[serde(skip, default)]
    pub drift: BTreeMap<String, u32>,
}

impl PartialEq for Expected {
    /// Two expected files agree when they freeze the same profiles of the
    /// same trace; the drift belongs to the replay that was measured, not to
    /// the file.
    fn eq(&self, other: &Self) -> bool {
        self.schema == other.schema && self.trace == other.trace && self.profiles == other.profiles
    }
}

impl Eq for Expected {}

/// The key of the profile at `mid_ms`: the subject and the time.
pub fn key(unit: &str, mid_ms: u64) -> String {
    format!("{unit} @{mid_ms}ms")
}

/// Why an expected file cannot be read or written.
#[derive(Debug)]
pub struct ExpectedError {
    path: String,
    reason: String,
}

impl fmt::Display for ExpectedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.reason)
    }
}

impl std::error::Error for ExpectedError {}

impl Expected {
    /// Reads an expected file.
    pub fn load(path: &Path) -> Result<Self, ExpectedError> {
        let text = std::fs::read_to_string(path).map_err(|error| ExpectedError {
            path: path.display().to_string(),
            reason: error.to_string(),
        })?;
        let expected: Expected = serde_json::from_str(&text).map_err(|error| ExpectedError {
            path: path.display().to_string(),
            reason: format!("not an expected file: {error}"),
        })?;
        if expected.schema != 1 {
            return Err(ExpectedError {
                path: path.display().to_string(),
                reason: format!("schema is {}, only 1 is known", expected.schema),
            });
        }
        Ok(expected)
    }

    /// Writes an expected file with sorted keys and one profile per line.
    pub fn save(&self, path: &Path) -> Result<(), ExpectedError> {
        let mut text = String::new();
        text.push_str("{\n  \"schema\": ");
        text.push_str(&self.schema.to_string());
        text.push_str(",\n  \"trace\": ");
        text.push_str(&serde_json::to_string(&self.trace).unwrap_or_else(|_| "\"\"".to_owned()));
        text.push_str(",\n  \"profiles\": {\n");
        let last = self.profiles.len().saturating_sub(1);
        for (index, (key, profile)) in self.profiles.iter().enumerate() {
            text.push_str("    ");
            text.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned()));
            text.push_str(": ");
            text.push_str(&serde_json::to_string(profile).unwrap_or_else(|_| "null".to_owned()));
            text.push_str(if index == last { "\n" } else { ",\n" });
        }
        text.push_str("  }\n}\n");
        std::fs::write(path, text).map_err(|error| ExpectedError {
            path: path.display().to_string(),
            reason: error.to_string(),
        })
    }

    /// Captures the profile at the middle of every labelled interval of a
    /// replay, and how often each interval that asserts a value changed its
    /// profile after it had settled on what the labels say. An interval in
    /// the middle of which nothing was published for its subject is captured
    /// as `null`, the abstention to hold the replay to.
    pub fn capture(trace: &str, labels: &Labels, replay: &Replay) -> Self {
        let mut profiles = BTreeMap::new();
        let mut drift = BTreeMap::new();
        for interval in &labels.labels {
            let middle = interval.from_us() + (interval.to_us() - interval.from_us()) / 2;
            let at = replay.timeline.base_us + middle;
            let key = key(&interval.unit, (interval.from_ms + interval.to_ms) / 2);
            profiles.insert(key.clone(), replay.profile_at(&interval.unit, at).cloned());
            if interval.asserts_value() {
                drift.insert(key, flips(interval, replay));
            }
        }
        Self {
            schema: 1,
            trace: trace.to_owned(),
            profiles,
            drift,
        }
    }
}

/// How often the profile of the interval's subject changed after it first
/// said what the interval labels, counted in the lanes the interval labels,
/// to the end of the interval.
///
/// These are the lanes the metrics count flips of: one that changes in the
/// middle of the interval once it was right is a flip there, and one the
/// interval says nothing about never speaks against it. A moment at which
/// several lanes changed at once is one change. A subject taken away inside
/// the interval changes to publishing nothing, which is a change like any
/// other: from then on it no longer says what it said.
///
/// An interval in which the labels were never met has no settled state to
/// drift away from, so nothing is counted; the profile at the middle of the
/// interval and the metrics' misses are what report such an interval.
fn flips(interval: &Interval, replay: &Replay) -> u32 {
    let Some(subject) = replay.timeline.subjects.get(&interval.unit) else {
        return 0;
    };
    let from = replay.timeline.base_us + interval.from_us();
    let to = replay.timeline.base_us + interval.to_us();
    let mut edges: Vec<u64> = Vec::with_capacity(subject.states.len() + 2);
    edges.push(from);
    edges.extend(subject.changes(from, to));
    edges.push(to);
    let mut settled: Option<Published> = None;
    let mut flips = 0;
    for pair in edges.windows(2) {
        let published = subject.at(pair[0]).cloned().unwrap_or_else(Published::nothing);
        match &settled {
            None if published.meets(interval) => settled = Some(published),
            None => {}
            Some(last) => {
                if differs_in_a_labelled_lane(interval, last, &published) {
                    flips += 1;
                }
                settled = Some(published);
            }
        }
    }
    flips
}

/// Whether two published states differ in a lane `interval` labels; a lane
/// it does not label differs as far as this is concerned only in nothing.
fn differs_in_a_labelled_lane(interval: &Interval, left: &Published, right: &Published) -> bool {
    (interval.identity.launch != Truth::Unlabeled && left.launch != right.launch)
        || (interval.identity.desktop_id != Truth::Unlabeled && left.desktop_id != right.desktop_id)
        || (interval.identity.flatpak_id != Truth::Unlabeled && left.flatpak_id != right.flatpak_id)
        || (interval.attention != Truth::Unlabeled && left.attention != right.attention)
        || (interval.cpu != Truth::Unlabeled && left.cpu != right.cpu)
        || (interval.io != Truth::Unlabeled && left.io != right.io)
        || (interval.mem != Truth::Unlabeled && left.mem != right.mem)
        || (interval.scenario != Truth::Unlabeled && left.scenario != right.scenario)
}

/// Describes how two expected files differ; an empty list means they agree.
pub fn differences(expected: &Expected, actual: &Expected) -> Vec<String> {
    let mut found = Vec::new();
    for (key, frozen) in &expected.profiles {
        let Some(published) = actual.profiles.get(key) else {
            found.push(format!("{key}: missing"));
            continue;
        };
        match (frozen, published) {
            (None, None) => {}
            (None, Some(_)) => found.push(format!("{key}: something was published, where the labels ask for nothing")),
            (Some(_), None) => found.push(format!("{key}: nothing was published, against a frozen profile")),
            (Some(frozen), Some(published)) => {
                let left = comparable(frozen);
                let right = comparable(published);
                for field in ["unit", "identity", "attention", "axes", "devices", "scenario"] {
                    if left[field] != right[field] {
                        found.push(format!("{key}: {field} differs: expected {}, published {}", left[field], right[field]));
                    }
                }
            }
        }
    }
    for key in actual.profiles.keys() {
        if !expected.profiles.contains_key(key) {
            found.push(format!("{key}: unexpected"));
        }
    }
    for (key, count) in &actual.drift {
        if *count > line::FLIPS {
            found.push(format!(
                "{key}: the profile changed {count} times after it settled on the labels, over the {} a settled interval may",
                line::FLIPS
            ));
        }
    }
    found
}

/// A profile reduced to the parts two replays must agree on; see the
/// module text for what is left out and why.
fn comparable(profile: &Profile) -> serde_json::Map<String, serde_json::Value> {
    use serde_json::Value;
    let mut whole = serde_json::to_value(profile).expect("a profile always serialises");
    let object = whole.as_object_mut().expect("a profile serialises to an object");
    for history in ["stable_ms", "evidence"] {
        object.remove(history);
    }
    if let Some(axes) = object.get_mut("axes").and_then(Value::as_object_mut) {
        for axis in axes.values_mut().filter_map(Value::as_object_mut) {
            axis.remove("stable_ms");
            axis.remove("confidence");
        }
    }
    if let Some(identity) = object.get_mut("identity").and_then(Value::as_object_mut) {
        for list in ["exe", "names", "exe_count", "names_count"] {
            identity.remove(list);
        }
    }
    let gpu = object.get_mut("devices").and_then(|devices| devices.get_mut("gpu")).and_then(Value::as_object_mut);
    if let Some(engines) = gpu {
        for busy in engines.values_mut() {
            *busy = Value::Bool(busy.as_f64().is_some_and(|share| share > 0.0));
        }
    }
    match whole {
        serde_json::Value::Object(fields) => fields,
        _ => unreachable!("a profile serialises to an object"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wident_model::{Attention, AttentionState, CpuNeed, Launch};

    fn profile(launch: Launch, focused: bool, cpu: CpuNeed) -> Profile {
        Profile {
            schema: 1,
            unit: String::new(),
            identity: wident_model::Identity {
                launch: Some(launch),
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
            attention: AttentionState {
                state: if focused { Attention::Focused } else { Attention::Background },
                fullscreen: false,
            },
            axes: wident_model::Axes {
                cpu: wident_model::AxisState { value: Some(cpu), confidence: 0.5, source: Some("io.kleinia.core/x".to_owned()), stable_ms: 10 },
                io: wident_model::AxisState::unknown(),
                mem: wident_model::AxisState::unknown(),
            },
            devices: wident_model::Devices { gpu: None, audio: None },
            scenario: None,
            stable_ms: 10,
            evidence: Vec::new(),
            revision: 1,
            cgroup: Some("/sys/fs/cgroup/system.slice/a.scope".to_owned()),
        }
    }

    /// An expected file of `entries`; a file carries no drift.
    fn frozen(trace: &str, entries: Vec<(String, Option<Profile>)>) -> Expected {
        Expected {
            schema: 1,
            trace: trace.to_owned(),
            profiles: entries.into_iter().collect(),
            drift: BTreeMap::new(),
        }
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("wident-expected-test-{}-{name}", std::process::id()))
    }

    #[test]
    fn the_middle_of_every_labelled_interval_is_captured() {
        let labels: Labels = serde_json::from_str(
            r#"{"schema":1,"trace":"t.jsonl","labels":[
                {"unit":"a","from_ms":0,"to_ms":2000,"cpu":"interactive"},
                {"unit":"ghost","from_ms":0,"to_ms":1000,"cpu":"idle"}]}"#,
        )
        .expect("labels");
        let mut first = profile(Launch::UserApp, false, CpuNeed::Background);
        first.stable_ms = 1;
        first.unit = "a".to_owned();
        let mut second = profile(Launch::UserApp, true, CpuNeed::Interactive);
        second.stable_ms = 9000;
        second.unit = "a".to_owned();
        let replay = Replay::from_publication(
            5_000_000,
            7_000_000,
            vec![(5_000_000, "a".to_owned(), first), (6_500_000, "a".to_owned(), second)],
        );
        let expected = Expected::capture("t.jsonl", &labels, &replay);
        assert_eq!(expected.profiles.len(), 2, "every labelled interval is frozen");
        let middle = expected.profiles[&key("a", 1000)].as_ref().expect("a publishes a profile");
        assert_eq!(middle.axes.cpu.value, Some(CpuNeed::Background), "the middle of the interval is at 6 000 000 us absolute");
        assert!(expected.profiles[&key("ghost", 500)].is_none(), "nothing was published for the ghost, so its abstention is frozen");
        assert_eq!(expected.drift[&key("a", 1000)], 0, "it kept saying what the labels say once it said it");
        assert_eq!(expected.drift[&key("ghost", 500)], 0, "an interval nothing was published in did not drift");
        assert_eq!(expected.trace, "t.jsonl");
    }

    #[test]
    fn the_profile_may_not_wander_off_once_it_settled() {
        let labels: Labels = serde_json::from_str(
            r#"{"schema":1,"trace":"t.jsonl","labels":[
                {"unit":"a","from_ms":0,"to_ms":3000,"cpu":"interactive"},
                {"unit":"a","from_ms":3000,"to_ms":4000,"cpu":"unknown"}]}"#,
        )
        .expect("labels");
        // Right at 1000 ms, away at 1500 ms, back at 2500 ms.
        let replay = Replay::from_publication(
            0,
            4_000_000,
            vec![
                (1_000_000, "a".to_owned(), profile(Launch::UserApp, false, CpuNeed::Interactive)),
                (1_500_000, "a".to_owned(), profile(Launch::UserApp, false, CpuNeed::Background)),
                (2_500_000, "a".to_owned(), profile(Launch::UserApp, false, CpuNeed::Interactive)),
            ],
        );
        let captured = Expected::capture("t.jsonl", &labels, &replay);
        assert_eq!(captured.drift[&key("a", 1500)], 2, "away and back, once each");
        assert!(!captured.drift.contains_key(&key("a", 3500)), "an interval that asserts no value cannot drift away from it");
        let found = differences(&captured, &captured);
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(
            found[0].starts_with("a @1500ms: the profile changed 2 times after it settled on the labels, over the 1"),
            "{found:#?}"
        );
    }

    #[test]
    fn a_lane_the_interval_says_nothing_about_does_not_drift() {
        let labels: Labels = serde_json::from_str(
            r#"{"schema":1,"trace":"t.jsonl","labels":[
                {"unit":"a","from_ms":0,"to_ms":3000,"identity":{"launch":"user-app"}}]}"#,
        )
        .expect("labels");
        let replay = Replay::from_publication(
            0,
            4_000_000,
            vec![
                (0, "a".to_owned(), profile(Launch::UserApp, false, CpuNeed::Idle)),
                (1_000_000, "a".to_owned(), profile(Launch::UserApp, false, CpuNeed::Throughput)),
                (2_000_000, "a".to_owned(), profile(Launch::UserApp, false, CpuNeed::Interactive)),
                (2_500_000, "a".to_owned(), profile(Launch::UserApp, false, CpuNeed::Idle)),
            ],
        );
        let captured = Expected::capture("t.jsonl", &labels, &replay);
        assert_eq!(
            captured.drift[&key("a", 1500)],
            0,
            "the cpu changes, but the interval only says what the subject is, and that never moved"
        );
        assert!(differences(&captured, &captured).is_empty());
    }

    #[test]
    fn an_abstention_is_frozen_and_told_apart_from_a_published_profile() {
        let quiet = frozen("t", vec![(key("a", 0), None)]);
        let loud = frozen("t", vec![(key("a", 0), Some(profile(Launch::UserApp, false, CpuNeed::Idle)))]);
        assert!(differences(&quiet, &quiet).is_empty());
        assert_eq!(
            differences(&quiet, &loud),
            ["a @0ms: something was published, where the labels ask for nothing"]
        );
        assert_eq!(differences(&loud, &quiet), ["a @0ms: nothing was published, against a frozen profile"]);
    }

    #[test]
    fn an_expected_file_round_trips_with_one_profile_per_line() {
        let mut expected = frozen("t.jsonl", vec![(key("a", 1000), Some(profile(Launch::UserApp, true, CpuNeed::Interactive)))]);
        expected.profiles.insert(key("ghost", 500), None);
        expected.drift.insert(key("a", 1000), 3);
        let path = scratch("round-trip.json");
        expected.save(&path).expect("saved");
        let text = std::fs::read_to_string(&path).expect("read");
        assert_eq!(text.lines().filter(|line| line.starts_with("    \"a @1000ms\"")).count(), 1);
        assert!(text.contains("    \"ghost @500ms\": null\n"), "{text}");
        assert!(!text.contains("drift"), "the drift is measured, not frozen");
        assert!(text.ends_with("  }\n}\n"));
        assert_eq!(Expected::load(&path).expect("loaded"), expected);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn differences_ignore_volatile_parts_and_name_the_field() {
        let mut left = profile(Launch::UserApp, true, CpuNeed::Interactive);
        left.stable_ms = 1;
        let mut right = profile(Launch::UserApp, true, CpuNeed::Interactive);
        right.stable_ms = 999_999;
        right.scenario = Some("game".to_owned());
        // History that does not change the conclusion: ignored.
        right.axes.cpu.confidence = 0.9;
        right.axes.cpu.stable_ms = 4242;
        right.identity.exe = vec!["/usr/bin/game".to_owned()];
        right.identity.exe_count = 1;
        let expected = frozen(
            "t",
            vec![(key("a", 0), Some(left.clone())), (key("gone", 0), Some(left.clone()))],
        );
        let actual = frozen("t", vec![(key("a", 0), Some(right)), (key("new", 0), Some(left))]);
        let found = differences(&expected, &actual);
        assert_eq!(found.len(), 3, "{found:#?}");
        assert!(found.iter().any(|line| line == "a @0ms: scenario differs: expected null, published \"game\""), "{found:#?}");
        assert!(differences(&expected, &expected).is_empty());
        // A GPU that is busy stays busy, whatever the exact figure.
        let mut busy = profile(Launch::UserApp, true, CpuNeed::Interactive);
        busy.devices.gpu = Some(wident_model::GpuUsage { render: 0.5, decode: 0.0, compute: 0.0 });
        let mut busier = busy.clone();
        busier.devices.gpu = Some(wident_model::GpuUsage { render: 0.9, decode: 0.0, compute: 0.0 });
        let one = frozen("t", vec![(key("a", 0), Some(busy))]);
        let other = frozen("t", vec![(key("a", 0), Some(busier))]);
        assert!(differences(&one, &other).is_empty());
        let decoding = frozen("t", vec![(key("a", 0), Some(profile(Launch::UserApp, true, CpuNeed::Interactive)))]);
        assert_eq!(
            differences(&one, &decoding),
            ["a @0ms: devices differs: expected {\"audio\":null,\"gpu\":{\"compute\":false,\"decode\":false,\"render\":true}}, published {\"audio\":null,\"gpu\":null}"]
        );
        assert!(found.iter().any(|line| line == "gone @0ms: missing"));
        assert!(found.iter().any(|line| line == "new @0ms: unexpected"));
    }

    #[test]
    fn a_broken_file_is_refused() {
        for (text, needle) in [
            ("{\"schema\":2,\"trace\":\"t\",\"profiles\":{}}", "schema is 2"),
            ("{\"trace\":\"t\",\"profiles\":{}}", "not an expected file"),
            ("{\"schema\":1,\"trace\":\"t\",\"profiles\":{\"a @0ms\":5}}", "not an expected file"),
            ("not json", "not an expected file"),
        ] {
            let path = scratch("broken.json");
            std::fs::write(&path, text).expect("written");
            let error = Expected::load(&path).expect_err(text);
            assert!(error.to_string().contains(needle), "{text}: {error}");
            let _ = std::fs::remove_file(&path);
        }
    }
}
