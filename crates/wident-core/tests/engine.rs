// SPDX-License-Identifier: Apache-2.0
//! The engine on the events that do not concern identity or rules: how
//! subjects and tasks come and go, what reconciles the task table, what
//! attention, audio and agents say about a subject, and when a profile is
//! announced at all.

mod support;

use support::{
    agents, axis, audio, audio_of, audio_removed, changed, commands, focus, gpu_render, id, key_values, sample,
    system_changes, task, task_seen, unit_appeared, watches, windows, Driver, Growth, MS, UNKNOWN,
};
use wident_core::Output;
use wident_model::{
    AgentClass, AudioDirection, AudioState, Command, CgroupStat, Event, GpuCounters, Manager, PressureScope,
    Resource, Source, SourceHealth, TaskId,
};

const SYSTEM: Manager = Manager::System;
const USER: Manager = Manager::User(1000);
const APP_SLICE: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice";
const OUTER: &str = "session-2.scope";
const OUTER_CGROUP: &str = "/user.slice/user-1000.slice/session-2.scope";
const INNER: &str = "app-gnome-inner-10.scope";
const INNER_CGROUP: &str = "/user.slice/user-1000.slice/session-2.scope/inner/app-gnome-inner-10.scope";
const STILL: Growth = Growth::STILL;

fn task_id(pid: u32, start_ticks: u64) -> TaskId {
    TaskId {
        pid,
        start_ticks,
    }
}

fn inspect_requests(outputs: &[Output]) -> Vec<Vec<u32>> {
    commands(outputs)
        .iter()
        .filter_map(|command| match command {
            Command::InspectPids { pids } => Some(pids.clone()),
            _ => None,
        })
        .collect()
}

fn sample_requests(outputs: &[Output]) -> usize {
    commands(outputs)
        .iter()
        .filter(|command| matches!(command, Command::Sample { .. }))
        .count()
}

#[test]
fn a_unit_appears_with_its_requests_and_ends_with_its_release() {
    let mut driver = Driver::new();
    assert_eq!(driver.engine.counts(), wident_core::Counts {
        subjects: 0,
        tasks: 0
    });
    let outputs = driver.feed(0, unit_appeared(SYSTEM, "postgresql-14.service", "/system.slice/postgresql-14.service"));
    let requests: Vec<String> = commands(&outputs)
        .iter()
        .map(|command| command.name().to_owned())
        .collect();
    assert_eq!(requests, ["list_tasks", "watch_pressure", "watch_pressure", "watch_pressure", "sample"]);
    let armed: Vec<Resource> = commands(&outputs)
        .iter()
        .filter_map(|command| match command {
            Command::WatchPressure {
                scope: PressureScope::Subject { manager, unit, resource },
            } => {
                assert_eq!((*manager, unit.as_str()), (SYSTEM, "postgresql-14.service"));
                Some(*resource)
            }
            _ => None,
        })
        .collect();
    assert_eq!(armed, RESOURCES_ORDER);
    assert_eq!(changed(&outputs), ["postgresql-14.service"], "a new subject is announced");
    assert_eq!(driver.engine.subjects(), ["postgresql-14.service"]);
    assert_eq!(driver.engine.counts().subjects, 1);

    let outputs = driver.feed(1, Event::UnitRemoved {
        manager: SYSTEM,
        unit: "postgresql-14.service".to_owned(),
    });
    assert!(matches!(outputs[0], Output::SubjectRemoved { ref unit } if unit == "postgresql-14.service"));
    assert_eq!(outputs.len(), 4);
    let disarmed: Vec<Resource> = commands(&outputs)
        .iter()
        .filter_map(|command| match command {
            Command::UnwatchPressure {
                scope: PressureScope::Subject { resource, .. },
            } => Some(*resource),
            _ => None,
        })
        .collect();
    assert_eq!(disarmed, RESOURCES_ORDER);
    assert!(driver.engine.profile("postgresql-14.service").is_none());
    assert_eq!(driver.engine.counts().subjects, 0);
    assert_eq!(driver.engine.next_deadline_us(), None, "its timer went with it");

    // A unit that was never tracked ends silently.
    let outputs = driver.feed(2, Event::UnitRemoved {
        manager: SYSTEM,
        unit: "never-seen.service".to_owned(),
    });
    assert!(outputs.is_empty());
}

const RESOURCES_ORDER: [Resource; 3] = [Resource::Cpu, Resource::Memory, Resource::Io];

#[test]
fn a_task_belongs_to_the_deepest_subject_whose_cgroup_contains_its_own() {
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    driver.feed(0, unit_appeared(USER, INNER, INNER_CGROUP));

    driver.feed(1, task_seen(11, 1, "bash", OUTER_CGROUP));
    driver.feed(2, task_seen(12, 1, "inner", INNER_CGROUP));
    driver.feed(3, task_seen(13, 1, "deeper", &format!("{INNER_CGROUP}/nested")));
    // No subject contains this cgroup: the task is dropped, not kept around.
    driver.feed(4, task_seen(14, 1, "stray", "/user.slice/user-1000.slice/session-2.scope-ish"));
    driver.feed(5, task_seen(15, 1, "elsewhere", "/user.slice/user-1000.slice/session-20.scope"));
    assert_eq!(driver.engine.counts().tasks, 3);
    assert_eq!(driver.profile(OUTER)["identity"]["names"], serde_json::json!(["bash"]));
    assert_eq!(driver.profile(&id(USER, INNER))["identity"]["names"], serde_json::json!(["deeper", "inner"]));

    // A task leaves: the subject it belonged to is told so at once, and
    // asked for nothing, since what left cannot have made it busy.
    let outputs = driver.feed(6, Event::TaskGone { task: task_id(12, 1) });
    assert!(sampled_units(&outputs).is_empty(), "{outputs:?}");
    assert_eq!(driver.profile(&id(USER, INNER))["identity"]["names"], serde_json::json!(["deeper"]));
    assert_eq!(driver.engine.counts().tasks, 2);
    // A task that was never seen cannot leave.
    let outputs = driver.feed(7, Event::TaskGone { task: task_id(12, 1) });
    assert!(outputs.is_empty());

    // The nested subject goes away: its tasks go with it, the outer one is
    // not handed what no longer has a home.
    driver.feed(8, Event::UnitRemoved {
        manager: USER,
        unit: INNER.to_owned(),
    });
    assert_eq!(driver.engine.counts().tasks, 1);
    assert_eq!(driver.profile(OUTER)["identity"]["names"], serde_json::json!(["bash"]));
}

#[test]
fn a_recycled_pid_replaces_the_earlier_task_wherever_it_lives_now() {
    let other_cgroup = "/user.slice/user-1000.slice/session-3.scope";
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    driver.feed(0, unit_appeared(SYSTEM, "session-3.scope", other_cgroup));
    driver.feed(1, task_seen(100, 1, "first", OUTER_CGROUP));

    // The same pid with another start time is another process.
    driver.feed(2, task_seen(100, 2, "second", other_cgroup));
    assert_eq!(driver.engine.counts().tasks, 1);
    assert_eq!(driver.profile(OUTER)["identity"]["names"], serde_json::json!([]));
    assert_eq!(driver.profile("session-3.scope")["identity"]["names"], serde_json::json!(["second"]));

    // The same process seen again after an exec replaces its record where
    // it is.
    driver.feed(3, task(100, 2, "third", Some("/usr/bin/third"), other_cgroup, &[], Some("third --flag")));
    assert_eq!(driver.engine.counts().tasks, 1);
    assert_eq!(driver.profile("session-3.scope")["identity"]["names"], serde_json::json!(["third"]));
    assert_eq!(driver.profile("session-3.scope")["identity"]["exe"], serde_json::json!(["/usr/bin/third"]));
    // Back on the ramp: the last reading is less than an interval old, so
    // the next one is due one interval after it.
    assert_eq!(driver.engine.next_deadline_us(), Some(100_000));
    assert!(!driver.profile("session-3.scope").to_string().contains("--flag"));
}

#[test]
fn a_task_list_reconciles_the_task_table() {
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    driver.feed(1, task_seen(5, 1, "known", OUTER_CGROUP));
    assert_eq!(driver.engine.counts().tasks, 1);

    // A pid the table does not know is asked for; a known one is left alone.
    let outputs = driver.feed(100, Event::TaskList {
        manager: SYSTEM,
        unit: OUTER.to_owned(),
        pids: vec![5, 7],
    });
    assert_eq!(inspect_requests(&outputs), [vec![7]]);
    assert_eq!(driver.engine.counts().tasks, 1, "nothing is deleted while it is listed");
    // Asking twice in a row changes nothing.
    let outputs = driver.feed(100, Event::TaskList {
        manager: SYSTEM,
        unit: OUTER.to_owned(),
        pids: vec![5, 7],
    });
    assert!(inspect_requests(&outputs).is_empty(), "the pid was asked for already");
    assert!(outputs.is_empty());

    // The known task is no longer listed: it is gone, and the subject's
    // profile says so. The answer is not a reason to read again: the
    // cadence provides the next sample.
    driver.feed(200, Event::TaskList {
        manager: SYSTEM,
        unit: OUTER.to_owned(),
        pids: vec![7],
    });
    assert_eq!(driver.engine.counts().tasks, 0);
    assert_eq!(sample_requests(&driver.last), 0, "an answer to a request of the core asks for nothing: {:?}", driver.last);
    assert_eq!(driver.profile(OUTER)["identity"]["names"], serde_json::json!([]));

    // The report about pid 7 makes it a task of the subject.
    driver.feed(300, task_seen(7, 3, "late", OUTER_CGROUP));
    assert_eq!(driver.engine.counts().tasks, 1);
    let outputs = driver.feed(301, Event::TaskList {
        manager: SYSTEM,
        unit: OUTER.to_owned(),
        pids: vec![7],
    });
    assert!(outputs.is_empty(), "everything is in step");

    // Listed in another subject's cgroup while the table has it here: the
    // process moved and nothing said so. It is read again, and the reading
    // moves it.
    driver.feed(302, unit_appeared(SYSTEM, "session-3.scope", "/user.slice/user-1000.slice/session-3.scope"));
    let outputs = driver.feed(303, Event::TaskList {
        manager: SYSTEM,
        unit: "session-3.scope".to_owned(),
        pids: vec![7],
    });
    assert_eq!(inspect_requests(&outputs), [vec![7]]);
    assert_eq!(driver.profile(OUTER)["identity"]["names"], serde_json::json!(["late"]), "until the reading says so");
    driver.feed(304, task_seen(7, 3, "late", "/user.slice/user-1000.slice/session-3.scope"));
    assert_eq!(driver.profile(OUTER)["identity"]["names"], serde_json::json!([]));
    assert_eq!(driver.profile("session-3.scope")["identity"]["names"], serde_json::json!(["late"]));
    // Asking again within the retry interval is not asking again.
    let outputs = driver.feed(305, Event::TaskList {
        manager: SYSTEM,
        unit: "session-3.scope".to_owned(),
        pids: vec![7],
    });
    assert!(outputs.is_empty(), "everything is in step: {outputs:?}");

    // A task list for a unit that is not tracked is ignored.
    let outputs = driver.feed(306, Event::TaskList {
        manager: SYSTEM,
        unit: "nope.scope".to_owned(),
        pids: vec![99],
    });
    assert!(outputs.is_empty());
}

#[test]
fn a_pid_that_is_never_reported_is_asked_for_again() {
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    let list = || Event::TaskList {
        manager: SYSTEM,
        unit: OUTER.to_owned(),
        pids: vec![42],
    };
    assert_eq!(inspect_requests(&driver.feed(0, list())), [vec![42]]);
    assert!(inspect_requests(&driver.feed(900, list())).is_empty(), "asked for less than a second ago");
    // The source skips a pid that no longer exists without saying so. A
    // later process with the same pid must not be ignored for good.
    assert_eq!(inspect_requests(&driver.feed(1000, list())), [vec![42]]);

    // The stream of process events lost messages: what was asked for is
    // asked for again.
    driver.feed(1001, Event::Resync {});
    assert_eq!(inspect_requests(&driver.feed(1002, list())), [vec![42]]);
    // Once the pid is reported, or gone, it is not waited for any more.
    driver.feed(1003, Event::TaskGone { task: task_id(42, 1) });
    assert_eq!(inspect_requests(&driver.feed(1004, list())), [vec![42]]);
    driver.feed(1005, task_seen(42, 2, "recycled", OUTER_CGROUP));
    assert!(inspect_requests(&driver.feed(1006, list())).is_empty());
}

#[test]
fn a_sample_that_carries_a_task_list_reconciles_with_it() {
    let mut driver = Driver::manual();
    driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    driver.feed(1, task_seen(5, 1, "known", OUTER_CGROUP));
    let outputs = driver.feed(100, Event::Sample {
        manager: SYSTEM,
        unit: OUTER.to_owned(),
        stat: STILL.stat(100 * MS),
        pids: Some(vec![7]),
    });
    assert_eq!(inspect_requests(&outputs), [vec![7]]);
    assert_eq!(driver.engine.counts().tasks, 0, "pid 5 is no longer in the cgroup");
    assert_eq!(sample_requests(&outputs), 0, "the task list came with a reading: nothing is read again");
}

#[test]
fn a_resync_asks_for_the_task_list_of_every_subject() {
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    driver.feed(0, unit_appeared(SYSTEM, "cron.service", "/system.slice/cron.service"));
    driver.feed(0, unit_appeared(USER, "pipewire.service", "/user.slice/user-1000.slice/user@1000.service/pipewire.service"));
    let outputs = driver.feed(1, Event::Resync {});
    let lists: Vec<String> = commands(&outputs)
        .iter()
        .filter_map(|command| match command {
            Command::ListTasks { unit, .. } => Some(unit.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(lists, ["cron.service", "session-2.scope", "pipewire.service"]);
}

#[test]
fn a_manager_that_went_down_ends_all_of_its_subjects() {
    let mut driver = Driver::new();
    driver.feed(0, Event::ManagerUp { manager: SYSTEM });
    driver.feed(0, Event::ManagerUp { manager: USER });
    driver.feed(1, unit_appeared(SYSTEM, "cron.service", "/system.slice/cron.service"));
    driver.feed(1, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    driver.feed(1, task_seen(5, 1, "bash", OUTER_CGROUP));
    let scope = "app-gnome-x-1.scope";
    let cgroup = format!("{APP_SLICE}/{scope}");
    driver.feed(1, unit_appeared(USER, scope, &cgroup));
    driver.feed(1, task_seen(6, 1, "x", &cgroup));

    let outputs = driver.feed(2, Event::ManagerDown { manager: SYSTEM });
    let removed: Vec<&str> = outputs
        .iter()
        .filter_map(|output| match output {
            Output::SubjectRemoved { unit } => Some(unit.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(removed, ["cron.service", "session-2.scope"]);
    assert_eq!(outputs.len(), 2 + 2 * 3, "one release and three disarmed triggers each");
    assert!(outputs.iter().all(|output| !matches!(output, Output::SystemChanged)));
    assert_eq!(driver.engine.subjects(), [id(USER, scope)]);
    assert_eq!(driver.engine.counts().tasks, 1, "the user's task stays, the system's tasks went with their subjects");

    let outputs = driver.feed(3, Event::ManagerDown { manager: SYSTEM });
    assert!(outputs.is_empty(), "it had nothing left");
    driver.feed(4, Event::ManagerDown { manager: USER });
    assert!(driver.engine.subjects().is_empty());
    assert_eq!(driver.engine.counts().tasks, 0);
}

#[test]
fn a_restart_of_a_unit_leaves_nothing_of_the_earlier_subject() {
    let unit = "app-gnome-org.example.Build-50.scope";
    let cgroup = format!("{APP_SLICE}/{unit}");
    let id = id(USER, unit);
    let mut driver = Driver::manual();
    driver.feed(0, unit_appeared(USER, unit, &cgroup));
    driver.feed(1, task_seen(50, 4, "make", &cgroup));
    driver.feed(1, task_seen(51, 4, "gcc", &cgroup));
    let base = CgroupStat {
        cpu_usage_usec: 5_000_000,
        ..STILL.stat(0)
    };
    driver.feed(1, sample(USER, unit, base));
    let outputs = driver.advance(101);
    assert!(commands(&outputs).iter().any(|command| matches!(command, Command::RefreshGpuFds { .. })));
    driver.feed(102, gpu_render(50, 4, 0, 1));
    // The other task holds no descriptor; with that the scan is complete.
    driver.feed(103, Event::GpuGone { task: task_id(51, 4) });
    driver.feed(1102, gpu_render(50, 4, 900_000_000, 1));
    driver.feed(2001, sample(USER, unit, CgroupStat {
        cpu_usage_usec: 6_000_000,
        ..base
    }));
    let before = driver.profile(&id);
    assert_eq!(axis(&before, "cpu"), "throughput");
    assert_eq!(axis(&before, "io"), "latency");
    assert_eq!(axis(&before, "mem"), "stable");
    assert_eq!(before["scenario"], "build");
    assert_eq!(before["identity"]["names"], serde_json::json!(["gcc", "make"]));
    assert_eq!(before["devices"]["gpu"]["render"], 0.9);
    assert_eq!(driver.engine.counts().tasks, 2);

    // The unit appears again: it is a new subject, not the old one changed.
    let outputs = driver.feed(2500, unit_appeared(USER, unit, &cgroup));
    // (Timers that were due before the unit appeared again fired first.)
    let requests: Vec<&str> = commands(&outputs).iter().map(|command| command.name()).collect();
    let count = requests.len();
    assert_eq!(&requests[count - 5..], ["list_tasks", "watch_pressure", "watch_pressure", "watch_pressure", "sample"]);
    assert!(outputs.iter().any(|output| matches!(output, Output::ProfileChanged { .. })));
    let after = driver.profile(&id);
    for lane in ["cpu", "io", "mem"] {
        assert_eq!(axis(&after, lane), UNKNOWN, "{lane}");
    }
    assert_eq!(after["scenario"], serde_json::Value::Null);
    assert_eq!(after["identity"]["names"], serde_json::json!([]));
    assert_eq!(after["identity"]["names_count"], 0);
    assert_eq!(after["devices"]["gpu"], serde_json::Value::Null, "no scan of the new subject completed");
    assert_eq!(after["evidence"], serde_json::json!([]));
    assert_eq!(after["stable_ms"], 0);
    assert_eq!(driver.engine.counts().tasks, 0, "the old tasks are forgotten and found again by the task list");

    // The counters start from the first reading after the restart. Had the
    // earlier baseline survived, this reading a second after it would be the
    // second of an idle pair and the subject would be idle by now.
    driver.feed(2500, sample(USER, unit, base));
    driver.feed(3500, sample(USER, unit, base));
    assert_eq!(axis(&driver.profile(&id), "cpu"), UNKNOWN, "the first rate is measured from the reading after the restart");
    driver.feed(4501, sample(USER, unit, base));
    assert_eq!(axis(&driver.profile(&id), "cpu"), "idle");
}

#[test]
fn profile_changed_is_emitted_only_for_a_published_value() {
    let unit = "app-gnome-play-4242.scope";
    let cgroup = format!("{APP_SLICE}/{unit}");
    let id = id(USER, unit);
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, unit, &cgroup));
    assert_eq!(driver.profiles.len(), 1, "a new subject is announced once");

    // Executables and names are not published values.
    let outputs = driver.feed(1, task_seen(4242, 9, "play", &cgroup));
    assert!(changed(&outputs).is_empty());
    assert_eq!(driver.profile(&id)["identity"]["names"], serde_json::json!(["play"]));

    // The first tick asks which descriptors the task holds; the answer
    // completes the scan and the GPU shows up in the devices.
    let outputs = driver.advance(102);
    assert!(commands(&outputs).iter().any(|command| matches!(command, Command::RefreshGpuFds { tasks } if tasks == &[task_id(4242, 9)])));
    assert_eq!(driver.profile(&id)["devices"]["gpu"], serde_json::Value::Null, "the scan has not completed");
    let outputs = driver.feed(110, gpu_render(4242, 9, 0, 1));
    assert!(changed(&outputs).is_empty());
    assert_eq!(driver.profile(&id)["devices"]["gpu"], serde_json::json!({"render": 0.0, "decode": 0.0, "compute": 0.0}));
    // The engine keeps reading the counters of a task that holds descriptors.
    let outputs = driver.advance(300);
    assert!(commands(&outputs).iter().any(|command| matches!(command, Command::SampleGpu { tasks } if tasks == &[task_id(4242, 9)])));

    // What the counters say settles, and is announced once for all lanes.
    let outputs = driver.advance(1300);
    assert_eq!(changed(&outputs), [id.as_str()]);
    assert_eq!(driver.engine.next_deadline_us(), None, "then the subject sleeps");
    let settled = driver.profiles.len();
    // Time passing and `stable_ms` growing announce nothing. A profile
    // speaks as of the engine's last input, which keeps its age at zero
    // while nothing arrives.
    let outputs = driver.advance(1200);
    assert!(outputs.is_empty(), "an asleep subject has no timer");
    assert_eq!(driver.profile(&id)["stable_ms"], 0);
    assert_eq!(driver.profiles.len(), settled);

    // A utilisation that changes no conclusion changes no profile: the GPU
    // is busy, but no rule looks at the GPU alone.
    let outputs = driver.feed(1500, gpu_render(4242, 9, 300_000_000, 1));
    assert!(changed(&outputs).is_empty());
    assert_eq!(driver.profile(&id)["stable_ms"], 400);
    let render = driver.profile(&id)["devices"]["gpu"]["render"].as_f64().expect("a number");
    assert!((render - 300.0 / 1390.0).abs() < 1e-9, "{render}");
    let outputs = driver.feed(2500, gpu_render(4242, 9, 1_100_000_000, 1));
    assert!(changed(&outputs).is_empty());
    let render = driver.profile(&id)["devices"]["gpu"]["render"].as_f64().expect("a number");
    assert!((render - 0.8).abs() < 1e-9, "{render}");
    assert_eq!(driver.profile(&id)["stable_ms"], 1400, "the published values still date from 1100");

    // Attention is a published value.
    let outputs = driver.feed(3000, focus(1000, 4242, true));
    assert!(changed(&outputs).contains(&id.as_str()));
    assert_eq!(driver.profiles.len(), settled + 1);

    // Every announcement is about a profile whose published values differ
    // from the ones announced before.
    let announced: Vec<&serde_json::Value> = driver.profiles.iter().filter(|(unit, _)| unit == &id).map(|(_, profile)| profile).collect();
    assert_eq!(announced.len(), settled + 1);
    for pair in announced.windows(2) {
        assert_ne!(key_values(pair[0]), key_values(pair[1]), "each announcement carries other published values");
    }
    assert_eq!(key_values(announced[announced.len() - 1]), key_values(&driver.profile(&id)));
}

#[test]
fn attention_follows_the_focus_the_windows_and_their_loss() {
    let a = "app-gnome-a-1.scope";
    let b = "app-gnome-b-2.scope";
    let c = "app-gnome-c-3.scope";
    let mut driver = Driver::new();
    for (unit, pid) in [(a, 101), (b, 102), (c, 103)] {
        let cgroup = format!("{APP_SLICE}/{unit}");
        driver.feed(0, unit_appeared(USER, unit, &cgroup));
        driver.feed(1, task_seen(pid, 1, unit.trim_start_matches("app-gnome-").trim_end_matches(".scope"), &cgroup));
    }
    let attention = |driver: &Driver, unit: &str| {
        let state = driver.profile(&id(USER, unit))["attention"].clone();
        (state["state"].as_str().unwrap_or("").to_owned(), state["fullscreen"].as_bool().unwrap_or(false))
    };
    for unit in [a, b, c] {
        assert_eq!(attention(&driver, unit), ("unknown".to_owned(), false), "no session has reported a focus: {unit}");
    }

    let outputs = driver.feed(10, focus(1000, 101, true));
    assert_eq!(changed(&outputs).len(), 3, "attention becomes known for every subject");
    assert_eq!(attention(&driver, a), ("focused".to_owned(), true));
    assert_eq!(attention(&driver, b), ("background".to_owned(), false));
    driver.feed(11, windows(1000, &[102]));
    assert_eq!(attention(&driver, b), ("visible".to_owned(), false));

    // The focus moves on: the earlier subject loses it.
    driver.feed(12, focus(1000, 102, false));
    assert_eq!(attention(&driver, a), ("background".to_owned(), false));
    assert_eq!(attention(&driver, b), ("focused".to_owned(), false));
    driver.feed(13, windows(1000, &[102, 103]));
    assert_eq!(attention(&driver, c), ("visible".to_owned(), false));
    driver.feed(14, windows(1000, &[102]));
    assert_eq!(attention(&driver, c), ("background".to_owned(), false), "its last window was closed");
    // A window list that says the same as before announces nothing.
    let outputs = driver.feed(15, windows(1000, &[102]));
    assert!(changed(&outputs).is_empty());

    // Another user's session reports a focus of its own: both subjects are
    // focused, by their own session.
    driver.feed(16, focus(1001, 103, false));
    assert_eq!(attention(&driver, b), ("focused".to_owned(), false));
    assert_eq!(attention(&driver, c), ("focused".to_owned(), false));
    driver.feed(17, Event::FocusLost { uid: 1001 });
    assert_eq!(attention(&driver, c), ("background".to_owned(), false));
    assert_eq!(attention(&driver, b), ("focused".to_owned(), false), "the other session still reports its focus");

    // The last focus source goes away: nothing is known any more.
    driver.feed(18, Event::FocusLost { uid: 1000 });
    for unit in [a, b, c] {
        assert_eq!(attention(&driver, unit), ("unknown".to_owned(), false));
    }
    // Windows alone do not bring attention back.
    driver.feed(19, windows(1000, &[101]));
    assert_eq!(attention(&driver, a), ("unknown".to_owned(), false));
    assert_eq!(driver.state(19)["focus"], serde_json::Value::Null);
}

#[test]
fn a_focus_without_a_process_names_a_flatpak_by_its_application_id() {
    let firefox = "app-flatpak-org.mozilla.firefox-4242.scope";
    let cgroup = format!("{APP_SLICE}/{firefox}");
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, firefox, &cgroup));
    driver.feed(1, task_seen(4242, 1, "firefox", &cgroup));
    // The compositor could not tell which process owns the window.
    let outputs = driver.feed(2, Event::Focus {
        uid: 1000,
        pid: None,
        app_id: Some("org.mozilla.firefox".to_owned()),
        title: Some("Secret document — Mozilla Firefox".to_owned()),
        fullscreen: false,
    });
    assert!(changed(&outputs).contains(&id(USER, firefox).as_str()));
    assert_eq!(driver.profile(&id(USER, firefox))["attention"]["state"], "focused");
    assert_eq!(driver.state(2)["focus"], id(USER, firefox));
    assert!(!driver.profile(&id(USER, firefox)).to_string().contains("Secret document"), "a title never reaches a profile");

    // An application id that names no subject focuses nobody.
    driver.feed(3, Event::Focus {
        uid: 1000,
        pid: None,
        app_id: Some("org.example.Nowhere".to_owned()),
        title: None,
        fullscreen: false,
    });
    assert_eq!(driver.state(3)["focus"], serde_json::Value::Null);
}

#[test]
fn audio_streams_are_attributed_and_counted_while_they_run() {
    let a = "app-gnome-a-1.scope";
    let b = "app-gnome-b-2.scope";
    let mut driver = Driver::new();
    for (unit, pid) in [(a, 101), (b, 102)] {
        let cgroup = format!("{APP_SLICE}/{unit}");
        driver.feed(0, unit_appeared(USER, unit, &cgroup));
        driver.feed(1, task_seen(pid, 1, "app", &cgroup));
    }
    assert_eq!(driver.profile(&id(USER, a))["devices"]["audio"], serde_json::Value::Null);

    driver.feed(10, audio(1, 101, AudioDirection::Playback, false, Some("Music"), AudioState::Running));
    let profile = driver.profile(&id(USER, a));
    assert_eq!(profile["devices"]["audio"], serde_json::json!({"playback": true, "capturing": false, "roles": ["Music"]}));
    assert_eq!(driver.profile(&id(USER, b))["devices"]["audio"], serde_json::Value::Null, "the other subject has no stream");

    // A live capture with the role of a call makes the subject a video call
    // after the definition has held for a second.
    driver.feed(11, audio(2, 102, AudioDirection::Playback, false, Some("Music"), AudioState::Idle));
    assert_eq!(driver.profile(&id(USER, b))["devices"]["audio"], serde_json::json!({"playback": false, "capturing": false, "roles": []}), "an idle stream is not counted");
    driver.feed(12, audio(3, 102, AudioDirection::Capture, true, Some("Phone"), AudioState::Running));
    assert_eq!(driver.profile(&id(USER, b))["devices"]["audio"], serde_json::json!({"playback": false, "capturing": true, "roles": ["Phone"]}));
    driver.advance(1200);
    assert_eq!(driver.profile(&id(USER, a))["scenario"], "audio-playback");
    assert_eq!(driver.profile(&id(USER, b))["scenario"], "video-call");

    // A stream that is not live is no capture, and a node that is not audio
    // is nothing at all.
    driver.feed(1300, audio(3, 102, AudioDirection::Capture, false, Some("Phone"), AudioState::Running));
    assert_eq!(driver.profile(&id(USER, b))["devices"]["audio"]["capturing"], false);
    driver.feed(1301, Event::Audio {
        node: 9,
        media_class: "Stream/Output/Video".to_owned(),
        uid: 1000,
        pid: Some(102),
        app_id: None,
        role: Some("Movie".to_owned()),
        category: None,
        live: true,
        direction: AudioDirection::Playback,
        state: AudioState::Running,
    });
    assert_eq!(driver.profile(&id(USER, b))["devices"]["audio"]["roles"], serde_json::json!(["Phone"]));

    // Streams go away: so does the device, and the scenario after the quiet
    // period.
    driver.feed(2000, audio_removed(1));
    assert_eq!(driver.profile(&id(USER, a))["devices"]["audio"], serde_json::Value::Null);
    driver.feed(2100, audio_removed(2));
    driver.feed(2101, audio_removed(3));
    driver.feed(2102, audio_removed(9));
    driver.feed(2103, audio_removed(55));
    assert_eq!(driver.profile(&id(USER, b))["scenario"], "video-call");
    driver.advance(5200);
    assert_eq!(driver.profile(&id(USER, b))["scenario"], serde_json::Value::Null);
}

#[test]
fn a_stream_that_arrives_before_its_process_belongs_to_it_once_it_is_seen() {
    let unit = "app-gnome-late-9.scope";
    let cgroup = format!("{APP_SLICE}/{unit}");
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, unit, &cgroup));
    driver.feed(1, audio(1, 4242, AudioDirection::Playback, false, Some("Game"), AudioState::Running));
    assert_eq!(driver.profile(&id(USER, unit))["devices"]["audio"], serde_json::Value::Null, "pid 4242 is not known yet");

    // The process events were slower than PipeWire.
    let outputs = driver.feed(2, task_seen(4242, 1, "game", &cgroup));
    assert!(changed(&outputs).is_empty(), "devices are not published values");
    assert_eq!(driver.profile(&id(USER, unit))["devices"]["audio"]["roles"], serde_json::json!(["Game"]));
    // The process leaves: the stream belongs to nobody until a process with
    // that pid is seen again.
    driver.feed(3, Event::TaskGone { task: task_id(4242, 1) });
    assert_eq!(driver.profile(&id(USER, unit))["devices"]["audio"], serde_json::Value::Null);
}

#[test]
fn a_stream_without_a_process_names_a_flatpak_by_its_application_id() {
    let firefox = "app-flatpak-org.mozilla.firefox-4242.scope";
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, firefox, &format!("{APP_SLICE}/{firefox}")));
    driver.feed(1, Event::Audio {
        node: 1,
        media_class: "Stream/Output/Audio".to_owned(),
        uid: 1000,
        pid: None,
        app_id: Some("org.mozilla.firefox".to_owned()),
        role: Some("Movie".to_owned()),
        category: None,
        live: false,
        direction: AudioDirection::Playback,
        state: AudioState::Running,
    });
    // Woken for its stream: back on the ramp, with the next reading one
    // interval after the last one.
    assert_eq!(driver.engine.next_deadline_us(), Some(100_000));
    assert_eq!(driver.profile(&id(USER, firefox))["devices"]["audio"]["roles"], serde_json::json!(["Movie"]));
    driver.advance(1200);
    assert_eq!(driver.profile(&id(USER, firefox))["scenario"], "video-playback", "by the role of its stream");
}

#[test]
fn agents_give_their_members_a_class() {
    let unit = "session-2.scope";
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, unit, OUTER_CGROUP));
    driver.feed(1, task_seen(5, 1, "worker", OUTER_CGROUP));
    assert_eq!(driver.profile(unit)["identity"]["agent_class"], serde_json::Value::Null);

    // A system agent keeps out of the way, an application agent is what the
    // user is busy with.
    driver.feed(2, agents(AgentClass::Sys, &[5, 999]));
    let profile = driver.profile(unit);
    assert_eq!(profile["identity"]["agent_class"], "sys");
    assert_eq!(axis(&profile, "cpu"), "background");
    assert_eq!(profile["axes"]["cpu"]["source"], "io.kleinia.apps.system/sys-agent");
    driver.feed(3, agents(AgentClass::App, &[5]));
    let profile = driver.profile(unit);
    assert_eq!(profile["identity"]["agent_class"], "app");
    assert_eq!(axis(&profile, "cpu"), "interactive");
    // An agent that was listed before the task is known still counts.
    driver.feed(4, agents(AgentClass::Sys, &[77]));
    assert_eq!(driver.profile(unit)["identity"]["agent_class"], serde_json::Value::Null);
    driver.feed(5, task_seen(77, 1, "new-worker", OUTER_CGROUP));
    assert_eq!(driver.profile(unit)["identity"]["agent_class"], "sys");

    // The list is replaced as a whole.
    driver.feed(6, agents(AgentClass::App, &[77]));
    assert_eq!(driver.profile(unit)["identity"]["agent_class"], "app");
    driver.feed(7, Event::Agents { agents: Vec::new() });
    assert_eq!(driver.profile(unit)["identity"]["agent_class"], serde_json::Value::Null);
    // The name rule is gone; behaviour says the subject is idle, which is
    // less urgent than what was published, so it waits for the quiet period.
    assert_eq!(axis(&driver.profile(unit), "cpu"), "interactive");
    // The behaviour rule's dwell only starts with the first reading that
    // shows the idle subject, at 100 ms; then the quiet period runs.
    driver.advance(1099);
    assert_eq!(axis(&driver.profile(unit), "cpu"), "interactive");
    driver.advance(4099);
    assert_eq!(axis(&driver.profile(unit), "cpu"), "interactive", "three seconds after the rule began to hold");
    driver.advance(4100);
    assert_eq!(axis(&driver.profile(unit), "cpu"), "idle");
}

#[test]
fn a_pressure_trigger_wakes_only_the_subject_it_belongs_to() {
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    driver.feed(0, unit_appeared(SYSTEM, "cron.service", "/system.slice/cron.service"));
    driver.advance(1500);
    assert_eq!(driver.engine.next_deadline_us(), None, "both fell asleep");

    let outputs = driver.feed(2000, Event::Pressure {
        scope: PressureScope::Subject {
            manager: SYSTEM,
            unit: OUTER.to_owned(),
            resource: Resource::Io,
        },
    });
    assert_eq!(sample_requests(&outputs), 1);
    assert!(matches!(commands(&outputs)[0], Command::Sample { unit, .. } if unit == OUTER));
    assert_eq!(driver.engine.next_deadline_us(), None, "the reading showed nothing: back to sleep, without a timer");
    // The system-wide state is brought up to date, which changed nothing.
    assert_eq!(system_changes(&outputs), 0);

    let outputs = driver.feed(2001, Event::Pressure {
        scope: PressureScope::System {
            resource: Resource::Memory,
        },
    });
    assert!(outputs.is_empty(), "system-wide pressure samples nothing");
    let outputs = driver.feed(2002, Event::Pressure {
        scope: PressureScope::Subject {
            manager: SYSTEM,
            unit: "nope.service".to_owned(),
            resource: Resource::Io,
        },
    });
    assert!(outputs.is_empty());
}

/// The units whose cgroup is asked for by the outputs of one event.
fn sampled_units(outputs: &[Output]) -> Vec<&str> {
    commands(outputs)
        .iter()
        .filter_map(|command| match command {
            Command::Sample { unit, .. } => Some(unit.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn pressure_on_a_subject_that_is_sampled_already_costs_one_sample_and_keeps_the_cadence() {
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    driver.growing(SYSTEM, OUTER, Growth::cores(2.0));
    driver.advance(14_700);
    // Busy all along, and settled: the ramp is over and the next sample is
    // a heartbeat later.
    let beat = driver.engine.next_deadline_us().expect("it is sampled on");
    assert_eq!(beat, 19_700_000);

    // Pressure is reported shortly before that. The trigger fires again
    // every window for as long as the pressure lasts; each time, that is
    // one sample at once, not the ramp from the first step over again.
    let samples = driver.samples;
    let at = (beat / 1000 - 900) as u64;
    let outputs = driver.feed(at, Event::Pressure {
        scope: PressureScope::Subject {
            manager: SYSTEM,
            unit: OUTER.to_owned(),
            resource: Resource::Cpu,
        },
    });
    assert_eq!(sampled_units(&outputs), [OUTER]);
    assert_eq!(driver.samples, samples + 1, "one sample, answered at once");
    assert_eq!(
        driver.engine.next_deadline_us(),
        Some(at * 1000 + 5_000_000),
        "the heartbeat goes on from the sample that pressure asked for"
    );
    let outputs = driver.advance(at + 4_000);
    assert!(sampled_units(&outputs).is_empty(), "nothing is sampled before the next heartbeat: {outputs:?}");
}

#[test]
fn a_rule_that_begins_to_dwell_in_a_sleeping_subject_is_waited_for() {
    // The subject sleeps, its rendering engine gets busy and the game
    // definition begins to hold. Nothing else asks for the subject, so the
    // end of the dwell is what it is read for; without that the definition
    // would never be published.
    let unit = "app-gnome-zoom-6001.scope";
    let cgroup = format!("{APP_SLICE}/{unit}");
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, unit, &cgroup));
    driver.feed(1, task_seen(6001, 730_000, "zoom", &cgroup));
    driver.feed(200, gpu_render(6001, 730_000, 0, 1));
    driver.feed(300, focus(1000, 6001, true));
    driver.advance(1100);
    assert_eq!(driver.engine.next_deadline_us(), None, "it sleeps");

    driver.feed(1200, gpu_render(6001, 730_000, 1_000_000_000, 1));
    assert_eq!(driver.profile(&id(USER, unit))["scenario"], serde_json::Value::Null, "the definition has to hold for a second");
    assert_eq!(driver.engine.next_deadline_us(), Some(2_200_000), "and is read when the second is over");
    driver.advance(2200);
    assert_eq!(driver.profile(&id(USER, unit))["scenario"], "game");
}

#[test]
fn pressure_on_a_sleeping_subject_costs_one_reading_and_no_timer_while_nothing_moves() {
    // A trigger fires again every window for as long as the pressure
    // lasts, and a system at rest has some pressure of its own. Each time,
    // the sleeping subject is read once, and a reading that shows nothing
    // puts it back to sleep at once: with a second one on a timer there
    // would be a timer per window while nothing happens.
    let pressure = || Event::Pressure {
        scope: PressureScope::Subject {
            manager: SYSTEM,
            unit: OUTER.to_owned(),
            resource: Resource::Io,
        },
    };
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    driver.advance(10_000);
    assert_eq!(driver.engine.next_deadline_us(), None, "it fell asleep");
    let (ticks, samples) = (driver.ticks, driver.samples);
    for window in 0..5u64 {
        let outputs = driver.feed(20_000 + window * 2_000, pressure());
        assert_eq!(sampled_units(&outputs), [OUTER]);
        assert_eq!(driver.engine.next_deadline_us(), None, "back to sleep without a timer");
    }
    assert_eq!(driver.samples, samples + 5, "one reading per trigger");
    assert_eq!(driver.ticks, ticks, "and no timer for any of them");

    // A reading that finds the subject busy starts the ramp, as it does for
    // a subject that is new.
    driver.growing(SYSTEM, OUTER, Growth::cores(2.0));
    driver.feed(40_000, pressure());
    assert_eq!(driver.engine.next_deadline_us(), Some(40_200_000), "the ramp goes on from the first step");
}

#[test]
fn system_pressure_asks_the_focused_subject_for_a_sample_and_nobody_else() {
    let system_pressure = || Event::Pressure {
        scope: PressureScope::System {
            resource: Resource::Memory,
        },
    };
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    driver.feed(0, unit_appeared(SYSTEM, "cron.service", "/system.slice/cron.service"));
    driver.feed(0, task_seen(4242, 1, "app", OUTER_CGROUP));
    driver.growing(SYSTEM, OUTER, Growth::cores(2.0));
    driver.advance(2_000);

    // Without a focus nothing is asked of anybody.
    driver.feed(2_100, system_pressure());
    assert!(sampled_units(&driver.last).is_empty(), "{:?}", driver.last);

    // With the focus on a task of the subject, the subject is asked.
    driver.feed(2_200, focus(1000, 4242, false));
    driver.feed(2_300, system_pressure());
    assert_eq!(sampled_units(&driver.last), [OUTER]);

    // A focus that names no task of any subject asks nobody.
    driver.feed(2_400, focus(1000, 999_999, false));
    driver.feed(2_500, system_pressure());
    assert!(sampled_units(&driver.last).is_empty(), "{:?}", driver.last);
}

#[test]
fn a_reading_that_says_nothing_is_no_sign_of_idleness() {
    // A subject whose tasks are there right away gets its first reading,
    // and a second one when the tasks are seen: 2 ms later, too soon for a
    // rate. Both say nothing, and neither may count towards falling asleep.
    let growth = Growth::cores(2.0);
    let mut driver = Driver::manual();
    driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    driver.feed(0, task_seen(4242, 1, "app", OUTER_CGROUP));
    let reading = |at_ms: u64| sample(SYSTEM, OUTER, growth.stat(at_ms * 1000));
    driver.feed(500, reading(500));
    driver.feed(502, reading(502));
    assert_eq!(driver.engine.next_deadline_us(), Some(602_000), "the next reading is a whole interval after this one");
    // Readings go on as long as the subject is asked for them, and the work
    // is seen.
    for _ in 0..6 {
        let at = driver.engine.next_deadline_us().expect("it is sampled while it works") / 1000;
        driver.feed(at, reading(at));
    }
    let profile = driver.profile(OUTER);
    assert_eq!(axis(&profile, "cpu"), "throughput");
    assert_eq!(profile["scenario"], "batch-compute");
    assert!(driver.engine.next_deadline_us().is_some(), "a working subject keeps being sampled");
}

#[test]
fn a_rule_counts_the_moment_its_dwell_ends_and_not_with_the_reading_after() {
    let growth = Growth::cores(2.0);
    let mut driver = Driver::manual();
    driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    let reading = |at_ms: u64| sample(SYSTEM, OUTER, growth.stat(at_ms * 1000));
    driver.feed(0, reading(0));
    for at in [100u64, 300, 700] {
        driver.feed(at, reading(at));
    }
    // `batch-multicore` has matched since 100 ms and dwells for a second.
    // The ramp's next reading would be at 1500 ms; the reading is asked
    // for when the dwell ends instead.
    assert_eq!(driver.engine.next_deadline_us(), Some(1_100_000));
    assert_eq!(axis(&driver.profile(OUTER), "cpu"), UNKNOWN, "the dwell is not over yet");
    driver.feed(1100, reading(1100));
    assert_eq!(axis(&driver.profile(OUTER), "cpu"), "throughput");
    assert_eq!(driver.profile(OUTER)["scenario"], "batch-compute");
}

#[test]
fn a_task_leaving_asks_for_no_sample() {
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    driver.feed(0, task_seen(4242, 1, "app", OUTER_CGROUP));
    driver.feed(10, Event::TaskGone { task: task_id(4242, 1) });
    // The task was recorded and forgotten; its leaving cost no reading.
    assert!(sampled_units(&driver.last).is_empty(), "{:?}", driver.last);

    // Nor once the subject had gone to sleep: what left cannot have made
    // it busy.
    driver.advance(1_500);
    assert_eq!(driver.engine.next_deadline_us(), None, "it sleeps");
    driver.feed(1_600, task_seen(4243, 1, "helper", OUTER_CGROUP));
    driver.advance(3_100);
    assert_eq!(driver.engine.next_deadline_us(), None, "it sleeps again");
    driver.feed(3_200, Event::TaskGone { task: task_id(4243, 1) });
    assert!(sampled_units(&driver.last).is_empty(), "{:?}", driver.last);
    assert_eq!(driver.engine.next_deadline_us(), None, "and it stays asleep");
}

#[test]
fn the_state_of_the_signal_sources_is_remembered_and_announced_once() {
    let mut driver = Driver::new();
    let status = |health, detail: &str| Event::SourceStatus {
        source: Source::Procconn,
        health,
        detail: detail.to_owned(),
    };
    let outputs = driver.feed(0, status(SourceHealth::Unavailable, "bind: Operation not permitted"));
    assert_eq!(system_changes(&outputs), 1);
    assert_eq!(driver.engine.source_status()["procconn"].detail, "bind: Operation not permitted");
    assert_eq!(driver.engine.source_status()["procconn"].health, SourceHealth::Unavailable);
    assert_eq!(driver.state(0)["sources"]["procconn"]["health"], "unavailable");

    let outputs = driver.feed(1, status(SourceHealth::Unavailable, "bind: Operation not permitted"));
    assert_eq!(system_changes(&outputs), 0, "the same state again is no change");
    let outputs = driver.feed(2, status(SourceHealth::Degraded, "events were lost"));
    assert_eq!(system_changes(&outputs), 1);
    assert_eq!(driver.engine.source_status().len(), 1);
    let outputs = driver.feed(3, status(SourceHealth::Ok, ""));
    assert_eq!(system_changes(&outputs), 1);
    assert_eq!(driver.engine.source_status()["procconn"].health, SourceHealth::Ok);
    assert_eq!(driver.engine.source_status()["procconn"].detail, "");
}

#[test]
fn time_never_runs_backwards() {
    let unit = "app-gnome-org.example.Build-50.scope";
    let cgroup = format!("{APP_SLICE}/{unit}");
    let id = id(USER, unit);
    let mut driver = Driver::new();
    driver.feed(10_000, unit_appeared(USER, unit, &cgroup));
    driver.feed(10_001, task_seen(50, 4, "make", &cgroup));
    let stable = |driver: &Driver, at_ms: u64| {
        let profile = driver.profile(&id);
        (profile["stable_ms"].as_u64().unwrap_or(0), profile["axes"]["cpu"]["stable_ms"].as_u64().unwrap_or(0), driver.state(at_ms)["dominant"].clone())
    };
    let later = stable(&driver, 10_001);

    // Events and timers that arrive with earlier timestamps than before.
    driver.feed(9000, task_seen(51, 4, "gcc", &cgroup));
    driver.feed(1000, Event::Resync {});
    let (fired, _) = driver.engine.due_timers(500 * MS);
    assert_eq!(fired, 0);
    assert_eq!(driver.engine.next_deadline_us(), Some(10_100_000), "the timer is in the future of the last time seen");
    let earlier = stable(&driver, 1000);
    assert_eq!(earlier.0, later.0, "a duration does not shrink");
    assert_eq!(earlier.1, later.1);
    // A subject announced at a clamped time is announced once.
    assert_eq!(driver.profiles.iter().filter(|(unit, _)| unit == &id).count(), 2);
}

#[test]
fn the_same_event_stream_twice_gives_the_same_outputs() {
    fn play(driver: &mut Driver) {
        driver.growing(SYSTEM, "session-2.scope", Growth {
            read_mb_s: 40.0,
            request_bytes: 128 * 1024,
            ..Growth::cores(3.0)
        });
        driver.feed(0, Event::ManagerUp { manager: SYSTEM });
        driver.feed(0, Event::ManagerUp { manager: USER });
        driver.feed(1, unit_appeared(SYSTEM, "session-2.scope", OUTER_CGROUP));
        driver.feed(2, unit_appeared(USER, "app-gnome-cs2-4242.scope", &format!("{APP_SLICE}/app-gnome-cs2-4242.scope")));
        driver.feed(3, task(5001, 7, "make", Some("/usr/bin/make"), OUTER_CGROUP, &[], Some("make -j16")));
        driver.feed(4, task(5002, 7, "gcc", Some("/usr/bin/gcc"), OUTER_CGROUP, &[], Some("gcc -c foo.c")));
        driver.feed(5, task(4242, 9, "cs2", Some("/games/cs2"), &format!("{APP_SLICE}/app-gnome-cs2-4242.scope"), &[("SteamAppId", "730")], None));
        driver.feed(6, Event::TaskList {
            manager: SYSTEM,
            unit: "session-2.scope".to_owned(),
            pids: vec![5001, 5002, 6000],
        });
        driver.feed(7, focus(1000, 4242, true));
        driver.feed(8, windows(1000, &[5001]));
        driver.feed(9, audio(1, 4242, AudioDirection::Playback, false, Some("Game"), AudioState::Running));
        driver.feed(10, agents(AgentClass::App, &[5002]));
        driver.feed(11, Event::SourceStatus {
            source: Source::Drm,
            health: SourceHealth::Degraded,
            detail: "no fdinfo for i915".to_owned(),
        });
        driver.advance(100);
        driver.feed(101, gpu_render(4242, 9, 0, 1));
        driver.advance(2500);
        driver.feed(2501, gpu_render(4242, 9, 2_000_000_000, 1));
        driver.feed(2502, Event::DesktopInfo { entry: None });
        driver.feed(2600, Event::TaskGone { task: task_id(5002, 7) });
        driver.advance(4000);
        driver.feed(4000, Event::RpmOwner {
            path: "/games/cs2".to_owned(),
            package: Some("steam-cs2".to_owned()),
        });
        driver.feed(4100, Event::GpuGone { task: task_id(4242, 9) });
        driver.feed(4200, focus(1000, 5001, false));
        driver.advance(12_000);
        driver.feed(12_001, audio_removed(1));
        driver.feed(12_002, Event::ManagerDown { manager: USER });
        driver.advance(20_000);
        let (rules, _) = wident_rules::RuleSet::builtin();
        driver.feed(20_001, Event::Resync {});
        let outputs = driver.engine.replace_rules(20_002 * MS, rules);
        assert!(outputs.iter().any(|output| matches!(output, Output::SystemChanged)));
    }

    let mut first = Driver::new();
    play(&mut first);
    let mut second = Driver::new();
    play(&mut second);
    assert_eq!(first.trace, second.trace, "{} outputs", first.trace.len());
    assert_eq!(first.profiles, second.profiles);
    assert_eq!(first.engine.subjects(), second.engine.subjects());
    for unit in first.engine.subjects() {
        assert_eq!(first.engine.profile(&unit), second.engine.profile(&unit), "{unit}");
    }
    assert_eq!(first.engine.system_state(21_000 * MS), second.engine.system_state(21_000 * MS));
    assert_eq!(first.engine.next_deadline_us(), second.engine.next_deadline_us());
    assert!(first.trace.iter().any(|line| line.contains("ProfileChanged")));
}

#[test]
fn a_subject_without_tasks_has_its_gpu_measured_as_idle_after_its_first_tick() {
    let unit = "postgresql-14.service";
    let mut driver = Driver::manual();
    driver.feed(0, unit_appeared(SYSTEM, unit, "/system.slice/postgresql-14.service"));
    assert_eq!(driver.profile(unit)["devices"]["gpu"], serde_json::Value::Null, "nothing was scanned yet");
    let outputs = driver.advance(100);
    assert!(
        commands(&outputs).iter().all(|command| !matches!(command, Command::RefreshGpuFds { .. })),
        "there is no task whose descriptors could be scanned"
    );
    assert_eq!(
        driver.profile(unit)["devices"]["gpu"],
        serde_json::json!({"render": 0.0, "decode": 0.0, "compute": 0.0})
    );
}

#[test]
fn gpu_levels_come_from_the_summed_engine_time_of_the_subject() {
    let unit = "app-gnome-play-4242.scope";
    let cgroup = format!("{APP_SLICE}/{unit}");
    let id = id(USER, unit);
    let mut driver = Driver::manual();
    driver.feed(0, unit_appeared(USER, unit, &cgroup));
    driver.feed(1, task_seen(4242, 9, "play", &cgroup));
    driver.feed(2, task_seen(4243, 9, "helper", &cgroup));

    // The first tick scans every task of the subject; the scan completes
    // when each of them has answered.
    let outputs = driver.advance(101);
    assert!(commands(&outputs).iter().any(|command| matches!(command, Command::RefreshGpuFds { tasks } if tasks == &[task_id(4242, 9), task_id(4243, 9)])));
    assert_eq!(driver.profile(&id)["devices"]["gpu"], serde_json::Value::Null);
    driver.feed(102, gpu_render(4242, 9, 0, 1));
    assert_eq!(driver.profile(&id)["devices"]["gpu"], serde_json::Value::Null, "one task has not answered");
    driver.feed(103, gpu_render(4243, 9, 0, 2));
    assert_eq!(
        driver.profile(&id)["devices"]["gpu"],
        serde_json::json!({"render": 0.0, "decode": 0.0, "compute": 0.0})
    );

    // A second of work for one task on one engine, and for the other on
    // half of its two engines: 0.9 and 0.6, cut at one.
    driver.feed(1102, gpu_render(4242, 9, 900_000_000, 1));
    driver.feed(1103, gpu_render(4243, 9, 1_200_000_000, 2));
    let render = driver.profile(&id)["devices"]["gpu"]["render"].as_f64().expect("a number");
    assert!((render - 1.0).abs() < 1e-9, "{render}");

    // The helper closes its device: only the first task is left.
    driver.feed(1200, Event::GpuGone { task: task_id(4243, 9) });
    let render = driver.profile(&id)["devices"]["gpu"]["render"].as_f64().expect("a number");
    assert!((render - 0.9).abs() < 1e-9, "{render}");

    // The descriptors are not scanned again until the refresh interval has
    // passed; the counters of the task that holds them are read meanwhile.
    let outputs = driver.advance(10_000);
    assert!(commands(&outputs).iter().all(|command| !matches!(command, Command::RefreshGpuFds { .. })));
    assert!(commands(&outputs).iter().any(|command| matches!(command, Command::SampleGpu { tasks } if tasks == &[task_id(4242, 9)])));
    let outputs = driver.advance(14_000);
    assert!(commands(&outputs).iter().any(|command| matches!(command, Command::RefreshGpuFds { tasks } if tasks.len() == 2)));
}

#[test]
fn a_wake_while_a_sample_is_outstanding_does_not_ask_for_a_second_one() {
    // Nobody answers here, so the sample asked for when the unit appeared
    // stays outstanding.
    let mut driver = Driver::manual();
    let outputs = driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    assert_eq!(sample_requests(&outputs), 1);
    assert_eq!(driver.engine.next_deadline_us(), Some(100_000));

    // A task shows up: the subject goes back on the ramp, but one sample at
    // a time is enough. A timer one interval after the request makes sure
    // the request is repeated should its answer never come.
    let outputs = driver.feed(1, task_seen(5, 1, "bash", OUTER_CGROUP));
    assert_eq!(sample_requests(&outputs), 0);
    assert_eq!(driver.engine.next_deadline_us(), Some(100_000));
    let outputs = driver.advance(99);
    assert_eq!(sample_requests(&outputs), 0);
    let outputs = driver.advance(100);
    assert_eq!(sample_requests(&outputs), 1, "the unanswered request is repeated");

    // Answered at once, a new event less than an interval later asks for
    // nothing: the next reading is due one interval after the last one.
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    let outputs = driver.feed(1, task_seen(5, 1, "bash", OUTER_CGROUP));
    assert_eq!(sample_requests(&outputs), 0);
    assert_eq!(driver.engine.next_deadline_us(), Some(100_000));

    // An event an interval after the last reading asks for one at once.
    let outputs = driver.feed(150, task_seen(6, 1, "make", OUTER_CGROUP));
    assert_eq!(sample_requests(&outputs), 1);
}

#[test]
fn a_storm_of_processes_is_read_at_the_ramp_s_pace_and_not_once_per_process() {
    // Every process that appears in the scope puts it back on the ramp.
    // With a reading at once each time, a scope that starts thousands of
    // short-lived processes a second would be read thousands of times a
    // second, and no two readings close enough to each other for a rate.
    // Two thousand of them appear within a millisecond here.
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, OUTER, OUTER_CGROUP));
    driver.feed(0, task_seen(5, 1, "bash", OUTER_CGROUP));
    let samples = driver.samples;
    for index in 0..2000u32 {
        let outputs = driver.feed(1, task_seen(10_000 + index, 1, "cc1", OUTER_CGROUP));
        assert!(sampled_units(&outputs).is_empty(), "process {index} is not read at once");
    }
    assert_eq!(driver.samples, samples, "one reading in the first hundred milliseconds, the first");
    let outputs = driver.advance(100);
    assert_eq!(sampled_units(&outputs), [OUTER], "the next reading comes with the timer");
}

#[test]
fn a_window_that_is_reported_before_its_process_counts_once_it_is_seen() {
    let unit = "app-gnome-w-1.scope";
    let cgroup = format!("{APP_SLICE}/{unit}");
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, unit, &cgroup));
    driver.feed(1, focus(1000, 999, false));
    driver.feed(2, windows(1000, &[777]));
    assert_eq!(driver.profile(&id(USER, unit))["attention"]["state"], "background");
    driver.feed(3, task_seen(777, 1, "w", &cgroup));
    assert_eq!(driver.profile(&id(USER, unit))["attention"]["state"], "visible");
}

#[test]
fn a_list_of_more_than_sixteen_executables_is_cut_in_the_profile_only() {
    let unit = "session-2.scope";
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(SYSTEM, unit, OUTER_CGROUP));
    for pid in 1..=20u32 {
        driver.feed(u64::from(pid), task(pid, 1, &format!("rustc-{pid}"), Some(&format!("/usr/bin/rustc-{pid}")), OUTER_CGROUP, &[], None));
    }
    let identity = &driver.profile(unit)["identity"];
    assert_eq!(identity["exe"].as_array().expect("list").len(), 16);
    assert_eq!(identity["exe_count"], 20);
}

#[test]
fn answers_to_the_core_s_own_requests_never_ask_for_another_sample() {
    const UNIT: &str = "app-gnome-play-4242.scope";
    let cgroup = format!("{APP_SLICE}/{UNIT}");
    let mut driver = Driver::manual();
    // One busy core: the subject is active and keeps a sampling cadence.
    driver.growing(USER, UNIT, Growth::cores(1.0));
    driver.feed(0, unit_appeared(USER, UNIT, &cgroup));
    driver.feed(1, task_seen(4242, 9, "play", &cgroup));
    let outputs = driver.advance(101);
    assert_eq!(driver.ticks, 1);
    assert_eq!(driver.samples, 2, "one sample when the unit appeared, one for the tick");
    assert!(commands(&outputs).iter().any(|command| matches!(command, Command::RefreshGpuFds { .. })));

    // What the worker reports for one sample: the reading, then the GPU
    // counters of every task of the subject that holds descriptors. None of
    // it may ask for the next sample: only a timer does that.
    fn answer(driver: &mut Driver, at: u64, round: u64) {
        let stat = driver.read(USER, UNIT);
        driver.feed(at, sample(USER, UNIT, stat));
        assert_eq!(sample_requests(&driver.last), 0, "the reading at {at} ms");
        driver.feed(at, gpu_render(4242, 9, round * 300_000_000, 1));
        assert_eq!(sample_requests(&driver.last), 0, "the GPU counters that came with it at {at} ms");
    }
    let mut round = 1_u64;
    // Far enough apart for the first rates, so that the subject is active.
    for at in [102, 202, 302] {
        answer(&mut driver, at, round);
        round += 1;
    }
    // Then as fast as the loop went: one pair a millisecond...
    for at in 303..603 {
        answer(&mut driver, at, round);
        round += 1;
    }
    // ...and one every 50 ms for eight seconds.
    for at in (603..9000).step_by(50) {
        answer(&mut driver, at, round);
        round += 1;
    }
    // Left alone, the cadence samples on its own.
    driver.advance(30_000);
    assert!(driver.ticks >= 4, "the cadence went on: {} ticks", driver.ticks);
    // Every sample was asked for by a timer or by the unit appearing.
    assert_eq!(driver.samples, driver.ticks + 1, "one sample per tick, and not one more");
    // The counters were still accounted for: far more engine time than the
    // intervals, cut at one.
    let render = driver.profile(&id(USER, UNIT))["devices"]["gpu"]["render"].as_f64().expect("a number");
    assert!((render - 1.0).abs() < 1e-9, "{render}");
    assert_eq!(axis(&driver.profile(&id(USER, UNIT)), "cpu"), "background");

    // The answers to every other request of the core ask for nothing either.
    let entry = || Event::DesktopInfo {
        entry: Some(wident_model::DesktopEntry {
            desktop_id: "play".to_owned(),
            categories: vec!["Game".to_owned()],
            workload: Some("game".to_owned()),
        }),
    };
    let answers = [
        Event::RpmOwner {
            path: "/usr/bin/play".to_owned(),
            package: Some("play".to_owned()),
        },
        Event::DesktopInfo { entry: None },
        entry(),
        Event::TaskList {
            manager: USER,
            unit: UNIT.to_owned(),
            pids: vec![4242],
        },
        // A pid to inspect is asked for; a sample is not.
        Event::TaskList {
            manager: USER,
            unit: UNIT.to_owned(),
            pids: vec![7777],
        },
        // A task that is no longer listed goes, and the profile with it.
        Event::TaskList {
            manager: USER,
            unit: UNIT.to_owned(),
            pids: Vec::new(),
        },
        agents(AgentClass::App, &[4242]),
        Event::Agents { agents: Vec::new() },
        Event::GpuGone { task: task_id(4242, 9) },
    ];
    let (samples_before, ticks_before) = (driver.samples, driver.ticks);
    for (index, event) in answers.into_iter().enumerate() {
        let at = 30_001 + index as u64;
        driver.feed(at, event);
        assert_eq!(sample_requests(&driver.last), 0, "answer {index}: {:?}", driver.last);
    }
    assert_eq!(
        (driver.samples, driver.ticks),
        (samples_before, ticks_before),
        "no timer fell due in those few milliseconds, and no sample was asked for"
    );
    assert_eq!(driver.engine.counts().tasks, 0);

    // What happens to the system still does: a process shows up.
    driver.feed(30_100, task_seen(4242, 9, "play", &cgroup));
    assert_eq!(sample_requests(&driver.last), 1);
    assert_eq!(driver.samples, samples_before + 1);
}

#[test]
fn a_daemon_that_reports_gpu_counters_with_every_sample_does_not_set_off_a_loop() {
    // The way the daemon works: one `Command::Sample` is answered with the
    // reading and then with the GPU counters of every task of the subject
    // that holds descriptors, and every GPU request is answered per task.
    // Fifteen seconds of that, one step a millisecond.
    let unit = "app-gnome-play-4242.scope";
    let cgroup = format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{unit}");
    let mut engine = wident_core::Engine::new(support::rules());
    let mut now = 0_u64;
    let mut handled = 0_u64;
    let mut queue: std::collections::VecDeque<Event> = Default::default();
    // Samples and GPU readings the daemon was asked for.
    let mut counts = (0_u64, 0_u64);

    fn counters(now_ms: u64) -> GpuCounters {
        let idle = wident_model::EngineCounters {
            active_ns: 0,
            capacity: 1,
        };
        GpuCounters {
            // The engine was as busy as the interval was long.
            render: wident_model::EngineCounters {
                active_ns: now_ms * MS * 1000,
                capacity: 1,
            },
            decode: idle,
            compute: idle,
        }
    }

    // What the daemon does with one output of the core.
    fn report(
        output: &Output,
        queue: &mut std::collections::VecDeque<Event>,
        now: u64,
        counts: &mut (u64, u64),
    ) {
        match output {
            Output::Command(Command::Sample { manager, unit }) => {
                counts.0 += 1;
                queue.push_back(Event::Sample {
                    manager: *manager,
                    unit: unit.clone(),
                    stat: STILL.stat(now * MS),
                    pids: None,
                });
                queue.push_back(Event::Gpu {
                    task: TaskId {
                        pid: 4242,
                        start_ticks: 9,
                    },
                    counters: counters(now),
                });
            }
            Output::Command(Command::RefreshGpuFds { tasks }) | Output::Command(Command::SampleGpu { tasks }) => {
                for task in tasks {
                    counts.1 += 1;
                    queue.push_back(Event::Gpu {
                        task: *task,
                        counters: counters(now),
                    });
                }
            }
            _ => {}
        }
    }

    queue.push_back(unit_appeared(USER, unit, &cgroup));
    queue.push_back(task_seen(4242, 9, "play", &cgroup));
    while now < 15_000 {
        if let Some(event) = queue.pop_front() {
            handled += 1;
            let outputs = engine.handle(now * MS, event);
            for output in &outputs {
                report(output, &mut queue, now, &mut counts);
            }
        }
        now += 1;
        if engine.next_deadline_us().is_some_and(|deadline| deadline <= now * MS) {
            let (fired, outputs) = engine.due_timers(now * MS);
            assert!(fired >= 1);
            for output in &outputs {
                report(output, &mut queue, now, &mut counts);
            }
        }
    }
    let (samples, readings) = counts;
    // Were an answer to ask for the next sample, every millisecond would
    // hold a sample and a GPU reading, twenty-eight thousand of them.
    assert!(samples < 40, "{samples} samples in fifteen seconds");
    assert!(readings < 40, "{readings} GPU readings in fifteen seconds");
    assert!(handled < 400, "{handled} events in fifteen seconds");
    assert!(queue.is_empty(), "{} events left over", queue.len());
    // The subject got to the end of it: idle, and asleep.
    assert_eq!(engine.next_deadline_us(), None);
    let profile = engine.profile(&id(USER, unit)).expect("tracked");
    assert_eq!(profile.axes.cpu.value, Some(wident_model::CpuNeed::Idle));
    assert_eq!(profile.devices.gpu.map(|usage| usage.render), Some(1.0));
}

#[test]
fn node_ids_belong_to_the_user_whose_daemon_reported_them() {
    const OTHER: Manager = Manager::User(1001);
    let mine = "app-gnome-mine-1.scope";
    let theirs = "app-gnome-theirs-2.scope";
    let my_cgroup = format!("{APP_SLICE}/{mine}");
    let their_cgroup = format!("/user.slice/user-1001.slice/user@1001.service/app.slice/{theirs}");
    let mut driver = Driver::new();
    driver.feed(0, unit_appeared(USER, mine, &my_cgroup));
    driver.feed(0, unit_appeared(OTHER, theirs, &their_cgroup));
    driver.feed(1, task_seen(101, 1, "mine", &my_cgroup));
    driver.feed(1, task_seen(102, 1, "theirs", &their_cgroup));
    let roles = |driver: &Driver, manager: Manager, unit: &str| {
        driver.profile(&id(manager, unit))["devices"]["audio"]["roles"].clone()
    };

    // Each user's PipeWire daemon handed out the node id 7 to a stream.
    driver.feed(2, audio_of(1000, 7, 101, AudioDirection::Playback, false, Some("Music"), AudioState::Running));
    driver.feed(3, audio_of(1001, 7, 102, AudioDirection::Playback, false, Some("Game"), AudioState::Running));
    assert_eq!(roles(&driver, USER, mine), serde_json::json!(["Music"]));
    assert_eq!(roles(&driver, OTHER, theirs), serde_json::json!(["Game"]));

    // User 1001's node 7 goes away: that says nothing about user 1000's.
    driver.feed(4, Event::AudioRemoved { uid: 1001, node: 7 });
    assert_eq!(roles(&driver, OTHER, theirs), serde_json::Value::Null);
    assert_eq!(roles(&driver, USER, mine), serde_json::json!(["Music"]));
    // Nor does a node of a user that was never heard of.
    driver.feed(5, Event::AudioRemoved { uid: 1002, node: 7 });
    assert_eq!(roles(&driver, USER, mine), serde_json::json!(["Music"]));
    // The stream of user 1000 changes: it replaces that user's node 7 and
    // does not become a second stream.
    driver.feed(6, audio_of(1000, 7, 101, AudioDirection::Playback, false, Some("Phone"), AudioState::Running));
    assert_eq!(roles(&driver, USER, mine), serde_json::json!(["Phone"]));
    // User 1001 reports the same pid under its own node id: by pid, that
    // process belongs to the subject of user 1000, whoever reports it.
    driver.feed(7, audio_of(1001, 8, 101, AudioDirection::Playback, false, Some("Game"), AudioState::Running));
    assert_eq!(roles(&driver, USER, mine), serde_json::json!(["Game", "Phone"]));
    driver.feed(8, Event::AudioRemoved { uid: 1000, node: 7 });
    assert_eq!(roles(&driver, USER, mine), serde_json::json!(["Game"]));
    driver.feed(9, Event::AudioRemoved { uid: 1001, node: 8 });
    assert_eq!(roles(&driver, USER, mine), serde_json::Value::Null);
    assert_eq!(driver.engine.counts().subjects, 2);
}

#[test]
fn a_unit_with_a_tracked_subject_below_it_publishes_its_identity_only() {
    // The cgroup of the user manager's own unit is read like any other
    // unit's — but it holds every session's work, and a reading of it is
    // the sum of its descendants' counters. While a tracked subject lives
    // inside it, the unit publishes its identity only.
    let parent = "user@1000.service";
    let parent_cgroup = "/user.slice/user-1000.slice/user@1000.service";
    let child = "app-gnome-x-42.scope";
    let child_cgroup = format!("{parent_cgroup}/app.slice/{child}");
    let mut driver = Driver::new();
    driver.growing(SYSTEM, parent, Growth::cores(2.0));
    let outputs = driver.feed(0, unit_appeared(SYSTEM, parent, parent_cgroup));
    assert_eq!(sample_requests(&outputs), 1, "on its own it is a leaf, and is read");
    assert_eq!(watches(&outputs, SYSTEM, parent), 3, "a leaf is watched");
    driver.advance(15_000);
    assert_eq!(axis(&driver.profile(parent), "cpu"), "throughput");
    assert_eq!(driver.profile(parent)["scenario"], "batch-compute");

    let outputs = driver.feed(16_000, unit_appeared(SYSTEM, child, &child_cgroup));
    assert_eq!(watches(&outputs, SYSTEM, parent), 0, "no trigger is armed for an aggregate");
    let disarmed: Vec<&str> = commands(&outputs)
        .iter()
        .filter_map(|command| match command {
            Command::UnwatchPressure {
                scope: PressureScope::Subject { unit, .. },
            } => Some(unit.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        disarmed,
        [parent, parent, parent],
        "the parent lets go of the triggers it armed as a leaf"
    );
    assert!(!sampled_units(&driver.last).contains(&parent), "an aggregate is never read: {:?}", driver.last);
    assert_eq!(
        changed(&driver.last),
        [child, parent],
        "the new subject is announced, and so is the parent's retraction"
    );
    let profile = driver.profile(parent);
    assert_eq!(axis(&profile, "cpu"), UNKNOWN, "the need read off the sum of the descendants is retracted");
    assert_eq!(profile["scenario"], serde_json::Value::Null, "the scenario came from the levels of the sum");
    assert_eq!(profile["identity"]["launch"], "system-service", "the identity stays");

    // The child is a leaf and samples on; the parent is not read again.
    driver.growing(SYSTEM, child, Growth::cores(1.0));
    let outputs = driver.advance(18_000);
    assert!(sampled_units(&outputs).iter().all(|unit| *unit != parent), "{outputs:?}");
    assert!(sampled_units(&outputs).contains(&child));

    // The last descendant goes: the parent is a leaf again. The child was a
    // leaf and releases the three triggers it armed; the parent, never
    // armed with any, releases none. And the parent is read at once.
    let outputs = driver.feed(19_000, Event::UnitRemoved {
        manager: SYSTEM,
        unit: child.to_owned(),
    });
    assert!(
        outputs.iter().any(|output| matches!(output, Output::SubjectRemoved { unit } if unit == child)),
        "{outputs:?}"
    );
    let disarmed: Vec<&str> = commands(&driver.last)
        .iter()
        .filter_map(|command| match command {
            Command::UnwatchPressure {
                scope: PressureScope::Subject { unit, .. },
            } => Some(unit.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(disarmed, [child, child, child], "one per resource, and none for the parent");
    let rearmed: Vec<&str> = commands(&driver.last)
        .iter()
        .filter_map(|command| match command {
            Command::WatchPressure {
                scope: PressureScope::Subject { unit, .. },
            } => Some(unit.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        rearmed,
        [parent, parent, parent],
        "a leaf again, its own stall is watched again"
    );
    assert_eq!(sampled_units(&driver.last), [parent], "the parent is woken for its own counters");
    driver.advance(22_000);
    assert_eq!(axis(&driver.profile(parent), "cpu"), "throughput", "its own counters again");
    assert_eq!(driver.profile(parent)["scenario"], "batch-compute");
}

#[test]
fn twin_units_on_one_cgroup_are_aggregates_together() {
    // The same unit is run by both managers on one cgroup: two subjects
    // that read the same counters. Neither may act on them.
    let unit = "user@1000.service";
    let cgroup = "/user.slice/user-1000.slice/user@1000.service";
    let mut driver = Driver::new();
    let outputs = driver.feed(0, unit_appeared(SYSTEM, unit, cgroup));
    assert_eq!(sample_requests(&outputs), 1, "the first twin is a leaf until the second arrives");
    driver.feed(0, unit_appeared(USER, unit, cgroup));
    assert_eq!(sample_requests(&driver.last), 0, "the twin aggregates from the start");
    assert_eq!(watches(&driver.last, USER, unit), 0);
    assert_eq!(changed(&driver.last), [id(USER, unit).as_str()], "the new twin is announced");
    let outputs = driver.advance(2_000);
    assert!(sampled_units(&outputs).is_empty(), "neither twin is ever read: {outputs:?}");
    assert_eq!(driver.engine.next_deadline_us(), None, "and neither has a timer");

    // One twin goes: the other is a leaf again.
    let outputs = driver.feed(2_001, Event::UnitRemoved {
        manager: SYSTEM,
        unit: unit.to_owned(),
    });
    assert!(
        commands(&driver.last).iter().all(|command| !matches!(command, Command::UnwatchPressure { .. })),
        "the removed twin's triggers were never armed"
    );
    assert_eq!(sampled_units(&driver.last), [unit], "the remaining twin is read again");
    assert!(outputs.iter().any(|output| matches!(output, Output::SubjectRemoved { unit: ended } if ended == unit)));
}

#[test]
fn a_burst_of_due_timers_is_shared_across_calls() {
    // Six hundred subjects appear together, so their first readings fall
    // due at the same moment. One call fires a bounded number of them and
    // leaves the rest due, for the next call to fire.
    let mut driver = Driver::manual();
    for index in 0..600u32 {
        let unit = format!("burst-{index}.service");
        driver.feed(0, unit_appeared(SYSTEM, &unit, &format!("/system.slice/{unit}")));
    }
    let (fired, _) = driver.engine.due_timers(100 * MS);
    assert_eq!(fired, 512, "one call fires no more than its share");
    assert_eq!(driver.engine.next_deadline_us(), Some(100 * MS), "the rest stay due at the same moment");
    let (fired, _) = driver.engine.due_timers(100 * MS);
    assert_eq!(fired, 88);
    assert_eq!(driver.engine.next_deadline_us(), Some(200 * MS), "the readings asked for are an interval later");
}
