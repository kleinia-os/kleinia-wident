// SPDX-License-Identifier: Apache-2.0
//! The truth a replay is measured against.
//!
//! A labels file says, per subject and interval, what each lane really was.
//! A lane may be left out of an interval when the truth is not known; that
//! time then counts for no figure. The word `unknown` is a value like any
//! other: it asserts that the right answer was to abstain.
//!
//! ```json
//! {
//!   "schema": 1,
//!   "trace": "game-steam.jsonl",
//!   "labels": [
//!     {
//!       "unit": "user-1000/app-gnome-cs2-4242.scope",
//!       "from_ms": 4000, "to_ms": 62000,
//!       "identity": { "launch": "user-app" },
//!       "attention": "focused",
//!       "cpu": "interactive", "io": "latency",
//!       "scenario": "game", "origin": "name"
//!     }
//!   ]
//! }
//! ```
//!
//! Times are milliseconds since the first record of the trace.

use std::fmt;
use std::path::Path;

use serde::Deserialize;
use wident_model::{Attention, CpuNeed, IoNeed, Launch, MemNeed};

/// What a lane is asserted to be.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Truth<T> {
    /// Nothing is asserted for this lane.
    #[default]
    Unlabeled,
    /// The right answer is to abstain.
    Unknown,
    /// The right answer is this value.
    Value(T),
}

impl<T: PartialEq> Truth<T> {
    /// The asserted value, if there is one.
    pub fn value(&self) -> Option<&T> {
        match self {
            Truth::Value(value) => Some(value),
            _ => None,
        }
    }

    /// Whether a published value is what the truth says.
    pub fn accepts(&self, published: Option<&T>) -> bool {
        match self {
            Truth::Unlabeled => true,
            Truth::Unknown => published.is_none(),
            Truth::Value(value) => published == Some(value),
        }
    }
}

/// Deserializes a lane: `null` or absent means unlabelled, the string
/// `unknown` means abstain, anything else is parsed as the value.
fn lane<'de, D, T>(deserializer: D) -> Result<Truth<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Null,
        Text(String),
    }
    match Option::<Raw>::deserialize(deserializer)? {
        None | Some(Raw::Null) => Ok(Truth::Unlabeled),
        Some(Raw::Text(text)) if text == "unknown" => Ok(Truth::Unknown),
        Some(Raw::Text(text)) => {
            serde_json::from_value(serde_json::Value::String(text)).map(Truth::Value).map_err(serde::de::Error::custom)
        }
    }
}

/// Deserializes an optional name: `null` is unlabelled, `unknown` asserts
/// that there is no name, any other non-empty string asserts that name. An
/// empty string is refused: it would assert a name that nothing can
/// publish, and the lane would fail every time without saying why.
fn name<'de, D>(deserializer: D) -> Result<Truth<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Null,
        Text(String),
    }
    match Option::<Raw>::deserialize(deserializer)? {
        None | Some(Raw::Null) => Ok(Truth::Unlabeled),
        Some(Raw::Text(text)) if text == "unknown" => Ok(Truth::Unknown),
        Some(Raw::Text(text)) if text.is_empty() => Err(serde::de::Error::custom(
            "an empty name asserts nothing: leave the lane out, or write \"unknown\"",
        )),
        Some(Raw::Text(text)) => Ok(Truth::Value(text)),
    }
}

/// What the subject is.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityTruth {
    /// Launch class.
    #[serde(default, deserialize_with = "lane")]
    pub launch: Truth<Launch>,
    /// Desktop-entry id; `unknown` asserts that there is none.
    #[serde(default, deserialize_with = "name")]
    pub desktop_id: Truth<String>,
    /// Flatpak application id; `unknown` asserts that there is none.
    #[serde(default, deserialize_with = "name")]
    pub flatpak_id: Truth<String>,
}

/// Where the truth of a scenario comes from, which decides how strict the
/// pass line is: a scenario a name rule covers must always be recognised,
/// a scenario read from behaviour may be missed now and then.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Identity alone settles it.
    Name,
    /// Only behaviour reveals it.
    Behavior,
}

/// One labelled interval of one subject.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Interval {
    /// Subject identifier as the daemon reports it.
    pub unit: String,
    /// Start of the interval, in milliseconds since the first record.
    pub from_ms: u64,
    /// End of the interval, exclusive.
    pub to_ms: u64,
    /// What the subject is.
    #[serde(default)]
    pub identity: IdentityTruth,
    /// Whether the user is looking at it.
    #[serde(default, deserialize_with = "lane")]
    pub attention: Truth<Attention>,
    /// CPU need.
    #[serde(default, deserialize_with = "lane")]
    pub cpu: Truth<CpuNeed>,
    /// IO need.
    #[serde(default, deserialize_with = "lane")]
    pub io: Truth<IoNeed>,
    /// Page-cache need.
    #[serde(default, deserialize_with = "lane")]
    pub mem: Truth<MemNeed>,
    /// Scenario; `unknown` asserts that there is none.
    #[serde(default, deserialize_with = "name")]
    pub scenario: Truth<String>,
    /// How the scenario is expected to be recognised; `behavior` when left
    /// out.
    #[serde(default)]
    pub origin: Option<Origin>,
}

impl Interval {
    /// Start of the interval in microseconds.
    pub fn from_us(&self) -> u64 {
        self.from_ms * 1_000
    }

    /// End of the interval in microseconds.
    pub fn to_us(&self) -> u64 {
        self.to_ms * 1_000
    }

    /// How the scenario is expected to be recognised.
    pub fn scenario_origin(&self) -> Origin {
        self.origin.unwrap_or(Origin::Behavior)
    }

    /// Whether any lane asserts a value, as opposed to `unknown` or nothing
    /// at all. Only such an interval holds a conclusion that has to stay
    /// put; an interval that asserts abstention cannot drift away from it.
    pub fn asserts_value(&self) -> bool {
        self.identity.launch.value().is_some()
            || self.identity.desktop_id.value().is_some()
            || self.identity.flatpak_id.value().is_some()
            || self.attention.value().is_some()
            || self.cpu.value().is_some()
            || self.io.value().is_some()
            || self.mem.value().is_some()
            || self.scenario.value().is_some()
    }

    /// Whether any lane is labelled at all.
    pub fn is_empty(&self) -> bool {
        self.identity == IdentityTruth::default()
            && self.attention == Truth::Unlabeled
            && self.cpu == Truth::Unlabeled
            && self.io == Truth::Unlabeled
            && self.mem == Truth::Unlabeled
            && self.scenario == Truth::Unlabeled
    }
}

/// Why a labels file cannot be used.
#[derive(Debug)]
pub struct LabelsError {
    path: String,
    index: Option<usize>,
    reason: String,
}

impl fmt::Display for LabelsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.path)?;
        if let Some(index) = self.index {
            write!(f, ": labels[{index}]")?;
        }
        write!(f, ": {}", self.reason)
    }
}

impl std::error::Error for LabelsError {}

/// The truth for one trace.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Labels {
    /// Format version; only 1 exists.
    pub schema: u32,
    /// File name of the trace the labels belong to.
    pub trace: String,
    /// The labelled intervals.
    pub labels: Vec<Interval>,
}

impl Labels {
    /// Reads and checks a labels file.
    pub fn load(path: &Path) -> Result<Self, LabelsError> {
        let text = std::fs::read_to_string(path).map_err(|error| LabelsError {
            path: path.display().to_string(),
            index: None,
            reason: error.to_string(),
        })?;
        let labels: Labels =
            serde_json::from_str(&text).map_err(|error| LabelsError {
                path: path.display().to_string(),
                index: None,
                reason: error.to_string(),
            })?;
        labels.validate(path)?;
        Ok(labels)
    }

    /// Checks what the format cannot express: the version, the order of the
    /// interval ends, that an interval says something, and that the
    /// intervals of one subject do not overlap.
    pub fn validate(&self, path: &Path) -> Result<(), LabelsError> {
        let error = |index: usize, reason: String| LabelsError {
            path: path.display().to_string(),
            index: Some(index),
            reason,
        };
        if self.schema != 1 {
            return Err(LabelsError {
                path: path.display().to_string(),
                index: None,
                reason: format!("schema is {}, only 1 is known", self.schema),
            });
        }
        for (index, interval) in self.labels.iter().enumerate() {
            if interval.to_ms <= interval.from_ms {
                return Err(error(index, format!("to_ms {} is not after from_ms {}", interval.to_ms, interval.from_ms)));
            }
            if interval.is_empty() {
                return Err(error(index, "no lane is labelled".to_owned()));
            }
            for (other, previous) in self.labels.iter().enumerate().take(index) {
                if previous.unit == interval.unit && previous.from_ms < interval.to_ms && interval.from_ms < previous.to_ms {
                    return Err(error(
                        index,
                        format!("overlaps labels[{other}] of the same subject; one subject has one truth at a time"),
                    ));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str) -> Result<Labels, LabelsError> {
        let path = crate::scratch::path("labels.json");
        std::fs::write(&path, text).expect("written");
        let labels = Labels::load(&path);
        let _ = std::fs::remove_file(&path);
        labels
    }

    #[test]
    fn lanes_read_null_unknown_and_values() {
        let labels = load(
            r#"{"schema":1,"trace":"a.jsonl","labels":[
                {"unit":"u","from_ms":0,"to_ms":1000,"cpu":"throughput","io":"unknown",
                 "identity":{"launch":"user-app","desktop_id":"org.example.App","flatpak_id":"unknown"},
                 "scenario":"unknown","origin":"name"}
            ]}"#,
        )
        .expect("valid");
        let interval = &labels.labels[0];
        assert_eq!(interval.cpu, Truth::Value(CpuNeed::Throughput));
        assert_eq!(interval.io, Truth::Unknown);
        assert_eq!(interval.mem, Truth::Unlabeled, "a lane left out is not labelled");
        assert_eq!(interval.identity.launch, Truth::Value(Launch::UserApp));
        assert_eq!(interval.identity.desktop_id, Truth::Value("org.example.App".to_owned()));
        assert_eq!(interval.identity.flatpak_id, Truth::Unknown);
        assert_eq!(interval.scenario, Truth::Unknown, "an empty scenario asserts that there is none");
        assert_eq!(interval.scenario_origin(), Origin::Name);
        assert_eq!((interval.from_us(), interval.to_us()), (0, 1_000_000));
        assert!(interval.asserts_value(), "a lane with a value is a conclusion");
        let quiet = load(
            r#"{"schema":1,"trace":"a.jsonl","labels":[
                {"unit":"u","from_ms":0,"to_ms":1000,"cpu":"unknown","scenario":"unknown","attention":"unknown"}
            ]}"#,
        )
        .expect("valid");
        assert!(!quiet.labels[0].asserts_value(), "abstaining everywhere asserts no value to hold on to");
    }

    #[test]
    fn a_mislabelled_file_is_refused_with_the_interval() {
        for (text, needle) in [
            (r#"{"schema":2,"trace":"a","labels":[]}"#, "schema is 2"),
            (r#"{"schema":1,"trace":"a","labels":[{"unit":"u","from_ms":5,"to_ms":5,"cpu":"idle"}]}"#, "to_ms 5 is not after from_ms 5"),
            (r#"{"schema":1,"trace":"a","labels":[{"unit":"u","from_ms":0,"to_ms":5}]}"#, "no lane is labelled"),
            (
                r#"{"schema":1,"trace":"a","labels":[{"unit":"u","from_ms":0,"to_ms":10,"cpu":"idle"},{"unit":"u","from_ms":9,"to_ms":20,"cpu":"idle"}]}"#,
                "overlaps labels[0] of the same subject",
            ),
            (r#"{"schema":1,"trace":"a","labels":[{"unit":"u","from_ms":0,"to_ms":10,"cpu":"turbo"}]}"#, "unknown variant `turbo`"),
            (r#"{"schema":1,"trace":"a","labels":[{"unit":"u","from_ms":0,"to_ms":10,"cpu":"idle","wheight":1}]}"#, "unknown field"),
            (r#"{"schema":1,"labels":[]}"#, "missing field `trace`"),
            (r#"{"schema":1,"trace":"a","labels":[{"unit":"u","from_ms":0,"to_ms":10,"scenario":""}]}"#, "an empty name asserts nothing"),
        ] {
            let error = load(text).expect_err(text);
            assert!(error.to_string().contains(needle), "{text}\n{error}");
        }
    }

    #[test]
    fn truth_accepts_only_what_it_asserts() {
        let truth = Truth::Value(CpuNeed::Idle);
        assert!(truth.accepts(Some(&CpuNeed::Idle)));
        assert!(!truth.accepts(Some(&CpuNeed::Interactive)));
        assert!(!truth.accepts(None));
        assert!(Truth::<CpuNeed>::Unknown.accepts(None));
        assert!(!Truth::<CpuNeed>::Unknown.accepts(Some(&CpuNeed::Idle)));
        assert!(Truth::<CpuNeed>::Unlabeled.accepts(None));
        assert!(Truth::<CpuNeed>::Unlabeled.accepts(Some(&CpuNeed::Idle)));
        assert_eq!(truth.value(), Some(&CpuNeed::Idle));
        assert_eq!(Truth::<CpuNeed>::Unlabeled.value(), None);
    }
}
