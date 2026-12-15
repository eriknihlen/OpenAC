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
//! `events.unsubscribe`, `events.replay` and `world.reload`. A request names its session with a `session`
//! parameter, which may be left out when the client runs one.

use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ac_host::json::{Member, Node, Value};
use ac_runtime::agent::{
    AGENT_VOCABULARY_VERSION, Access, AgentCall, AgentError, AgentFeed, AgentRequest, EVENT_KINDS,
    EventFilter, METHODS, Method, Param, ParamKind, array, boolean, codes, feed_event, integer,
    null, object, text, to_line,
};
use ac_runtime::session::SessionCommand;

use crate::stdio::errln;

/// Turns the bridge on: the loopback address (or just the port, on
/// 127.0.0.1) to listen on.
pub(crate) const BRIDGE_VARIABLE: &str = "OPENAC_AGENT_BRIDGE";
/// The token every connection presents first.
pub(crate) const TOKEN_VARIABLE: &str = "OPENAC_AGENT_TOKEN";
/// The most a connection may do: `read`, `act` or `command`.
pub(crate) const ACCESS_VARIABLE: &str = "OPENAC_AGENT_ACCESS";
/// Where the audit lines go.
pub(crate) const AUDIT_VARIABLE: &str = "OPENAC_AGENT_AUDIT";
/// How many actions all connections together may take in a minute.
pub(crate) const BUDGET_VARIABLE: &str = "OPENAC_AGENT_ACTIONS_PER_MINUTE";
/// The world file routes are planned through (places, portals, links).
pub(crate) const WORLD_VARIABLE: &str = "OPENAC_AGENT_WORLD";
/// The knowledge pack `world.lookup` and `plan` read (JSON Lines).
pub(crate) const KNOWLEDGE_VARIABLE: &str = "OPENAC_AGENT_KNOWLEDGE";
/// Lets the agent act while a window is attached to its session (off: an
/// attached player always overrides the agent).
pub(crate) const ACT_WITH_WINDOW_VARIABLE: &str = "OPENAC_AGENT_ACT_WITH_WINDOW";

/// The transport's own methods: every scope may call them, whatever its
/// lists say.
const TRANSPORT_METHODS: &[&str] = &[
    "auth",
    "bridge.info",
    "sessions",
    "events.subscribe",
    "events.unsubscribe",
];

/// Whether the bridge offers a method of this name (a scope's lists and
/// budgets may only name these).
pub(crate) fn offers(method: &str) -> bool {
    TRANSPORT_METHODS.contains(&method)
        || matches!(method, "world.reload" | "knowledge.reload" | "agent.pause")
        || METHODS.iter().chain(HOST_METHODS).any(|m| m.name == method)
}

/// The bridge's own methods an agent may want as tools (the MCP adapter
/// offers them beside [`METHODS`]; `bridge.info` lists them); `auth`,
/// `sessions` and the event subscription are the transport's.
pub(crate) const HOST_METHODS: &[Method] = &[
    Method {
        name: "agent.pause",
        access: Access::Act,
        doc: "Pause (true) or resume (false) the agent on a session: while paused, actions are \
              refused and goals and routes wait; reads still answer. The agent lifts only its own \
              pause: one the player set with /agent pause at the console stays until the player \
              resumes.",
        params: &[Param {
            name: "paused",
            kind: ParamKind::Bool,
            required: true,
            doc: "Pause (true) or resume (false).",
        }],
    },
    Method {
        name: "world.lookup",
        access: Access::Read,
        doc: "Look a name up in the knowledge pack (NPCs, creatures, items, quests, vendors, places, \
              spells: what the pack says, such as level, where, what it sells), with objects of \
              that name in view.",
        params: &[
            Param {
                name: "name",
                kind: ParamKind::Text,
                required: true,
                doc: "The name, or part of it.",
            },
            Param {
                name: "kind",
                kind: ParamKind::Choice(crate::agent_knowledge::KINDS),
                required: false,
                doc: "Only facts of this kind.",
            },
            Param {
                name: "limit",
                kind: ParamKind::Integer,
                required: false,
                doc: "At most this many (default 20).",
            },
        ],
    },
    Method {
        name: "plan",
        access: Access::Read,
        doc: "What the knowledge pack offers for an objective, as goals for goal.start: quest (its \
              steps), buy (the vendors that sell it) or hunt (creatures near the character's level \
              and where they are). The choosing is the agent's.",
        params: &[
            Param {
                name: "quest",
                kind: ParamKind::Text,
                required: false,
                doc: "A quest's name.",
            },
            Param {
                name: "buy",
                kind: ParamKind::Text,
                required: false,
                doc: "Or an item to buy.",
            },
            Param {
                name: "hunt",
                kind: ParamKind::Bool,
                required: false,
                doc: "Or true: where to hunt.",
            },
            Param {
                name: "spread",
                kind: ParamKind::Integer,
                required: false,
                doc: "With hunt: levels either side of the character's (default 10).",
            },
        ],
    },
    Method {
        name: "events.replay",
        access: Access::Read,
        doc: "The events a session kept (its last 2000) after a number: what a reconnecting agent \
              missed.",
        params: &[
            Param {
                name: "after",
                kind: ParamKind::Integer,
                required: false,
                doc: "Only events after this number.",
            },
            Param {
                name: "limit",
                kind: ParamKind::Integer,
                required: false,
                doc: "At most this many.",
            },
        ],
    },
];

/// The shortest token accepted: long enough that it cannot be guessed by
/// trying.
const MINIMUM_TOKEN_LENGTH: usize = 24;
/// Actions a minute when the setting is left out.
const DEFAULT_BUDGET: u32 = 120;
/// Connections at once.
const MAX_CONNECTIONS: usize = 4;
/// The longest request line read, bytes.
const MAX_LINE: usize = 64 * 1024;
/// How long a request waits for its session's answer.
const ANSWER_PATIENCE: Duration = Duration::from_secs(5);
/// Wrong tokens before a connection is closed.
const MAX_AUTH_FAILURES: u32 = 3;
/// The bridge's own protocol version, beside the request vocabulary's.
const BRIDGE_VERSION: u32 = 1;
/// Events kept per session for `events.replay`.
const REPLAY_KEPT: usize = 2000;
/// The most events one `events.replay` answers.
const REPLAY_LIMIT: usize = 2000;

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
    /// The world file, if one is named.
    pub world: Option<PathBuf>,
    /// The knowledge pack, if one is named.
    pub knowledge: Option<PathBuf>,
    /// The scopes from the tokens file; empty: the one token and access
    /// above.
    pub scopes: Vec<crate::agent_policy::Scope>,
    /// The agent may act while a window is attached.
    pub act_with_window: bool,
}

impl std::fmt::Debug for BridgeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeOptions")
            .field("address", &self.address)
            .field("token", &"(hidden)")
            .field("access", &self.access)
            .field("audit", &self.audit)
            .field("actions_per_minute", &self.actions_per_minute)
            .field("world", &self.world)
            .field("knowledge", &self.knowledge)
            .field("scopes", &self.scopes)
            .field("act_with_window", &self.act_with_window)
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
        let scopes =
            match read(crate::agent_policy::TOKENS_VARIABLE).filter(|t| !t.trim().is_empty()) {
                None => Vec::new(),
                Some(path) => {
                    crate::agent_policy::read_scopes(std::path::Path::new(path.trim()), offers)?
                }
            };
        let token = read(TOKEN_VARIABLE).unwrap_or_default();
        if scopes.is_empty() && token.trim().chars().count() < MINIMUM_TOKEN_LENGTH {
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
        let world = read(WORLD_VARIABLE)
            .filter(|w| !w.trim().is_empty())
            .map(|w| PathBuf::from(w.trim()));
        let knowledge = read(KNOWLEDGE_VARIABLE)
            .filter(|k| !k.trim().is_empty())
            .map(|k| PathBuf::from(k.trim()));
        let act_with_window = read(ACT_WITH_WINDOW_VARIABLE)
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"));
        Ok(Some(Self {
            address,
            token: token.trim().to_owned(),
            access,
            audit,
            actions_per_minute,
            world,
            knowledge,
            scopes,
            act_with_window,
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

/// A connection's writing half, shared by its answers and its events.
type Writer = Arc<Mutex<TcpStream>>;

fn send_line(writer: &Writer, node: &Node) -> bool {
    let mut line = to_line(node);
    line.push('\n');
    let mut stream = writer.lock().unwrap_or_else(PoisonError::into_inner);
    stream.write_all(line.as_bytes()).is_ok()
}

/// Someone listening to a session's events.
struct Subscriber {
    connection: u64,
    writer: Writer,
    filter: EventFilter,
}

/// What happened in a session lately: (sequence number, time, item).
type Recent = Arc<Mutex<VecDeque<(u64, i64, AgentFeed)>>>;

/// One session the bridge reaches.
struct SessionEntry {
    id: String,
    commands: Sender<SessionCommand>,
    subscribers: Arc<Mutex<Vec<Subscriber>>>,
    recent: Recent,
}

/// The world file as read, and what it holds.
type World = Option<Arc<ac_runtime::agent_route::WorldGraph>>;

/// Reads the world file at `path`; what is wrong with it, if anything.
fn read_world(path: &std::path::Path) -> Result<Arc<ac_runtime::agent_route::WorldGraph>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("the world file {} cannot be read: {e}", path.display()))?;
    ac_runtime::agent_route::WorldGraph::parse(&text)
        .map(Arc::new)
        .map_err(|e| format!("the world file {}: {e}", path.display()))
}

/// Reads the knowledge pack at `path`.
fn read_knowledge(
    path: &std::path::Path,
) -> Result<Arc<crate::agent_knowledge::Knowledge>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("the knowledge pack {} cannot be read: {e}", path.display()))?;
    crate::agent_knowledge::Knowledge::parse(&text)
        .map(Arc::new)
        .map_err(|e| format!("the knowledge pack {}: {e}", path.display()))
}

/// What every connection shares.
struct Hub {
    /// Who may do what: the tokens file's scopes, or the one token's.
    scopes: Vec<crate::agent_policy::Scope>,
    /// Each scope's and each scope's methods' actions in the last minute.
    scope_budgets: Mutex<crate::agent_policy::Budgets>,
    /// Which scope each connection presented.
    connection_scopes: Mutex<std::collections::HashMap<u64, usize>>,
    knowledge: Mutex<Option<Arc<crate::agent_knowledge::Knowledge>>>,
    world: Mutex<World>,
    options: BridgeOptions,
    sessions: Vec<SessionEntry>,
    audit: Mutex<Audit>,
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
    let world: World = match options.world.as_deref().map(read_world) {
        None => None,
        Some(Ok(world)) => Some(world),
        Some(Err(error)) => {
            errln!("agent bridge: {error}; routes plan without it");
            None
        }
    };
    let mut entries = Vec::new();
    for (id, commands) in sessions {
        let _ = commands.send(SessionCommand::AgentWorld(world.clone()));
        if options.act_with_window {
            let _ = commands.send(SessionCommand::AgentPause(
                ac_runtime::agent::AgentPause::ActWithWindow(true),
            ));
        }
        let subscribers: Arc<Mutex<Vec<Subscriber>>> = Arc::default();
        let (feed_to, feed) = mpsc::channel::<AgentFeed>();
        // The session keeps the listener across reconnects; a session that
        // has already ended simply never feeds it.
        let _ = commands.send(SessionCommand::AgentListen(Some(feed_to)));
        let fan_out = Arc::clone(&subscribers);
        let recent: Recent = Arc::default();
        let kept = Arc::clone(&recent);
        let session_id = id.clone();
        std::thread::Builder::new()
            .name(format!("agent-events-{id}"))
            .spawn(move || fan_out_events(&session_id, &feed, &fan_out, &kept))
            .map_err(|e| e.to_string())?;
        entries.push(SessionEntry {
            id,
            commands,
            subscribers,
            recent,
        });
    }
    let knowledge = match options.knowledge.as_deref().map(read_knowledge) {
        None => None,
        Some(Ok(knowledge)) => Some(knowledge),
        Some(Err(error)) => {
            errln!("agent bridge: {error}; world.lookup and plan answer without it");
            None
        }
    };
    let scopes = if options.scopes.is_empty() {
        vec![crate::agent_policy::Scope::single(
            options.token.clone(),
            options.access,
        )]
    } else {
        options.scopes.clone()
    };
    let hub = Arc::new(Hub {
        scopes,
        scope_budgets: Mutex::default(),
        connection_scopes: Mutex::default(),
        knowledge: Mutex::new(knowledge),
        world: Mutex::new(world),
        audit: Mutex::new(Audit {
            path: options.audit.clone(),
            reported: false,
        }),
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

fn fan_out_events(
    session: &str,
    feed: &mpsc::Receiver<AgentFeed>,
    subscribers: &Mutex<Vec<Subscriber>>,
    recent: &Mutex<VecDeque<(u64, i64, AgentFeed)>>,
) {
    // Every feed item takes a number, so numbers rise with gaps where a
    // filter left an item out.
    for (sequence, item) in (1u64..).zip(feed) {
        let t = unix_ms();
        {
            let mut recent = recent.lock().unwrap_or_else(PoisonError::into_inner);
            if recent.len() >= REPLAY_KEPT {
                recent.pop_front();
            }
            recent.push_back((sequence, t, item.clone()));
        }
        let mut subscribers = subscribers.lock().unwrap_or_else(PoisonError::into_inner);
        if subscribers.is_empty() {
            continue;
        }
        // Each filter's form of the event, made once.
        let mut made: Vec<(EventFilter, Option<Node>)> = Vec::new();
        let mut gone = Vec::new();
        for (index, subscriber) in subscribers.iter().enumerate() {
            let line = if let Some((_, line)) = made.iter().find(|(f, _)| *f == subscriber.filter) {
                line.clone()
            } else {
                let line = feed_event(&item, &subscriber.filter)
                    .map(|(kind, data)| notification(session, sequence, t, kind, data));
                made.push((subscriber.filter.clone(), line.clone()));
                line
            };
            if let Some(line) = line
                && !send_line(&subscriber.writer, &line)
            {
                gone.push(index);
            }
        }
        for index in gone.into_iter().rev() {
            subscribers.remove(index);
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

/// The events a filter takes from what a session kept, after `after`, at
/// most `limit`, oldest first.
fn replay(
    session: &SessionEntry,
    after: u64,
    limit: usize,
    filter: &EventFilter,
) -> (Vec<Node>, Option<u64>) {
    let recent = session
        .recent
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let oldest = recent.front().map(|(sequence, _, _)| *sequence);
    let events = recent
        .iter()
        .filter(|(sequence, _, _)| *sequence > after)
        .filter_map(|(sequence, t, item)| {
            feed_event(item, filter)
                .map(|(kind, data)| event_body(&session.id, *sequence, *t, kind, data))
        })
        .take(limit)
        .collect();
    (events, oldest)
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
    Ok(EventFilter {
        object_updates: bool_member(params, "object_updates").unwrap_or(false),
        kinds,
    })
}

fn accept(listener: &TcpListener, hub: &Arc<Hub>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let _ = stream.set_nodelay(true);
        if hub.connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            hub.connections.fetch_sub(1, Ordering::SeqCst);
            if let Ok(clone) = stream.try_clone() {
                let writer = Arc::new(Mutex::new(clone));
                send_line(
                    &writer,
                    &error_answer(
                        &null(),
                        &AgentError::new(codes::INVALID_REQUEST, "too many connections"),
                    ),
                );
            }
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
                    session
                        .subscribers
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .retain(|s| s.connection != connection);
                }
                hub.audit_event(connection, "disconnected", None);
                hub.connection_scopes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&connection);
                hub.connections.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            // The thread never ran: give its place back.
            hub.connections.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Reads one line of at most [`MAX_LINE`] bytes; `None` at the end or past
/// the limit.
fn read_line(reader: &mut BufReader<TcpStream>) -> Option<String> {
    let mut bytes = Vec::new();
    let read = reader
        .by_ref()
        .take(u64::try_from(MAX_LINE).unwrap_or(u64::MAX) + 1)
        .read_until(b'\n', &mut bytes)
        .ok()?;
    if read == 0 || bytes.len() > MAX_LINE {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn serve_connection(stream: TcpStream, connection: u64, hub: &Hub) {
    let Ok(write_half) = stream.try_clone() else {
        return;
    };
    let writer: Writer = Arc::new(Mutex::new(write_half));
    let peer = stream.peer_addr().ok();
    hub.audit_event(connection, "connected", peer.map(|p| text(&p.to_string())));
    let mut reader = BufReader::new(stream);
    let mut scope: Option<usize> = None;
    let mut failures = 0;
    while let Some(line) = read_line(&mut reader) {
        if line.trim().is_empty() {
            continue;
        }
        let (id, answer) = match ac_host::json::parse(line.as_bytes()) {
            Err(_) => (null(), Err(AgentError::new(codes::PARSE_ERROR, "not JSON"))),
            Ok(request) => {
                let id = member(&request, "id").cloned().unwrap_or_else(null);
                let answer = handle(hub, connection, &writer, &request, &mut scope);
                if matches!(&answer, Err(e) if e.code == codes::NOT_AUTHENTICATED) {
                    failures += 1;
                }
                (id, answer)
            }
        };
        let line = match answer {
            Ok(result) => object([("jsonrpc", text("2.0")), ("id", id), ("result", result)]),
            Err(error) => error_answer(&id, &error),
        };
        if !send_line(&writer, &line) || failures >= MAX_AUTH_FAILURES {
            break;
        }
    }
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

fn number_member(node: Option<&Node>, name: &str) -> Option<usize> {
    match &member(node?, name)?.value {
        Value::Number(n) => n.parse().ok(),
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
        let scope = self
            .connection_scopes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&connection)
            .and_then(|index| self.scopes.get(*index))
            .map_or("", |scope| scope.name.as_str())
            .to_owned();
        let entry = object([
            ("t", integer(unix_ms())),
            ("connection", integer(connection)),
            ("scope", text(&scope)),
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

    /// The world file's path and size, or null.
    fn world_info(&self) -> Node {
        let world = self.world.lock().unwrap_or_else(PoisonError::into_inner);
        let count = |n: usize| integer(u64::try_from(n).unwrap_or(u64::MAX));
        match (&self.options.world, world.as_ref()) {
            (None, _) => null(),
            (Some(path), loaded) => object([
                ("path", text(&path.display().to_string())),
                ("loaded", boolean(loaded.is_some())),
                (
                    "places",
                    loaded.map_or_else(null, |w| count(w.places.len())),
                ),
                ("links", loaded.map_or_else(null, |w| count(w.links.len()))),
            ]),
        }
    }

    /// The knowledge pack's path and what it holds, or null.
    fn knowledge_info(&self) -> Node {
        let knowledge = self
            .knowledge
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match (&self.options.knowledge, knowledge.as_ref()) {
            (None, _) => null(),
            (Some(path), loaded) => object([
                ("path", text(&path.display().to_string())),
                ("loaded", boolean(loaded.is_some())),
                ("facts", loaded.map_or_else(null, |k| k.summary())),
            ]),
        }
    }

    /// Reads the knowledge pack again.
    fn reload_knowledge(&self) -> Result<Node, AgentError> {
        let Some(path) = &self.options.knowledge else {
            return Err(AgentError::new(
                codes::NOT_YET,
                format!("no knowledge pack is named ({KNOWLEDGE_VARIABLE})"),
            ));
        };
        let knowledge = read_knowledge(path).map_err(|e| AgentError::new(codes::BAD_PARAMS, e))?;
        *self
            .knowledge
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(knowledge);
        Ok(self.knowledge_info())
    }

    /// `world.lookup`: the pack's facts, and objects of that name in view
    /// when a session can be asked.
    fn lookup(&self, params: Option<&Node>) -> Result<Node, AgentError> {
        let name = text_member(params, "name")
            .filter(|n| !n.trim().is_empty())
            .ok_or_else(|| AgentError::bad_params("name is required"))?;
        let kind = text_member(params, "kind");
        if let Some(kind) = kind
            && !crate::agent_knowledge::KINDS.contains(&kind)
        {
            return Err(AgentError::bad_params("kind: unknown value"));
        }
        let limit = number_member(params, "limit").map_or(20, |l| l.min(200));
        let knowledge = self
            .knowledge
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let facts: Vec<Node> = knowledge.as_ref().map_or_else(Vec::new, |k| {
            k.lookup(kind, name, limit)
                .into_iter()
                .map(|f| f.data.clone())
                .collect()
        });
        // What is in view, asked of the session (nothing when it cannot
        // answer: not in the world, or several sessions and none named).
        let seen = self
            .session(params)
            .ok()
            .and_then(|session| {
                let query = object([
                    ("name", text(name)),
                    ("max_distance", integer(500)),
                    ("limit", integer(u64::try_from(limit).unwrap_or(20))),
                ]);
                let request = AgentRequest::parse("objects", Some(&query)).ok()?;
                ask(session, request).ok()
            })
            .unwrap_or_else(|| array([]));
        Ok(object([
            ("pack", boolean(knowledge.is_some())),
            ("facts", array(facts)),
            ("seen", seen),
        ]))
    }

    /// `plan`: what the pack offers for an objective.
    fn plan(&self, params: Option<&Node>) -> Result<Node, AgentError> {
        use crate::agent_knowledge::Objective;
        let objective = match (
            text_member(params, "quest"),
            text_member(params, "buy"),
            bool_member(params, "hunt"),
        ) {
            (Some(quest), None, None | Some(false)) => Objective::Quest(quest.to_owned()),
            (None, Some(item), None | Some(false)) => Objective::Buy(item.to_owned()),
            (None, None, Some(true)) => Objective::Hunt {
                spread: number_member(params, "spread")
                    .map_or(10, |s| i64::try_from(s).unwrap_or(10)),
            },
            _ => {
                return Err(AgentError::bad_params(
                    "give one of quest, buy or hunt: true",
                ));
            }
        };
        let knowledge = self
            .knowledge
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                AgentError::new(
                    codes::NOT_YET,
                    format!("no knowledge pack is loaded ({KNOWLEDGE_VARIABLE})"),
                )
            })?;
        // The character's level, when a session can tell it.
        let level = self
            .session(params)
            .ok()
            .and_then(|session| ask(session, AgentRequest::State).ok())
            .and_then(|state| {
                let character = member(&state, "character")?;
                match &member(character, "level")?.value {
                    Value::Number(n) => n.parse::<i64>().ok(),
                    _ => None,
                }
            });
        Ok(crate::agent_knowledge::plan(&knowledge, &objective, level))
    }

    /// Reads the world file again and hands it to every session.
    fn reload_world(&self) -> Result<Node, AgentError> {
        let Some(path) = &self.options.world else {
            return Err(AgentError::new(
                codes::NOT_YET,
                format!("no world file is named ({WORLD_VARIABLE})"),
            ));
        };
        let world = read_world(path).map_err(|e| AgentError::new(codes::BAD_PARAMS, e))?;
        for session in &self.sessions {
            let _ = session
                .commands
                .send(SessionCommand::AgentWorld(Some(Arc::clone(&world))));
        }
        *self.world.lock().unwrap_or_else(PoisonError::into_inner) = Some(world);
        Ok(self.world_info())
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

    fn info(&self, scope: &crate::agent_policy::Scope) -> Node {
        object([
            ("bridge_version", integer(BRIDGE_VERSION)),
            ("vocabulary_version", integer(AGENT_VOCABULARY_VERSION)),
            ("client_version", text(env!("CARGO_PKG_VERSION"))),
            ("scope", text(&scope.name)),
            ("access", text(scope.access.name())),
            (
                "actions_per_minute",
                integer(self.options.actions_per_minute),
            ),
            ("sessions", array(self.sessions.iter().map(|s| text(&s.id)))),
            ("world", self.world_info()),
            ("knowledge", self.knowledge_info()),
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
                array(METHODS.iter().chain(HOST_METHODS).map(|m| {
                    object([
                        ("name", text(m.name)),
                        ("access", text(m.access.name())),
                        (
                            "allowed",
                            boolean(m.access <= scope.access && scope.refuses(m.name).is_none()),
                        ),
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

fn handle(
    hub: &Hub,
    connection: u64,
    writer: &Writer,
    request: &Node,
    authenticated: &mut Option<usize>,
) -> Result<Node, AgentError> {
    if text_member(Some(request), "jsonrpc") != Some("2.0") {
        return Err(AgentError::new(codes::INVALID_REQUEST, "not JSON-RPC 2.0"));
    }
    let Some(method) = text_member(Some(request), "method") else {
        return Err(AgentError::new(codes::INVALID_REQUEST, "no method"));
    };
    let params = member(request, "params");
    if method == "auth" {
        let given = text_member(params, "token").unwrap_or_default();
        // Every scope's token is compared, so the time taken says nothing
        // about which (if any) came close.
        let matched = hub
            .scopes
            .iter()
            .enumerate()
            .fold(None, |found, (index, scope)| {
                if same_token(given, scope.token()) {
                    found.or(Some(index))
                } else {
                    found
                }
            });
        if let Some(index) = matched {
            *authenticated = Some(index);
            hub.connection_scopes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(connection, index);
            let scope = &hub.scopes[index];
            hub.audit_event(connection, "authenticated", Some(text(&scope.name)));
            return Ok(object([
                ("ok", boolean(true)),
                ("scope", text(&scope.name)),
                ("access", text(scope.access.name())),
            ]));
        }
        hub.audit_event(connection, "authentication refused", None);
        return Err(AgentError::new(codes::NOT_AUTHENTICATED, "wrong token"));
    }
    let Some(scope_index) = *authenticated else {
        return Err(AgentError::new(
            codes::NOT_AUTHENTICATED,
            "present the token first (auth)",
        ));
    };
    let scope = &hub.scopes[scope_index];
    if !TRANSPORT_METHODS.contains(&method)
        && let Some(why) = scope.refuses(method)
    {
        let error = AgentError::new(codes::NOT_PERMITTED, why);
        if HOST_METHODS
            .iter()
            .chain(METHODS)
            .find(|m| m.name == method)
            .is_some_and(|m| m.access > Access::Read)
        {
            let session = hub
                .session(params)
                .map_or_else(|_| String::new(), |s| s.id.clone());
            hub.audit_action(connection, &session, method, params, &Err(error.clone()));
        }
        return Err(error);
    }
    match method {
        "bridge.info" => return Ok(hub.info(scope)),
        "agent.pause" => return agent_pause(hub, connection, scope, params),
        "world.reload" => return hub.reload_world(),
        "knowledge.reload" => return hub.reload_knowledge(),
        "world.lookup" => return hub.lookup(params),
        "plan" => return hub.plan(params),
        "sessions" => {
            return Ok(array(hub.sessions.iter().map(|s| text(&s.id))));
        }
        "events.replay" => {
            let session = hub.session(params)?;
            let filter = event_filter(params)?;
            let after = match params.and_then(|p| member(p, "after")).map(|n| &n.value) {
                None | Some(Value::Null) => 0,
                Some(Value::Number(n)) => n
                    .parse::<u64>()
                    .map_err(|_| AgentError::bad_params("after must be an event number"))?,
                Some(_) => return Err(AgentError::bad_params("after must be an event number")),
            };
            let limit = match params.and_then(|p| member(p, "limit")).map(|n| &n.value) {
                None | Some(Value::Null) => REPLAY_LIMIT,
                Some(Value::Number(n)) => n
                    .parse::<usize>()
                    .map_err(|_| AgentError::bad_params("limit must be a count"))?
                    .min(REPLAY_LIMIT),
                Some(_) => return Err(AgentError::bad_params("limit must be a count")),
            };
            let (events, oldest) = replay(session, after, limit, &filter);
            return Ok(object([
                ("session", text(&session.id)),
                ("oldest_kept", oldest.map_or_else(null, integer)),
                ("events", array(events)),
            ]));
        }
        "events.subscribe" => {
            let session = hub.session(params)?;
            let filter = event_filter(params)?;
            let mut subscribers = session
                .subscribers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            subscribers.retain(|s| s.connection != connection);
            subscribers.push(Subscriber {
                connection,
                writer: Arc::clone(writer),
                filter,
            });
            return Ok(object([("session", text(&session.id))]));
        }
        "events.unsubscribe" => {
            let session = hub.session(params)?;
            session
                .subscribers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|s| s.connection != connection);
            return Ok(object([("session", text(&session.id))]));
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
    let outcome = if access > scope.access {
        Err(AgentError::new(
            codes::NOT_PERMITTED,
            format!(
                "{method} needs access {}; {} allows {}",
                access.name(),
                scope.name,
                scope.access.name()
            ),
        ))
    } else if let Some(error) = (access > Access::Read)
        .then(|| scope_spends(hub, scope, method))
        .flatten()
    {
        Err(error)
    } else if let Some(why) = (access > Access::Read)
        .then(|| content_refusal(session, scope, &request))
        .flatten()
    {
        Err(AgentError::new(codes::NOT_PERMITTED, why))
    } else if access > Access::Read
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
        ask(session, request)
    };
    if access > Access::Read {
        hub.audit_action(connection, &session.id, method, rest.as_ref(), &outcome);
    }
    outcome
}

/// The scope's own budgets: its actions a minute and the method's, if
/// it has them; an error when one is spent (counted when not).
fn scope_spends(hub: &Hub, scope: &crate::agent_policy::Scope, method: &str) -> Option<AgentError> {
    let now = Instant::now();
    let mut budgets = hub
        .scope_budgets
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(per_minute) = scope.actions_per_minute
        && !budgets.take(&scope.name, per_minute, now)
    {
        return Some(AgentError::new(
            codes::BUDGET_SPENT,
            format!("{}'s budget ({per_minute} a minute) is spent", scope.name),
        ));
    }
    if let Some(per_minute) = scope.budgets.get(method)
        && !budgets.take(&format!("{}/{method}", scope.name), *per_minute, now)
    {
        return Some(AgentError::new(
            codes::BUDGET_SPENT,
            format!(
                "{}'s budget for {method} ({per_minute} a minute) is spent",
                scope.name
            ),
        ));
    }
    None
}

/// Why the scope's content rules refuse `request`, if they do: no give
/// to a player, no sale of an item above a value. The rules hold closed:
/// what cannot be checked is refused under them (a target or an item the
/// session cannot describe, a goal whose gives or sales are only known as
/// it runs, adding to or accepting a trade, which is always with a player,
/// and a typed command line, which could do either).
fn content_refusal(
    session: &SessionEntry,
    scope: &crate::agent_policy::Scope,
    request: &AgentRequest,
) -> Option<String> {
    use ac_runtime::agent_goal::{Goal, QuestStep};
    fn gives_or_sells(goal: &Goal) -> (bool, bool) {
        match goal {
            Goal::Shop(shop) => (false, !shop.sell.is_empty()),
            Goal::Quest(steps) => steps
                .iter()
                .fold((false, false), |(g, s), step| match step {
                    QuestStep::Give { .. } => (true, s),
                    QuestStep::Goal(inner) => {
                        let (ig, is) = gives_or_sells(inner);
                        (g || ig, s || is)
                    }
                    _ => (g, s),
                }),
            _ => (false, false),
        }
    }
    let no_gift = scope.never_give_to_players;
    let sale_limit = scope.max_sell_value;
    if !no_gift && sale_limit.is_none() {
        return None;
    }
    match request {
        AgentRequest::Give { target, .. } if no_gift => {
            let class = ask(session, AgentRequest::Object(*target))
                .ok()
                .and_then(|object| text_member(Some(&object), "class").map(str::to_owned));
            match class.as_deref() {
                Some("player") => Some(format!("{} never gives to players", scope.name)),
                Some(_) => None,
                None => Some(format!(
                    "{} never gives to players, and the target cannot be told apart from one",
                    scope.name
                )),
            }
        }
        AgentRequest::TradeAdd(_) | AgentRequest::TradeAccept if no_gift => Some(format!(
            "{} never gives to players, and a trade is with a player",
            scope.name
        )),
        AgentRequest::Command(_) => Some(format!(
            "{} has content rules, and a typed command cannot be checked against them",
            scope.name
        )),
        AgentRequest::Sell(items) => {
            let maximum = sale_limit?;
            let inventory = ask(session, AgentRequest::Inventory).ok();
            let owned: &[Node] = match inventory.as_ref().map(|i| &i.value) {
                Some(Value::Array(owned)) => owned,
                _ => {
                    return Some(format!(
                        "{} has a sale limit, and the inventory cannot be read",
                        scope.name
                    ));
                }
            };
            let id_of = |item: &Node| match &member(item, "id").map(|n| &n.value) {
                Some(Value::Number(id)) => id.parse::<u32>().ok(),
                _ => None,
            };
            for id in items {
                let Some(item) = owned.iter().find(|item| id_of(item) == Some(*id)) else {
                    return Some(format!(
                        "{} has a sale limit, and item {id} is not in the inventory to be valued",
                        scope.name
                    ));
                };
                let value = match &member(item, "value").map(|n| &n.value) {
                    Some(Value::Number(v)) => v.parse::<u64>().ok(),
                    _ => None,
                };
                let name = text_member(Some(item), "name").unwrap_or("an item");
                match value {
                    Some(value) if value <= maximum => {}
                    Some(_) => {
                        return Some(format!(
                            "{} never sells an item worth more than {maximum} ({name} is)",
                            scope.name
                        ));
                    }
                    None => {
                        return Some(format!(
                            "{} has a sale limit, and the value of {name} is not known",
                            scope.name
                        ));
                    }
                }
            }
            None
        }
        AgentRequest::GoalStart(goal) => {
            let (gives, sells) = gives_or_sells(goal);
            if gives && no_gift {
                Some(format!(
                    "{} never gives to players, and a goal's give step cannot be checked before it runs",
                    scope.name
                ))
            } else if sells && sale_limit.is_some() {
                Some(format!(
                    "{} has a sale limit, and a goal's sales cannot be checked before it runs",
                    scope.name
                ))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `agent.pause {paused}`: the agent pauses or resumes itself on a session.
fn agent_pause(
    hub: &Hub,
    connection: u64,
    scope: &crate::agent_policy::Scope,
    params: Option<&Node>,
) -> Result<Node, AgentError> {
    let session = hub.session(params)?;
    let outcome = if scope.access < Access::Act {
        Err(AgentError::new(
            codes::NOT_PERMITTED,
            format!(
                "agent.pause needs access act; {} allows {}",
                scope.name,
                scope.access.name()
            ),
        ))
    } else {
        match bool_member(params, "paused") {
            None => Err(AgentError::bad_params("paused (true or false) is required")),
            Some(paused) => {
                session
                    .commands
                    .send(SessionCommand::AgentPause(
                        ac_runtime::agent::AgentPause::Agent(paused),
                    ))
                    .map_err(|_| AgentError::new(codes::NO_SESSION, "the session has ended"))
                    .map(|()| {
                        object([
                            ("ok", boolean(true)),
                            (
                                "status",
                                // The agent lifts only its own pause; one
                                // the player set stays (an `agent` event
                                // tells the state).
                                text(if paused { "paused" } else { "own pause lifted" }),
                            ),
                        ])
                    })
            }
        }
    };
    hub.audit_action(connection, &session.id, "agent.pause", params, &outcome);
    outcome
}

/// Carries `request` to the session thread and waits for its answer.
fn ask(session: &SessionEntry, request: AgentRequest) -> Result<Node, AgentError> {
    let (reply, answer) = mpsc::channel();
    if session
        .commands
        .send(SessionCommand::Agent(AgentCall { request, reply }))
        .is_err()
    {
        return Err(AgentError::new(codes::NO_SESSION, "the session has ended"));
    }
    match answer.recv_timeout(ANSWER_PATIENCE) {
        Ok(answer) => answer,
        Err(RecvTimeoutError::Timeout) => Err(AgentError::new(
            codes::TIMED_OUT,
            "the session did not answer in time (it may be logging in)",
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
