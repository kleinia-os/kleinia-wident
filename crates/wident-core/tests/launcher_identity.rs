// SPDX-License-Identifier: Apache-2.0
//! Identity the game launchers stamp on the tasks they start: the variables
//! umu, Heroic and Lutris set reach the identity view of the subject their
//! task belongs to, so that a name rule can match them. The name rules here
//! are written for the test alone: each names a scenario of its own, so that
//! the scenario of a profile says which attribute was in the view. The pack
//! of the repository that matches these attributes is rules.d/10-apps-launchers.json.

mod support;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use support::{commands, id, task, unit_appeared, Driver};
use wident_core::{Engine, Output};
use wident_model::{Command, Event, Manager};
use wident_rules::RuleSet;

const USER: Manager = Manager::User(1000);
const APP_SLICE: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice";

/// One name rule per launcher attribute, each naming a scenario of its own,
/// so that the scenario a profile carries says which attribute was in the
/// view.
const PACK: &str = r#"{
  "schema": 1,
  "id": "io.kleinia.test.launchers",
  "scenarios": [
    { "id": "umu-run" },
    { "id": "gog-store" },
    { "id": "heroic-name" },
    { "id": "heroic-source" },
    { "id": "lutris-uuid" }
  ],
  "apps": [
    { "id": "umu-id", "match": { "umu_id": "umu-1091500" }, "scenario": "umu-run", "confidence": 0.9 },
    { "id": "store", "match": { "store": "gog" }, "scenario": "gog-store", "confidence": 0.9 },
    { "id": "heroic-app-name", "match": { "heroic_app_name": "Cyberpunk 2077" }, "scenario": "heroic-name", "confidence": 0.9 },
    { "id": "heroic-app-source", "match": { "heroic_app_source": "gog" }, "scenario": "heroic-source", "confidence": 0.9 },
    { "id": "lutris-game-uuid", "match": { "lutris_game_uuid": "2f2e8ae4-1d6e-4a0f-9e4c-3c6a1d2b9f10" }, "scenario": "lutris-uuid", "confidence": 0.9 }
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

/// A driver whose rule set is the built-in core pack and [`PACK`].
fn driver() -> Driver {
    let scratch = Scratch::new("launchers");
    let path = scratch.0.join("10-launchers.json");
    std::fs::write(&path, PACK).expect("the pack is written");
    let (rules, rejected) = RuleSet::load(&[scratch.0.clone()]);
    assert!(rejected.is_empty(), "the test pack loads: {rejected:?}");
    let mut driver = Driver::new();
    driver.engine = Engine::new(rules);
    driver
}

/// The desktop entries an event caused the engine to ask for.
fn lookups(outputs: &[Output]) -> Vec<String> {
    commands(outputs)
        .iter()
        .filter_map(|command| match command {
            Command::LookupDesktop { desktop_id } => Some(desktop_id.clone()),
            _ => None,
        })
        .collect()
}

/// Puts one subject with one task carrying `env` into the driver and gives
/// the subject's id. The desktop entries the unit's name suggests are
/// answered as not installed, so that nothing but the task's environment
/// says what the subject is.
fn subject(driver: &mut Driver, unit: &str, pid: u32, env: &[(&str, &str)]) -> String {
    let cgroup = format!("{APP_SLICE}/{unit}");
    let mut outputs = driver.feed(0, unit_appeared(USER, unit, &cgroup));
    let mut at = 1;
    while !lookups(&outputs).is_empty() {
        outputs = driver.feed(at, Event::DesktopInfo { entry: None });
        at += 1;
    }
    driver.feed(
        at,
        task(pid, 1, "game", Some("/usr/bin/game"), &cgroup, env, None),
    );
    id(USER, unit)
}

/// The scenario a subject's profile publishes.
fn scenario(driver: &Driver, subject: &str) -> serde_json::Value {
    driver.profile(subject)["scenario"].clone()
}

#[test]
fn a_umu_id_reaches_the_identity_view() {
    let mut driver = driver();
    let subject = subject(
        &mut driver,
        "app-gnome-org.example.Game-4242.scope",
        500,
        &[("UMU_ID", "umu-1091500")],
    );
    assert_eq!(scenario(&driver, &subject), "umu-run");
    assert_eq!(
        driver.profile(&subject)["evidence"][0]["rule"],
        "io.kleinia.test.launchers/umu-id"
    );
}

#[test]
fn a_game_id_names_an_umu_id_only_with_the_umu_prefix() {
    let mut driver = driver();
    // The umu launcher stamps the same id on `GAMEID` when `UMU_ID` is not
    // set: the prefix is what makes it an umu id.
    let prefixed = subject(
        &mut driver,
        "app-gnome-org.example.Game-4243.scope",
        501,
        &[("GAMEID", "umu-1091500")],
    );
    assert_eq!(scenario(&driver, &prefixed), "umu-run");

    // A `GAMEID` of another launcher names no umu id.
    let plain = subject(
        &mut driver,
        "app-gnome-org.example.Game-4244.scope",
        502,
        &[("GAMEID", "570")],
    );
    assert_ne!(scenario(&driver, &plain), "umu-run");

    // An empty value is no id.
    let empty = subject(
        &mut driver,
        "app-gnome-org.example.Game-4245.scope",
        503,
        &[("UMU_ID", "")],
    );
    assert_ne!(scenario(&driver, &empty), "umu-run");

    // An empty `UMU_ID` leaves the `GAMEID`, which then decides.
    let both = subject(
        &mut driver,
        "app-gnome-org.example.Game-4246.scope",
        504,
        &[("UMU_ID", ""), ("GAMEID", "umu-1091500")],
    );
    assert_eq!(scenario(&driver, &both), "umu-run");
}

#[test]
fn the_store_and_heroic_and_lutris_variables_reach_the_identity_view() {
    let mut driver = driver();
    let cases = [
        ("STORE", "gog", "gog-store", "store"),
        ("HEROIC_APP_NAME", "Cyberpunk 2077", "heroic-name", "heroic-app-name"),
        ("HEROIC_APP_SOURCE", "gog", "heroic-source", "heroic-app-source"),
        (
            "LUTRIS_GAME_UUID",
            "2f2e8ae4-1d6e-4a0f-9e4c-3c6a1d2b9f10",
            "lutris-uuid",
            "lutris-game-uuid",
        ),
    ];
    for (index, (name, value, expected, rule)) in cases.iter().enumerate() {
        let unit = format!("app-gnome-org.example.Game-{}.scope", 4250 + index);
        let subject = subject(&mut driver, &unit, 510 + index as u32, &[(name, value)]);
        assert_eq!(scenario(&driver, &subject), *expected, "{name}");
        assert_eq!(
            driver.profile(&subject)["evidence"][0]["rule"],
            format!("io.kleinia.test.launchers/{rule}"),
            "{name}"
        );
    }
}
