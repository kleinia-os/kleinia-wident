// SPDX-License-Identifier: Apache-2.0
//! What a replacement of the rule set does to a subject a name rule named:
//! the scenario it named leaves once the quiet period of the new rule set has
//! passed without any further event.

mod support;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use support::{id, task, unit_appeared, Driver, MS};
use wident_core::Engine;
use wident_model::{Event, Manager};
use wident_rules::RuleSet;

const USER: Manager = Manager::User(1000);
const UNIT: &str = "app-gnome-idle-6001.scope";
const CGROUP: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-idle-6001.scope";
const COMM: &str = "idle-name";

/// A pack that names one scenario by process name, and nothing else.
const PACK: &str = r#"
{
  "schema": 1,
  "id": "io.kleinia.test.named",
  "scenarios": [
    { "id": "named-idle" }
  ],
  "apps": [
    { "id": "named-idle", "match": { "comm": ["idle-name"] }, "scenario": "named-idle", "confidence": 0.9 }
  ]
}
"#;

/// A directory below the temporary directory that removes itself. Tests of
/// one binary run in parallel, so every instance takes a path of its own:
/// the process, a counter and the tag name it, and creating it must not
/// find it there already.
struct Scratch(PathBuf);

/// Counts the scratch directories of this process.
static SCRATCHES: AtomicU64 = AtomicU64::new(0);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "wident-core-test-{}-{}-{tag}",
            std::process::id(),
            SCRATCHES.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).expect("the scratch directory is created");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The built-in pack and [`PACK`], loaded from a scratch directory.
fn named_rules() -> RuleSet {
    let scratch = Scratch::new("rule-replacement");
    std::fs::write(scratch.0.join("20-named.json"), PACK).expect("the pack is written");
    let (rules, rejected) = RuleSet::load(&[scratch.0.clone()]);
    assert!(rejected.is_empty(), "the test pack loads: {rejected:?}");
    rules
}

#[test]
fn a_scenario_a_name_rule_named_leaves_after_the_quiet_period_of_the_new_rules() {
    let mut driver = Driver::new();
    driver.engine = Engine::new(named_rules());
    driver.feed(0, Event::ManagerUp { manager: USER });
    driver.feed(0, unit_appeared(USER, UNIT, CGROUP));
    driver.feed(1, task(6001, 21, COMM, Some("/usr/bin/idle-name"), CGROUP, &[], None));
    driver.advance(6000);
    let subject = id(USER, UNIT);
    assert_eq!(driver.profile(&subject)["scenario"], "named-idle");
    assert_eq!(driver.engine.next_deadline_us(), None, "the idle subject has no timer");

    // Only the built-in pack stays: nothing names the scenario any more.
    let (builtin, rejected) = RuleSet::builtin();
    assert!(rejected.is_empty());
    assert!(!builtin.has_scenario("named-idle"));
    driver.engine.replace_rules(6000 * MS, builtin);
    assert_eq!(
        driver.profile(&subject)["scenario"],
        "named-idle",
        "the quiet period of leaving is not over yet"
    );

    // The quiet period is three seconds; nothing else happens.
    driver.advance(8999);
    assert_eq!(driver.profile(&subject)["scenario"], "named-idle");
    driver.advance(9000);
    assert_eq!(driver.profile(&subject)["scenario"], serde_json::Value::Null);
}
