// SPDX-License-Identifier: Apache-2.0
//! Naming a subject after the application its executables belong to.
//!
//! An application started over D-Bus has a unit name like
//! `dbus-:1.1-org.gnome.Nautilus@0.service`, which carries no desktop-entry
//! id, so the subject would stay anonymous. The driver hands the core the
//! applications of executables, built from the AppStream catalogs of the
//! machine, and the core asks it by the file name of the executables its
//! tasks run. Everything else — the rule packs, the events — is the
//! repository's own.

mod support;

use support::{axis, commands, id, task, unit_appeared, Driver};
use wident_core::{Application, Applications};
use wident_model::{Command, DesktopEntry, Event, Manager};

const USER: Manager = Manager::User(1000);
const USER_SLICE: &str = "/user.slice/user-1000.slice/user@1000.service";

/// The applications the tests' catalog knows.
fn applications() -> Applications {
    Applications::new(|executable| {
        let (desktop_id, categories): (&str, &[&str]) = match executable {
            "nautilus" => ("org.gnome.Nautilus", &["GNOME", "GTK", "Utility", "FileManager"]),
            "supergame" => ("org.example.SuperGame", &["Game", "ActionGame"]),
            _ => return None,
        };
        Some(Application {
            desktop_id: desktop_id.to_owned(),
            categories: categories.iter().map(|category| (*category).to_owned()).collect(),
        })
    })
}

fn cgroup(unit: &str) -> String {
    format!("{USER_SLICE}/{unit}")
}

/// A D-Bus activated application is named after the executable its task
/// runs, and its categories are published with the name.
#[test]
fn a_subject_without_a_desktop_entry_is_named_after_its_executable() {
    let unit = "dbus-:1.1-org.gnome.Nautilus@0.service";
    let cgroup = cgroup(unit);
    let mut driver = Driver::new();
    driver.engine.set_applications(applications());
    let outputs = driver.feed(0, unit_appeared(USER, unit, &cgroup));
    assert!(
        !commands(&outputs).iter().any(|command| matches!(command, Command::LookupDesktop { .. })),
        "the name carries no desktop-entry candidate: {:?}",
        commands(&outputs)
    );
    assert_eq!(driver.profile(&id(USER, unit))["identity"]["desktop_id"], serde_json::Value::Null);

    driver.feed(1, task(500, 5, "nautilus", Some("/usr/bin/nautilus"), &cgroup, &[], None));
    let profile = driver.profile(&id(USER, unit));
    assert_eq!(profile["identity"]["desktop_id"], "org.gnome.Nautilus");
    assert_eq!(
        profile["identity"]["desktop_categories"],
        serde_json::json!(["GNOME", "GTK", "Utility", "FileManager"])
    );
    // The executable path itself is never what the catalog is asked for.
    assert_eq!(profile["identity"]["exe"], serde_json::json!(["/usr/bin/nautilus"]));
}

/// The categories the catalog gives the application make a rule that
/// matches a desktop category fire.
#[test]
fn the_categories_of_the_application_reach_a_desktop_category_rule() {
    let unit = "supergame.service";
    let cgroup = cgroup(unit);
    let mut driver = Driver::new();
    driver.engine.set_applications(applications());
    driver.feed(0, unit_appeared(USER, unit, &cgroup));
    driver.feed(1, task(600, 5, "supergame", Some("/usr/bin/supergame"), &cgroup, &[], None));
    let profile = driver.profile(&id(USER, unit));
    assert_eq!(profile["identity"]["desktop_id"], "org.example.SuperGame");
    assert_eq!(profile["identity"]["desktop_categories"], serde_json::json!(["Game", "ActionGame"]));
    assert_eq!(profile["scenario"], "game");
    assert_eq!(axis(&profile, "cpu"), "interactive");
    assert_eq!(axis(&profile, "io"), "latency");
    assert!(
        profile["evidence"]
            .as_array()
            .expect("evidence is a list")
            .iter()
            .any(|entry| entry["rule"] == "io.kleinia.apps.games/desktop-game"),
        "{profile}"
    );
}

/// A desktop entry found under the subject's own name wins over the
/// application of an executable.
#[test]
fn the_desktop_entry_of_the_name_wins() {
    let unit = "app-org.gnome.Nautilus-100.scope";
    let cgroup = format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{unit}");
    let mut driver = Driver::new();
    driver.engine.set_applications(applications());
    let outputs = driver.feed(0, unit_appeared(USER, unit, &cgroup));
    assert_eq!(
        commands(&outputs)
            .iter()
            .filter_map(|command| match command {
                Command::LookupDesktop { desktop_id } => Some(desktop_id.as_str()),
                _ => None,
            })
            .collect::<Vec<&str>>(),
        ["org.gnome.Nautilus"]
    );
    driver.feed(
        1,
        Event::DesktopInfo {
            entry: Some(DesktopEntry {
                desktop_id: "org.gnome.Nautilus".to_owned(),
                categories: vec!["FileManager".to_owned()],
                workload: None,
            }),
        },
    );
    driver.feed(2, task(700, 5, "supergame", Some("/usr/bin/supergame"), &cgroup, &[], None));
    let profile = driver.profile(&id(USER, unit));
    assert_eq!(profile["identity"]["desktop_id"], "org.gnome.Nautilus");
    assert_eq!(profile["identity"]["desktop_categories"], serde_json::json!(["FileManager"]));
}

/// Without a table the core invents nothing: the subject stays anonymous.
#[test]
fn a_core_without_a_table_names_nothing() {
    let unit = "dbus-:1.1-org.gnome.Nautilus@0.service";
    let cgroup = cgroup(unit);
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, unit, &cgroup));
    driver.feed(1, task(500, 5, "nautilus", Some("/usr/bin/nautilus"), &cgroup, &[], None));
    let profile = driver.profile(&id(USER, unit));
    assert_eq!(profile["identity"]["desktop_id"], serde_json::Value::Null);
    assert_eq!(profile["identity"]["desktop_categories"], serde_json::json!([]));
}
