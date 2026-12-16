//! The agent bridge: a program on this computer (an AI agent, a test, a
//! script) reads the sessions of this client and acts in them, through a
//! small JSON-RPC 2.0 endpoint.
//!
//! Off unless `OPENAC_AGENT_BRIDGE` names a loopback address to listen on.
//! Every connection first presents the token from `OPENAC_AGENT_TOKEN`
//! (`auth`); the token is never written anywhere. What a connection may do
//! is capped by `OPENAC_AGENT_ACCESS` (`read`, the default; `act`; or
//! `command`), actions are limited to `OPENAC_AGENT_ACTIONS_PER_MINUTE`
//! (default 120), and every action, refused or not, is appended to the
//! audit file (`OPENAC_AGENT_AUDIT`, default `agent-audit.jsonl` in the log
//! folder).
//!
//! The wire is one JSON object per line, both ways: requests and answers
//! as JSON-RPC 2.0, and, after `events.subscribe`, `event` notifications.
//! The requests a session answers are [`ac_runtime::agent::METHODS`]; the
//! bridge's own are `auth`, `bridge.info`, `sessions`, `events.subscribe`,
//! `events.unsubscribe`, `events.replay` and `events.wait`. A request names
//! its session with a `session` parameter, which may be left out when the
//! client runs one.
//!
//! Requests are answered in order, save `events.wait`: its answer comes when
//! the event does, after the answers to what was asked meanwhile. Nothing
//! stands still for it; the connection goes on reading, so an agent that
//! waits can stop what it has under way. A connection has one wait at a
//! time, and a second ends the first.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ac_host::json::{Member, Node, Value};
use ac_runtime::agent::{
    AGENT_VOCABULARY_VERSION, Access, AgentCall, AgentEar, AgentError, AgentFeed, AgentRequest,
    EVENT_KINDS, EventFilter, EventKind, METHODS, ParamKind, array, boolean, codes, feed_event,
    integer, is_object_update, kind_under, null, object, text, to_line,
};
use ac_runtime::session::SessionCommand;

use crate::stdio::errln;

/// Turns the bridge on: the loopback address (or just the port, on
/// 127.0.0.1) to listen on.
pub(crate) const BRIDGE_VARIABLE: &str = "OPENAC_AGENT_BRIDGE";
/// The token every connection presents first.
pub(crate) const TOKEN_VARIABLE: &str = ac_runtime::agent::TOKEN_VARIABLE;
/// The most a connection may do: `read`, `act` or `command`.
pub(crate) const ACCESS_VARIABLE: &str = "OPENAC_AGENT_ACCESS";
/// Where the audit lines go.
pub(crate) const AUDIT_VARIABLE: &str = "OPENAC_AGENT_AUDIT";
/// How many actions all connections together may take in a minute.
pub(crate) const BUDGET_VARIABLE: &str = "OPENAC_AGENT_ACTIONS_PER_MINUTE";

/// The shortest token accepted: long enough that it cannot be guessed by
/// trying.
const MINIMUM_TOKEN_LENGTH: usize = 24;
/// Actions a minute when the setting is left out.
const DEFAULT_BUDGET: u32 = 120;
/// Connections at once.
const MAX_CONNECTIONS: usize = 4;
/// The longest request line read, bytes.
const MAX_LINE: usize = 64 * 1024;
/// How long a request waits for its session to take it up.
const ANSWER_PATIENCE: Duration = Duration::from_secs(5);
/// How long more it waits once the session has taken it up.
const TAKEN_PATIENCE: Duration = Duration::from_secs(3);
/// The same for a call of a plugin's service: the plugin is stopped at its
/// own deadline, and that is worth hearing.
const SERVICE_PATIENCE: Duration = ac_plugin::CALL_DEADLINE.saturating_add(TAKEN_PATIENCE);
/// How long a connection has to present the token.
const AUTH_PATIENCE: Duration = Duration::from_secs(5);
/// Lines waiting to be read by a connection before it is closed: one that
/// has stopped reading must not hold up the session or the others.
const MAX_UNREAD: usize = 4096;
/// How long one write may wait for a connection that does not read.
const WRITE_PATIENCE: Duration = Duration::from_secs(10);
/// Wrong tokens before a connection is closed.
const MAX_AUTH_FAILURES: u32 = 3;
/// The bridge's own protocol version, beside the request vocabulary's.
const BRIDGE_VERSION: u32 = 1;
/// Events kept per session for a replay: this many of objects, and as many
/// of everything else.
const REPLAY_KEPT: usize = 2000;
/// The most events one `events.replay` answers.
const REPLAY_LIMIT: usize = 2000;
/// The most events one `events.wait` answers.
const WAIT_LIMIT: usize = 100;
/// How long `events.wait` waits when it does not say, and at most.
const WAIT_DEFAULT: Duration = Duration::from_secs(30);
/// See [`WAIT_DEFAULT`].
pub(crate) const WAIT_LONGEST: Duration = Duration::from_secs(60);

/// The audit file's name in the log folder when none is set.
pub(crate) const DEFAULT_AUDIT_FILE: &str = "agent-audit.jsonl";

/// The bridge's settings, from the environment.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct BridgeOptions {
    /// Where it listens (always a loopback address).
    pub address: SocketAddr,
    token: String,
    /// The most a connection may do.
    pub access: Access,
    /// Where the audit lines go (none: not kept).
    pub audit: Option<PathBuf>,
    /// Actions a minute, all connections together.
    pub actions_per_minute: u32,
}

impl std::fmt::Debug for BridgeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeOptions")
            .field("address", &self.address)
            .field("token", &"(hidden)")
            .field("access", &self.access)
            .field("audit", &self.audit)
            .field("actions_per_minute", &self.actions_per_minute)
            .finish()
    }
}

impl BridgeOptions {
    /// The settings `read` finds (an environment variable lookup), none
    /// when the bridge is off; `logs` is the log folder the audit file
    /// goes to by default.
    ///
    /// # Errors
    /// A setting that is there but wrong: the bridge stays off and the
    /// session runs on.
    pub(crate) fn from_env(
        read: impl Fn(&str) -> Option<String>,
        logs: Option<PathBuf>,
    ) -> Result<Option<Self>, String> {
        let Some(address) = read(BRIDGE_VARIABLE).filter(|a| !a.trim().is_empty()) else {
            return Ok(None);
        };
        let address = parse_address(address.trim())?;
        let token = read(TOKEN_VARIABLE).unwrap_or_default();
        if token.trim().chars().count() < MINIMUM_TOKEN_LENGTH {
            return Err(format!(
                "{TOKEN_VARIABLE} must be set to a token of at least {MINIMUM_TOKEN_LENGTH} characters"
            ));
        }
        let access = match read(ACCESS_VARIABLE).filter(|a| !a.trim().is_empty()) {
            None => Access::Read,
            Some(level) => Access::parse(&level)
                .ok_or_else(|| format!("{ACCESS_VARIABLE} must be read, act or command"))?,
        };
        let audit = match read(AUDIT_VARIABLE).filter(|a| !a.trim().is_empty()) {
            Some(path) => Some(PathBuf::from(path.trim())),
            None => logs.map(|logs| logs.join(DEFAULT_AUDIT_FILE)),
        };
        let actions_per_minute = match read(BUDGET_VARIABLE).filter(|b| !b.trim().is_empty()) {
            None => DEFAULT_BUDGET,
            Some(value) => value
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|v| *v > 0)
                .ok_or_else(|| format!("{BUDGET_VARIABLE} must be a whole number above 0"))?,
        };
        Ok(Some(Self {
            address,
            token: token.trim().to_owned(),
            access,
            audit,
            actions_per_minute,
        }))
    }
}

/// `127.0.0.1:47800`, `[::1]:47800`, `localhost:47800` or `47800`; only a
/// loopback address is accepted, so nothing off this computer can reach
/// the bridge.
pub(crate) fn parse_address(text: &str) -> Result<SocketAddr, String> {
    let address = if let Ok(port) = text.parse::<u16>() {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    } else if let Some(port) = text.strip_prefix("localhost:") {
        let port = port
            .parse::<u16>()
            .map_err(|_| format!("{BRIDGE_VARIABLE}: {text} is not an address"))?;
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    } else {
        text.parse::<SocketAddr>()
            .map_err(|_| format!("{BRIDGE_VARIABLE}: {text} is not an address"))?
    };
    if !address.ip().is_loopback() {
        return Err(format!(
            "{BRIDGE_VARIABLE}: the agent bridge listens on this computer only (127.0.0.1 or ::1)"
        ));
    }
    Ok(address)
}

/// Two texts compared in time that depends only on their lengths.
fn same_token(given: &str, expected: &str) -> bool {
    let (a, b) = (given.as_bytes(), expected.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Actions taken in the last minute.
#[derive(Debug)]
struct Budget {
    per_minute: u32,
    taken: VecDeque<Instant>,
}

impl Budget {
    fn new(per_minute: u32) -> Self {
        Self {
            per_minute,
            taken: VecDeque::new(),
        }
    }

    /// Whether one more action fits at `now`; it is counted when it does.
    fn take(&mut self, now: Instant) -> bool {
        while self
            .taken
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
        {
            self.taken.pop_front();
        }
        if self.taken.len() >= usize::try_from(self.per_minute).unwrap_or(usize::MAX) {
            return false;
        }
        self.taken.push_back(now);
        true
    }
}

/// The audit file: one JSON line per action and per connection's coming,
/// authentication and going.
#[derive(Debug)]
struct Audit {
    path: Option<PathBuf>,
    reported: bool,
}

impl Audit {
    fn write(&mut self, entry: &Node) {
        let Some(path) = &self.path else {
            return;
        };
        let mut line = to_line(entry);
        line.push('\n');
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| OpenOptions::new().create(true).append(true).open(path))
            .and_then(|mut file| file.write_all(line.as_bytes()));
        match written {
            Ok(()) => self.reported = false,
            Err(error) if !self.reported => {
                self.reported = true;
                errln!(
                    "agent bridge: the audit file {} cannot be written: {error}",
                    path.display()
                );
            }
            Err(_) => {}
        }
    }
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Which run of the client the event numbers belong to: when its bridge
/// started, in Unix milliseconds. An agent that finds another one here
/// knows its last number means nothing any more.
fn epoch() -> i64 {
    static EPOCH: OnceLock<i64> = OnceLock::new();
    *EPOCH.get_or_init(unix_ms)
}

fn line_of(node: &Node) -> String {
    let mut line = to_line(node);
    line.push('\n');
    line
}

/// A connection's writing half, shared by its answers and its events. Lines
/// wait in a queue its own thread writes out, so nobody who sends one ever
/// waits for the program at the other end to read.
struct Outlet {
    lines: SyncSender<String>,
    stream: TcpStream,
}

impl Outlet {
    fn new(stream: TcpStream, connection: u64) -> std::io::Result<Arc<Self>> {
        stream.set_write_timeout(Some(WRITE_PATIENCE))?;
        let mut writer = stream.try_clone()?;
        let (lines, queued) = mpsc::sync_channel::<String>(MAX_UNREAD);
        std::thread::Builder::new()
            .name(format!("agent-writer-{connection}"))
            .spawn(move || {
                for line in queued {
                    if writer.write_all(line.as_bytes()).is_err() {
                        break;
                    }
                }
                // All said, or nobody reads: the other end sees it close.
                let _ = writer.shutdown(Shutdown::Both);
            })?;
        Ok(Arc::new(Self { lines, stream }))
    }

    /// Queues `node`. False when the connection has gone, or has left so
    /// much unread that it is closed.
    fn send(&self, node: &Node) -> bool {
        let queued = self.lines.try_send(line_of(node)).is_ok();
        if !queued {
            let _ = self.stream.shutdown(Shutdown::Both);
        }
        queued
    }
}

/// Someone listening to a session's events.
struct Subscriber {
    connection: u64,
    outlet: Arc<Outlet>,
    filter: EventFilter,
}

/// Someone waiting for the next event of some kinds.
struct Wait {
    /// Tells it from the others, for its timer.
    number: u64,
    connection: u64,
    outlet: Arc<Outlet>,
    /// The request to answer.
    id: Node,
    filter: EventFilter,
    /// Something it waits for may have come since the number it named, and
    /// was not kept.
    missed: bool,
    /// Its timer waits at the other end, and goes when this does.
    _timer: Sender<()>,
}

/// An event kept for a replay.
struct Kept {
    sequence: u64,
    /// When it happened, Unix milliseconds.
    t: i64,
    kind: &'static str,
    item: AgentFeed,
}

/// The last events of one sort.
#[derive(Default)]
struct Ring {
    events: VecDeque<Kept>,
    /// The newest number pushed out, by kind.
    gone: BTreeMap<&'static str, u64>,
}

/// What happened in a session lately. Objects coming, going and moving are
/// kept apart from everything else: a crowded place must not push out a
/// death or a question.
#[derive(Default)]
struct Recent {
    /// The newest event's number; 0 before the first.
    newest: u64,
    objects: Ring,
    others: Ring,
    /// Object updates are told (and kept) now.
    updates: bool,
    /// The newest number before they were told again: one up to here knows
    /// nothing of the updates since.
    updates_untold: u64,
}

/// What a replay found.
#[derive(Default)]
struct Replay {
    events: Vec<Node>,
    /// Something that was asked for is not kept any more.
    missed: bool,
    /// There was more than the limit: ask again after the last one.
    more: bool,
}

impl Recent {
    /// Object updates are told from now on, or no more. Being told again
    /// takes a number, which no event gets: one who knows of it has been
    /// told of every update since.
    fn tell_updates(&mut self, told: bool) {
        if told && !self.updates {
            self.updates_untold = self.newest;
            self.newest += 1;
        }
        self.updates = told;
    }

    /// Numbers and keeps an event of `kind`.
    fn keep(&mut self, t: i64, kind: &'static str, item: AgentFeed) -> u64 {
        self.newest += 1;
        let ring = if kind_under(kind, "object") {
            &mut self.objects
        } else {
            &mut self.others
        };
        if ring.events.len() >= REPLAY_KEPT
            && let Some(old) = ring.events.pop_front()
        {
            ring.gone.insert(old.kind, old.sequence);
        }
        ring.events.push_back(Kept {
            sequence: self.newest,
            t,
            kind,
            item,
        });
        self.newest
    }

    /// The events `filter` takes after number `after`, oldest first, at
    /// most `limit`.
    fn replay(&self, session: &str, after: u64, limit: usize, filter: &EventFilter) -> Replay {
        // A number never given here is from a client that ran before.
        let other_run = after > self.newest;
        let after = if other_run { 0 } else { after };
        let rings = [&self.objects, &self.others];
        let mut found: Vec<&Kept> = rings
            .iter()
            .flat_map(|ring| &ring.events)
            .filter(|kept| kept.sequence > after && filter.takes(kept.kind))
            .collect();
        found.sort_unstable_by_key(|kept| kept.sequence);
        let more = found.len() > limit;
        found.truncate(limit);
        // Object updates come only while someone asks for them.
        let untold = if self.updates {
            self.updates_untold
        } else {
            self.newest
        };
        let missed = other_run
            || (filter.wants_object_updates() && after <= untold)
            || rings
                .iter()
                .flat_map(|ring| &ring.gone)
                .any(|(kind, number)| *number > after && filter.takes(kind));
        let events = found
            .into_iter()
            .filter_map(|kept| {
                let (kind, data) = feed_event(&kept.item, filter)?;
                Some(event_body(session, kept.sequence, kept.t, kind, data))
            })
            .collect();
        Replay {
            events,
            missed,
            more,
        }
    }
}

/// Who listens to a session, what it has been asked to tell, and what it
/// told lately.
struct Audience {
    /// The session's id.
    session: String,
    commands: Sender<SessionCommand>,
    feed: Sender<AgentFeed>,
    heard: Mutex<Heard>,
}

/// Behind one lock, so that an event is either in the replay an agent
/// subscribed with or sent to it afterwards, never both and never neither.
#[derive(Default)]
struct Heard {
    subscribers: Vec<Subscriber>,
    waits: Vec<Wait>,
    /// The last number a wait was given.
    last_wait: u64,
    /// What the session tells now: none yet, or whether object updates are
    /// in.
    asked: Option<bool>,
    recent: Recent,
}

impl Audience {
    fn heard(&self) -> MutexGuard<'_, Heard> {
        self.heard.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes who listens, then asks the session for what they want.
    fn change(&self, change: impl FnOnce(&mut Heard)) {
        let mut heard = self.heard();
        change(&mut heard);
        self.ask(&mut heard);
    }

    /// Asks the session to tell what the listeners want, unless it does. It
    /// is asked from the start, so that what happens while nobody listens is
    /// kept; object updates come only while someone wants them.
    fn ask(&self, heard: &mut Heard) {
        let object_updates = heard
            .subscribers
            .iter()
            .map(|s| &s.filter)
            .chain(heard.waits.iter().map(|w| &w.filter))
            .any(EventFilter::wants_object_updates);
        if heard.asked != Some(object_updates) {
            heard.asked = Some(object_updates);
            heard.recent.tell_updates(object_updates);
            // A session that has ended simply never feeds it.
            let _ = self
                .commands
                .send(SessionCommand::AgentListen(Some(AgentEar {
                    feed: self.feed.clone(),
                    object_updates,
                })));
        }
    }

    /// `connection` no longer listens; what it waits for still ends its
    /// wait.
    fn leave(&self, connection: u64) {
        self.change(|heard| heard.subscribers.retain(|s| s.connection != connection));
    }

    /// `connection` has gone.
    fn forget(&self, connection: u64) {
        self.change(|heard| {
            heard.subscribers.retain(|s| s.connection != connection);
            heard.waits.retain(|w| w.connection != connection);
        });
    }

    /// The answer to a wait: the events that ended it, none when the time
    /// was up or (`replaced`) another wait of the connection's took its
    /// place.
    fn waited(&self, newest: u64, replay: Replay, replaced: bool) -> Node {
        object([
            ("session", text(&self.session)),
            ("epoch", integer(epoch())),
            ("newest", integer(newest)),
            ("missed", boolean(replay.missed)),
            ("more", boolean(replay.more)),
            ("replaced", boolean(replaced)),
            ("events", array(replay.events)),
        ])
    }

    /// Ends the waits `which` takes, with nothing to tell.
    fn end_waits(&self, replaced: bool, which: impl Fn(&Wait) -> bool) {
        self.change(|heard| {
            let newest = heard.recent.newest;
            for wait in heard.waits.extract_if(.., |wait| which(wait)) {
                let replay = Replay {
                    missed: wait.missed,
                    ..Replay::default()
                };
                let answer = self.waited(newest, replay, replaced);
                wait.outlet.send(&result_answer(&wait.id, answer));
            }
        });
    }

    /// Answers request `id` of `connection` as soon as there is an event
    /// `filter` takes after number `after` (none: after now), or when
    /// `patience` is up. Only a timer stands waiting, in a thread of its own.
    fn wait(
        self: &Arc<Self>,
        (connection, outlet, id): (u64, &Arc<Outlet>, &Node),
        filter: EventFilter,
        after: Option<u64>,
        patience: Duration,
    ) {
        let (timer, over) = mpsc::channel::<()>();
        let mut number = None;
        self.change(|heard| {
            let replay = after.map_or_else(Replay::default, |after| {
                heard
                    .recent
                    .replay(&self.session, after, WAIT_LIMIT, &filter)
            });
            let missed = replay.missed;
            if !replay.events.is_empty() {
                let answer = self.waited(heard.recent.newest, replay, false);
                outlet.send(&result_answer(id, answer));
                return;
            }
            heard.last_wait += 1;
            number = Some(heard.last_wait);
            heard.waits.push(Wait {
                number: heard.last_wait,
                connection,
                outlet: Arc::clone(outlet),
                id: id.clone(),
                filter,
                missed,
                _timer: timer,
            });
        });
        let Some(number) = number else { return };
        let audience = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name(format!("agent-wait-{connection}"))
            .spawn(move || {
                if over.recv_timeout(patience) == Err(RecvTimeoutError::Timeout) {
                    audience.end_waits(false, |wait| wait.number == number);
                }
            });
        if spawned.is_err() {
            // Nobody would end it: the agent may ask again.
            self.end_waits(false, |wait| wait.number == number);
        }
    }

    /// `subscriber` listens from now on (instead of as it did before), and
    /// is answered with what it missed since `after`. The answer to request
    /// `id` goes out here, before any event that follows it.
    fn subscribe(&self, subscriber: Subscriber, after: Option<u64>, id: Option<&Node>) {
        let mut heard = self.heard();
        let replay = after.map_or(
            Replay {
                events: Vec::new(),
                missed: false,
                more: false,
            },
            |after| {
                heard
                    .recent
                    .replay(&self.session, after, usize::MAX, &subscriber.filter)
            },
        );
        let (connection, outlet) = (subscriber.connection, Arc::clone(&subscriber.outlet));
        heard.subscribers.retain(|s| s.connection != connection);
        heard.subscribers.push(subscriber);
        self.ask(&mut heard);
        let result = object([
            ("session", text(&self.session)),
            ("epoch", integer(epoch())),
            ("newest", integer(heard.recent.newest)),
            ("missed", boolean(replay.missed)),
            ("events", array(replay.events)),
        ]);
        // A request without an id asks for no answer.
        if id.is_some_and(|id| !outlet.send(&result_answer(id, result))) {
            heard.subscribers.retain(|s| s.connection != connection);
            self.ask(&mut heard);
        }
    }
}

/// One session the bridge reaches.
struct SessionEntry {
    id: String,
    commands: Sender<SessionCommand>,
    audience: Arc<Audience>,
    /// The connections that have acted in it.
    actors: Mutex<HashSet<u64>>,
}

impl SessionEntry {
    /// `connection` has gone. When nobody who acted here is left, what the
    /// agent had under way ends: nobody is there to stop it. True when the
    /// session was told so.
    fn left_by(&self, connection: u64) -> bool {
        self.audience.forget(connection);
        let mut actors = self.actors.lock().unwrap_or_else(PoisonError::into_inner);
        if !actors.remove(&connection) || !actors.is_empty() {
            return false;
        }
        let (call, _) = AgentCall::new(AgentRequest::LetGo);
        self.commands.send(SessionCommand::Agent(call)).is_ok()
    }
}

/// What every connection shares.
struct Hub {
    options: BridgeOptions,
    sessions: Vec<SessionEntry>,
    audit: Arc<Mutex<Audit>>,
    budget: Mutex<Budget>,
    connections: AtomicUsize,
    next_connection: AtomicU64,
}

/// The bridge, listening. It runs until the process ends.
#[derive(Debug)]
pub(crate) struct Bridge {
    /// Where it listens (the port the system chose, for port 0).
    pub address: SocketAddr,
}

/// Starts the bridge for `sessions` (id, commands), when the environment
/// turns it on; a bridge that cannot start says why and the sessions run
/// on without it.
pub(crate) fn start_from_env(
    sessions: Vec<(String, Sender<SessionCommand>)>,
    logs: Option<PathBuf>,
) -> Option<Bridge> {
    match BridgeOptions::from_env(|name| std::env::var(name).ok(), logs) {
        Ok(None) => None,
        Ok(Some(options)) => match start(options, sessions) {
            Ok(bridge) => Some(bridge),
            Err(error) => {
                errln!("agent bridge: not started: {error}");
                None
            }
        },
        Err(error) => {
            errln!("agent bridge: not started: {error}");
            None
        }
    }
}

/// Starts the bridge for `sessions` (id, commands) with `options`.
///
/// # Errors
/// The address cannot be listened on, or a thread cannot start.
pub(crate) fn start(
    options: BridgeOptions,
    sessions: Vec<(String, Sender<SessionCommand>)>,
) -> Result<Bridge, String> {
    let listener = TcpListener::bind(options.address)
        .map_err(|error| format!("cannot listen on {}: {error}", options.address))?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    epoch();
    let audit = Arc::new(Mutex::new(Audit {
        path: options.audit.clone(),
        reported: false,
    }));
    let mut entries = Vec::new();
    for (id, commands) in sessions {
        let (feed_to, feed) = mpsc::channel::<AgentFeed>();
        let audience = Arc::new(Audience {
            session: id.clone(),
            commands: commands.clone(),
            feed: feed_to,
            heard: Mutex::default(),
        });
        audience.change(|_| ());
        let (fan_out, log) = (Arc::clone(&audience), Arc::clone(&audit));
        std::thread::Builder::new()
            .name(format!("agent-events-{id}"))
            .spawn(move || fan_out_events(&feed, &fan_out, &log))
            .map_err(|e| e.to_string())?;
        entries.push(SessionEntry {
            id,
            commands,
            audience,
            actors: Mutex::default(),
        });
    }
    let hub = Arc::new(Hub {
        audit,
        budget: Mutex::new(Budget::new(options.actions_per_minute)),
        options,
        sessions: entries,
        connections: AtomicUsize::new(0),
        next_connection: AtomicU64::new(1),
    });
    let accepting = Arc::clone(&hub);
    std::thread::Builder::new()
        .name("agent-bridge".into())
        .spawn(move || accept(&listener, &accepting))
        .map_err(|e| e.to_string())?;
    let bridge = Bridge { address };
    errln!(
        "agent bridge: listening on {} (access {}, audit {})",
        bridge.address,
        hub.options.access.name(),
        hub.options
            .audit
            .as_ref()
            .map_or_else(|| "off".to_owned(), |p| p.display().to_string())
    );
    Ok(bridge)
}

/// The player's hold on the agent belongs in the audit as the agent's own
/// actions do.
fn audit_the_player(session: &str, item: &AgentFeed, audit: &Mutex<Audit>) {
    if let AgentFeed::Derived {
        kind: EventKind::Agent,
        data,
    } = item
        && text_member(Some(data), "changed_by") == Some("player")
    {
        let held = bool_member(Some(data), "held") == Some(true);
        let entry = object([
            ("t", integer(unix_ms())),
            ("session", text(session)),
            (
                "event",
                text(if held {
                    "paused by the player"
                } else {
                    "resumed by the player"
                }),
            ),
        ]);
        audit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write(&entry);
    }
}

fn fan_out_events(feed: &mpsc::Receiver<AgentFeed>, audience: &Audience, audit: &Mutex<Audit>) {
    for item in feed {
        // Only what can become an event takes a number and a place.
        let Some(kind) = item.kind() else { continue };
        audit_the_player(&audience.session, &item, audit);
        let mut heard = audience.heard();
        if is_object_update(kind) && heard.asked != Some(true) {
            // Told before the session heard that nobody wants them now.
            continue;
        }
        let t = unix_ms();
        // Every event takes a number, so a listener's numbers rise with
        // gaps where its filter left one out.
        let sequence = heard.recent.keep(t, kind, item.clone());
        // Each filter's form of the event, made once.
        let mut made: Vec<(&EventFilter, Option<Node>)> = Vec::new();
        let mut gone = Vec::new();
        for subscriber in &heard.subscribers {
            let line = if let Some((_, line)) = made.iter().find(|(f, _)| **f == subscriber.filter)
            {
                line.clone()
            } else {
                let line = feed_event(&item, &subscriber.filter)
                    .map(|(kind, data)| notification(&audience.session, sequence, t, kind, data));
                made.push((&subscriber.filter, line.clone()));
                line
            };
            if let Some(line) = line
                && !subscriber.outlet.send(&line)
            {
                gone.push(subscriber.connection);
            }
        }
        drop(made);
        let mut waited = false;
        for wait in heard.waits.extract_if(.., |wait| wait.filter.takes(kind)) {
            let event = feed_event(&item, &wait.filter)
                .map(|(kind, data)| event_body(&audience.session, sequence, t, kind, data));
            let replay = Replay {
                events: event.into_iter().collect(),
                missed: wait.missed,
                more: false,
            };
            let answer = audience.waited(sequence, replay, false);
            wait.outlet.send(&result_answer(&wait.id, answer));
            waited = true;
        }
        drop(heard);
        for connection in gone {
            audience.leave(connection);
        }
        if waited {
            // What only a wait wanted is not listened to any more.
            audience.change(|_| ());
        }
    }
}

fn notification(session: &str, sequence: u64, t: i64, kind: &str, data: Node) -> Node {
    object([
        ("jsonrpc", text("2.0")),
        ("method", text("event")),
        ("params", event_body(session, sequence, t, kind, data)),
    ])
}

/// An event as a notification's parameters (and a replay lists it).
fn event_body(session: &str, sequence: u64, t: i64, kind: &str, data: Node) -> Node {
    object([
        ("session", text(session)),
        ("seq", integer(sequence)),
        ("t", integer(t)),
        ("kind", text(kind)),
        ("data", data),
    ])
}

/// A count or an event number among a request's parameters; none when it is
/// left out.
fn number_member(params: Option<&Node>, name: &str) -> Result<Option<u64>, AgentError> {
    match params.and_then(|p| member(p, name)).map(|n| &n.value) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) if n.parse::<u64>().is_ok() => Ok(n.parse().ok()),
        Some(_) => Err(AgentError::bad_params(format!(
            "{name} must be a whole number, 0 or more"
        ))),
    }
}

/// How long a wait may take: seconds, at most [`WAIT_LONGEST`].
pub(crate) fn wait_patience(timeout: Option<&Node>) -> Result<Duration, AgentError> {
    let seconds = match timeout.map(|n| &n.value) {
        None | Some(Value::Null) => return Ok(WAIT_DEFAULT),
        Some(Value::Number(n)) => n.parse::<f64>().ok().filter(|s| *s >= 0.0),
        Some(_) => None,
    };
    let seconds = seconds
        .ok_or_else(|| AgentError::bad_params("timeout must be seconds, 0 or more"))?
        .min(WAIT_LONGEST.as_secs_f64());
    Ok(Duration::from_secs_f64(seconds))
}

/// The event filter a request's parameters name.
fn event_filter(params: Option<&Node>) -> Result<EventFilter, AgentError> {
    let kinds = match params.and_then(|p| member(p, "kinds")).map(|n| &n.value) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match &item.value {
                Value::String(kind) => Ok(kind.trim().to_owned()),
                _ => Err(AgentError::bad_params(
                    "kinds must be a list of event kinds",
                )),
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(AgentError::bad_params(
                "kinds must be a list of event kinds",
            ));
        }
    };
    EventFilter::new(
        kinds,
        bool_member(params, "object_updates").unwrap_or(false),
    )
}

fn accept(listener: &TcpListener, hub: &Arc<Hub>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let _ = stream.set_nodelay(true);
        if hub.connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            hub.connections.fetch_sub(1, Ordering::SeqCst);
            let refusal = error_answer(
                &null(),
                &AgentError::new(codes::INVALID_REQUEST, "too many connections"),
            );
            // A new connection's empty buffer takes one line at once.
            let _ = stream.set_write_timeout(Some(WRITE_PATIENCE));
            let _ = (&stream).write_all(line_of(&refusal).as_bytes());
            continue;
        }
        let connection = hub.next_connection.fetch_add(1, Ordering::SeqCst);
        let shared = Arc::clone(hub);
        let spawned = std::thread::Builder::new()
            .name(format!("agent-connection-{connection}"))
            .spawn(move || {
                let hub = shared;
                serve_connection(stream, connection, &hub);
                for session in &hub.sessions {
                    if session.left_by(connection) {
                        hub.audit_event(connection, "let go", Some(text(&session.id)));
                    }
                }
                hub.audit_event(connection, "disconnected", None);
                hub.connections.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            // The thread never ran: give its place back.
            hub.connections.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Reads one line of at most [`MAX_LINE`] bytes; `None` at the end, past
/// the limit, or when it is not there whole by `deadline`.
fn read_line(reader: &mut BufReader<TcpStream>, deadline: Option<Instant>) -> Option<String> {
    let mut bytes = Vec::new();
    loop {
        if let Some(deadline) = deadline {
            let left = deadline
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())?;
            reader.get_ref().set_read_timeout(Some(left)).ok()?;
        }
        let ready = match reader.fill_buf() {
            Ok(ready) => ready,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        let end = ready.iter().position(|b| *b == b'\n');
        let taken = end.map_or(ready.len(), |end| end + 1);
        let last = end.is_some() || ready.is_empty();
        bytes.extend_from_slice(&ready[..taken]);
        reader.consume(taken);
        if bytes.len() > MAX_LINE {
            return None;
        }
        if last {
            break;
        }
    }
    if bytes.is_empty() {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn serve_connection(stream: TcpStream, connection: u64, hub: &Hub) {
    let Ok(outlet) = stream
        .try_clone()
        .and_then(|write_half| Outlet::new(write_half, connection))
    else {
        return;
    };
    let peer = stream.peer_addr().ok();
    hub.audit_event(connection, "connected", peer.map(|p| text(&p.to_string())));
    let mut reader = BufReader::new(stream);
    let mut authenticated = false;
    let mut failures = 0;
    // Until the token is there a connection holds one of the few places for
    // a short while only, and a line that is no request ends it: whoever
    // sends one does not speak this protocol (a web page, say).
    let mut deadline = Some(Instant::now() + AUTH_PATIENCE);
    while let Some(line) = read_line(&mut reader, deadline) {
        if line.trim().is_empty() {
            continue;
        }
        let (id, answer) = match ac_host::json::parse(line.as_bytes()) {
            Err(_) => (
                Some(null()),
                Err(AgentError::new(codes::PARSE_ERROR, "not JSON")),
            ),
            Ok(request) => {
                let answer = handle(hub, connection, &outlet, &request, &mut authenticated);
                let id = match &answer {
                    // Not a request: it has no id to go by.
                    Err(e) if e.code == codes::INVALID_REQUEST => {
                        Some(member(&request, "id").cloned().unwrap_or_else(null))
                    }
                    // It sent its answer itself.
                    Ok(None) => None,
                    _ => member(&request, "id").cloned(),
                };
                let answer = answer.map(|result| result.unwrap_or_else(null));
                (id, answer)
            }
        };
        if authenticated {
            if deadline.take().is_some() && reader.get_ref().set_read_timeout(None).is_err() {
                break;
            }
        } else {
            failures += match &answer {
                Err(e) if e.code == codes::NOT_AUTHENTICATED => 1,
                _ => MAX_AUTH_FAILURES,
            };
        }
        // A request without an id asks for no answer.
        let sent = id.is_none_or(|id| {
            outlet.send(&match answer {
                Ok(result) => result_answer(&id, result),
                Err(error) => error_answer(&id, &error),
            })
        });
        if !sent || failures >= MAX_AUTH_FAILURES {
            break;
        }
    }
}

fn result_answer(id: &Node, result: Node) -> Node {
    object([
        ("jsonrpc", text("2.0")),
        ("id", id.clone()),
        ("result", result),
    ])
}

fn error_answer(id: &Node, error: &AgentError) -> Node {
    object([
        ("jsonrpc", text("2.0")),
        ("id", id.clone()),
        (
            "error",
            object([
                ("code", integer(error.code)),
                ("message", text(&error.message)),
            ]),
        ),
    ])
}

fn member<'a>(node: &'a Node, name: &str) -> Option<&'a Node> {
    match &node.value {
        Value::Object(members) => members.iter().find(|m| m.name == name).map(|m| &m.value),
        _ => None,
    }
}

fn text_member<'a>(node: Option<&'a Node>, name: &str) -> Option<&'a str> {
    match &member(node?, name)?.value {
        Value::String(text) => Some(text),
        _ => None,
    }
}

fn bool_member(node: Option<&Node>, name: &str) -> Option<bool> {
    match member(node?, name)?.value {
        Value::Bool(value) => Some(value),
        _ => None,
    }
}

/// The parameters without `session`, which the bridge reads itself.
fn without_session(params: Option<&Node>) -> Option<Node> {
    let node = params?;
    match &node.value {
        Value::Object(members) => Some(Node::made(Value::Object(
            members
                .iter()
                .filter(|m| m.name != "session")
                .cloned()
                .collect::<Vec<Member>>(),
        ))),
        _ => Some(node.clone()),
    }
}

impl Hub {
    fn audit_event(&self, connection: u64, what: &str, detail: Option<Node>) {
        let entry = object([
            ("t", integer(unix_ms())),
            ("connection", integer(connection)),
            ("event", text(what)),
            ("detail", detail.unwrap_or_else(null)),
        ]);
        self.audit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write(&entry);
    }

    fn audit_action(
        &self,
        connection: u64,
        session: &str,
        method: &str,
        params: Option<&Node>,
        outcome: &Result<Node, AgentError>,
    ) {
        let outcome = match outcome {
            Ok(result) => object([
                (
                    "ok",
                    member(result, "ok")
                        .cloned()
                        .unwrap_or_else(|| boolean(true)),
                ),
                (
                    "status",
                    member(result, "status").cloned().unwrap_or_else(null),
                ),
            ]),
            Err(error) => object([
                ("ok", boolean(false)),
                ("error", integer(error.code)),
                ("message", text(&error.message)),
            ]),
        };
        let entry = object([
            ("t", integer(unix_ms())),
            ("connection", integer(connection)),
            ("session", text(session)),
            ("method", text(method)),
            ("params", params.cloned().unwrap_or_else(null)),
            ("outcome", outcome),
        ]);
        self.audit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write(&entry);
    }

    /// The session a request names, or the only one.
    fn session(&self, params: Option<&Node>) -> Result<&SessionEntry, AgentError> {
        match text_member(params, "session") {
            Some(id) => self
                .sessions
                .iter()
                .find(|s| s.id == id)
                .ok_or_else(|| AgentError::new(codes::NO_SESSION, format!("no session {id}"))),
            None => match self.sessions.as_slice() {
                [only] => Ok(only),
                [] => Err(AgentError::new(codes::NO_SESSION, "no sessions")),
                _ => Err(AgentError::bad_params(
                    "this client runs several sessions: name one with session",
                )),
            },
        }
    }

    fn info(&self) -> Node {
        object([
            ("bridge_version", integer(BRIDGE_VERSION)),
            ("vocabulary_version", integer(AGENT_VOCABULARY_VERSION)),
            ("client_version", text(env!("CARGO_PKG_VERSION"))),
            ("access", text(self.options.access.name())),
            (
                "actions_per_minute",
                integer(self.options.actions_per_minute),
            ),
            ("sessions", array(self.sessions.iter().map(|s| text(&s.id)))),
            ("epoch", integer(epoch())),
            (
                "newest",
                object(self.sessions.iter().map(|s| {
                    let newest = s.audience.heard().recent.newest;
                    (s.id.as_str(), integer(newest))
                })),
            ),
            (
                "events",
                array(
                    EVENT_KINDS
                        .iter()
                        .map(|(kind, doc)| object([("kind", text(kind)), ("doc", text(doc))])),
                ),
            ),
            (
                "methods",
                array(METHODS.iter().map(|m| {
                    object([
                        ("name", text(m.name)),
                        ("access", text(m.access.name())),
                        ("allowed", boolean(m.access <= self.options.access)),
                        ("doc", text(m.doc)),
                        (
                            "params",
                            array(m.params.iter().map(|p| {
                                object([
                                    ("name", text(p.name)),
                                    ("type", text(param_type(p.kind))),
                                    ("required", boolean(p.required)),
                                    ("doc", text(p.doc)),
                                ])
                            })),
                        ),
                    ])
                })),
            ),
        ])
    }
}

/// A parameter kind's name in `bridge.info`.
pub(crate) fn param_type(kind: ParamKind) -> &'static str {
    match kind {
        ParamKind::Id => "id",
        ParamKind::Integer => "integer",
        ParamKind::Number => "number",
        ParamKind::Text => "text",
        ParamKind::Bool => "bool",
        ParamKind::Choice(_) => "choice",
        ParamKind::Ids => "ids",
        ParamKind::Purchases => "purchases",
        ParamKind::Object => "object",
    }
}

/// Carries out one request: its result, or none when the answer is sent
/// already.
fn handle(
    hub: &Hub,
    connection: u64,
    outlet: &Arc<Outlet>,
    request: &Node,
    authenticated: &mut bool,
) -> Result<Option<Node>, AgentError> {
    if text_member(Some(request), "jsonrpc") != Some("2.0") {
        return Err(AgentError::new(codes::INVALID_REQUEST, "not JSON-RPC 2.0"));
    }
    let Some(method) = text_member(Some(request), "method") else {
        return Err(AgentError::new(codes::INVALID_REQUEST, "no method"));
    };
    let params = member(request, "params");
    if method == "auth" {
        let given = text_member(params, "token").unwrap_or_default();
        if same_token(given, &hub.options.token) {
            *authenticated = true;
            hub.audit_event(connection, "authenticated", None);
            return Ok(Some(object([
                ("ok", boolean(true)),
                ("access", text(hub.options.access.name())),
            ])));
        }
        hub.audit_event(connection, "authentication refused", None);
        return Err(AgentError::new(codes::NOT_AUTHENTICATED, "wrong token"));
    }
    if !*authenticated {
        return Err(AgentError::new(
            codes::NOT_AUTHENTICATED,
            "present the token first (auth)",
        ));
    }
    match method {
        "bridge.info" => return Ok(Some(hub.info())),
        "sessions" => {
            return Ok(Some(array(hub.sessions.iter().map(|s| text(&s.id)))));
        }
        "events.replay" => {
            let session = hub.session(params)?;
            let filter = event_filter(params)?;
            let after = number_member(params, "after")?.unwrap_or(0);
            let limit = number_member(params, "limit")?
                .and_then(|limit| usize::try_from(limit).ok())
                .map_or(REPLAY_LIMIT, |limit| limit.clamp(1, REPLAY_LIMIT));
            let heard = session.audience.heard();
            let replay = heard.recent.replay(&session.id, after, limit, &filter);
            return Ok(Some(object([
                ("session", text(&session.id)),
                ("epoch", integer(epoch())),
                ("newest", integer(heard.recent.newest)),
                ("missed", boolean(replay.missed)),
                ("more", boolean(replay.more)),
                ("events", array(replay.events)),
            ])));
        }
        "events.subscribe" => {
            let session = hub.session(params)?;
            let subscriber = Subscriber {
                connection,
                outlet: Arc::clone(outlet),
                filter: event_filter(params)?,
            };
            let after = number_member(params, "after")?;
            session
                .audience
                .subscribe(subscriber, after, member(request, "id"));
            return Ok(None);
        }
        "events.wait" => {
            let session = hub.session(params)?;
            let filter = event_filter(params)?;
            if filter.kinds.is_empty() {
                return Err(AgentError::bad_params("name the kinds to wait for"));
            }
            let after = number_member(params, "after")?;
            let patience = wait_patience(params.and_then(|p| member(p, "timeout")))?;
            for other in &hub.sessions {
                other
                    .audience
                    .end_waits(true, |wait| wait.connection == connection);
            }
            // A request without an id asks for no answer: nothing to wait
            // for.
            if let Some(id) = member(request, "id") {
                let asker = (connection, outlet, id);
                session.audience.wait(asker, filter, after, patience);
            }
            return Ok(None);
        }
        "events.unsubscribe" => {
            let session = hub.session(params)?;
            session.audience.leave(connection);
            return Ok(Some(object([("session", text(&session.id))])));
        }
        _ => {}
    }
    let session = hub.session(params)?;
    let rest = without_session(params);
    let parsed = AgentRequest::parse(method, rest.as_ref());
    let request = match parsed {
        Ok(request) => request,
        Err(error) => {
            // A malformed action is still an attempt at one.
            if ac_runtime::agent::method(method).is_some_and(|m| m.access > Access::Read) {
                hub.audit_action(
                    connection,
                    &session.id,
                    method,
                    rest.as_ref(),
                    &Err(error.clone()),
                );
            }
            return Err(error);
        }
    };
    let access = request.access();
    let outcome = if access > hub.options.access {
        Err(AgentError::new(
            codes::NOT_PERMITTED,
            format!(
                "{method} needs access {}; this bridge allows {}",
                access.name(),
                hub.options.access.name()
            ),
        ))
    } else if access > Access::Read
        && !request.only_stops()
        && !hub
            .budget
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take(Instant::now())
    {
        Err(AgentError::new(
            codes::BUDGET_SPENT,
            format!(
                "the action budget ({} a minute) is spent; try again shortly",
                hub.options.actions_per_minute
            ),
        ))
    } else {
        if access > Access::Read {
            session
                .actors
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(connection);
        }
        ask(session, request, ANSWER_PATIENCE)
    };
    if access > Access::Read {
        hub.audit_action(connection, &session.id, method, rest.as_ref(), &outcome);
    }
    outcome.map(Some)
}

/// Carries `request` to the session thread and waits for its answer. A
/// request the session has not taken up within `patience` is taken back: it
/// will not be carried out later, so asking again cannot do it twice.
fn ask(
    session: &SessionEntry,
    request: AgentRequest,
    patience: Duration,
) -> Result<Node, AgentError> {
    let taken_patience = if matches!(request, AgentRequest::PluginCall { .. }) {
        SERVICE_PATIENCE
    } else {
        TAKEN_PATIENCE
    };
    let (call, asker) = AgentCall::new(request);
    if session.commands.send(SessionCommand::Agent(call)).is_err() {
        return Err(AgentError::new(codes::NO_SESSION, "the session has ended"));
    }
    let mut answer = asker.answer.recv_timeout(patience);
    if matches!(answer, Err(RecvTimeoutError::Timeout)) {
        if asker.give_up() {
            return Err(AgentError::new(
                codes::TIMED_OUT,
                "the session did not take the request in time; nothing was done",
            ));
        }
        answer = asker.answer.recv_timeout(taken_patience);
    }
    match answer {
        Ok(answer) => answer,
        Err(RecvTimeoutError::Timeout) => Err(AgentError::new(
            codes::TIMED_OUT,
            "the session took the request but has not answered; it may still be done: read the \
             state before asking again",
        )),
        Err(RecvTimeoutError::Disconnected) => Err(AgentError::new(
            codes::NO_SESSION,
            "the session did not take the request (it is not connected)",
        )),
    }
}

#[cfg(test)]
#[path = "agent_bridge_tests.rs"]
mod tests;
