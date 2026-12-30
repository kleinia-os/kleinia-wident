// SPDX-License-Identifier: Apache-2.0
//! The entry points of the engine that do not take an event: looking a name
//! up without runtime evidence, exchanging the rule set, and what an engine
//! that has seen nothing reports.

mod support;

use support::{axis, changed, id, key_values, revision, rules, system_changes, task, task_seen, unit_appeared, Driver, MS};
use wident_core::{Counts, Engine, Output};
use wident_model::{
    AgentClass, Attention, AttentionState, AxisState, Axes, CpuNeed, Devices, Event, Evidence, EvidenceKind,
    IoNeed, Launch, Manager, MemNeed, PressureScope, Resource,
};
use wident_rules::{RuleSet, View};

const SYSTEM: Manager = Manager::System;
const SESSION: &str = "session-2.scope";
const SESSION_CGROUP: &str = "/user.slice/user-1000.slice/session-2.scope";

fn axis_state<T: Copy + std::fmt::Debug + PartialEq>(value: T, confidence: f64, source: &str) -> AxisState<T> {
    AxisState {
        value: Some(value),
        confidence,
        source: Some(source.to_owned()),
        stable_ms: 0,
    }
}

#[test]
fn resolve_reads_the_name_rules_and_nothing_else() {
    let engine = Engine::new(rules());
    let mut view = View::new();
    view.set("steam_appid", ["730"]);
    view.set("exe", ["/games/cs2/cs2.sh", "/games/cs2/cs2"]);
    view.set("comm", ["cs2"]);

    let profile = engine.resolve(&view);
    assert_eq!(profile.schema, wident_model::SCHEMA_VERSION);
    assert_eq!(profile.unit, "", "no subject is named");
    assert_eq!(profile.identity.launch, None, "the view names no launch class");
    assert_eq!(profile.identity.desktop_id, None, "the view names no desktop entry");
    assert_eq!(profile.identity.desktop_categories, Vec::<String>::new());
    assert_eq!(profile.identity.exe, ["/games/cs2/cs2", "/games/cs2/cs2.sh"], "sorted");
    assert_eq!(profile.identity.exe_count, 2);
    assert_eq!(profile.identity.names, ["cs2"]);
    assert_eq!(profile.identity.names_count, 1);
    assert_eq!(profile.identity.flatpak_id, None);
    assert_eq!(profile.identity.steam_appid.as_deref(), Some("730"));
    assert_eq!(profile.identity.rpm, None);
    assert_eq!(profile.identity.agent_class, None);
    assert_eq!(
        profile.attention,
        AttentionState {
            state: Attention::Unknown,
            fullscreen: false
        }
    );
    assert_eq!(
        profile.axes,
        Axes {
            cpu: axis_state(CpuNeed::Interactive, 0.95, "io.kleinia.apps.games/steam-game"),
            io: axis_state(IoNeed::Latency, 0.95, "io.kleinia.apps.games/steam-game"),
            mem: axis_state(MemNeed::Stable, 0.95, "io.kleinia.apps.games/steam-game"),
        }
    );
    assert_eq!(
        profile.devices,
        Devices {
            gpu: None,
            audio: None
        }
    );
    assert_eq!(profile.scenario.as_deref(), Some("game"), "the scenario is the rule's");
    assert_eq!(profile.stable_ms, 0);
    assert_eq!(
        profile.cgroup, None,
        "the view names no running subject, so there is no cgroup to publish"
    );
    assert_eq!(
        profile.revision,
        engine.system_state(0).revision,
        "a lookup carries the change counter as it stands"
    );
    assert_eq!(
        profile.evidence,
        [Evidence {
            kind: EvidenceKind::Name,
            rule: "io.kleinia.apps.games/steam-game".to_owned(),
            confidence: 0.95,
            lanes: vec!["cpu".to_owned(), "io".to_owned(), "mem".to_owned()]
        }]
    );
    // The lookup changes nothing in the engine.
    assert_eq!(engine.counts(), Counts {
        subjects: 0,
        tasks: 0
    });
}

#[test]
fn resolve_follows_every_identity_attribute_of_the_view() {
    let engine = Engine::new(rules());

    // A Steam game: known by its application id, whatever else it is.
    let mut view = View::new();
    view.set("launch", ["user-app"]);
    view.set("steam_appid", ["730"]);
    let profile = engine.resolve(&view);
    assert_eq!(profile.identity.launch, Some(Launch::UserApp));
    assert_eq!(profile.identity.steam_appid.as_deref(), Some("730"));
    assert_eq!(profile.axes.cpu, axis_state(CpuNeed::Interactive, 0.95, "io.kleinia.apps.games/steam-game"));
    assert_eq!(profile.axes.io, axis_state(IoNeed::Latency, 0.95, "io.kleinia.apps.games/steam-game"));
    assert_eq!(profile.axes.mem, axis_state(MemNeed::Stable, 0.95, "io.kleinia.apps.games/steam-game"));
    assert_eq!(profile.scenario.as_deref(), Some("game"), "the scenario is the rule's");
    assert_eq!(profile.evidence[0].lanes, ["cpu", "io", "mem"]);

    // Everything the identity can carry.
    let mut view = View::new();
    view.set("launch", ["flatpak"]);
    view.set("desktop_id", ["org.mozilla.firefox"]);
    view.set("desktop_category", ["GNOME", "GTK", "WebBrowser"]);
    view.set("flatpak_id", ["org.mozilla.firefox"]);
    view.set("rpm", ["firefox"]);
    view.set("agent_class", ["sys"]);
    view.set("unit", ["app-flatpak-org.mozilla.firefox-4242.scope"]);
    let profile = engine.resolve(&view);
    assert_eq!(profile.identity.launch, Some(Launch::Flatpak));
    assert_eq!(profile.identity.desktop_id.as_deref(), Some("org.mozilla.firefox"));
    assert_eq!(
        profile.identity.desktop_categories,
        ["GNOME", "GTK", "WebBrowser"],
        "in the sorted order of a view"
    );
    assert_eq!(profile.identity.flatpak_id.as_deref(), Some("org.mozilla.firefox"));
    assert_eq!(profile.identity.rpm.as_deref(), Some("firefox"));
    assert_eq!(profile.identity.agent_class, Some(AgentClass::Sys));
    assert_eq!(profile.identity.exe_count, 0);
    // The system agent rule is the only name rule that matches.
    assert_eq!(profile.axes.cpu, axis_state(CpuNeed::Background, 0.7, "io.kleinia.apps.system/sys-agent"));
    assert_eq!(profile.axes.io, AxisState::unknown());

    // A launch value that is not a launch class is none.
    let mut view = View::new();
    view.set("launch", ["turbo"]);
    view.set("agent_class", ["root"]);
    assert_eq!(engine.resolve(&view).identity.launch, None);
    assert_eq!(engine.resolve(&view).identity.agent_class, None);
}

#[test]
fn resolve_without_a_matching_name_rule_is_unknown_all_over() {
    let engine = Engine::new(rules());
    let mut view = View::new();
    // Behaviour is not identity: a lookup cannot use it.
    view.set("cpu.cores", ["multi"]);
    view.set("attention", ["focused"]);
    let profile = engine.resolve(&view);
    assert_eq!(profile.identity.launch, None);
    assert!(profile.evidence.is_empty());
    assert_eq!(profile.axes.cpu, AxisState::unknown());
    assert_eq!(profile.axes.io, AxisState::unknown());
    assert_eq!(profile.axes.mem, AxisState::unknown());

    // A rule that concludes only a scenario contributes no lane.
    let mut view = View::new();
    view.set("comm", ["ollama"]);
    let profile = engine.resolve(&view);
    assert_eq!(profile.axes.cpu, AxisState::unknown());
    assert_eq!(profile.scenario.as_deref(), Some("inference"), "a rule may conclude a scenario alone");
    assert!(profile.evidence.is_empty());
}

#[test]
fn resolve_cuts_the_lists_like_a_profile_does() {
    let engine = Engine::new(rules());
    let mut view = View::new();
    for number in 0..20 {
        view.add("comm", &format!("worker-{number:02}"));
        view.add("exe", &format!("/opt/{number:02}/bin"));
    }
    view.set("steam_appid", ["730"]);
    let profile = engine.resolve(&view);
    assert_eq!(profile.identity.names.len(), wident_model::Identity::LIST_CAP);
    assert_eq!(profile.identity.names_count, 20);
    assert_eq!(profile.identity.exe.len(), wident_model::Identity::LIST_CAP);
    assert_eq!(profile.identity.exe_count, 20);
    assert_eq!(profile.identity.names[0], "worker-00");
    assert_eq!(profile.identity.names[15], "worker-15");
}

#[test]
fn a_subject_profile_names_its_cgroup_under_the_mount_point_of_cgroup2() {
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, SESSION, SESSION_CGROUP));
    driver.advance(200);
    assert_eq!(
        driver.profile(SESSION)["cgroup"],
        "/sys/fs/cgroup/user.slice/user-1000.slice/session-2.scope",
        "the absolute path the schedmgr loaders take, prefixed with the mount point of cgroup2"
    );

    // A machine that mounts cgroup2 elsewhere is answered for with its own
    // mount point, which is the one its counters are read from.
    driver.engine.set_cgroup_root(std::path::PathBuf::from("/mnt/cgroup2"));
    assert_eq!(
        driver.profile(SESSION)["cgroup"],
        "/mnt/cgroup2/user.slice/user-1000.slice/session-2.scope"
    );
}

#[test]
fn the_change_counter_only_moves_forward() {
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, SESSION, SESSION_CGROUP));
    let first = revision(&driver.profile(SESSION));
    assert!(first >= 1, "the profile of a subject that was announced carries a change");
    assert_eq!(
        revision(&driver.profile(SESSION)),
        first,
        "reading the profile again is not a change"
    );

    // A task that makes the subject another one changes what is published.
    let outputs = driver.feed(1, task_seen(5001, 7, "make", SESSION_CGROUP));
    driver.advance(200);
    assert_eq!(changed(&outputs), [SESSION], "the profile was announced anew");
    let after_task = revision(&driver.profile(SESSION));
    assert!(
        after_task > first,
        "the change after {first} carries a number above it, not {after_task}"
    );
}

#[test]
fn the_system_state_carries_the_change_counter_of_the_moment_it_was_computed() {
    const USER: Manager = Manager::User(1000);
    let game = "app-gnome-cs2-4242.scope";
    let cgroup = format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{game}");
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, game, &cgroup));
    driver.feed(1, task(4242, 9, "cs2", Some("/games/cs2"), &cgroup, &[("SteamAppId", "730")], None));
    driver.feed(100, support::focus(1000, 4242, true));
    driver.advance(2000);
    let before = revision(&driver.state(2000));

    // The scenario of the focused subject becomes the dominant one once it
    // has dwelt long enough: that is a `SystemChanged`.
    let outputs = driver.advance(3100);
    assert_eq!(system_changes(&outputs), 1);
    let announced = revision(&driver.state(3100));
    assert!(
        announced > before,
        "the state after the change carries a number above {before}, not {announced}"
    );
    assert!(
        revision(&driver.state(9000)) >= announced,
        "a state asked for later is never below the change that came before it"
    );
}

#[test]
fn a_new_engine_has_seen_nothing() {
    let mut engine = Engine::new(rules());
    assert!(engine.subjects().is_empty());
    assert_eq!(engine.counts(), Counts {
        subjects: 0,
        tasks: 0
    });
    assert_eq!(engine.next_deadline_us(), None);
    assert_eq!(engine.due_timers(1_000_000), (0, Vec::new()));
    assert!(engine.profile("docker.service").is_none());
    assert!(engine.source_status().is_empty());

    let state = engine.system_state(0);
    assert_eq!(state.schema, wident_model::SCHEMA_VERSION);
    assert_eq!(state.dominant, None);
    assert_eq!(state.focus, None);
    assert_eq!((state.subjects, state.tasks), (0, 0));
    assert!(state.sources.is_empty());
    assert_eq!(state.rules.builtin_only, false, "the packs of the repository are loaded");
    assert_eq!(
        state.rules.loaded,
        ["io.kleinia.core", "io.kleinia.apps.dev", "io.kleinia.apps.games", "io.kleinia.apps.launchers", "io.kleinia.apps.system"]
    );
    assert!(state.rules.rejected.is_empty());
    assert_eq!(engine.rules().timing().system_dwell_ms, 3000);
}

#[test]
fn replacing_the_rules_keeps_the_subjects_and_announces_the_system_once() {
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, SESSION, SESSION_CGROUP));
    driver.feed(1, task_seen(5001, 7, "make", SESSION_CGROUP));
    driver.advance(201);
    assert_eq!(driver.engine.next_deadline_us(), None);
    let before = driver.profile(SESSION);
    assert_eq!(before["scenario"], "build");
    assert_eq!(axis(&before, "cpu"), "throughput");
    assert_eq!(axis(&before, "io"), "latency");

    // Only the built-in pack stays. It knows neither `build` nor the name
    // rule that concluded it.
    let (builtin, rejected) = RuleSet::builtin();
    assert!(rejected.is_empty());
    assert!(!builtin.has_scenario("build"));
    let outputs = driver.engine.replace_rules(2000 * MS, builtin);
    assert_eq!(outputs.len(), 1, "{outputs:?}");
    assert!(matches!(outputs[0], Output::SystemChanged));
    assert!(driver.trace.iter().rev().skip(1).all(|line| !line.contains("SystemChanged")));

    // Subjects, tasks and published values are kept.
    assert_eq!(driver.engine.subjects(), [SESSION]);
    assert_eq!(driver.engine.counts().tasks, 1);
    let kept = driver.profile(SESSION);
    assert_eq!(key_values(&kept), key_values(&before));
    assert_eq!(
        driver.engine.next_deadline_us(),
        Some(5000 * MS),
        "the sleeping subject is woken when what the new rules propose falls due"
    );

    // The state reports the rule set in effect.
    let state = driver.state(2000);
    assert_eq!(state["rules"]["builtin_only"], true);
    assert_eq!(state["rules"]["loaded"], serde_json::json!(["io.kleinia.core"]));
    assert_eq!(driver.engine.rules().packs().len(), 1);
    assert_eq!(driver.engine.rules().timing().quiet_ms, 3000);

    // Under the new rules nothing names the workload. Replacing the rule set
    // re-evaluated the subject, so the quiet period of what the behaviour
    // rules see dates from then; the values published before stay until it
    // is over.
    let outputs = driver.feed(2100, Event::Pressure {
        scope: PressureScope::Subject {
            manager: SYSTEM,
            unit: SESSION.to_owned(),
            resource: Resource::Cpu,
        },
    });
    assert_eq!(changed(&outputs).len(), 0);
    assert_eq!(driver.profile(SESSION)["scenario"], "build");
    let outputs = driver.advance(4999);
    assert!(changed(&outputs).is_empty());
    assert_eq!(driver.profile(SESSION)["scenario"], "build");
    let outputs = driver.advance(5000);
    assert_eq!(changed(&outputs), [SESSION]);
    let after = driver.profile(SESSION);
    assert_eq!(after["scenario"], serde_json::Value::Null);
    assert_eq!(axis(&after, "cpu"), "idle");
    assert_eq!(axis(&after, "io"), "none");
    assert_eq!(axis(&after, "mem"), "stable");
    assert_eq!(
        after["evidence"],
        serde_json::json!([
            {"kind": "fallback", "rule": "io.kleinia.core/cpu-idle", "confidence": 0.9, "lanes": ["cpu"]},
            {"kind": "fallback", "rule": "io.kleinia.core/io-none", "confidence": 0.9, "lanes": ["io"]},
            {"kind": "fallback", "rule": "io.kleinia.core/mem-stable", "confidence": 0.5, "lanes": ["mem"]}
        ])
    );
    assert_eq!(system_changes(&outputs), 0, "a profile is not the system-wide state");
}

#[test]
fn replacing_the_rules_while_a_dominant_scenario_is_pending_announces_once() {
    const USER: Manager = Manager::User(1000);
    let game = "app-gnome-cs2-4242.scope";
    let cgroup = format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{game}");
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, game, &cgroup));
    driver.feed(1, task(4242, 9, "cs2", Some("/games/cs2"), &cgroup, &[("SteamAppId", "730")], None));
    driver.feed(100, support::focus(1000, 4242, true));
    driver.advance(2000);
    assert_eq!(driver.engine.next_deadline_us(), Some(3100 * MS), "the dwell is waited for");

    let outputs = driver.engine.replace_rules(2500 * MS, rules());
    assert_eq!(outputs.len(), 1);
    assert!(matches!(outputs[0], Output::SystemChanged));
    // The dwell goes on undisturbed.
    assert_eq!(driver.engine.next_deadline_us(), Some(3100 * MS));
    let outputs = driver.advance(3100);
    assert_eq!(system_changes(&outputs), 1);
    assert_eq!(
        driver.state(3100)["dominant"],
        serde_json::json!({"scenario": "game", "unit": id(USER, game), "stable_ms": 3099})
    );
}
