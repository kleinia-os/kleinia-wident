// SPDX-License-Identifier: Apache-2.0
//! Four workloads as event streams, each with the conclusion the core is
//! expected to reach: a Steam game, a video call, a build, and two services
//! that do nothing. Each stream names every event with its moment; timers
//! fire between them and time runs on afterwards until the stream is played
//! to the end.

mod support;

use support::{
    axis, audio, audio_removed, fixture, focus, gpu_render, id, task, task_seen, unit_appeared, Driver,
    Growth, MS,
};
use wident_model::{AudioDirection, AudioState, DesktopEntry, Event, Manager};

const SYSTEM: Manager = Manager::System;
const USER: Manager = Manager::User(1000);

/// Plays a stream to its end: every event at its moment, then time up to
/// `until_ms`.
fn play(stream: Vec<(u64, Event)>, prepare: impl FnOnce(&mut Driver), until_ms: u64) -> Driver {
    let mut driver = Driver::new();
    prepare(&mut driver);
    driver.play(stream, until_ms);
    driver
}

const GAME: &str = "app-gnome-cs2-4242.scope";
const GAME_CGROUP: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-cs2-4242.scope";

/// A reading of the game's rendering engine.
fn render(active_ns: u64) -> Event {
    gpu_render(4242, 730_000, active_ns, 1)
}

#[test]
fn a_steam_game_that_renders_and_is_focused_is_a_game() {
    let driver = play(
        vec![
            (0, Event::ManagerUp { manager: USER }),
            (0, unit_appeared(USER, GAME, GAME_CGROUP)),
            // Steam sets the application id in the environment of the game.
            (
                10,
                task(4242, 730_000, "cs2", Some("/games/steam/cs2"), GAME_CGROUP, &[("SteamAppId", "730")], Some("cs2 -v")),
            ),
            // `cs2` is not a desktop entry that is installed.
            (20, Event::DesktopInfo { entry: None }),
            // The first tick asked which descriptors the task holds: one.
            (200, render(0)),
            // The user plays full-screen, and the game makes itself heard.
            (
                300,
                Event::Focus {
                    uid: 1000,
                    pid: Some(4242),
                    app_id: Some("cs2".to_owned()),
                    title: Some("Counter-Strike 2".to_owned()),
                    fullscreen: true,
                },
            ),
            (400, audio(7, 4242, AudioDirection::Playback, false, Some("Game"), AudioState::Running)),
            // A second later the descriptor shows a second of rendering.
            (1200, render(1_000_000_000)),
        ],
        |_| {},
        6000,
    );
    let profile = driver.profile(&id(USER, GAME));
    assert_eq!(profile["scenario"], "game");
    assert_eq!(axis(&profile, "cpu"), "interactive");
    assert_eq!(axis(&profile, "io"), "latency");
    assert_eq!(axis(&profile, "mem"), "stable");
    assert_eq!(profile["identity"]["launch"], "user-app");
    assert_eq!(profile["identity"]["steam_appid"], "730");
    assert_eq!(profile["identity"]["desktop_id"], serde_json::Value::Null);
    assert_eq!(profile["identity"]["names"], serde_json::json!(["cs2"]));
    assert_eq!(profile["attention"], serde_json::json!({"state": "focused", "fullscreen": true}));
    assert_eq!(profile["devices"]["gpu"], serde_json::json!({"render": 1.0, "decode": 0.0, "compute": 0.0}));
    assert_eq!(
        profile["devices"]["audio"],
        serde_json::json!({"playback": true, "capturing": false, "roles": ["Game"]})
    );
    // Steam's application id is the most specific thing known about the
    // subject, so its rule decides every lane.
    assert_eq!(
        profile["evidence"],
        serde_json::json!([{
            "kind": "name",
            "rule": "io.kleinia.apps.games/steam-game",
            "confidence": 0.95,
            "lanes": ["cpu", "io", "mem", "scenario"]
        }])
    );
    let text = profile.to_string();
    assert!(!text.contains("cs2 -v") && !text.contains("Counter-Strike"), "no command line and no title: {text}");
    // With the user looking at a game, that is what the system is busy with.
    assert_eq!(driver.state(6000)["dominant"], serde_json::json!({
        "scenario": "game",
        "unit": id(USER, GAME),
        "stable_ms": 5990
    }));
}

/// A game nothing names: no Steam, no desktop entry. What it does is all
/// there is: it renders from 1200 ms on when `renders`, its window is
/// full-screen or not, and it plays a stream of `role` from 400 ms on.
fn nameless(fullscreen: bool, role: Option<&str>, renders: bool) -> Driver {
    let mut stream = vec![
        (0, unit_appeared(USER, GAME, GAME_CGROUP)),
        (10, task(4242, 730_000, "nameless", Some("/opt/game/bin"), GAME_CGROUP, &[], None)),
        (200, render(0)),
        (300, focus(1000, 4242, fullscreen)),
    ];
    if let Some(role) = role {
        stream.push((400, audio(7, 4242, AudioDirection::Playback, false, Some(role), AudioState::Running)));
    }
    if renders {
        stream.push((1200, render(1_000_000_000)));
    }
    play(stream, |_| {}, 3000)
}

#[test]
fn without_steam_a_game_is_recognised_by_what_it_does() {
    // Full-screen and a busy rendering engine: a game, whatever it sounds
    // like.
    assert_eq!(nameless(true, None, true).profile(&id(USER, GAME))["scenario"], "game");
    // The role of its audio and a busy rendering engine: a game too.
    assert_eq!(nameless(false, Some("Game"), true).profile(&id(USER, GAME))["scenario"], "game");
    // Either alone is not.
    let muted = nameless(false, None, true);
    assert_eq!(muted.profile(&id(USER, GAME))["scenario"], serde_json::Value::Null);
    assert_eq!(muted.profile(&id(USER, GAME))["devices"]["gpu"]["render"], 1.0);
    assert_eq!(nameless(true, None, false).profile(&id(USER, GAME))["scenario"], serde_json::Value::Null);
    // Music is a playback, whatever the rendering engine does.
    assert_eq!(nameless(false, Some("Music"), true).profile(&id(USER, GAME))["scenario"], "audio-playback");
    assert_eq!(nameless(false, Some("Music"), false).profile(&id(USER, GAME))["scenario"], "audio-playback");

    // The definition has to hold for a second. Both signals are true from
    // 1200 ms on; the subject is looked at, which alone makes it interactive.
    let mut driver = Driver::new();
    for (at, event) in [
        (0, unit_appeared(USER, GAME, GAME_CGROUP)),
        (10, task(4242, 730_000, "nameless", Some("/opt/game/bin"), GAME_CGROUP, &[], None)),
        (200, render(0)),
        (300, focus(1000, 4242, false)),
        (400, audio(7, 4242, AudioDirection::Playback, false, Some("Game"), AudioState::Running)),
        (1200, render(1_000_000_000)),
    ] {
        driver.feed(at, event);
    }
    assert_eq!(axis(&driver.profile(&id(USER, GAME)), "cpu"), "interactive", "a focused subject is interactive after half a second");
    driver.advance(2199);
    assert_eq!(driver.profile(&id(USER, GAME))["scenario"], serde_json::Value::Null);
    driver.advance(2200);
    let profile = driver.profile(&id(USER, GAME));
    assert_eq!(profile["scenario"], "game");
    // The definition stands on the `interactive` profile, so it gives every
    // lane; it ranks above the behaviour rule that made the subject
    // interactive first.
    assert_eq!(
        profile["evidence"],
        serde_json::json!([{
            "kind": "scenario",
            "rule": "io.kleinia.core/game",
            "confidence": 0.85,
            "lanes": ["cpu", "io", "mem", "scenario"]
        }])
    );
}

const CALL: &str = "app-gnome-zoom-6001.scope";
const CALL_CGROUP: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-zoom-6001.scope";

#[test]
fn a_focused_meeting_client_that_captures_audio_is_a_video_call() {
    let mut driver = play(
        vec![
            (0, Event::ManagerUp { manager: USER }),
            (0, unit_appeared(USER, CALL, CALL_CGROUP)),
            (10, task(6001, 9, "zoom", Some("/usr/bin/zoom"), CALL_CGROUP, &[], None)),
            // The launcher named the process `zoom`, which is no desktop entry.
            (20, Event::DesktopInfo { entry: None }),
            (
                100,
                Event::Focus {
                    uid: 1000,
                    pid: Some(6001),
                    app_id: Some("us.zoom.Zoom".to_owned()),
                    title: Some("Zoom Meeting".to_owned()),
                    fullscreen: false,
                },
            ),
            // A live microphone, and the speakers.
            (200, audio(11, 6001, AudioDirection::Capture, true, Some("Communication"), AudioState::Running)),
            (210, audio(12, 6001, AudioDirection::Playback, false, None, AudioState::Running)),
        ],
        |_| {},
        2000,
    );
    let profile = driver.profile(&id(USER, CALL));
    assert_eq!(profile["scenario"], "video-call");
    assert_eq!(axis(&profile, "cpu"), "interactive");
    assert_eq!(axis(&profile, "io"), "latency");
    assert_eq!(axis(&profile, "mem"), "stable");
    assert_eq!(profile["attention"]["state"], "focused");
    assert_eq!(
        profile["devices"]["audio"],
        serde_json::json!({"playback": true, "capturing": true, "roles": ["Communication"]})
    );
    assert_eq!(profile["identity"]["desktop_id"], serde_json::Value::Null);
    assert_eq!(
        profile["evidence"],
        serde_json::json!([
            {"kind": "scenario", "rule": "io.kleinia.core/video-call", "confidence": 0.9, "lanes": ["cpu", "io", "scenario"]},
            {"kind": "fallback", "rule": "io.kleinia.core/mem-stable", "confidence": 0.5, "lanes": ["mem"]}
        ])
    );
    // The scenario was published the moment its dwell ended, at 1200 ms;
    // the system-wide dwell counts from there.
    assert_eq!(driver.state(2000)["dominant"], serde_json::Value::Null, "not focused with that scenario for three seconds yet");
    driver.advance(4199);
    assert_eq!(driver.state(4199)["dominant"], serde_json::Value::Null);
    driver.advance(4200);
    assert_eq!(driver.state(4200)["dominant"]["scenario"], "video-call");

    // The microphone goes first. The speakers' stream has no role, so the
    // definition does not hold any more; leaving a scenario is not urgent
    // and waits for the quiet period.
    driver.feed(4300, audio_removed(11));
    assert_eq!(driver.profile(&id(USER, CALL))["scenario"], "video-call");
    driver.feed(4400, audio_removed(12));
    let outputs = driver.advance(7299);
    assert!(support::changed(&outputs).is_empty(), "still inside the quiet period");
    assert_eq!(driver.profile(&id(USER, CALL))["scenario"], "video-call");
    let outputs = driver.advance(7300);
    assert_eq!(support::changed(&outputs), [id(USER, CALL).as_str()]);
    let profile = driver.profile(&id(USER, CALL));
    assert_eq!(profile["scenario"], serde_json::Value::Null);
    assert_eq!(profile["devices"]["audio"], serde_json::Value::Null);
    // The user still looks at it, so it stays interactive.
    assert_eq!(axis(&profile, "cpu"), "interactive");
    assert_eq!(axis(&profile, "io"), "none");
    assert_eq!(driver.state(7300)["dominant"], serde_json::Value::Null, "and the system-wide scenario ended with it");
}

const MEETING: &str = "app-gnome-us.zoom.Zoom-6001.scope";
const MEETING_CGROUP: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-us.zoom.Zoom-6001.scope";

/// The desktop entry of the meeting client, as the lookup returns it.
fn meeting_entry() -> DesktopEntry {
    DesktopEntry {
        desktop_id: "us.zoom.Zoom".to_owned(),
        categories: ["Network", "AudioVideo"].iter().map(|category| (*category).to_owned()).collect(),
        workload: None,
    }
}

#[test]
fn a_meeting_client_is_a_call_only_while_it_carries_one() {
    let mut driver = Driver::new();
    for (at, event) in [
        (0, Event::ManagerUp { manager: USER }),
        (0, unit_appeared(USER, MEETING, MEETING_CGROUP)),
        (10, task(6001, 9, "zoom", Some("/usr/bin/zoom"), MEETING_CGROUP, &[], None)),
        // The scope names two candidates; the second one is installed.
        (20, Event::DesktopInfo { entry: None }),
        (30, Event::DesktopInfo { entry: Some(meeting_entry()) }),
        (100, focus(1000, 6001, false)),
    ] {
        driver.feed(at, event);
    }
    // Running and looked at, but no stream: the client is no call.
    driver.advance(3000);
    let profile = driver.profile(&id(USER, MEETING));
    assert_eq!(profile["identity"]["desktop_id"], "us.zoom.Zoom");
    assert_eq!(profile["scenario"], serde_json::Value::Null, "the desktop id alone is no call");
    assert_eq!(axis(&profile, "cpu"), "interactive");

    // A communication stream makes it a call, once the definition has held
    // for its dwell time.
    driver.feed(3000, audio(11, 6001, AudioDirection::Capture, true, Some("Communication"), AudioState::Running));
    driver.advance(3999);
    assert_eq!(driver.profile(&id(USER, MEETING))["scenario"], serde_json::Value::Null, "still inside the dwell");
    driver.advance(4000);
    assert_eq!(driver.profile(&id(USER, MEETING))["scenario"], "video-call");
}

const BLENDER: &str = "app-gnome-blender-7001.scope";
const BLENDER_CGROUP: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-blender-7001.scope";

/// A process of `name` that Steam launched with `appid` in its environment,
/// focused and doing nothing else.
fn steam_launched(unit: &str, cgroup: &str, name: &str, appid: &str) -> Driver {
    let exe = format!("/usr/bin/{name}");
    play(
        vec![
            (0, Event::ManagerUp { manager: USER }),
            (0, unit_appeared(USER, unit, cgroup)),
            (10, task(7001, 9, name, Some(&exe), cgroup, &[("SteamAppId", appid)], None)),
            // Neither name is a desktop entry that is installed.
            (20, Event::DesktopInfo { entry: None }),
            (300, focus(1000, 7001, false)),
        ],
        |_| {},
        4000,
    )
}

#[test]
fn steam_software_in_the_list_is_no_game() {
    // Steam sells applications, not only games: the id says which
    // application it is, and the game rule leaves the three shipped ids of
    // the software list alone.
    let driver = steam_launched(BLENDER, BLENDER_CGROUP, "blender", "365670");
    let profile = driver.profile(&id(USER, BLENDER));
    assert_eq!(profile["scenario"], serde_json::Value::Null);
    assert_eq!(profile["identity"]["steam_appid"], "365670");
    assert_eq!(
        profile["evidence"],
        serde_json::json!([
            {"kind": "fallback", "rule": "io.kleinia.core/focused-interactive", "confidence": 0.6, "lanes": ["cpu"]},
            {"kind": "fallback", "rule": "io.kleinia.core/io-none", "confidence": 0.9, "lanes": ["io"]},
            {"kind": "fallback", "rule": "io.kleinia.core/mem-stable", "confidence": 0.5, "lanes": ["mem"]}
        ]),
        "no name rule names it, so only what it does counts"
    );
    assert_eq!(axis(&profile, "cpu"), "interactive", "the user looks at it");

    // An application id the list does not name is a game.
    let game = steam_launched(BLENDER, BLENDER_CGROUP, "blender", "730");
    let profile = game.profile(&id(USER, BLENDER));
    assert_eq!(profile["scenario"], "game");
    assert_eq!(
        profile["evidence"],
        serde_json::json!([{
            "kind": "name",
            "rule": "io.kleinia.apps.games/steam-game",
            "confidence": 0.95,
            "lanes": ["cpu", "io", "mem", "scenario"]
        }])
    );
}

const LAUNCHED: &str = "app-gnome-cyberpunk2077-7002.scope";
const LAUNCHED_CGROUP: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-cyberpunk2077-7002.scope";

#[test]
fn a_process_a_game_launcher_started_is_a_game() {
    let driver = play(
        vec![
            (0, Event::ManagerUp { manager: USER }),
            (0, unit_appeared(USER, LAUNCHED, LAUNCHED_CGROUP)),
            // umu stamps the id of the game on the environment of every task
            // it started.
            (
                10,
                task(7002, 9, "cyberpunk2077.exe", Some("/games/cyberpunk/cyberpunk2077.exe"), LAUNCHED_CGROUP, &[("UMU_ID", "umu-1091500")], None),
            ),
            // Neither the process name nor the executable is a desktop entry
            // that is installed.
            (20, Event::DesktopInfo { entry: None }),
            (300, focus(1000, 7002, false)),
        ],
        |_| {},
        4000,
    );
    let profile = driver.profile(&id(USER, LAUNCHED));
    assert_eq!(profile["scenario"], "game");
    assert_eq!(axis(&profile, "cpu"), "interactive");
    assert_eq!(axis(&profile, "io"), "latency");
    assert_eq!(axis(&profile, "mem"), "stable");
    assert_eq!(
        profile["evidence"],
        serde_json::json!([{
            "kind": "name",
            "rule": "io.kleinia.apps.launchers/umu-game",
            "confidence": 0.9,
            "lanes": ["cpu", "io", "mem", "scenario"]
        }])
    );
}

const BUILD: &str = "session-2.scope";
const BUILD_CGROUP: &str = "/user.slice/user-1000.slice/session-2.scope";

/// Four cores, and 50 MB/s read in requests of 128 KiB.
const BUILD_LOAD: Growth = Growth {
    cores: 4.0,
    read_mb_s: 50.0,
    request_bytes: 128 * 1024,
    ..Growth::STILL
};

/// A login session with `make` and its compilers, or, without them, four
/// processes of a solver that nothing knows by name.
fn build(build_tools: bool) -> Vec<(u64, Event)> {
    let names: [(&str, &str, Option<&str>); 4] = match build_tools {
        true => [
            ("make", "/usr/bin/make", Some("make -j16")),
            ("gcc", "/usr/bin/gcc", Some("gcc -c a.c")),
            ("gcc", "/usr/bin/gcc", Some("gcc -c b.c")),
            ("ld", "/usr/bin/ld", None),
        ],
        false => [
            ("solver", "/opt/solver/bin", Some("solver --grid big")),
            ("solver-worker", "/opt/solver/bin", None),
            ("solver-worker", "/opt/solver/bin", None),
            ("solver-io", "/opt/solver/bin", None),
        ],
    };
    let mut stream = vec![
        (0, Event::ManagerUp { manager: SYSTEM }),
        (0, unit_appeared(SYSTEM, BUILD, BUILD_CGROUP)),
    ];
    for (index, (comm, exe, cmdline)) in names.into_iter().enumerate() {
        stream.push((10 + index as u64, task(5001 + index as u32, 7, comm, Some(exe), BUILD_CGROUP, &[], cmdline)));
    }
    stream.push((14, task(6001, 7, "cc1", Some("/usr/libexec/gcc/cc1"), BUILD_CGROUP, &[], None)));
    stream
}

#[test]
fn a_build_in_a_login_session_is_build_work() {
    let driver = play(build(true), |driver| driver.growing(SYSTEM, BUILD, BUILD_LOAD), 3000);
    let profile = driver.profile(BUILD);
    assert_eq!(profile["scenario"], "build");
    assert_eq!(axis(&profile, "cpu"), "throughput");
    assert_eq!(axis(&profile, "io"), "latency");
    assert_eq!(axis(&profile, "mem"), "stable");
    assert_eq!(profile["identity"]["launch"], "session");
    assert_eq!(profile["identity"]["names"], serde_json::json!(["cc1", "gcc", "ld", "make"]));
    assert_eq!(profile["identity"]["names_count"], 4);
    // Two compilers are one name and one executable.
    assert_eq!(profile["identity"]["exe_count"], 4);
    assert_eq!(profile["identity"]["exe"][0], "/usr/bin/gcc");
    // No focus source reported anything about this session.
    assert_eq!(profile["attention"]["state"], "unknown");
    assert_eq!(
        profile["evidence"],
        serde_json::json!([{
            "kind": "name",
            "rule": "io.kleinia.apps.dev/build-tools",
            "confidence": 0.9,
            "lanes": ["cpu", "io", "mem", "scenario"]
        }])
    );
    assert!(!profile.to_string().contains("-j16"), "a command line never reaches a profile");
}

#[test]
fn the_same_load_without_a_build_tool_is_batch_work_with_streaming_reads() {
    // The reading alone: four cores nobody looks at, and a sustained read
    // of large requests. The behaviour rules that conclude this have to hold
    // for two seconds, and a lateral change of the IO need waits for the
    // quiet period on top.
    let driver = play(build(false), |driver| driver.growing(SYSTEM, BUILD, BUILD_LOAD), 7000);
    let profile = driver.profile(BUILD);
    assert_eq!(profile["scenario"], "batch-compute");
    assert_eq!(axis(&profile, "cpu"), "throughput");
    assert_eq!(axis(&profile, "io"), "stream-read", "heavy, sequential and read, and not focused");
    assert_eq!(axis(&profile, "mem"), "streaming", "far more is read than kept");
    assert_eq!(profile["axes"]["io"]["source"], "io.kleinia.core/io-stream-read");
    assert_eq!(profile["axes"]["mem"]["source"], "io.kleinia.core/mem-streaming");
    assert_eq!(profile["axes"]["cpu"]["source"], "io.kleinia.core/batch-multicore");
}

const POSTGRES: &str = "postgresql-14.service";
const CRON: &str = "cron.service";
const POSTGRES_CGROUP: &str = "/system.slice/postgresql-14.service";
const CRON_CGROUP: &str = "/system.slice/cron.service";

#[test]
fn two_services_that_move_nothing_are_idle_and_sleep() {
    // The cgroup of systemd-resolved on the kleinia kernel, read twice with
    // nothing moving in between.
    let first = fixture("kleinia-system-service/a");
    let second = fixture("kleinia-system-service/b");
    assert_eq!(first, second);
    assert_eq!(first.cpu_usage_usec, 141_241);
    let mut driver = Driver::new();
    driver.counters(SYSTEM, POSTGRES, move |at_us| {
        let _ = at_us;
        first
    });
    driver.growing(SYSTEM, CRON, Growth::STILL);
    driver.play(vec![
        (0, Event::ManagerUp { manager: SYSTEM }),
        (
            0,
            Event::UnitAppeared {
                manager: SYSTEM,
                unit: POSTGRES.to_owned(),
                cgroup: POSTGRES_CGROUP.to_owned(),
                main_pid: Some(771),
            },
        ),
        (
            0,
            Event::UnitAppeared {
                manager: SYSTEM,
                unit: CRON.to_owned(),
                cgroup: CRON_CGROUP.to_owned(),
                main_pid: Some(900),
            },
        ),
        (10, task_seen(771, 5, "postgres", POSTGRES_CGROUP)),
        (11, task_seen(900, 6, "crond", CRON_CGROUP)),
        // The first tick asked whether the tasks hold DRM descriptors: none.
        (
            200,
            Event::GpuGone {
                task: wident_model::TaskId {
                    pid: 771,
                    start_ticks: 5,
                },
            },
        ),
        (
            201,
            Event::GpuGone {
                task: wident_model::TaskId {
                    pid: 900,
                    start_ticks: 6,
                },
            },
        ),
    ], 3000);

    for unit in [POSTGRES, CRON] {
        let profile = driver.profile(unit);
        assert_eq!(axis(&profile, "cpu"), "idle", "{unit}");
        assert_eq!(axis(&profile, "io"), "none", "{unit}");
        assert_eq!(axis(&profile, "mem"), "stable", "{unit}");
        assert_eq!(profile["scenario"], serde_json::Value::Null, "{unit}");
        assert_eq!(profile["identity"]["launch"], "system-service", "{unit}");
        assert_eq!(
            profile["devices"]["gpu"],
            serde_json::json!({"render": 0.0, "decode": 0.0, "compute": 0.0}),
            "{unit}: the scan found no descriptor"
        );
    }
    assert_eq!(driver.profile(POSTGRES)["axes"]["cpu"]["confidence"], 0.9);
    assert_eq!(driver.profile(CRON)["axes"]["cpu"]["source"], "io.kleinia.core/cpu-idle");
    // Both were sampled enough: nothing is sampled until something happens.
    assert_eq!(driver.engine.next_deadline_us(), None);
    let state = driver.state(3000);
    assert_eq!((state["subjects"].as_u64(), state["tasks"].as_u64()), (Some(2), Some(2)));
    assert_eq!(driver.engine.system_state(3000 * MS).dominant, None);
}
