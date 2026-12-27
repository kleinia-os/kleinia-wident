// SPDX-License-Identifier: Apache-2.0
//! Following the users who are logged in.
//!
//! A user's session bus exists only while the user has a session. The daemon
//! follows logind, and for every user who has at least one session it opens
//! that user's bus and keeps three things on it: the watcher of the user's
//! systemd manager, the focus signals of the desktop extension, and the
//! user's audio streams. When the last session of a user ends, all three are
//! dropped, and the core is told that the user's manager is gone.
//!
//! A user's bus that disappears while the user is still logged in (the
//! session bus restarts, the relay is refused, the manager stops answering,
//! PipeWire goes away) is opened again after a pause, as often as it takes:
//! nothing that is expected from a logged-in user is given up on while the
//! user is logged in. The pause matters: a bus that is reached and fails at
//! once would be reached again at once, for good. What is wrong is kept as
//! a cause under the user's key and forgotten when the user logs out.
//!
//! A change of the set of users with a session is also handed to the loop
//! that owns the core: the rule packs of a user belong to that user's
//! sessions, so what appeared is read and what ended is dropped.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use futures_lite::{FutureExt, Stream};
use wident_model::{Event, Manager, Source, Window};
use wident_providers::{
    logind::{self, LogindError, SessionChange},
    pipewire::AudioMonitor,
    session_bus::SessionBus,
    sink::{EventSink, SharedSink},
    systemd,
};
use zbus::message::{Message, Type};

use crate::{
    log::{self, Level},
    queue::Control,
    runtime::Shared,
};

/// How long to wait before something that could not be opened is tried
/// again: a lost connection, a user's bus that is not there yet.
const RECONNECT: Duration = Duration::from_secs(1);
/// How long the audio monitor of a user is left alone after it failed once
/// more. A PipeWire daemon that goes away usually stays away for a while,
/// and one that refuses the connection keeps refusing it; trying every
/// second would cost more than watching costs, and tell the same.
const AUDIO_BACKOFF: Duration = Duration::from_secs(15);
/// How often a user's audio monitor is looked at, to notice one that ended
/// by itself. Nothing else tells: the monitor's thread simply ends.
const AUDIO_CHECK: Duration = Duration::from_secs(5);

/// The cause key of everything that is logind's.
const LOGIND: &str = "logind";

/// The bus name of the desktop extension on a session bus.
const DESKTOP_NAME: &str = "io.kleinia.Desktop";

/// The cause key of everything that belongs to one user.
fn user_key(uid: u32) -> String {
    format!("user-{uid}")
}

#[zbus::proxy(
    interface = "io.kleinia.Focus1",
    default_service = "io.kleinia.Desktop",
    default_path = "/io/kleinia/Desktop",
    gen_blocking = false
)]
trait DesktopFocus {
    #[zbus(signal)]
    fn focus_changed(&self, app_id: &str, pid: u32, title: &str, fullscreen: bool) -> zbus::Result<()>;

    #[zbus(signal)]
    fn windows_changed(&self, windows: Vec<(u32, bool)>) -> zbus::Result<()>;
}

/// What changed for the users.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    /// The complete list of sessions: one user id per session. It is sent
    /// whenever logind is (re)started following, and replaces every count
    /// made before.
    Sync(Vec<u32>),
    /// A session of the user appeared.
    Added(u32),
    /// A session of the user ended.
    Removed(u32),
    /// The user's bus was lost while the user still has sessions.
    Lost(u32),
}

/// A stop channel, in a form that can be polled next to signal streams.
type Stop = Pin<Box<async_channel::Receiver<()>>>;

/// Watches logind until `stop` yields and reports every change of the
/// session list. A logind that stops answering is followed again.
pub async fn follow(
    connection: zbus::Connection,
    shared: Arc<Shared>,
    events: async_channel::Sender<SessionEvent>,
    stop: async_channel::Receiver<()>,
) {
    let stop: Stop = Box::pin(stop);
    loop {
        match watch_logind(&connection, &shared, &events, &stop).await {
            Ended::Stopped => return,
            Ended::Lost(error) => {
                shared.status.degrade(Source::Systemd, LOGIND, format!("sessions cannot be followed: {error}"));
            }
        }
        async_io::Timer::after(RECONNECT).await;
    }
}

/// How watching logind ended.
enum Ended {
    /// It was asked to stop.
    Stopped,
    /// logind cannot be followed any more.
    Lost(LogindError),
}

/// One round of watching logind: the sessions there are now, then every
/// change, until `stop` yields or logind stops answering.
async fn watch_logind(
    connection: &zbus::Connection,
    shared: &Arc<Shared>,
    events: &async_channel::Sender<SessionEvent>,
    stop: &Stop,
) -> Ended {
    let (added, removed) = match logind::changes(connection).await {
        Ok(streams) => streams,
        Err(error) => return Ended::Lost(error),
    };
    let sessions = match logind::list_sessions(connection).await {
        Ok(sessions) => sessions,
        Err(error) => return Ended::Lost(error),
    };
    let mut by_id: BTreeMap<String, u32> = sessions.iter().map(|session| (session.id.clone(), session.uid)).collect();
    let listed: Vec<u32> = sessions.into_iter().map(|session| session.uid).collect();
    if events.send(SessionEvent::Sync(listed)).await.is_err() {
        return Ended::Stopped;
    }
    shared.status.resolve(Source::Systemd, LOGIND);

    let (mut added, mut removed) = (Box::pin(added), Box::pin(removed));
    loop {
        let change = logind::next_change(connection, added.as_mut(), removed.as_mut());
        let stopped = async {
            let _ = stop.recv().await;
            Either::Stop
        };        let change = match async { Either::Change(change.await) }.or(stopped).await {
            Either::Stop => return Ended::Stopped,
            Either::Change(Ok(change)) => change,
            Either::Change(Err(error)) => return Ended::Lost(error),
        };
        let event = match change {
            SessionChange::Added(session) => {
                by_id.insert(session.id.clone(), session.uid);
                SessionEvent::Added(session.uid)
            }
            // A session that ended before it was ever seen adding has no
            // user to report; it never counted.
            SessionChange::Removed { id } => match by_id.remove(&id) {
                Some(uid) => SessionEvent::Removed(uid),
                None => continue,
            },
        };
        if events.send(event).await.is_err() {
            return Ended::Stopped;
        }
    }
}

enum Either {
    /// A session appeared or ended, or logind failed.
    Change(Result<SessionChange, LogindError>),
    /// The watching was asked to stop.
    Stop,
}

/// What one user's sessions amount to.
#[derive(Default)]
struct User {
    sessions: usize,
    link: Option<UserLink>,
    /// Until when the audio monitor is not tried again.
    audio_wait_until: Option<Instant>,
}

/// What is kept open for a user who is logged in. Dropping it ends all of
/// it.
struct UserLink {
    stops: Vec<async_channel::Sender<()>>,
    /// What the broker of the user's bus names as the peer of the
    /// connection: kept for as long as the connection is used, and let go
    /// here, which ends the relay child.
    credentials: SessionBus,
    audio: Option<AudioMonitor>,
}

impl Drop for UserLink {
    fn drop(&mut self) {
        for stop in &self.stops {
            let _ = stop.try_send(());
        }
        if let Some(audio) = &mut self.audio {
            if let Err(error) = audio.stop() {
                log::log_error(Level::Warning, "the audio streams of a user cannot be watched to the end", &error);
            }
        }
        self.credentials.release();
    }
}

/// Keeps a bus open for every user who has a session, for as long as they
/// have one, and everything that runs on it working.
pub async fn manage(
    shared: Arc<Shared>,
    events: async_channel::Receiver<SessionEvent>,
    lost: async_channel::Sender<SessionEvent>,
    stop: async_channel::Receiver<()>,
) {
    let mut users: BTreeMap<u32, User> = BTreeMap::new();
    let mut events = Box::pin(events);
    let mut stop: Stop = Box::pin(stop);
    loop {
        // Something that is missing is tried again soon; a monitor that
        // exists is looked at now and then; with neither there is nothing
        // to wait for.
        let now = Instant::now();
        let tick = if users.values().any(|user| user.missing(now)) {
            Some(RECONNECT)
        } else if users.values().any(|user| user.link.as_ref().is_some_and(|link| link.audio.is_some())) {
            Some(AUDIO_CHECK)
        } else {
            None
        };
        let mut tick = tick.map(|after| Box::pin(async_io::Timer::after(after)));
        enum Next {
            Event(Option<SessionEvent>),
            Stopped,
            Tick,
        }
        let next: Next = futures_lite::future::poll_fn(|cx| {
            if let Poll::Ready(item) = events.as_mut().poll_next(cx) {
                return Poll::Ready(Next::Event(item));
            }
            // A message on the stop channel and a closed stop channel both
            // mean stop.
            if let Poll::Ready(_) = stop.as_mut().poll_next(cx) {
                return Poll::Ready(Next::Stopped);
            }
            if let Some(timer) = tick.as_mut() {
                if timer.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Next::Tick);
                }
            }
            Poll::Pending
        })
        .await;
        // The rules of a user belong to the sessions of that user: a session
        // that appeared may bring packs, one that ended takes them away, and
        // the loop that reads the packs watches them from now on. What the
        // set of users comes to is compared there, so an event that adds a
        // second session of a user known already costs nothing.
        let sessions_changed =
            matches!(&next, Next::Event(Some(SessionEvent::Sync(_) | SessionEvent::Added(_) | SessionEvent::Removed(_))));
        match next {
            Next::Stopped | Next::Event(None) => return,
            Next::Tick => {
                for (uid, user) in &mut users {
                    if user.sessions == 0 {
                        continue;
                    }
                    // The two fields are borrowed apart: the link for what
                    // runs on it, the wait for the audio alone.
                    let User { link, audio_wait_until, .. } = user;
                    match link {
                        None => *link = connect(&shared, *uid, lost.clone()).await,
                        Some(link) => {
                            if audio_wait_until.is_some_and(|until| now < until) {
                                continue;
                            }
                            repair(&shared, *uid, link, audio_wait_until);
                        }
                    }
                }
            }
            Next::Event(Some(SessionEvent::Sync(listed))) => {
                let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
                for uid in listed {
                    *counts.entry(uid).or_default() += 1;
                }
                let gone: Vec<u32> = users.keys().filter(|uid| !counts.contains_key(uid)).copied().collect();
                for uid in gone {
                    if users.remove(&uid).is_some() {
                        forget(&shared, uid);
                    }
                }
                for (uid, count) in counts {
                    let user = users.entry(uid).or_default();
                    user.sessions = count;
                    if user.link.is_none() {
                        user.link = connect(&shared, uid, lost.clone()).await;
                    }
                }
            }
            Next::Event(Some(SessionEvent::Added(uid))) => {
                let user = users.entry(uid).or_default();
                user.sessions += 1;
                if user.link.is_none() {
                    user.link = connect(&shared, uid, lost.clone()).await;
                }
            }
            Next::Event(Some(SessionEvent::Removed(uid))) => {
                if let Some(user) = users.get_mut(&uid) {
                    user.sessions = user.sessions.saturating_sub(1);
                    if user.sessions == 0 {
                        // Dropping the user drops its link: the watchers
                        // stop, and the watcher of the manager announces
                        // that the manager is gone.
                        users.remove(&uid);
                        forget(&shared, uid);
                    }
                }
            }
            Next::Event(Some(SessionEvent::Lost(uid))) => {
                // Dropping the link stops what still runs on the bus that
                // was lost. The bus is not reached again at once: the user
                // now misses something, which the next tick attends to,
                // after the pause.
                if let Some(user) = users.get_mut(&uid) {
                    user.link = None;
                }
            }
        }
        if sessions_changed {
            shared.queue.push_control(Control::SessionsChanged);
        }
    }
}

impl User {
    /// Whether something the user should have is missing: the bus, or the
    /// audio streams on it — unless those are given time.
    fn missing(&self, now: Instant) -> bool {
        if self.sessions == 0 {
            return false;
        }
        match &self.link {
            None => true,
            Some(link) => link.audio.is_none() && !self.audio_waiting(now),
        }
    }

    /// Whether a failed audio monitor is still given time.
    fn audio_waiting(&self, now: Instant) -> bool {
        self.audio_wait_until.is_some_and(|until| now < until)
    }
}

/// Forgets what was wrong with a user who logged out: nothing is expected
/// of their bus any more.
fn forget(shared: &Shared, uid: u32) {
    let key = user_key(uid);
    shared.status.resolve(Source::Systemd, &key);
    shared.status.resolve(Source::Pipewire, &key);
    shared.status.resolve(Source::Focus, &key);
}

/// Looks at a user's audio monitor: one that ended by itself is replaced,
/// and one that cannot be started again is given time before the next try.
fn repair(shared: &Shared, uid: u32, link: &mut UserLink, wait_until: &mut Option<Instant>) {
    let ended = link.audio.as_ref().and_then(AudioMonitor::failure);
    if let Some(error) = ended {
        shared.status.degrade(Source::Pipewire, &user_key(uid), format!("the audio streams of user {uid} stopped: {error}"));
        // The thread has ended; stopping it releases what it holds.
        if let Some(mut monitor) = link.audio.take() {
            if let Err(error) = monitor.stop() {
                log::log_error(Level::Warning, "an ended audio monitor cannot be stopped", &error);
            }
        }
    }
    if link.audio.is_none() {
        link.audio = audio(shared, uid);
        // A monitor that is there needs none; one that is not is left
        // alone for a while.
        *wait_until = link.audio.is_none().then(|| Instant::now() + AUDIO_BACKOFF);
    }
}

/// Opens a user's bus and everything that runs on it, and says why it could
/// not be done.
async fn connect(shared: &Arc<Shared>, uid: u32, lost: async_channel::Sender<SessionEvent>) -> Option<UserLink> {
    match open(shared.clone(), uid, lost).await {
        Ok(link) => Some(link),
        Err(error) => {
            shared.status.degrade(Source::Systemd, &user_key(uid), format!("the session bus of user {uid} cannot be reached: {error}"));
            None
        }
    }
}

/// Opens a user's bus once and starts everything that runs on it.
async fn open(shared: Arc<Shared>, uid: u32, lost: async_channel::Sender<SessionEvent>) -> Result<UserLink, String> {
    let bus = SessionBus::connect(uid).map_err(|error| error.to_string())?;
    let connection = bus.connection().await.map_err(|error| error.to_string())?;
    shared.status.resolve(Source::Systemd, &user_key(uid));

    let sink: SharedSink = shared.queue.clone();
    let (stop_units, stop_units_rx) = async_channel::bounded(1);
    let (stop_focus, stop_focus_rx) = async_channel::bounded(1);
    connection
        .executor()
        .spawn(
            watch_units(connection.clone(), uid, shared.clone(), sink, stop_units_rx, lost),
            "wident-user-units",
        )
        .detach();
    connection
        .executor()
        .spawn(watch_focus(connection.clone(), uid, shared.clone(), stop_focus_rx), "wident-user-focus")
        .detach();

    let audio = audio(&shared, uid);
    Ok(UserLink {
        stops: vec![stop_units, stop_focus],
        credentials: bus,
        audio,
    })
}

/// Watches the audio streams of a user, or says why there are none watched.
fn audio(shared: &Shared, uid: u32) -> Option<AudioMonitor> {
    let key = user_key(uid);
    match AudioMonitor::start(
        PathBuf::from(format!("/run/user/{uid}/pipewire-0")),
        uid,
        shared.queue.clone(),
        shared.clock.clone(),
    ) {
        Ok(monitor) => {
            shared.status.resolve(Source::Pipewire, &key);
            Some(monitor)
        }
        Err(error) => {
            shared.status.degrade(Source::Pipewire, &key, format!("the audio streams of user {uid} cannot be watched: {error}"));
            None
        }
    }
}

/// Watches the user's systemd manager; a manager that is lost is reported
/// so that the bus is opened again.
async fn watch_units(
    connection: zbus::Connection,
    uid: u32,
    shared: Arc<Shared>,
    sink: SharedSink,
    stop: async_channel::Receiver<()>,
    lost: async_channel::Sender<SessionEvent>,
) {
    let key = user_key(uid);
    let (ready_shared, ready_key) = (shared.clone(), key.clone());
    let outcome = systemd::watch(
        connection,
        Manager::User(uid),
        sink,
        shared.clock.clone(),
        stop,
        move || ready_shared.status.resolve(Source::Systemd, &ready_key),
    )
    .await;
    if let Err(error) = outcome {
        shared.status.degrade(Source::Systemd, &key, format!("the manager of user {uid} cannot be followed: {error}"));
        let _ = lost.send(SessionEvent::Lost(uid)).await;
    }
}

/// Takes the focus and window signals of the desktop extension until `stop`
/// yields or the bus is gone. A focus that cannot be followed is reported
/// and nothing is said to be looked at.
async fn watch_focus(connection: zbus::Connection, uid: u32, shared: Arc<Shared>, stop: async_channel::Receiver<()>) {
    if let Err(error) = focus_signals(&connection, uid, &shared, Box::pin(stop)).await {
        shared.status.degrade(Source::Focus, &user_key(uid), format!("the focus of user {uid} cannot be followed: {error}"));
        nothing_known(&shared, uid);
    }
}

async fn focus_signals(connection: &zbus::Connection, uid: u32, shared: &Arc<Shared>, stop: Stop) -> zbus::Result<()> {
    let proxy = DesktopFocusProxy::new(connection).await?;
    let focused = proxy.receive_focus_changed().await?;
    let windows = proxy.receive_windows_changed().await?;
    let owners = name_owners(connection, DESKTOP_NAME).await?;
    let mut focused = Box::pin(focused);
    let mut windows = Box::pin(windows);
    let mut owners = owners;
    let mut stop: Stop = stop;

    // The bus does not announce a name that is owned already when the
    // connection is made, so whether anything publishes the focus is asked
    // for.
    let driver = zbus::fdo::DBusProxy::new(connection).await?;
    if driver.name_has_owner(DESKTOP_NAME.try_into()?).await? {
        shared.status.resolve(Source::Focus, &user_key(uid));
    } else {
        nothing_known(shared, uid);
        shared.status.missing(
            Source::Focus,
            &user_key(uid),
            format!("user {uid} publishes no focus: the desktop extension does not run"),
        );
    }

    loop {
        enum Next {
            Focus(Message),
            Windows(Message),
            Owner(Message),
            Stopped,
        }
        let next: Option<Next> = futures_lite::future::poll_fn(|cx| {
            if let Poll::Ready(Some(signal)) = focused.as_mut().poll_next(cx) {
                return Poll::Ready(Some(Next::Focus(signal.into())));
            }
            if let Poll::Ready(Some(signal)) = windows.as_mut().poll_next(cx) {
                return Poll::Ready(Some(Next::Windows(signal.into())));
            }
            match Pin::new(&mut owners).poll_next(cx) {
                // The stream ends when the bus is gone; the watcher of the
                // manager reports that.
                Poll::Ready(None) | Poll::Ready(Some(Err(_))) => return Poll::Ready(None),
                Poll::Ready(Some(Ok(message))) => return Poll::Ready(Some(Next::Owner(message))),
                Poll::Pending => {}
            }
            if let Poll::Ready(_) = stop.as_mut().poll_next(cx) {
                return Poll::Ready(Some(Next::Stopped));
            }
            Poll::Pending
        })
        .await;
        let at_us = shared.clock.now_us();
        match next {
            Some(Next::Focus(message)) => {
                let (app_id, pid, title, fullscreen): (String, u32, String, bool) = message.body().deserialize()?;
                shared.queue.emit(
                    at_us,
                    Event::Focus {
                        uid,
                        pid: Some(pid).filter(|pid| *pid != 0),
                        app_id: Some(app_id).filter(|id| !id.is_empty()),
                        title: Some(title).filter(|title| !title.is_empty()),
                        fullscreen,
                    },
                );
            }
            Some(Next::Windows(message)) => {
                let windows: Vec<(u32, bool)> = message.body().deserialize()?;
                shared.queue.emit(
                    at_us,
                    Event::Windows {
                        uid,
                        windows: windows
                            .into_iter()
                            .map(|(pid, fullscreen)| Window { pid: Some(pid).filter(|pid| *pid != 0), fullscreen })
                            .collect(),
                    },
                );
            }
            Some(Next::Owner(message)) => {
                let (_name, _previous, owner): (String, String, String) = message.body().deserialize()?;
                if owner.is_empty() {
                    // The extension went away while the bus stays.
                    nothing_known(shared, uid);
                    shared.status.missing(
                        Source::Focus,
                        &user_key(uid),
                        format!("user {uid} publishes no focus: the desktop extension does not run"),
                    );
                } else {
                    shared.status.resolve(Source::Focus, &user_key(uid));
                }
            }
            Some(Next::Stopped) | None => return Ok(()),
        }
    }
}

/// Says that nothing is known about what the user is looking at.
fn nothing_known(shared: &Shared, uid: u32) {
    shared.queue.emit(shared.clock.now_us(), Event::FocusLost { uid });
}

/// The messages that announce a change of the owner of `name`.
async fn name_owners(connection: &zbus::Connection, name: &str) -> zbus::Result<zbus::MessageStream> {
    let rule = zbus::MatchRule::builder()
        .msg_type(Type::Signal)
        .sender("org.freedesktop.DBus")?
        .path("/org/freedesktop/DBus")?
        .interface("org.freedesktop.DBus")?
        .member("NameOwnerChanged")?
        .arg(0, name)?
        .build();
    zbus::MessageStream::for_match_rule(rule, connection, None).await
}
