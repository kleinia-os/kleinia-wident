// SPDX-License-Identifier: Apache-2.0
//! Tests of the PipeWire signal source.
//!
//! The tests that always run need no PipeWire daemon. They feed the pure
//! parts with the `pw-dump` of a desktop session and with made-up properties,
//! and they start monitors against sockets that accept a connection but are
//! no daemon.
//!
//! The tests marked `ignore` need PipeWire programs:
//!
//! * `desktop_session_playback_is_reported_from_start_to_removal` and
//!   `desktop_session_capture_is_reported` need a desktop session: a
//!   logged-in user whose daemon listens on `/run/user/<uid>/pipewire-0`,
//!   and `pw-cat`. They remove the variables libpipewire would otherwise use
//!   to find that daemon, so that the explicit socket path is what makes the
//!   connection. Both play and record at volume zero: nothing is heard.
//! * `a_daemon_that_dies_takes_its_streams_and_fails_the_monitor` and
//!   `stopping_the_monitor_ends_the_streams_it_still_has` need only the
//!   `pipewire` and `pw-cat` programs: they start a daemon of their own, one
//!   without any device, in a directory below `/tmp`.
//! * `root_reaches_the_daemon_of_another_user` needs root and, in
//!   `WIDENT_TEST_PIPEWIRE_UID`, the uid of a user who is logged in. When
//!   `WIDENT_TEST_PIPEWIRE_STREAM_PID` names a process of that user that has
//!   a stream, the stream has to be reported as well.
//!
//! The tests that talk to a daemon change the environment of the process,
//! which is one for all tests: they serialize each other. The ignored ones
//! are meant to be run on their own, one after the other.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use proptest::prelude::*;
use serde::Deserialize;
use wident_model::{AudioDirection, AudioState, Event};

mod common;
use common::skip_if;
use wident_providers::clock::{Clock, MonotonicClock};
use wident_providers::pipewire::{
    client_facts, props_from_dict, stream_facts, AudioMonitor, Change, ClientFacts, PipewireError,
    PropValue, Props, StreamFacts, StreamTable,
};
use wident_providers::sink::SharedSink;

/// The `pw-dump` of a desktop session: its clients and its nodes, with the
/// numbers replaced.
const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/pipewire/kleinia-nodes.json"
);

/// The `pw-dump` of a session whose applications reach the daemon through
/// `pipewire-pulse`: the node names the application, the client names the
/// proxy.
const PULSE_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/pipewire/pulse-attribution.json"
);

/// One object of a `pw-dump`.
#[derive(Deserialize)]
struct Dumped {
    id: u32,
    #[serde(rename = "type")]
    kind: String,
    info: serde_json::Value,
}

impl Dumped {
    fn props(&self) -> Props {
        props_from_json(&self.info["props"])
    }

    fn state(&self) -> Option<&str> {
        self.info["state"].as_str()
    }

    /// Whether the object is of the interface `name`.
    fn is_a(&self, name: &str) -> bool {
        self.kind == format!("PipeWire:Interface:{name}")
    }
}

fn fixture() -> Vec<Dumped> {
    dumped(FIXTURE)
}

/// The objects of the `pw-dump` at `path`.
fn dumped(path: &str) -> Vec<Dumped> {
    let bytes = fs::read(path).expect("the fixture exists");
    serde_json::from_slice(&bytes).expect("the fixture parses")
}

/// Feeds a `pw-dump` to a table, the clients before the nodes, and gives what
/// was reported about each stream node.
fn replay(objects: &[Dumped]) -> BTreeMap<u32, StreamFacts> {
    let mut table = StreamTable::new();
    for client in objects.iter().filter(|object| object.is_a("Client")) {
        table.client_added(client.id, &client.props());
    }
    let mut reported = BTreeMap::new();
    for node in objects.iter().filter(|object| object.is_a("Node")) {
        table.node_added(node.id, &node.props());
        for change in table.node_info(node.id, None, node.state()) {
            if let Change::Audio { node, facts } = change {
                reported.insert(node, facts);
            }
        }
    }
    reported
}

/// Reads properties the way `pw-dump` prints them: numbers and booleans are
/// not quoted.
fn props_from_json(value: &serde_json::Value) -> Props {
    value
        .as_object()
        .expect("properties are an object")
        .iter()
        .map(|(key, value)| {
            let value = match value {
                serde_json::Value::Bool(value) => PropValue::Bool(*value),
                serde_json::Value::Number(number) => PropValue::Int(
                    i32::try_from(number.as_i64().expect("a plain integer"))
                        .expect("a number that fits"),
                ),
                serde_json::Value::String(value) => PropValue::Str(value.clone()),
                other => panic!("unexpected property value {other}"),
            };
            (key.clone(), value)
        })
        .collect()
}

fn text(value: &str) -> PropValue {
    PropValue::Str(value.to_owned())
}

fn props(pairs: &[(&str, PropValue)]) -> Props {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

/// A playing stream of client `client`, with what the simplest real stream
/// carries.
fn playback(client: u32) -> Props {
    props(&[
        ("media.class", text("Stream/Output/Audio")),
        ("client.id", PropValue::Int(client as i32)),
        ("media.role", text("Music")),
    ])
}

fn no_change(changes: Vec<Change>) {
    assert!(changes.is_empty(), "nothing is to be reported: {changes:?}");
}

fn audio(changes: Vec<Change>) -> (u32, StreamFacts) {
    assert_eq!(changes.len(), 1, "one stream is to be reported: {changes:?}");
    match changes.into_iter().next().expect("one change") {
        Change::Audio { node, facts } => (node, facts),
        other => panic!("expected a stream to report, got {other:?}"),
    }
}

fn removed(changes: Vec<Change>) -> u32 {
    assert_eq!(changes.len(), 1, "one stream is gone: {changes:?}");
    match changes.into_iter().next().expect("one change") {
        Change::Removed { node } => node,
        other => panic!("expected a removed stream, got {other:?}"),
    }
}

#[test]
fn nodes_that_are_not_streams_produce_nothing() {
    let objects = fixture();
    let nodes: Vec<&Dumped> = objects.iter().filter(|object| object.is_a("Node")).collect();
    assert_eq!(nodes.len(), 5);
    // The fixture has two drivers, two MIDI bridges and a sink; the drivers
    // say nothing about what they are.
    let classes: Vec<String> = nodes
        .iter()
        .map(|node| {
            node.props()
                .get("media.class")
                .map(|class| class.text())
                .unwrap_or_default()
        })
        .collect();
    assert!(classes.iter().filter(|class| *class == "Midi/Bridge").count() == 2);
    assert!(classes.iter().any(|class| class == "Audio/Sink"));
    assert!(classes.iter().any(|class| class.is_empty()));

    let mut table = StreamTable::new();
    for node in &nodes {
        let props = node.props();
        assert!(stream_facts(&props, Some("running"), None).is_none(), "{classes:?}");
        no_change(table.node_added(node.id, &props));
        no_change(table.node_info(node.id, None, node.state()));
        // Not when it runs: a sink that plays is a device, not a stream.
        no_change(table.node_info(node.id, None, Some("running")));
        no_change(table.node_removed(node.id));
    }
}

/// The number a property of the fixture carries, as the process it names.
fn process_id(value: &PropValue) -> u32 {
    match value {
        PropValue::Int(value) => *value as u32,
        PropValue::Str(value) => value.parse().expect("a number"),
        PropValue::Bool(_) => panic!("a process id is a number"),
    }
}

#[test]
fn the_pid_is_the_one_the_daemon_vouched_for() {
    let clients: Vec<Dumped> = fixture()
        .into_iter()
        .filter(|object| object.is_a("Client"))
        .collect();
    assert_eq!(clients.len(), 9);
    let mut table = StreamTable::new();
    let mut differed = 0;
    for client in &clients {
        let known = client.props();
        // The registry announces a client with a few properties; the rest
        // comes with its info.
        let announced = props(&[("pipewire.sec.uid", PropValue::Int(1000))]);
        no_change(table.client_added(client.id, &announced));
        let node = 1000 + client.id;
        no_change(table.node_added(node, &playback(client.id)));
        // The stream plays before the client said which process it is.
        let (reported, before) = audio(table.node_info(node, None, Some("running")));
        assert_eq!((reported, before.pid), (node, None));
        let (reported, facts) = audio(table.client_info(client.id, Some(&known)));
        assert_eq!(reported, node);
        // What the daemon read is reported, whatever the client claims.
        assert_eq!(
            facts.pid,
            Some(process_id(known.get("pipewire.sec.pid").expect("the daemon names the process"))),
            "stream of client {}",
            client.id
        );
        differed += usize::from(
            known.get("pipewire.sec.pid") != known.get("application.process.id"),
        );
        table.node_removed(node);
    }
    // The session has clients whose process claims to be another one.
    assert!(differed >= 2);

    // Without a known client, nothing is claimed by the node: no process.
    no_change(table.node_added(2000, &playback(9999)));
    let (_, facts) = audio(table.node_info(2000, None, Some("running")));
    assert_eq!(facts.pid, None);
    // With the claim of the node itself, that one.
    let mut own = playback(9999);
    own.insert("application.process.id".to_owned(), text("4711"));
    let (_, facts) = audio(table.node_info(2000, Some(&own), None));
    assert_eq!(facts.pid, Some(4711));
}

#[test]
fn a_stream_of_a_pulse_client_belongs_to_the_application_its_node_names() {
    let reported = replay(&dumped(PULSE_FIXTURE));
    // The daemon vouched for the proxy; the node names the application,
    // whose user is the one of the credentials. The application is what the
    // stream belongs to, so that it is not counted for `pipewire-pulse`.
    let facts = reported.get(&61).expect("the stream is reported");
    assert_eq!(facts.pid, Some(4711));

    // The node of the second stream names a process of another user than
    // the one of the credentials. Such a claim is not followed: the stream
    // stays with the process the daemon vouched for.
    let facts = reported.get(&63).expect("the stream is reported");
    assert_eq!(facts.pid, Some(3600));
}

#[test]
fn an_update_keeps_the_properties_it_did_not_carry() {
    let mut table = StreamTable::new();
    no_change(table.client_added(34, &props(&[("pipewire.sec.pid", PropValue::Int(3369))])));
    no_change(table.node_added(70, &playback(34)));
    // A node that is still being created has no state to report.
    no_change(table.node_info(70, None, Some("creating")));
    let (node, first) = audio(table.node_info(70, None, Some("running")));
    assert_eq!(
        (node, first.role.as_deref(), first.state),
        (70, Some("Music"), AudioState::Running)
    );

    // An update that carries one property leaves class, client and state alone.
    let update = props(&[("media.role", text("Communication"))]);
    let (node, second) = audio(table.node_info(70, Some(&update), None));
    assert_eq!(
        (node, second.media_class.as_str(), second.pid, second.role.as_deref(), second.state),
        (70, "Stream/Output/Audio", Some(3369), Some("Communication"), AudioState::Running)
    );

    // An update that carries only a state leaves the properties alone.
    let (node, third) = audio(table.node_info(70, None, Some("idle")));
    assert_eq!(
        (node, third.role.as_deref(), third.state),
        (70, Some("Communication"), AudioState::Idle)
    );
}

#[test]
fn a_client_that_completes_later_makes_its_streams_be_reported_again() {
    let mut table = StreamTable::new();
    // The registry announces a client with a few properties only; what
    // identifies its process comes with its info.
    no_change(table.client_added(74, &props(&[("pipewire.sec.uid", PropValue::Int(1000))])));
    no_change(table.node_added(75, &playback(74)));
    // The node names its client, but neither of them names a process yet:
    // the stream is reported without one.
    let (node, facts) = audio(table.node_info(75, None, Some("running")));
    assert_eq!((node, facts.pid), (75, None));

    // What the daemon read from the credentials is the process.
    let trusted = props(&[("pipewire.sec.pid", PropValue::Int(5150))]);
    let (node, facts) = audio(table.client_info(74, Some(&trusted)));
    assert_eq!((node, facts.pid), (75, Some(5150)));

    // An update that changes nothing reported is not passed on.
    no_change(table.client_info(74, Some(&props(&[("application.name", text("pw-cat"))]))));

    // Without its client, the stream has no process again.
    let (node, facts) = audio(table.client_removed(74));
    assert_eq!((node, facts.pid), (75, None));
}

#[test]
fn the_direction_follows_the_class() {
    let cases = [
        ("Stream/Output/Audio", Some(AudioDirection::Playback)),
        ("Stream/Input/Audio", Some(AudioDirection::Capture)),
        ("Stream/Output/Video", Some(AudioDirection::Playback)),
        ("Stream/Input/Midi", Some(AudioDirection::Capture)),
        // Both are named: capturing is what the stream does first.
        ("Stream/Output/Input/Audio", Some(AudioDirection::Capture)),
        ("Stream/Duplex/Audio", None),
        ("Stream/Neither/Audio", None),
        ("Stream/", None),
        ("Midi/Bridge", None),
        ("Audio/Sink", None),
        ("Audio/Duplex", None),
        ("Stream", None),
    ];
    for (class, direction) in cases {
        let props = props(&[("media.class", text(class))]);
        assert_eq!(
            stream_facts(&props, Some("running"), None).map(|facts| facts.direction),
            direction,
            "{class}"
        );
    }
    // A class that only contains the words is not directed.
    let props = props(&[("media.class", text("Stream/XInput/Audio"))]);
    assert_eq!(stream_facts(&props, Some("running"), None), None);
}

#[test]
fn live_follows_the_rules_of_pipewire() {
    let cases = [
        (PropValue::Str("true".to_owned()), true),
        (PropValue::Str("1".to_owned()), true),
        (PropValue::Str("false".to_owned()), false),
        (PropValue::Str("0".to_owned()), false),
        (PropValue::Str("TRUE".to_owned()), false),
        (PropValue::Str("yes".to_owned()), false),
        (PropValue::Str("".to_owned()), false),
        (PropValue::Str("2".to_owned()), false),
        (PropValue::Bool(true), true),
        (PropValue::Bool(false), false),
        (PropValue::Int(1), true),
        (PropValue::Int(0), false),
        (PropValue::Int(2), false),
    ];
    let node = playback(34);
    for (value, live) in cases {
        let mut props = node.clone();
        props.insert("stream.is-live".to_owned(), value.clone());
        assert_eq!(
            stream_facts(&props, Some("running"), None).map(|facts| facts.live),
            Some(live),
            "{value:?}"
        );
    }
    // A stream that does not say it is live is not live.
    assert_eq!(stream_facts(&node, Some("running"), None).map(|facts| facts.live), Some(false));
}

#[test]
fn the_states_are_the_three_pipewire_schedules_in() {
    let node = playback(34);
    let cases = [
        ("running", Some(AudioState::Running)),
        ("idle", Some(AudioState::Idle)),
        ("suspended", Some(AudioState::Suspended)),
        ("creating", None),
        ("error", None),
        ("Running", None),
        ("", None),
    ];
    for (state, expected) in cases {
        assert_eq!(
            stream_facts(&node, Some(state), None).map(|facts| facts.state),
            expected,
            "{state:?}"
        );
    }
    assert_eq!(stream_facts(&node, None, None), None);

    // A node in a state that cannot be reported changes nothing: what was
    // reported last stands until a state comes that can be reported.
    let mut table = StreamTable::new();
    no_change(table.client_added(34, &props(&[])));
    no_change(table.node_added(70, &node));
    let (node, _) = audio(table.node_info(70, None, Some("running")));
    no_change(table.node_info(node, None, Some("error")));
    no_change(table.node_info(node, None, None));
    let (_, facts) = audio(table.node_info(node, None, Some("suspended")));
    assert_eq!(facts.state, AudioState::Suspended);
}

#[test]
fn what_did_not_change_is_not_reported_again() {
    let mut table = StreamTable::new();
    no_change(table.client_added(34, &props(&[("pipewire.sec.pid", PropValue::Int(3369))])));
    no_change(table.node_added(70, &playback(34)));
    audio(table.node_info(70, None, Some("running")));
    // The same update again, with nothing new carried: nothing is reported.
    no_change(table.node_info(70, None, Some("running")));
    no_change(table.node_info(70, None, None));
    no_change(table.node_info(70, Some(&props(&[])), None));
    // A property that is not reported does not make a report either.
    no_change(table.node_info(70, Some(&props(&[("node.name", text("again"))])), None));
    // A client update that changes nothing reported does not either.
    no_change(table.client_info(34, Some(&props(&[("application.name", text("WirePlumber"))]))));

    // A node that was never reported is not reported as removed.
    no_change(table.node_added(71, &props(&[("media.class", text("Audio/Sink"))])));
    no_change(table.node_removed(71));
    // One that was is reported as removed exactly once.
    assert_eq!(removed(table.node_removed(70)), 70);
    no_change(table.node_removed(70));
    no_change(table.node_removed(70));
}

#[test]
fn ending_the_table_reports_every_stream_as_removed() {
    let mut table = StreamTable::new();
    no_change(table.client_added(34, &props(&[("pipewire.sec.pid", PropValue::Int(3369))])));
    no_change(table.node_added(70, &playback(34)));
    no_change(table.node_added(71, &playback(34)));
    no_change(table.node_added(72, &props(&[("media.class", text("Audio/Sink"))])));
    audio(table.node_info(70, None, Some("running")));
    audio(table.node_info(71, None, Some("idle")));
    no_change(table.node_info(72, None, Some("running")));

    let gone: Vec<u32> = table
        .clear()
        .into_iter()
        .map(|change| match change {
            Change::Removed { node } => node,
            other => panic!("expected removals, got {other:?}"),
        })
        .collect();
    assert_eq!(gone, [70, 71]);
    no_change(table.clear());

    // Afterwards the table starts over: the clients are gone, so a stream
    // that comes back has no process until its client does.
    no_change(table.node_added(70, &playback(34)));
    let (_, facts) = audio(table.node_info(70, None, Some("running")));
    assert_eq!(facts.pid, None);
}

#[test]
fn an_id_that_comes_back_replaces_what_was_reported_under_it() {
    let mut table = StreamTable::new();
    no_change(table.client_added(34, &props(&[("pipewire.sec.pid", PropValue::Int(3369))])));
    no_change(table.node_added(70, &playback(34)));
    audio(table.node_info(70, None, Some("running")));

    // The daemon reuses ids. A stream that was not seen leaving is ended by
    // the announcement of the next object with that id, and the next object
    // starts without anything of the earlier one.
    let mut next = props(&[
        ("media.class", text("Stream/Input/Audio")),
        ("client.id", PropValue::Int(34)),
    ]);
    next.insert("media.role".to_owned(), text("Communication"));
    let changes = table.node_added(70, &next);
    assert_eq!(removed(changes.clone()), 70, "{changes:?}");
    assert_eq!(changes.len(), 1, "{changes:?}");
    let (node, facts) = audio(table.node_info(70, None, Some("running")));
    assert_eq!(
        (node, facts.media_class.as_str(), facts.role.as_deref(), facts.direction),
        (70, "Stream/Input/Audio", Some("Communication"), AudioDirection::Capture)
    );
}

#[test]
fn the_app_id_is_the_one_a_portal_vouched_for() {
    let portal = props(&[("pipewire.access.portal.app_id", text("org.example.Player"))]);
    let from_client = ClientFacts {
        pid: Some(10),
        uid: Some(1000),
        app_id: Some("org.example.Client".to_owned()),
    };

    // Nothing is invented for a plain stream.
    let plain = stream_facts(&playback(34), Some("running"), None).and_then(|facts| facts.app_id);
    assert_eq!(plain, None);
    // The node's own property wins over the client's.
    let mut node = playback(34);
    node.insert("pipewire.access.portal.app_id".to_owned(), text("org.example.Node"));
    let own = stream_facts(&node, Some("running"), Some(&from_client))
        .and_then(|facts| facts.app_id);
    assert_eq!(own, Some("org.example.Node".to_owned()));
    // Failing that, the client's is reported.
    let inherited = stream_facts(&playback(34), Some("running"), Some(&from_client))
        .and_then(|facts| facts.app_id);
    assert_eq!(inherited, Some("org.example.Client".to_owned()));

    let facts = client_facts(&portal);
    assert_eq!((facts.pid, facts.app_id.as_deref()), (None, Some("org.example.Player")));
}

#[test]
fn values_that_name_nothing_are_not_reported() {
    let cases: [(&str, PropValue); 8] = [
        ("application.process.id", PropValue::Int(0)),
        ("application.process.id", PropValue::Int(-1)),
        ("application.process.id", PropValue::Int(-2147483648)),
        ("application.process.id", text("0")),
        ("application.process.id", text("4 711")),
        ("application.process.id", text("")),
        ("application.process.id", text("pw-cat")),
        ("application.process.id", PropValue::Bool(true)),
    ];
    for (key, value) in cases {
        let mut node = playback(9999);
        node.insert(key.to_owned(), value.clone());
        assert_eq!(
            stream_facts(&node, Some("running"), None).and_then(|facts| facts.pid),
            None,
            "{value:?}"
        );
    }
    let mut node = playback(9999);
    node.insert("application.process.id".to_owned(), text("4294967295"));
    let largest = stream_facts(&node, Some("running"), None).and_then(|facts| facts.pid);
    assert_eq!(largest, Some(u32::MAX));

    // A client id that is not a number leaves the stream without its client.
    let mut node = playback(34);
    node.insert("client.id".to_owned(), text("thirty-four"));
    no_change(StreamTable::new().node_added(70, &node));

    // Empty texts are absent.
    let mut node = playback(34);
    node.insert("media.role".to_owned(), text(""));
    let role = stream_facts(&node, Some("running"), None).and_then(|facts| facts.role);
    assert_eq!(role, None);
}

#[test]
fn a_value_of_every_variant_is_read_as_what_it_says() {
    let mut node = playback(34);
    node.insert("media.role".to_owned(), PropValue::Int(7));
    node.insert("media.category".to_owned(), PropValue::Bool(false));
    node.insert("client.id".to_owned(), text("34"));
    let facts = stream_facts(&node, Some("running"), None).expect("the node is a stream");
    assert_eq!((facts.role.as_deref(), facts.category.as_deref()), (Some("7"), Some("false")));

    let mut node = playback(34);
    node.insert("media.class".to_owned(), PropValue::Int(75));
    assert_eq!(stream_facts(&node, Some("running"), None), None);
    assert_eq!(PropValue::Bool(true).text(), "true");
    assert_eq!(PropValue::Int(-3).text(), "-3");
    assert_eq!(PropValue::Str("x".to_owned()).text(), "x");
}

#[test]
fn the_properties_of_the_binding_are_copied_as_text() {
    let properties = pipewire::properties::properties! {
        "media.class" => "Stream/Output/Audio",
        "client.id" => "34",
        "stream.is-live" => "true",
        "media.role" => "Music",
    };
    let props = props_from_dict(properties.dict());
    assert_eq!(props.len(), 4);
    assert_eq!(props.get("client.id"), Some(&PropValue::Str("34".to_owned())));
    assert_eq!(props.get("stream.is-live"), Some(&PropValue::Str("true".to_owned())));
    // PipeWire sends numbers as text; they are still read as numbers.
    let mut table = StreamTable::new();
    no_change(table.client_added(34, &props_from_dict(
        pipewire::properties::properties! { "pipewire.sec.pid" => "3369" }.dict(),
    )));
    no_change(table.node_added(70, &props));
    let (node, facts) = audio(table.node_info(70, None, Some("running")));
    assert_eq!(
        (node, facts.pid, facts.live, facts.role.as_deref()),
        (70, Some(3369), true, Some("Music"))
    );
}

#[test]
fn a_value_that_is_not_text_is_copied_with_a_replacement() {
    let mut properties = pipewire::properties::PropertiesBox::new();
    properties.insert("media.role", [0xff, b'M', b'u', b's', b'i', b'c']);
    properties.insert([0xff, b'k'], "v");
    let props = props_from_dict(properties.dict());
    assert_eq!(props.len(), 2);
    assert_eq!(
        props.get("media.role"),
        Some(&PropValue::Str("\u{FFFD}Music".to_owned()))
    );
    assert_eq!(props.get("\u{FFFD}k"), Some(&PropValue::Str("v".to_owned())));
}

/// Serializes the tests that change the environment or talk to a daemon: the
/// environment is one for the whole process, and libpipewire reads it.
static SESSION: Mutex<()> = Mutex::new(());

fn session() -> MutexGuard<'static, ()> {
    SESSION.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A clock that stands still.
struct FrozenClock(u64);

impl Clock for FrozenClock {
    fn now_us(&self) -> u64 {
        self.0
    }
}

/// A sink that keeps what it is given.
#[derive(Clone, Default)]
struct Recorder {
    events: Arc<Mutex<Vec<(u64, Event)>>>,
}

impl Recorder {
    fn sink(&self) -> SharedSink {
        let events = Arc::clone(&self.events);
        Arc::new(move |at_us, event| events.lock().unwrap().push((at_us, event)))
    }

    fn snapshot(&self) -> Vec<(u64, Event)> {
        self.events.lock().unwrap().clone()
    }

    /// Waits until `condition` holds for the events seen so far, looking
    /// every 20 ms for at most half a minute. Fails with everything seen
    /// when it never does.
    fn wait_for<T>(
        &self,
        what: &str,
        mut condition: impl FnMut(&[(u64, Event)]) -> Option<T>,
    ) -> T {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let seen = self.snapshot();
            if let Some(found) = condition(&seen) {
                return found;
            }
            assert!(
                Instant::now() < deadline,
                "gave up waiting for {what}; events seen so far: {:#?}",
                seen
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A path below `/tmp` that no daemon listens on.
fn abandoned_socket() -> PathBuf {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is past the epoch")
        .as_nanos();
    PathBuf::from(format!("/tmp/wident-pipewire-source-{}-{unique}.sock", std::process::id()))
}

#[test]
fn a_relative_path_is_refused() {
    let events = Recorder::default();
    let error = AudioMonitor::start(
        PathBuf::from("pipewire-0"),
        1000,
        events.sink(),
        Arc::new(FrozenClock(1)),
    )
    .expect_err("a relative name would be resolved against a runtime directory");
    assert_eq!(
        error,
        PipewireError::InvalidSocket {
            socket: "pipewire-0".to_owned(),
            reason: "the path is not absolute",
        }
    );
}

#[test]
fn a_socket_nobody_listens_on_fails_the_start() {
    let _session = session();
    let events = Recorder::default();
    let socket = abandoned_socket();
    let error = AudioMonitor::start(socket.clone(), 1000, events.sink(), Arc::new(FrozenClock(1)))
        .expect_err("no daemon listens on the socket");
    assert!(
        matches!(
            &error,
            PipewireError::Os {
                operation: "connecting to the daemon",
                socket: reported,
                ..
            } if reported == &socket.display().to_string()
        ),
        "{error}"
    );
    // Nothing was reported, and the socket was not created by trying.
    assert!(events.snapshot().is_empty());
    assert!(!socket.exists());
}

/// Binds a socket below `/tmp` that accepts the one connection a monitor
/// makes, on a thread of its own. The connection is handed to the caller
/// when `keep` is set, and closed as soon as it was accepted otherwise.
fn listening_socket(label: &'static str, keep: bool) -> (Scratch, PathBuf, Receiver<UnixStream>) {
    let scratch = Scratch::new(label);
    let socket = scratch.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).expect("the socket is bound");
    let (accepted, connection) = mpsc::channel();
    thread::spawn(move || {
        let (connection, _) = listener.accept().expect("the monitor connects");
        if keep {
            let _ = accepted.send(connection);
        }
    });
    (scratch, socket, connection)
}

#[test]
fn a_peer_that_hangs_up_fails_the_start_with_what_the_connection_said() {
    let _session = session();
    let (_scratch, socket, _connection) = listening_socket("hangs-up", false);
    let events = Recorder::default();
    let error = AudioMonitor::start(socket, 1000, events.sink(), Arc::new(FrozenClock(1)))
        .expect_err("whoever listened is gone");
    assert!(
        matches!(
            &error,
            PipewireError::Daemon {
                id: 0,
                message,
                ..
            } if message == "connection error"
        ),
        "{error}"
    );
    assert!(events.snapshot().is_empty());
}

#[test]
fn a_peer_that_never_greets_fails_the_start() {
    let _session = session();
    let (_scratch, socket, connection) = listening_socket("silent", true);
    let events = Recorder::default();
    let before = Instant::now();
    let error = AudioMonitor::start(socket.clone(), 1000, events.sink(), Arc::new(FrozenClock(1)))
        .expect_err("whoever listens does not answer");
    assert_eq!(
        error,
        PipewireError::NoGreeting {
            socket: socket.display().to_string(),
            seconds: 5,
        }
    );
    assert!(before.elapsed() >= Duration::from_secs(5));
    assert!(events.snapshot().is_empty());
    // The monitor gave up its end of the connection: after what the client
    // said, the peer reads end of file instead of waiting forever.
    let mut peer = connection.recv().expect("the peer holds the connection");
    peer.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("the timeout is set");
    let mut said = Vec::new();
    peer.read_to_end(&mut said).expect("the client's end is closed");
    assert!(!said.is_empty(), "the client introduced itself first");
}

#[test]
fn a_remote_in_the_environment_is_refused() {
    let _session = session();
    std::env::set_var("PIPEWIRE_REMOTE", "pipewire-9");
    let events = Recorder::default();
    let started = AudioMonitor::start(
        abandoned_socket(),
        1000,
        events.sink(),
        Arc::new(FrozenClock(1)),
    );
    std::env::remove_var("PIPEWIRE_REMOTE");
    let error = started.expect_err("the variable would send the monitor elsewhere");
    assert_eq!(error, PipewireError::Environment { variable: "PIPEWIRE_REMOTE" });
    assert!(events.snapshot().is_empty());
}

#[test]
fn errors_say_what_they_are_about() {
    let socket = "/run/user/1000/pipewire-0".to_owned();
    let cases = [
        (
            PipewireError::Os {
                socket: socket.clone(),
                operation: "connecting to the daemon",
                errno: Some(libc::EHOSTDOWN),
            },
            format!("connecting to the daemon for the PipeWire socket {socket} failed: "),
        ),
        (
            PipewireError::Daemon {
                socket: socket.clone(),
                id: 0,
                seq: 7,
                res: -32,
                message: "connection error".to_owned(),
            },
            format!("the PipeWire daemon at {socket} reported an error for proxy 0 (sequence 7): "),
        ),
        (
            PipewireError::NoGreeting {
                socket: socket.clone(),
                seconds: 5,
            },
            format!("the PipeWire daemon at {socket} sent no greeting within 5 s"),
        ),
        (
            PipewireError::Library {
                socket: socket.clone(),
                operation: "binding a node",
                detail: "No memory".to_owned(),
            },
            format!("binding a node for the PipeWire socket {socket} failed: No memory"),
        ),
    ];
    for (error, expected) in cases {
        let shown = error.to_string();
        assert!(shown.starts_with(&expected), "{shown}");
        assert!(std::error::Error::source(&error).is_none());
    }
    let shown = PipewireError::Daemon {
        socket,
        id: 0,
        seq: 7,
        res: -32,
        message: "connection error".to_owned(),
    }
    .to_string();
    assert!(shown.ends_with("os error 32): connection error"), "{shown}");
    let shown = PipewireError::ThreadPanicked.to_string();
    assert_eq!(shown, "the PipeWire monitor thread ended by unwinding");
}

/// A directory below `/tmp` that exists for one test and is removed when the
/// guard is dropped, also when the test fails.
struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let path = PathBuf::from(format!(
            "/tmp/wident-pipewire-source-{}-{label}",
            std::process::id()
        ));
        match fs::remove_dir_all(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("leftover scratch directory cannot be removed: {error}"),
        }
        fs::create_dir(&path).expect("the scratch directory is created");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A WAV file with a 440 Hz sine: mono, 16 bit, 48 kHz.
fn sine_wav(seconds: u32) -> Vec<u8> {
    const RATE: u32 = 48_000;
    let samples: Vec<i16> = (0..RATE * seconds)
        .map(|index| {
            let angle = 2.0 * std::f64::consts::PI * 440.0 * f64::from(index) / f64::from(RATE);
            (8000.0 * angle.sin()) as i16
        })
        .collect();
    let data: Vec<u8> = samples
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect();
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&u32::try_from(36 + data.len()).expect("a short tone").to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&RATE.to_le_bytes());
    wav.extend_from_slice(&(RATE * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&u32::try_from(data.len()).expect("a short tone").to_le_bytes());
    wav.extend_from_slice(&data);
    wav
}

/// The daemon of the user the test runs as.
struct Daemon {
    uid: u32,
    /// Where the daemon listens.
    socket: PathBuf,
    /// The directory a client of the daemon looks in to find it.
    runtime_dir: PathBuf,
}

/// Removes the variables libpipewire would use to find a daemon. The monitor
/// then gets by with the socket alone, which is what a system service has.
fn forget_daemon_variables() {
    for variable in ["PIPEWIRE_REMOTE", "PIPEWIRE_RUNTIME_DIR", "XDG_RUNTIME_DIR"] {
        std::env::remove_var(variable);
    }
}

fn own_daemon() -> Daemon {
    forget_daemon_variables();
    // SAFETY: `getuid` has no preconditions.
    let uid = unsafe { libc::getuid() };
    Daemon {
        uid,
        socket: PathBuf::from(format!("/run/user/{uid}/pipewire-0")),
        runtime_dir: PathBuf::from(format!("/run/user/{uid}")),
    }
}

/// Starts `pw-cat` with what it needs to find the daemon. It is a client like
/// any other, and the test took the runtime directory out of the environment.
fn pw_cat(daemon: &Daemon, arguments: &[&str], properties: &str) -> Command {
    let mut command = Command::new("pw-cat");
    command
        .args(arguments)
        .env("PIPEWIRE_PROPS", properties)
        .env("XDG_RUNTIME_DIR", &daemon.runtime_dir)
        .stdin(Stdio::null());
    command
}

fn start(socket: PathBuf, uid: u32, events: &Recorder) -> AudioMonitor {
    AudioMonitor::start(socket, uid, events.sink(), Arc::new(MonotonicClock))
        .unwrap_or_else(|error| panic!("the monitor cannot be started: {error}"))
}

fn wait_for_removal(events: &Recorder, node: u32) {
    events.wait_for("the stream being reported as removed", |seen| {
        seen.iter().find(|(_, event)| {
            matches!(
                event,
                Event::AudioRemoved { uid: _, node: gone } if *gone == node
            )
        })
        .map(|_| ())
    });
}

fn timestamps_are_observations(events: &[(u64, Event)]) {
    let stamps: Vec<u64> = events.iter().map(|(at_us, _)| *at_us).collect();
    assert!(stamps.iter().all(|at_us| *at_us > 0), "{stamps:?}");
    assert!(stamps.windows(2).all(|pair| pair[0] <= pair[1]), "{stamps:?}");
}

#[test]
#[ignore = "needs a desktop session: a daemon on /run/user/<uid>/pipewire-0, and pw-cat"]
fn desktop_session_playback_is_reported_from_start_to_removal() {
    let _session = session();
    let daemon = own_daemon();
    let scratch = Scratch::new("playback");
    let tone = scratch.path().join("tone.wav");
    fs::write(&tone, sine_wav(5)).expect("the tone is written");

    let events = Recorder::default();
    let mut monitor = start(daemon.socket.clone(), daemon.uid, &events);

    let mut player = pw_cat(&daemon, &["-p", "--volume", "0"], "{ media.role=Music }")
        .arg(&tone)
        .spawn()
        .expect("pw-cat starts");
    let player_pid = player.id();

    // The stream is reported once it plays.
    let (node, running) = events.wait_for("the stream playing in state running", |seen| {
        seen.iter().find_map(|(_, event)| match event {
            Event::Audio {
                node,
                pid,
                state: AudioState::Running,
                ..
            } if *pid == Some(player_pid) => Some((*node, event.clone())),
            _ => None,
        })
    });
    let Event::Audio {
        media_class,
        uid: reported_uid,
        app_id,
        role,
        category,
        live,
        direction,
        ..
    } = running
    else {
        panic!("an audio event was waited for: {running:?}");
    };
    assert_eq!(media_class, "Stream/Output/Audio");
    assert_eq!(reported_uid, daemon.uid);
    assert_eq!(role.as_deref(), Some("Music"));
    assert_eq!(category.as_deref(), Some("Playback"));
    assert_eq!(app_id, None);
    assert!(live);
    assert_eq!(direction, AudioDirection::Playback);

    // The tone ends, the player exits, and the stream is reported as gone.
    let status = player.wait().expect("pw-cat is waited for");
    assert!(status.success(), "pw-cat played the tone: {status}");
    wait_for_removal(&events, node);

    monitor.stop().expect("the monitor stops without a failure");
    assert_eq!(monitor.failure(), None);
    monitor.stop().expect("stopping twice does nothing");
    assert!(!events.snapshot().is_empty());
    timestamps_are_observations(&events.snapshot());
}

#[test]
#[ignore = "needs a desktop session: a daemon on /run/user/<uid>/pipewire-0, and pw-cat"]
fn desktop_session_capture_is_reported() {
    let _session = session();
    let daemon = own_daemon();
    let scratch = Scratch::new("capture");

    let events = Recorder::default();
    let mut monitor = start(daemon.socket.clone(), daemon.uid, &events);

    // The stream captures what the default output plays, so that no
    // microphone is needed.
    let mut recorder = pw_cat(
        &daemon,
        &["-r", "--volume", "0"],
        "{ media.role=Music stream.capture.sink=true }",
    )
    .arg(scratch.path().join("recording.wav"))
    .spawn()
    .expect("pw-cat starts");
    let recorder_pid = recorder.id();

    let (node, capturing) = events.wait_for("the recording stream", |seen| {
        seen.iter().find_map(|(_, event)| match event {
            Event::Audio { node, pid, .. } if *pid == Some(recorder_pid) => {
                Some((*node, event.clone()))
            }
            _ => None,
        })
    });
    let Event::Audio {
        media_class,
        uid: reported_uid,
        role,
        category,
        direction,
        ..
    } = capturing
    else {
        panic!("an audio event was waited for: {capturing:?}");
    };
    assert_eq!(media_class, "Stream/Input/Audio");
    assert_eq!(reported_uid, daemon.uid);
    assert_eq!(role.as_deref(), Some("Music"));
    assert_eq!(category.as_deref(), Some("Capture"));
    assert_eq!(direction, AudioDirection::Capture);

    // `pw-cat` records until it is ended; the stream is then reported as gone.
    recorder.kill().expect("pw-cat is ended");
    recorder.wait().expect("pw-cat is waited for");
    wait_for_removal(&events, node);

    monitor.stop().expect("the monitor stops without a failure");
    assert_eq!(monitor.failure(), None);
    timestamps_are_observations(&events.snapshot());
}

#[test]
#[ignore = "needs root, the daemon of another user, and WIDENT_TEST_PIPEWIRE_UID naming that user"]
fn root_reaches_the_daemon_of_another_user() {
    let _session = session();
    forget_daemon_variables();
    // SAFETY: `getuid` has no preconditions.
    let own = unsafe { libc::getuid() };
    let named = std::env::var("WIDENT_TEST_PIPEWIRE_UID").ok().and_then(|uid| uid.parse().ok());
    // Not root, or nobody whose daemon to watch is named: skipped, and
    // said so.
    skip_if!(own != 0 || named.is_none(), "needs root and WIDENT_TEST_PIPEWIRE_UID naming another user");
    let target = named.expect("the test named a user whose daemon to watch");
    assert_ne!(target, own, "the user to watch is another one");

    let events = Recorder::default();
    let socket = PathBuf::from(format!("/run/user/{target}/pipewire-0"));
    let mut monitor = start(socket, target, &events);

    // A stream that is known to exist has to be reported; its process is
    // named by the one who runs the test.
    let expected = std::env::var("WIDENT_TEST_PIPEWIRE_STREAM_PID").ok().map(|pid| {
        pid.parse::<u32>()
            .expect("WIDENT_TEST_PIPEWIRE_STREAM_PID is a pid")
    });
    if let Some(expected) = expected {
        let (_, event) = events.wait_for("the stream of the other user", |seen| {
            seen.iter().find_map(|(at_us, event)| match event {
                Event::Audio { pid: Some(pid), .. } if *pid == expected => {
                    Some((*at_us, event.clone()))
                }
                _ => None,
            })
        });
        let Event::Audio { uid, .. } = event else {
            panic!("an audio event was waited for: {event:?}");
        };
        assert_eq!(uid, target);
    } else {
        thread::sleep(Duration::from_secs(3));
    }

    // The connection held, and whatever was reported belongs to the user.
    assert_eq!(monitor.failure(), None);
    for (_, event) in events.snapshot() {
        if let Event::Audio { uid, .. } = event {
            assert_eq!(uid, target);
        }
    }
    monitor.stop().expect("the monitor stops without a failure");
}

/// The configuration of a daemon a test starts for itself: no device, no
/// PulseAudio socket and no session manager, only the protocol and what a
/// client needs to create a stream node. Nothing in it touches the daemon of
/// the session the test runs in.
const PRIVATE_DAEMON: &str = "\
context.properties = {
    link.max-buffers = 16
    core.daemon = true
    core.name = pipewire-0
    settings.check-quantum = false
    settings.check-rate = false
}

context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    audio.adapt     = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}

context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-access }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
    { name = libpipewire-module-spa-node-factory }
]

context.objects = [
    { factory = spa-node-factory
        args = {
            factory.name    = support.node.driver
            node.name       = Dummy-Driver
            node.group      = pipewire.dummy
            priority.driver = 20000
        }
    }
]
";

/// A PipeWire daemon started by the test. It listens on a socket in a
/// directory of its own below `/tmp`, and it is ended when the guard is
/// dropped.
struct PrivateDaemon {
    process: Child,
    socket: PathBuf,
    _scratch: Scratch,
}

impl PrivateDaemon {
    fn start() -> Self {
        let scratch = Scratch::new("daemon");
        let configuration = scratch.path().join("daemon.conf");
        fs::write(&configuration, PRIVATE_DAEMON).expect("the configuration is written");
        let mut process = Command::new("pipewire")
            .arg("-c")
            .arg(&configuration)
            // The daemon puts its socket into this directory and nowhere else.
            .env("PIPEWIRE_RUNTIME_DIR", scratch.path())
            .env_remove("PIPEWIRE_CORE")
            .env_remove("PIPEWIRE_REMOTE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("pipewire starts");
        let socket = scratch.path().join("pipewire-0");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !socket.exists() {
            let exited = process.try_wait().expect("the daemon is asked about");
            assert!(exited.is_none(), "the daemon exited at once: {exited:?}");
            assert!(
                Instant::now() < deadline,
                "the daemon did not listen on {}",
                socket.display()
            );
            thread::sleep(Duration::from_millis(20));
        }
        Self {
            process,
            socket,
            _scratch: scratch,
        }
    }

    /// Starts a playing stream of the role `role` on the daemon. Nothing
    /// links it, so it stays until it is ended.
    fn stream(&self, role: &str, tone: &Path) -> Child {
        Command::new("pw-cat")
            .args(["-p", "--volume", "0", "--target", "0"])
            .env("PIPEWIRE_PROPS", format!("{{ media.role={role} }}"))
            .arg("--remote")
            .arg(&self.socket)
            .arg(tone)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("pw-cat starts")
    }
}

impl Drop for PrivateDaemon {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Waits until the stream of the process `pid` is reported, and returns its
/// node.
fn stream_of(events: &Recorder, pid: u32) -> u32 {
    events.wait_for("the stream of a player", |seen| {
        seen.iter().find_map(|(_, event)| match event {
            Event::Audio {
                node,
                pid: owner,
                ..
            } if *owner == Some(pid) => Some(*node),
            _ => None,
        })
    })
}

/// Waits until the loop of the monitor ended by itself, and returns what
/// ended it.
fn what_ended_the_loop(monitor: &AudioMonitor) -> PipewireError {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(failure) = monitor.failure() {
            return failure;
        }
        assert!(Instant::now() < deadline, "the loop did not end by itself");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "needs the pipewire and pw-cat programs"]
fn stopping_the_monitor_ends_the_streams_it_still_has() {
    let _session = session();
    forget_daemon_variables();
    let daemon = PrivateDaemon::start();
    let scratch = Scratch::new("stopping");
    let tone = scratch.path().join("tone.wav");
    fs::write(&tone, sine_wav(30)).expect("the tone is written");

    let events = Recorder::default();
    let mut monitor = start(daemon.socket.clone(), 4242, &events);
    let mut players = Vec::new();
    let mut nodes = Vec::new();
    for role in ["Music", "Game", "Communication"] {
        let player = daemon.stream(role, &tone);
        nodes.push(stream_of(&events, player.id()));
        players.push(player);
    }
    assert_eq!(monitor.failure(), None);

    monitor.stop().expect("the monitor stops without a failure");
    // Every stream it still had is reported as gone, and nothing came after
    // the stop returned.
    let seen = events.snapshot();
    for node in &nodes {
        let gone = seen
            .iter()
            .filter(|(_, event)| {
                matches!(
                    event,
                    Event::AudioRemoved { uid: _, node: gone } if gone == node
                )
            })
            .count();
        assert_eq!(gone, 1, "stream {node}");
    }
    assert_eq!(monitor.failure(), None);
    assert_eq!(events.snapshot().len(), seen.len());
    for player in &mut players {
        let _ = player.kill();
        let _ = player.wait();
    }
    timestamps_are_observations(&seen);
}

#[test]
#[ignore = "needs the pipewire and pw-cat programs"]
fn a_daemon_that_dies_takes_its_streams_and_fails_the_monitor() {
    let _session = session();
    forget_daemon_variables();
    let mut daemon = PrivateDaemon::start();
    let scratch = Scratch::new("dying");
    let tone = scratch.path().join("tone.wav");
    fs::write(&tone, sine_wav(30)).expect("the tone is written");

    let events = Recorder::default();
    let mut monitor = start(daemon.socket.clone(), 4242, &events);
    let mut players = Vec::new();
    let mut nodes = Vec::new();
    for role in ["Music", "Game", "Communication"] {
        let player = daemon.stream(role, &tone);
        nodes.push(stream_of(&events, player.id()));
        players.push(player);
    }
    assert_eq!(monitor.failure(), None);

    // The daemon is gone without a word: nothing is removed, the connection
    // just ends.
    daemon.process.kill().expect("the daemon is ended");
    for node in &nodes {
        wait_for_removal(&events, *node);
    }
    let failure = what_ended_the_loop(&monitor);
    assert!(
        matches!(
            &failure,
            PipewireError::Daemon {
                id: 0,
                message,
                ..
            } if message == "connection error"
        ),
        "{failure}"
    );
    assert_eq!(monitor.stop(), Err(failure.clone()));
    monitor.stop().expect("stopping again does nothing");
    assert_eq!(monitor.failure(), Some(failure));
    for player in &mut players {
        let _ = player.kill();
        let _ = player.wait();
    }
    timestamps_are_observations(&events.snapshot());
}

/// One event fed to the table: what kind, for which id, with which
/// properties and which state.
#[derive(Debug, Clone)]
struct Step(u8, u8, Props, Option<&'static str>);

/// Properties with a `media.class` that is often one of a real stream. A
/// string literal is a regular expression to proptest.
fn any_properties() -> impl Strategy<Value = Props> {
    let key = prop_oneof![
        Just("media.role".to_owned()),
        Just("media.category".to_owned()),
        Just("stream.is-live".to_owned()),
        Just("client.id".to_owned()),
        Just("application.process.id".to_owned()),
        Just("pipewire.sec.pid".to_owned()),
        Just("pipewire.access.portal.app_id".to_owned()),
        "[a-z.]{1,10}",
    ];
    let value = prop_oneof![
        any::<bool>().prop_map(PropValue::Bool),
        any::<i32>().prop_map(PropValue::Int),
        ".{0,12}".prop_map(PropValue::Str),
    ];
    let class = prop_oneof![
        Just("Stream/Output/Audio".to_owned()),
        Just("Stream/Input/Audio".to_owned()),
        Just("Stream/Output/Video".to_owned()),
        Just("Stream/Duplex/Audio".to_owned()),
        Just("Audio/Sink".to_owned()),
        "Stream/[A-Za-z/]{0,12}",
        "[A-Za-z/]{0,12}",
    ];
    (prop::collection::btree_map(key, value, 0..6), class).prop_map(|(mut props, class)| {
        props.insert("media.class".to_owned(), PropValue::Str(class));
        props
    })
}

fn any_state() -> impl Strategy<Value = Option<&'static str>> {
    prop_oneof![
        Just(None),
        Just(Some("running")),
        Just(Some("idle")),
        Just(Some("suspended")),
        Just(Some("creating")),
        Just(Some("error")),
    ]
}

fn any_steps() -> impl Strategy<Value = Vec<Step>> {
    prop::collection::vec(
        (0u8..6, 0u8..4, any_properties(), any_state())
            .prop_map(|(kind, id, props, state)| Step(kind, id, props, state)),
        0..40,
    )
}

fn any_client() -> impl Strategy<Value = ClientFacts> {
    (any::<Option<u32>>(), any::<Option<u32>>(), any::<Option<String>>())
        .prop_map(|(pid, uid, app_id)| ClientFacts { pid, uid, app_id })
}

proptest! {
    #[test]
    fn whatever_pipewire_sends_the_table_keeps_its_promises(
        props in any_properties(),
        state in any_state(),
        client in any_client(),
        steps in any_steps(),
    ) {
        // The facts of a node are derived without failing, and only for a
        // stream whose state can be reported.
        if let Some(facts) = stream_facts(&props, state, Some(&client)) {
            prop_assert!(facts.media_class.starts_with("Stream/"));
            prop_assert!(
                state.is_some_and(|state| matches!(state, "running" | "idle" | "suspended"))
            );
            let parts: Vec<&str> = facts.media_class.split('/').collect();
            if parts.contains(&"Input") {
                prop_assert_eq!(facts.direction, AudioDirection::Capture);
            } else {
                prop_assert!(parts.contains(&"Output"));
                prop_assert_eq!(facts.direction, AudioDirection::Playback);
            }
        }

        // Whatever order the events come in, a stream is reported as removed
        // only after it was reported, and at most once.
        let mut table = StreamTable::new();
        let mut reported: BTreeMap<u32, StreamFacts> = BTreeMap::new();
        for step in &steps {
            let Step(kind, id, props, state) = step;
            let id = u32::from(*id);
            let changes = match kind % 6 {
                0 => table.node_added(id, props),
                1 => table.node_info(id, Some(props), *state),
                2 => table.node_info(id, None, *state),
                3 => table.node_removed(id),
                4 => table.client_added(id, props),
                _ => table.client_info(id, Some(props)),
            };
            let mut seen = Vec::new();
            for change in &changes {
                match change {
                    Change::Audio { node, facts } => {
                        prop_assert!(!seen.contains(node), "{changes:?}");
                        seen.push(*node);
                        reported.insert(*node, facts.clone());
                    }
                    Change::Removed { node } => {
                        prop_assert!(reported.remove(node).is_some(), "{changes:?}");
                    }
                }
            }
            // An update that carries nothing changes nothing that is reported.
            for node in 0..4u32 {
                prop_assert!(table.node_info(node, None, None).is_empty());
            }
        }
        prop_assert_eq!(table.clear().len(), reported.len());
    }
}

