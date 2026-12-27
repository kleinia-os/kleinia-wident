// SPDX-License-Identifier: Apache-2.0
//! The PipeWire signal source: what the applications of one user do with
//! their streams.
//!
//! # What is observed
//!
//! An [`AudioMonitor`] owns one thread that runs a PipeWire main loop
//! connected to exactly one daemon: the one listening on the socket the
//! monitor was started with. The daemon of a desktop session listens on
//! `/run/user/<uid>/pipewire-0`. The path is handed to libpipewire as the
//! remote name, and libpipewire uses an absolute remote name as it is. The
//! monitor therefore resolves nothing against the runtime directory of its
//! own process, which is what lets the wident daemon, a system service,
//! watch the daemons of the logged-in users.
//!
//! The monitor binds every `PipeWire:Interface:Client` and every node whose
//! `media.class` starts with `Stream/`: the streams, as opposed to devices,
//! drivers and bridges. Audio, video and MIDI streams are alike reported;
//! `media_class` tells them apart. A stream is reported as [`Event::Audio`]
//! as soon as its class gives a direction and its state is known, again
//! whenever what is reported about it changes, and as [`Event::AudioRemoved`]
//! when its node leaves the registry.
//!
//! # How the facts of a stream are derived
//!
//! Properties arrive in pieces: the registry announces a global with a first
//! set, and each later `info` update carries properties only when its PROPS
//! change bit is set. Every update is laid over the snapshot kept for its
//! object, so an update that carries one property leaves the others as they
//! were.
//!
//! * `pid` is the process the stream belongs to. A node that names one with
//!   `application.process.id` claims the process that created the stream: an
//!   application that reaches the daemon through `pipewire-pulse` creates its
//!   nodes from the proxy's process, so its client's `pipewire.sec.pid` is
//!   the proxy while the node keeps naming the application. The claim is
//!   followed unless the credentials of the client contradict it, i.e. when
//!   the node's `application.process.user-id` and the client's
//!   `pipewire.sec.uid` both exist and name different users: such a claim
//!   would move the stream into a subject of another user, so it is not
//!   followed, one warning line says so, and the stream stays with the
//!   `pipewire.sec.pid` of the client. A claim that names the very process
//!   the credentials vouch for is followed although the user ids differ,
//!   since the process is the same either way. Without a claim, the client's
//!   `pipewire.sec.pid` is the process, which the daemon fills from the
//!   credentials of the connecting socket, so an application cannot choose
//!   it; a node without a known client, or whose client names no credential
//!   pid, is reported with the claim it makes, else with no process. A client
//!   that appears or changes after its nodes makes the monitor report those
//!   nodes again.
//! * `app_id` is `pipewire.access.portal.app_id`, read from the node and,
//!   failing that, from its client. Only a desktop portal sets it, for
//!   connections it established on behalf of a sandboxed application.
//! * `direction` follows the class. The class names the side on which the
//!   stream hands samples to, or takes them from, the graph: `pw-cat -p`
//!   creates `Stream/Output/Audio` and plays, `pw-cat -r` creates
//!   `Stream/Input/Audio` and records. A class naming `Input` is therefore
//!   reported as capturing, one naming `Output` as playing.
//! * `state` is the scheduling state of the node. The states `creating` and
//!   `error` have no counterpart in [`AudioState`]; a node in one of them
//!   produces no event, and what was last reported about it stands until its
//!   state can be reported again or its node is removed.
//!
//! # Errors
//!
//! Nothing in this module panics on a runtime condition, least of all inside
//! a PipeWire callback, where unwinding is undefined behaviour. A callback
//! that runs into an error records it as the failure of the monitor and
//! ends the loop. [`AudioMonitor::start`] returns the failure when it
//! happens while connecting; later it is what [`AudioMonitor::stop`]
//! returns and what [`AudioMonitor::failure`] shows.
//!
//! Every error the daemon reports to the monitor ends the loop, including an
//! error about a single object. For an observer that only binds objects,
//! such an error means either that the connection is unusable, or that the
//! daemon refused a bind, as it does under a restrictive permission policy
//! and when the object vanished while it was being bound; in both cases the
//! view of the streams is incomplete. Whoever restarts a failed monitor
//! should wait before doing so, because a daemon that refuses a bind refuses
//! it again.
//!
//! # Lifetime
//!
//! A monitor connects once. Ending its loop, by stopping it or by a failure,
//! reports every stream it still has as removed: nothing outlives the
//! connection it was seen on, which matters because the daemon reuses node
//! ids.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::CString;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use pipewire::client::{Client, ClientInfoRef};
use pipewire::context::ContextRc;
use pipewire::main_loop::{MainLoopRc, MainLoopWeak};
use pipewire::node::{Node, NodeInfoRef};
use pipewire::properties::properties;
use pipewire::proxy::{Listener, ProxyListener, ProxyT};
use pipewire::registry::{GlobalObject, RegistryRc, RegistryWeak};
use pipewire::spa::support::system::IoFlags;
use pipewire::spa::utils::dict::DictRef;
use pipewire::sys as pw_sys;
use pipewire::types::ObjectType;

use wident_model::{AudioDirection, AudioState, Event};

use crate::clock::Clock;
use crate::sink::SharedSink;

/// How long [`AudioMonitor::start`] waits for the greeting of the daemon. A
/// daemon on the same machine answers in well under a second.
const GREETING_TIMEOUT: Duration = Duration::from_secs(5);

/// `media.class`: what a node is, for example `Stream/Output/Audio` for a
/// stream that plays or `Audio/Sink` for a device.
const MEDIA_CLASS: &str = "media.class";
/// `media.role`: what a stream is for, for example `Music` or
/// `Communication`.
const MEDIA_ROLE: &str = "media.role";
/// `media.category`: `Playback` or `Capture`, as the application declared it.
const MEDIA_CATEGORY: &str = "media.category";
/// `stream.is-live`: the stream produces or takes samples as they happen.
const STREAM_IS_LIVE: &str = "stream.is-live";
/// `client.id`: the id of the client a node was created through.
const CLIENT_ID: &str = "client.id";
/// `application.process.id`: the process an application says it created a
/// stream from.
const PROCESS_ID: &str = "application.process.id";
/// `application.process.user-id`: the user an application says that process
/// runs as.
const PROCESS_USER_ID: &str = "application.process.user-id";
/// `pipewire.sec.pid`: the process the daemon read from the credentials of a
/// client's socket.
const SEC_PID: &str = "pipewire.sec.pid";
/// `pipewire.sec.uid`: the user the daemon read from the credentials of a
/// client's socket.
const SEC_UID: &str = "pipewire.sec.uid";
/// `pipewire.access.portal.app_id`: the application id a desktop portal
/// vouched for.
const PORTAL_APP_ID: &str = "pipewire.access.portal.app_id";

/// Why a monitor could not be started, or why its loop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipewireError {
    /// [`AudioMonitor::start`] was given a path that cannot name a socket.
    InvalidSocket {
        /// The path.
        socket: String,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// An environment variable would make libpipewire connect somewhere else
    /// than to the socket that was given.
    Environment {
        /// Name of the variable.
        variable: &'static str,
    },
    /// A system call made on behalf of the monitor failed.
    Os {
        /// Socket the monitor was for.
        socket: String,
        /// What the monitor was doing.
        operation: &'static str,
        /// The error code, when the system gave one.
        errno: Option<i32>,
    },
    /// libpipewire could not create something the monitor needs.
    Library {
        /// Socket the monitor was for.
        socket: String,
        /// What the monitor was doing.
        operation: &'static str,
        /// What libpipewire said.
        detail: String,
    },
    /// The daemon was reached but sent no greeting in time.
    NoGreeting {
        /// Socket the monitor was for.
        socket: String,
        /// How long the monitor waited.
        seconds: u64,
    },
    /// The daemon reported an error.
    Daemon {
        /// Socket the monitor was for.
        socket: String,
        /// Proxy the error is about; `0` is the core, i.e. the connection.
        id: u32,
        /// Sequence number the error answers to.
        seq: i32,
        /// Error code, a negative `errno`.
        res: i32,
        /// What the daemon said.
        message: String,
    },
    /// The loop thread ended by unwinding.
    ThreadPanicked,
}

impl fmt::Display for PipewireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn os(errno: Option<i32>) -> String {
            errno.map_or_else(
                || "unknown error".to_owned(),
                |errno| io::Error::from_raw_os_error(errno).to_string(),
            )
        }

        match self {
            Self::InvalidSocket { socket, reason } => {
                write!(f, "PipeWire socket {socket:?} cannot be used: {reason}")
            }
            Self::Environment { variable } => write!(
                f,
                "{variable} is set; libpipewire would connect there instead \
                 of to the socket that was given"
            ),
            Self::Os {
                socket,
                operation,
                errno,
            } => write!(
                f,
                "{operation} for the PipeWire socket {socket} failed: {}",
                os(*errno)
            ),
            Self::Library {
                socket,
                operation,
                detail,
            } => write!(
                f,
                "{operation} for the PipeWire socket {socket} failed: {detail}"
            ),
            Self::NoGreeting { socket, seconds } => write!(
                f,
                "the PipeWire daemon at {socket} sent no greeting \
                 within {seconds} s"
            ),
            Self::Daemon {
                socket,
                id,
                seq,
                res,
                message,
            } => {
                let reason = if *res < 0 {
                    format!("{}: ", io::Error::from_raw_os_error(-res))
                } else {
                    String::new()
                };
                write!(
                    f,
                    "the PipeWire daemon at {socket} reported an error for \
                     proxy {id} (sequence {seq}): {reason}{message}"
                )
            }
            Self::ThreadPanicked => {
                f.write_str("the PipeWire monitor thread ended by unwinding")
            }
        }
    }
}

impl Error for PipewireError {}

/// A set of PipeWire properties.
pub type Props = BTreeMap<String, PropValue>;

/// One value of a PipeWire property.
///
/// PipeWire transmits every value as a string, so everything read from a
/// daemon is a [`PropValue::Str`]. The other two variants exist for typed
/// input, such as a JSON dump in which numbers and booleans are not quoted.
/// Every function of this module accepts a value of any variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropValue {
    /// A boolean.
    Bool(bool),
    /// An integer.
    Int(i32),
    /// Text.
    Str(String),
}

impl PropValue {
    /// The value as text.
    pub fn text(&self) -> String {
        match self {
            Self::Bool(value) => value.to_string(),
            Self::Int(value) => value.to_string(),
            Self::Str(value) => value.clone(),
        }
    }
}

/// Copies a property dictionary of the binding into owned values.
///
/// PipeWire declares no encoding for its strings. Bytes that are not valid
/// UTF-8 are replaced with U+FFFD; none of the keys this module interprets
/// can be affected, because PipeWire defines their values as ASCII.
pub fn props_from_dict(dict: &DictRef) -> Props {
    dict.iter_cstr()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                PropValue::Str(value.to_string_lossy().into_owned()),
            )
        })
        .collect()
}

/// What one PipeWire client is known for. A client is one connection to the
/// daemon; an application made of several processes has several clients.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClientFacts {
    /// `pipewire.sec.pid`: the process the daemon read from the credentials
    /// of the connecting socket, or `None` when the property is missing or
    /// does not name a process.
    pub pid: Option<u32>,
    /// `pipewire.sec.uid`: the user the daemon read from the credentials of
    /// the connecting socket, or `None` when the property is missing; a user
    /// id is a number, and `0` is the one of root.
    pub uid: Option<u32>,
    /// `pipewire.access.portal.app_id`: the application id a desktop portal
    /// vouched for, or `None` when the connection did not come through one.
    pub app_id: Option<String>,
}

/// Derives what is known about a client from its properties.
pub fn client_facts(props: &Props) -> ClientFacts {
    ClientFacts {
        pid: props.get(SEC_PID).and_then(process_id),
        uid: props.get(SEC_UID).and_then(user_id),
        app_id: text(props, PORTAL_APP_ID),
    }
}

/// What one stream node is known for, as this source reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamFacts {
    /// `media.class`, for example `Stream/Output/Audio`.
    pub media_class: String,
    /// The process the stream belongs to: the `application.process.id` of the
    /// node unless the credentials of its client name another user, else the
    /// `pipewire.sec.pid` of its client, else `None`.
    pub pid: Option<u32>,
    /// The application id a portal reported.
    pub app_id: Option<String>,
    /// `media.role`, for example `Music` or `Communication`.
    pub role: Option<String>,
    /// `media.category`, for example `Playback` or `Capture`.
    pub category: Option<String>,
    /// `stream.is-live`.
    pub live: bool,
    /// The direction of the stream as seen from the application.
    pub direction: AudioDirection,
    /// The scheduling state of the node.
    pub state: AudioState,
}

/// Derives what to report about one node from its properties, its state and
/// what is known about its client.
///
/// `state` is the name PipeWire gives the state (`running`, `idle`,
/// `suspended`, `creating`, `error`), or `None` when no state is known.
/// `client` is what [`client_facts`] made of the properties of the client
/// the node's `client.id` names, or `None` when there is no such client.
///
/// Returns `None` when there is nothing to report: the `media.class` does
/// not start with `Stream/` (devices, drivers, bridges), the class names
/// neither `Input` nor `Output`, or the state is absent or cannot be
/// expressed in [`AudioState`].
pub fn stream_facts(
    props: &Props,
    state: Option<&str>,
    client: Option<&ClientFacts>,
) -> Option<StreamFacts> {
    facts_of(props, state, client, attributed_pid(props, client))
}

/// [`stream_facts`] with the attribution of the stream already derived from
/// the same node and client: a caller that reports a claim it did not follow
/// decides and reports from one derivation.
fn facts_of(
    props: &Props,
    state: Option<&str>,
    client: Option<&ClientFacts>,
    attribution: Attribution,
) -> Option<StreamFacts> {
    let media_class = text(props, MEDIA_CLASS)?;
    let direction = direction(media_class.strip_prefix("Stream/")?)?;
    Some(StreamFacts {
        pid: attribution.pid,
        app_id: text(props, PORTAL_APP_ID)
            .or_else(|| client.and_then(|client| client.app_id.clone())),
        role: text(props, MEDIA_ROLE),
        category: text(props, MEDIA_CATEGORY),
        // `pw_properties_parse_bool` reads the text `true` and the integer
        // `1` as true and everything else as false.
        live: props.get(STREAM_IS_LIVE).is_some_and(|value| match value {
            PropValue::Bool(value) => *value,
            PropValue::Int(value) => *value == 1,
            PropValue::Str(value) => {
                value == "true" || value.parse::<i32>() == Ok(1)
            }
        }),
        state: audio_state(state?)?,
        direction,
        media_class,
    })
}

/// The text of a property. An empty text counts as absent, because it has
/// nothing to report.
fn text(props: &Props, key: &str) -> Option<String> {
    let value = props.get(key)?.text();
    (!value.is_empty()).then_some(value)
}

/// A value read as the id of a process. `0` and anything that is not a
/// decimal number are not a process.
fn process_id(value: &PropValue) -> Option<u32> {
    let pid = match value {
        PropValue::Bool(_) => return None,
        PropValue::Int(value) => u32::try_from(*value).ok()?,
        PropValue::Str(value) => value.parse().ok()?,
    };
    (pid != 0).then_some(pid)
}

/// A value read as the id of a user. `0` is the user id of root and is one
/// like any other, so only a value that is not a decimal number is none.
fn user_id(value: &PropValue) -> Option<u32> {
    match value {
        PropValue::Bool(_) => None,
        PropValue::Int(value) => u32::try_from(*value).ok(),
        PropValue::Str(value) => value.parse().ok(),
    }
}

/// A process a node names for itself that the credentials of its client do
/// not support, with the numbers the warning about it needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ContradictedClaim {
    /// The process the node named.
    process: u32,
    /// The user the node named for that process.
    claimed_user: u32,
    /// The user the daemon read from the credentials of the client.
    credential_user: u32,
}

/// The process a stream belongs to, and the claim that was not followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Attribution {
    /// The process the stream belongs to; `None` when neither the node nor
    /// the credentials name one.
    pid: Option<u32>,
    /// The claim of the node that was not followed, when there was one.
    contradicted: Option<ContradictedClaim>,
}

/// Derives the process a stream belongs to from what its node claims and what
/// the credentials of its client say.
///
/// The claim of a node (`application.process.id`) is followed whenever the
/// credentials do not contradict it. A client that reaches the daemon through
/// `pipewire-pulse` creates its nodes from the proxy's process, so its
/// `pipewire.sec.pid` is the proxy while the node keeps naming the
/// application; following the claim is what attributes such a stream to the
/// application.
///
/// The claim is not followed when the node's `application.process.user-id`
/// and the client's `pipewire.sec.uid` both exist and name different users: a
/// node must not pull a stream into a subject of another user. A claim that
/// names the very process the credentials vouch for is followed although the
/// two user ids disagree, since the process is the same either way.
///
/// Without a claim, and for every claim that was not followed, the stream
/// belongs to the credential pid of the client. When neither names a process,
/// the stream has none.
fn attributed_pid(props: &Props, client: Option<&ClientFacts>) -> Attribution {
    let Some(claimed) = props.get(PROCESS_ID).and_then(process_id) else {
        return Attribution {
            pid: client.and_then(|client| client.pid),
            contradicted: None,
        };
    };
    let Some((credential_pid, credential_user)) =
        client.and_then(|client| client.pid.map(|pid| (pid, client.uid)))
    else {
        return Attribution {
            pid: Some(claimed),
            contradicted: None,
        };
    };
    if claimed == credential_pid {
        return Attribution {
            pid: Some(claimed),
            contradicted: None,
        };
    }
    if let (Some(claimed_user), Some(credential_user)) =
        (props.get(PROCESS_USER_ID).and_then(user_id), credential_user)
    {
        if claimed_user != credential_user {
            return Attribution {
                pid: Some(credential_pid),
                contradicted: Some(ContradictedClaim {
                    process: claimed,
                    claimed_user,
                    credential_user,
                }),
            };
        }
    }
    Attribution {
        pid: Some(claimed),
        contradicted: None,
    }
}

/// Reports a node whose claim of a process was not followed. The source has
/// no logger of its own, so the line goes to the standard error stream the
/// daemon was started with, in the `<N>` form systemd reads a journal
/// priority from; it is a warning because the stream is attributed against
/// what its node says.
fn warn_contradicted_claim(claim: ContradictedClaim) {
    eprintln!(
        "<4>wident: the stream of process {} claims user {} while the credentials \
         of its client name user {}; the stream stays with the process the daemon \
         vouched for",
        claim.process, claim.claimed_user, claim.credential_user
    );
}

/// The direction a stream class gives, `class` being what follows
/// `Stream/`.
fn direction(class: &str) -> Option<AudioDirection> {
    let mut parts = class.split('/');
    if parts.clone().any(|part| part == "Input") {
        Some(AudioDirection::Capture)
    } else if parts.any(|part| part == "Output") {
        Some(AudioDirection::Playback)
    } else {
        None
    }
}

/// The state a node is in, by the name PipeWire gives it.
fn audio_state(state: &str) -> Option<AudioState> {
    match state {
        "running" => Some(AudioState::Running),
        "idle" => Some(AudioState::Idle),
        "suspended" => Some(AudioState::Suspended),
        _ => None,
    }
}

/// One thing a [`StreamTable`] learned and its owner has to report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The facts of a stream changed; they are reported as [`Event::Audio`].
    Audio {
        /// The node.
        node: u32,
        /// What is to be reported about it.
        facts: StreamFacts,
    },
    /// A node that was reported before is gone; it is reported as
    /// [`Event::AudioRemoved`].
    Removed {
        /// The node.
        node: u32,
    },
}

/// The properties and the state of one node as last seen.
#[derive(Debug, Default)]
struct NodeSnapshot {
    props: Props,
    state: Option<String>,
}

/// What is known about the clients and the nodes of one daemon, and what was
/// last reported about each stream.
///
/// Every method takes what one PipeWire event carried and returns what is to
/// be reported as a consequence. A node is reported only when
/// [`stream_facts`] yields something for it, and only again when that result
/// differs from what was reported before. Only a node that was reported is
/// reported as removed.
#[derive(Debug, Default)]
pub struct StreamTable {
    clients: BTreeMap<u32, Props>,
    nodes: BTreeMap<u32, NodeSnapshot>,
    reported: BTreeMap<u32, StreamFacts>,
}

impl StreamTable {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// A client appeared in the registry. `props` are the properties the
    /// registry announced; they replace whatever was known about that id.
    pub fn client_added(&mut self, client: u32, props: &Props) -> Vec<Change> {
        self.clients.insert(client, props.clone());
        self.refresh_all()
    }

    /// A client sent an `info` update. `props` is `None` when the update
    /// carried none; otherwise they are laid over the stored ones.
    pub fn client_info(
        &mut self,
        client: u32,
        props: Option<&Props>,
    ) -> Vec<Change> {
        if let Some(update) = props {
            self.clients.entry(client).or_default().extend(update.clone());
        }
        self.refresh_all()
    }

    /// A client left the registry. The nodes are derived again; a node that
    /// belonged to the client leaves when its own removal arrives.
    pub fn client_removed(&mut self, client: u32) -> Vec<Change> {
        self.clients.remove(&client);
        self.refresh_all()
    }

    /// A node appeared in the registry. `props` are the properties the
    /// registry announced; they replace whatever was known about that id, and
    /// a stream reported under that id before is reported as removed.
    pub fn node_added(&mut self, node: u32, props: &Props) -> Vec<Change> {
        let mut changes = self.remove(node);
        self.nodes.insert(
            node,
            NodeSnapshot {
                props: props.clone(),
                state: None,
            },
        );
        changes.extend(self.refresh(node));
        changes
    }

    /// A node sent an `info` update. `props` is `None` when the update
    /// carried none; otherwise they are laid over the stored ones. `state`
    /// is `None` when the update did not change the state.
    pub fn node_info(
        &mut self,
        node: u32,
        props: Option<&Props>,
        state: Option<&str>,
    ) -> Vec<Change> {
        let snapshot = self.nodes.entry(node).or_default();
        if let Some(update) = props {
            snapshot.props.extend(update.clone());
        }
        if let Some(state) = state {
            snapshot.state = Some(state.to_owned());
        }
        self.refresh(node)
    }

    /// A node left the registry. A stream that was reported under that id is
    /// reported as removed.
    pub fn node_removed(&mut self, node: u32) -> Vec<Change> {
        self.remove(node)
    }

    /// Forgets every client and node. Every stream that was reported is
    /// reported as removed.
    pub fn clear(&mut self) -> Vec<Change> {
        self.clients.clear();
        self.nodes.clear();
        std::mem::take(&mut self.reported)
            .into_keys()
            .map(|node| Change::Removed { node })
            .collect()
    }

    /// Derives the facts of every node again.
    fn refresh_all(&mut self) -> Vec<Change> {
        let nodes: Vec<u32> = self.nodes.keys().copied().collect();
        nodes.into_iter().flat_map(|node| self.refresh(node)).collect()
    }

    /// Derives the facts of one node and reports them when they differ from
    /// what was reported before. A node whose claim of a process was not
    /// followed is warned about at that moment, once per reported change.
    fn refresh(&mut self, node: u32) -> Vec<Change> {
        let Some(snapshot) = self.nodes.get(&node) else {
            return Vec::new();
        };
        let client = snapshot
            .props
            .get(CLIENT_ID)
            .and_then(process_id)
            .and_then(|client| self.clients.get(&client))
            .map(client_facts);
        let attribution = attributed_pid(&snapshot.props, client.as_ref());
        let Some(facts) = facts_of(
            &snapshot.props,
            snapshot.state.as_deref(),
            client.as_ref(),
            attribution,
        ) else {
            return Vec::new();
        };
        if self.reported.get(&node) == Some(&facts) {
            return Vec::new();
        }
        if let Some(claim) = attribution.contradicted {
            warn_contradicted_claim(claim);
        }
        self.reported.insert(node, facts.clone());
        vec![Change::Audio { node, facts }]
    }

    /// Forgets one node. A stream that was reported under that id is
    /// reported as removed.
    fn remove(&mut self, node: u32) -> Vec<Change> {
        self.nodes.remove(&node);
        self.reported
            .remove(&node)
            .map(|_| Change::Removed { node })
            .into_iter()
            .collect()
    }
}

/// State shared between the loop thread and the owner of the monitor.
#[derive(Debug, Default)]
struct Shared {
    /// The first error the loop thread ran into, if it ran into one.
    failure: Mutex<Option<PipewireError>>,
}

impl Shared {
    /// Opens the failure slot. A slot left locked by a panicking thread is
    /// opened anyway: it holds one option, which is whole whatever cut the
    /// last access short.
    fn lock(&self) -> MutexGuard<'_, Option<PipewireError>> {
        self.failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Which kind of global a bound proxy stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Node,
    Client,
}

/// A proxy bound to a global, with the listeners that feed it.
///
/// The fields are dropped in declaration order: both listeners are removed
/// while the proxy still exists, and the proxy is destroyed last. A listener
/// removed after its proxy would write into freed memory.
struct Bound {
    /// Set once the global left the registry. The proxy then only waits to be
    /// dropped, and what still arrives for it is ignored.
    retired: Cell<bool>,
    kind: Kind,
    _removed: ProxyListener,
    _events: Box<dyn Listener>,
    _proxy: Box<dyn ProxyT>,
}

/// Everything the callbacks of one loop share. It exists on the loop thread
/// only.
struct Observer {
    socket: String,
    uid: u32,
    sink: SharedSink,
    clock: Arc<dyn Clock>,
    shared: Arc<Shared>,
    table: RefCell<StreamTable>,
    bound: RefCell<BTreeMap<u32, Bound>>,
    /// Whether the greeting of the daemon was passed on. That happens once.
    greeted: Cell<bool>,
    ready: Sender<Result<(), PipewireError>>,
    loop_weak: MainLoopWeak,
}

impl Observer {
    /// Ends the loop.
    fn quit(&self) {
        if let Some(main_loop) = self.loop_weak.upgrade() {
            main_loop.quit();
        }
    }

    /// Records `error` as the failure of the monitor, keeping the first one,
    /// and ends the loop.
    fn fail(&self, error: PipewireError) {
        self.shared.lock().get_or_insert(error);
        self.quit();
    }

    /// Passes on what the table changed, stamped as observed now.
    fn publish(&self, changes: Vec<Change>) {
        for change in changes {
            let at_us = self.clock.now_us();
            let event = match change {
                Change::Audio { node, facts } => Event::Audio {
                    node,
                    media_class: facts.media_class,
                    uid: self.uid,
                    pid: facts.pid,
                    app_id: facts.app_id,
                    role: facts.role,
                    category: facts.category,
                    live: facts.live,
                    direction: facts.direction,
                    state: facts.state,
                },
                Change::Removed { node } => Event::AudioRemoved { uid: self.uid, node },
            };
            self.sink.emit(at_us, event);
        }
    }

    /// The daemon sent its greeting: the connection is up.
    fn greeted(&self) {
        if !self.greeted.replace(true) {
            // The receiving end is gone once `AudioMonitor::start` returned.
            let _ = self.ready.send(Ok(()));
        }
    }

    /// Ends the loop on every error the daemon reports. An error about the
    /// core means the connection is unusable; an error about another proxy
    /// means the daemon refused something asked of it.
    fn daemon_error(&self, id: u32, seq: i32, res: i32, message: &str) {
        self.fail(PipewireError::Daemon {
            socket: self.socket.clone(),
            id,
            seq,
            res,
            message: message.to_owned(),
        });
    }

    /// The wake-up descriptor was written: the stop signal arrived.
    fn woken(&self, reader: &mut File) {
        // The counter is drained so that the descriptor stops being readable.
        let mut counter = [0u8; 8];
        if let Err(error) = reader.read(&mut counter) {
            if error.kind() != io::ErrorKind::WouldBlock {
                self.fail(PipewireError::Os {
                    socket: self.socket.clone(),
                    operation: "reading the wake-up descriptor",
                    errno: error.raw_os_error(),
                });
                return;
            }
        }
        self.quit();
    }

    /// The registry announced a global. Clients and stream nodes are bound;
    /// everything else is left alone.
    fn global(
        self: &Rc<Self>,
        registry: &RegistryWeak,
        object: &GlobalObject<&DictRef>,
    ) {
        let Some(dict) = object.props else {
            return;
        };
        let props = props_from_dict(dict);
        let kind = match object.type_ {
            ObjectType::Client => Kind::Client,
            ObjectType::Node if is_stream(&props) => Kind::Node,
            _ => return,
        };
        // The registry is dropped only when the loop is taken apart, after
        // the last callback.
        let Some(registry) = registry.upgrade() else {
            return;
        };
        let id = object.id;
        // An id that is announced again was never seen leaving. What was
        // held for it belongs to an earlier object.
        self.global_removed(id);
        let stale = self.bound.borrow_mut().remove(&id);
        drop(stale);
        let bound = match self.bind(&registry, object, kind) {
            Ok(bound) => bound,
            Err(error) => {
                self.fail(error);
                return;
            }
        };
        let changes = match kind {
            Kind::Node => self.table.borrow_mut().node_added(id, &props),
            Kind::Client => self.table.borrow_mut().client_added(id, &props),
        };
        self.bound.borrow_mut().insert(id, bound);
        self.publish(changes);
    }

    /// Binds a global and listens to it. `id` is the id of the global.
    fn bind(
        self: &Rc<Self>,
        registry: &RegistryRc,
        object: &GlobalObject<&DictRef>,
        kind: Kind,
    ) -> Result<Bound, PipewireError> {
        let id = object.id;
        let library = |error: pipewire::Error| PipewireError::Library {
            socket: self.socket.clone(),
            operation: match kind {
                Kind::Node => "binding a node",
                Kind::Client => "binding a client",
            },
            detail: error.to_string(),
        };
        let removed = {
            let observer = Rc::clone(self);
            // The clone is what the call goes through: dropping the bound
            // proxy frees this callback, and with it the captured `observer`.
            move || Rc::clone(&observer).removed(id)
        };
        Ok(match kind {
            Kind::Node => {
                let node: Node = registry.bind(object).map_err(library)?;
                let _removed = node
                    .upcast_ref()
                    .add_listener_local()
                    .removed(removed)
                    .register();
                let observer = Rc::clone(self);
                let _events = node
                    .add_listener_local()
                    .info(move |info| observer.node_info(id, info))
                    .register();
                Bound {
                    retired: Cell::new(false),
                    kind,
                    _removed,
                    _events: Box::new(_events),
                    _proxy: Box::new(node),
                }
            }
            Kind::Client => {
                let client: Client = registry.bind(object).map_err(library)?;
                let _removed = client
                    .upcast_ref()
                    .add_listener_local()
                    .removed(removed)
                    .register();
                let observer = Rc::clone(self);
                let _events = client
                    .add_listener_local()
                    .info(move |info| observer.client_info(id, info))
                    .register();
                Bound {
                    retired: Cell::new(false),
                    kind,
                    _removed,
                    _events: Box::new(_events),
                    _proxy: Box::new(client),
                }
            }
        })
    }

    /// A node sent an `info` update.
    fn node_info(self: &Rc<Self>, id: u32, info: &NodeInfoRef) {
        if !self.is_current(id) {
            return;
        }
        // Properties are only meaningful when the update says they changed,
        // and so is the state. The state is read from the raw structure
        // because the accessor of the binding unwinds on a state it does not
        // know, which this monitor merely does not report.
        let changed = info.as_raw().change_mask;
        let props = if changed & NODE_PROPS_CHANGED != 0 {
            info.props().map(props_from_dict)
        } else {
            None
        };
        let state = if changed & NODE_STATE_CHANGED != 0 {
            state_name(info.as_raw().state)
        } else {
            None
        };
        let changes = self
            .table
            .borrow_mut()
            .node_info(id, props.as_ref(), state);
        self.publish(changes);
    }

    /// A client sent an `info` update.
    fn client_info(self: &Rc<Self>, id: u32, info: &ClientInfoRef) {
        if !self.is_current(id) {
            return;
        }
        let changed = info.as_raw().change_mask;
        let props = if changed & CLIENT_PROPS_CHANGED != 0 {
            info.props().map(props_from_dict)
        } else {
            None
        };
        let changes = self.table.borrow_mut().client_info(id, props.as_ref());
        self.publish(changes);
    }

    /// Whether `id` still names the global that was bound, i.e. a global
    /// that did not leave the registry.
    fn is_current(&self, id: u32) -> bool {
        self.bound
            .borrow()
            .get(&id)
            .is_some_and(|bound| !bound.retired.get())
    }

    /// The registry announced that a global left. The proxy is kept until the
    /// daemon removes it: destroying it here would ask the daemon to destroy
    /// a resource that is already going away, which it answers with an error.
    fn global_removed(&self, id: u32) {
        let kind = self.bound.borrow().get(&id).map(|bound| {
            bound.retired.set(true);
            bound.kind
        });
        self.forget(id, kind);
    }

    /// The daemon removed a bound object. A stream reported under its id is
    /// reported as removed, and the proxy is dropped.
    fn removed(self: &Rc<Self>, id: u32) {
        let (bound, kind) = {
            let mut bound = self.bound.borrow_mut();
            let bound = bound.remove(&id);
            let kind = bound.as_ref().map(|bound| bound.kind);
            (bound, kind)
        };
        self.forget(id, kind);
        // The listeners go before the proxy: a listener removed after its
        // proxy would write into freed memory.
        drop(bound);
    }

    /// Takes an object out of the table and reports a stream that was
    /// reported under its id as removed. `kind` is `None` for an object that
    /// was not bound, which has nothing in the table.
    fn forget(&self, id: u32, kind: Option<Kind>) {
        let changes = match kind {
            Some(Kind::Node) => self.table.borrow_mut().node_removed(id),
            Some(Kind::Client) => self.table.borrow_mut().client_removed(id),
            None => return,
        };
        self.publish(changes);
    }
}

/// The bit of a node's `info` update that says the properties changed.
const NODE_PROPS_CHANGED: u64 = pw_sys::PW_NODE_CHANGE_MASK_PROPS as u64;
/// The bit of a node's `info` update that says the state changed.
const NODE_STATE_CHANGED: u64 = pw_sys::PW_NODE_CHANGE_MASK_STATE as u64;
/// The bit of a client's `info` update that says the properties changed.
const CLIENT_PROPS_CHANGED: u64 = pw_sys::PW_CLIENT_CHANGE_MASK_PROPS as u64;

/// Whether a node's properties say it is a stream.
fn is_stream(props: &Props) -> bool {
    props
        .get(MEDIA_CLASS)
        .is_some_and(|class| class.text().starts_with("Stream/"))
}

/// The name PipeWire gives a node state, or `None` for a value this build of
/// the bindings does not know.
fn state_name(state: pw_sys::pw_node_state) -> Option<&'static str> {
    match state {
        pw_sys::pw_node_state_PW_NODE_STATE_ERROR => Some("error"),
        pw_sys::pw_node_state_PW_NODE_STATE_CREATING => Some("creating"),
        pw_sys::pw_node_state_PW_NODE_STATE_SUSPENDED => Some("suspended"),
        pw_sys::pw_node_state_PW_NODE_STATE_IDLE => Some("idle"),
        pw_sys::pw_node_state_PW_NODE_STATE_RUNNING => Some("running"),
        _ => None,
    }
}

/// The body of the monitor thread: builds the loop, runs it and takes it
/// apart again.
fn run_loop(
    remote: CString,
    uid: u32,
    sink: SharedSink,
    clock: Arc<dyn Clock>,
    shared: Arc<Shared>,
    wake_read: File,
    ready: Sender<Result<(), PipewireError>>,
) -> Result<(), PipewireError> {
    let socket = remote.to_string_lossy().into_owned();
    let library = |operation: &'static str, error: &pipewire::Error| {
        PipewireError::Library {
            socket: socket.clone(),
            operation,
            detail: error.to_string(),
        }
    };

    let main_loop = MainLoopRc::new(None)
        .map_err(|error| library("creating the PipeWire main loop", &error))?;
    let context = ContextRc::new(&main_loop, None)
        .map_err(|error| library("creating the PipeWire context", &error))?;
    // An absolute remote name is the socket libpipewire connects to.
    let properties = properties! {
        *pipewire::keys::REMOTE_NAME => remote,
        "application.name" => "wident",
    };
    let core = match context.connect_rc(Some(properties)) {
        Ok(core) => core,
        Err(_) => {
            // libpipewire says why it could not connect through `errno`. A
            // socket that does not exist is reported as `EHOSTDOWN`.
            return Err(PipewireError::Os {
                socket,
                operation: "connecting to the daemon",
                errno: io::Error::last_os_error().raw_os_error(),
            });
        }
    };
    let registry = core
        .get_registry_rc()
        .map_err(|error| library("requesting the registry", &error))?;

    let observer = Rc::new(Observer {
        socket,
        uid,
        sink,
        clock,
        shared,
        table: RefCell::new(StreamTable::new()),
        bound: RefCell::new(BTreeMap::new()),
        greeted: Cell::new(false),
        ready,
        loop_weak: main_loop.downgrade(),
    });

    // Any thread stops the loop by writing to the descriptor; `stop` holds
    // the other end of it.
    let _wake = main_loop.loop_().add_io(wake_read, IoFlags::IN, {
        let observer = Rc::clone(&observer);
        move |reader: &mut File| observer.woken(reader)
    });
    let _core_listener = core
        .add_listener_local()
        .info({
            let observer = Rc::clone(&observer);
            move |_info| observer.greeted()
        })
        .error({
            let observer = Rc::clone(&observer);
            move |id, seq, res, message: &str| {
                observer.daemon_error(id, seq, res, message)
            }
        })
        .register();
    let _registry_listener = registry
        .add_listener_local()
        .global({
            let observer = Rc::clone(&observer);
            let registry = registry.downgrade();
            move |object| observer.global(&registry, object)
        })
        .global_remove({
            let observer = Rc::clone(&observer);
            move |id| observer.global_removed(id)
        })
        .register();

    main_loop.run();

    // The failure stays in the slot: `failure` keeps showing it afterwards.
    let failure = observer.shared.lock().clone();
    if !observer.greeted.get() {
        // `AudioMonitor::start` is still waiting for an answer.
        let error = failure.clone().unwrap_or(PipewireError::NoGreeting {
            socket: observer.socket.clone(),
            seconds: GREETING_TIMEOUT.as_secs(),
        });
        let _ = observer.ready.send(Err(error));
    }
    // Everything the monitor reported ends with its loop.
    let changes = observer.table.borrow_mut().clear();
    observer.publish(changes);

    // Listening ends first. Then the proxies go, each with its listeners,
    // and only then what they belong to.
    drop(_registry_listener);
    drop(_core_listener);
    drop(_wake);
    // The callbacks hold the observer and the observer holds their proxies.
    // This is what breaks that cycle.
    observer.bound.borrow_mut().clear();
    drop(observer);
    drop(registry);
    drop(core);
    drop(context);
    drop(main_loop);

    failure.map_or(Ok(()), Err)
}

/// A PipeWire main loop on a thread of its own, connected to one daemon.
///
/// Events are handed to the sink with the time at which the loop thread
/// observed them, in microseconds of the clock the monitor was started with.
pub struct AudioMonitor {
    socket: PathBuf,
    uid: u32,
    /// The writing end of the wake-up descriptor of the loop thread. It is
    /// taken by [`AudioMonitor::stop`].
    wake: Option<File>,
    thread: Option<JoinHandle<Result<(), PipewireError>>>,
    shared: Arc<Shared>,
}

impl AudioMonitor {
    /// Connects to the daemon listening on `socket` and starts reporting its
    /// streams, attributed to `uid`, to `sink`.
    ///
    /// `socket` must be the absolute path of the daemon's socket. It is
    /// passed to libpipewire as the remote name, which the environment
    /// variable `PIPEWIRE_REMOTE` takes precedence over; starting fails when
    /// that variable is set to a non-empty value.
    ///
    /// The monitor is connected when this returns: the daemon has sent its
    /// greeting. Otherwise the thread is stopped again and the reason is
    /// returned: a path that cannot be a socket, the variable above, a
    /// socket no daemon answers on, a daemon that sends no greeting within
    /// five seconds, or a failure to create what the loop needs.
    pub fn start(
        socket: PathBuf,
        uid: u32,
        sink: SharedSink,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, PipewireError> {
        let name = socket.display().to_string();
        if !socket.is_absolute() {
            return Err(PipewireError::InvalidSocket {
                socket: name,
                reason: "the path is not absolute",
            });
        }
        let remote = CString::new(socket.as_os_str().as_bytes()).map_err(|_| {
            PipewireError::InvalidSocket {
                socket: name.clone(),
                reason: "the path contains a NUL byte",
            }
        })?;
        // libpipewire reads this variable before the remote name.
        let remote_override = std::env::var_os("PIPEWIRE_REMOTE");
        if remote_override.is_some_and(|value| !value.is_empty()) {
            return Err(PipewireError::Environment {
                variable: "PIPEWIRE_REMOTE",
            });
        }
        let os = |operation: &'static str, error: &io::Error| {
            PipewireError::Os {
                socket: name.clone(),
                operation,
                errno: error.raw_os_error(),
            }
        };

        let (wake, wake_read) = wake_pair()
            .map_err(|error| os("creating the wake-up descriptor", &error))?;
        let shared = Arc::new(Shared::default());
        let (ready, greeted) = mpsc::channel();
        let thread = thread::Builder::new()
            .name(format!("pipewire-{uid}"))
            .spawn({
                let shared = Arc::clone(&shared);
                move || {
                    run_loop(remote, uid, sink, clock, shared, wake_read, ready)
                }
            })
            .map_err(|error| os("starting the monitor thread", &error))?;

        let mut monitor = Self {
            socket,
            uid,
            wake: Some(wake),
            thread: Some(thread),
            shared,
        };
        let failure = match greeted.recv_timeout(GREETING_TIMEOUT) {
            Ok(Ok(())) => return Ok(monitor),
            Ok(Err(error)) => Some(error),
            Err(RecvTimeoutError::Timeout) => Some(PipewireError::NoGreeting {
                socket: monitor.socket.display().to_string(),
                seconds: GREETING_TIMEOUT.as_secs(),
            }),
            Err(RecvTimeoutError::Disconnected) => None,
        };
        let stopped = monitor.stop();
        Err(failure
            .or(stopped.err())
            .unwrap_or(PipewireError::ThreadPanicked))
    }

    /// The error that ended the loop by itself, or `None` while the loop
    /// runs and after it was stopped without one.
    ///
    /// Ending by itself is what a loop does when the daemon goes away or
    /// reports an error. Whoever wants a monitor that failed to come back has
    /// to look here, because nothing else tells it before [`Self::stop`] is
    /// called.
    pub fn failure(&self) -> Option<PipewireError> {
        if self
            .thread
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
        {
            return None;
        }
        self.shared.lock().clone()
    }

    /// Ends the loop and waits for its thread. Every stream the monitor still
    /// has is reported as removed before this returns.
    ///
    /// Returns the error that ended the loop, if one did. Calling this on a
    /// monitor that is already stopped does nothing and returns `Ok`.
    pub fn stop(&mut self) -> Result<(), PipewireError> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        if let Some(mut wake) = self.wake.take() {
            // The counter is 64 bit wide and nothing else is ever written.
            if let Err(error) = wake.write_all(&1u64.to_ne_bytes()) {
                // Without the signal the thread would not end, so it is not
                // waited for.
                return Err(PipewireError::Os {
                    socket: self.socket.display().to_string(),
                    operation: "signalling the monitor thread to stop",
                    errno: error.raw_os_error(),
                });
            }
        }
        thread.join().unwrap_or(Err(PipewireError::ThreadPanicked))
    }
}

impl Drop for AudioMonitor {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl fmt::Debug for AudioMonitor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioMonitor")
            .field("socket", &self.socket)
            .field("uid", &self.uid)
            .field(
                "running",
                &self
                    .thread
                    .as_ref()
                    .is_some_and(|thread| !thread.is_finished()),
            )
            .finish()
    }
}

/// Creates the wake-up descriptor of a monitor: an event file descriptor and
/// a second handle to it for whoever stops the monitor.
fn wake_pair() -> io::Result<(File, File)> {
    // SAFETY: `eventfd` creates a new descriptor and touches nothing else.
    let flags = libc::EFD_CLOEXEC | libc::EFD_NONBLOCK;
    let fd = unsafe { libc::eventfd(0, flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor that nobody else owns.
    let reader = unsafe { File::from_raw_fd(fd) };
    let writer = reader.try_clone()?;
    Ok((writer, reader))
}
