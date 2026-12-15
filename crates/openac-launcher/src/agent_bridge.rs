//! The launcher bridge: a program on this computer (a fleet agent, a test,
//! a script) lists the clients this launcher manages and starts, stops,
//! restarts them or opens and closes their game windows, through a small
//! JSON-RPC 2.0 endpoint shaped like the client's agent bridge.
//!
//! Off unless `OPENAC_LAUNCHER_BRIDGE` names a loopback address to listen
//! on. Every connection first presents the token from
//! `OPENAC_LAUNCHER_TOKEN` (`auth`); the token is never written anywhere and
//! is not passed on to the clients the launcher starts. What a connection
//! may do is capped by `OPENAC_LAUNCHER_ACCESS` (`read`, the default, or
//! `act`), actions are limited to `OPENAC_LAUNCHER_ACTIONS_PER_MINUTE`
//! (default 30), and every action, refused or not, is appended to the audit
//! file (`OPENAC_LAUNCHER_AUDIT`, default `launcher-agent-audit.jsonl` in
//! the launcher's log folder).
//!
//! The wire is one JSON object per line, both ways: requests and answers as
//! JSON-RPC 2.0, and, after `events.subscribe`, `event` notifications.
//!
//! A client is a saved account row (one session per account at a time),
//! named `<server>/<account>`. Every action goes through the launcher's own
//! orchestration, the one the window and the control pipe use: a start is
//! the row's Play, a stop the row's Stop (a graceful logout, then a kill
//! after the same 30 s), a window switch the row's mode box. No answer,
//! audit line or event carries a password, a logon command or a session
//! document's contents: the launcher's snapshots carry no password, and the
//! rows here copy only names, states and status lines out of them.

use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ac_host_core::json::{self, Member, Node, Value};
use ac_launcher_core::cancel::CancelToken;
use ac_launcher_core::orchestration::{
    LauncherActivityKind, LauncherActivityState, LauncherCapability, LauncherSessionSnapshot,
    LauncherSessionStop, LauncherStateSnapshot, OrchestratorError, StateChangedListener,
};
use ac_launcher_core::profiles::LaunchMode;
use ac_launcher_core::window::{GRACEFUL_STOP_TIMEOUT, Orchestration};

/// Turns the bridge on: the loopback address (or just the port, on
/// 127.0.0.1) to listen on.
pub(crate) const BRIDGE_VARIABLE: &str = "OPENAC_LAUNCHER_BRIDGE";
/// The token every connection presents first.
pub(crate) const TOKEN_VARIABLE: &str = ac_launcher_core::launching::LAUNCHER_TOKEN_VARIABLE;
/// The most a connection may do: `read` or `act`.
pub(crate) const ACCESS_VARIABLE: &str = "OPENAC_LAUNCHER_ACCESS";
/// Where the audit lines go.
pub(crate) const AUDIT_VARIABLE: &str = "OPENAC_LAUNCHER_AUDIT";
/// How many actions all connections together may take in a minute.
pub(crate) const BUDGET_VARIABLE: &str = "OPENAC_LAUNCHER_ACTIONS_PER_MINUTE";

/// The shortest token accepted: long enough that it cannot be guessed by
/// trying.
const MINIMUM_TOKEN_LENGTH: usize = 24;
/// Actions a minute when the setting is left out: starting and stopping
/// clients is slow work, so fewer than a client bridge's game actions.
const DEFAULT_BUDGET: u32 = 30;
/// Connections at once.
const MAX_CONNECTIONS: usize = 4;
/// The longest request line read, bytes.
const MAX_LINE: usize = 64 * 1024;
/// Wrong tokens before a connection is closed.
const MAX_AUTH_FAILURES: u32 = 3;
/// The bridge's protocol version; additions keep it, renames and removals
/// raise it.
const BRIDGE_VERSION: u32 = 1;
/// The longest text parameter taken (a client id or character name).
const MAX_TEXT_PARAM: usize = 256;

/// The audit file's name in the launcher's log folder when none is set.
pub(crate) const DEFAULT_AUDIT_FILE: &str = "launcher-agent-audit.jsonl";

/// JSON-RPC error codes: the protocol's, then the bridge's own (the same
/// numbers the client's agent bridge uses).
pub(crate) mod codes {
    /// The text was not JSON.
    pub const PARSE_ERROR: i32 = -32700;
    /// The request was not JSON-RPC.
    pub const INVALID_REQUEST: i32 = -32600;
    /// The method does not exist.
    pub const NO_SUCH_METHOD: i32 = -32601;
    /// The parameters are not what the method takes.
    pub const BAD_PARAMS: i32 = -32602;
    /// The connection has not presented the token yet, or a wrong one.
    pub const NOT_AUTHENTICATED: i32 = -32001;
    /// The bridge's access level does not allow the method.
    pub const NOT_PERMITTED: i32 = -32002;
    /// The action budget is spent; try again later.
    pub const BUDGET_SPENT: i32 = -32003;
    /// No client by that id.
    pub const NO_CLIENT: i32 = -32004;
    /// The launcher could not be read.
    pub const UNAVAILABLE: i32 = -32005;
}

/// How much a request may do. Ordered: `Act` may also read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Access {
    /// Reads the clients; changes nothing.
    Read,
    /// Starts, stops, restarts clients and opens or closes their windows.
    Act,
}

impl Access {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Act => "act",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [Self::Read, Self::Act]
            .into_iter()
            .find(|level| level.name().eq_ignore_ascii_case(text.trim()))
    }
}

/// A request that could not be answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BridgeError {
    pub code: i32,
    pub message: String,
}

impl BridgeError {
    fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn bad_params(message: impl Into<String>) -> Self {
        Self::new(codes::BAD_PARAMS, message)
    }
}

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
    /// when the bridge is off; `logs` is the folder the audit file goes to
    /// by default.
    ///
    /// # Errors
    /// A setting that is there but wrong: the bridge stays off and the
    /// launcher runs on.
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
                .ok_or_else(|| format!("{ACCESS_VARIABLE} must be read or act"))?,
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

/// `127.0.0.1:47900`, `[::1]:47900`, `localhost:47900` or `47900`; only a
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
            "{BRIDGE_VARIABLE}: the launcher bridge listens on this computer only (127.0.0.1 or ::1)"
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

/// What the bridge needs from the launcher: the orchestration's reads and
/// the same start, stop and window calls the window and the control pipe
/// make. The launcher's orchestrator implements it; tests use a stand-in.
pub(crate) trait Fleet: Send + Sync {
    /// Folds in what the clients' status files say since the last look.
    fn refresh(&self);
    /// Everything the launcher knows now.
    fn snapshot(&self) -> Result<LauncherStateSnapshot, OrchestratorError>;
    /// Whether the account may start in `mode` now, and why not.
    fn capability(
        &self,
        server: &str,
        account: &str,
        mode: LaunchMode,
    ) -> Result<LauncherCapability, OrchestratorError>;
    /// Starts a play session; returns once its process is started.
    fn launch(
        &self,
        server: &str,
        account: &str,
        character: &str,
        mode: LaunchMode,
        cancel: &CancelToken,
    ) -> Result<LauncherSessionSnapshot, OrchestratorError>;
    /// A graceful logout, then a kill after `timeout`; blocks until done.
    fn stop(
        &self,
        session_id: &str,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<(), OrchestratorError>;
    /// Opens or closes a running session's game window.
    fn set_window(&self, session_id: &str, open: bool) -> Result<(), OrchestratorError>;
    /// Calls `listener` whenever the launcher's state changes.
    fn subscribe(&self, listener: StateChangedListener);
}

impl Fleet for Arc<dyn Orchestration> {
    fn refresh(&self) {
        // A status file that cannot be read now is read on the next look.
        let _ = self.poll_status();
    }
    fn snapshot(&self) -> Result<LauncherStateSnapshot, OrchestratorError> {
        Orchestration::snapshot(self.as_ref())
    }
    fn capability(
        &self,
        server: &str,
        account: &str,
        mode: LaunchMode,
    ) -> Result<LauncherCapability, OrchestratorError> {
        self.account_launch_capability(server, account, mode)
    }
    fn launch(
        &self,
        server: &str,
        account: &str,
        character: &str,
        mode: LaunchMode,
        cancel: &CancelToken,
    ) -> Result<LauncherSessionSnapshot, OrchestratorError> {
        Orchestration::launch(
            self.as_ref(),
            server,
            account,
            Some(character),
            mode,
            cancel,
        )
    }
    fn stop(
        &self,
        session_id: &str,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<(), OrchestratorError> {
        self.stop_session(session_id, timeout, cancel)
    }
    fn set_window(&self, session_id: &str, open: bool) -> Result<(), OrchestratorError> {
        self.set_session_window(session_id, open)
    }
    fn subscribe(&self, listener: StateChangedListener) {
        Orchestration::subscribe(self.as_ref(), listener);
    }
}

// --- JSON -----------------------------------------------------------------

fn null() -> Node {
    Node::made(Value::Null)
}

fn boolean(value: bool) -> Node {
    Node::made(Value::Bool(value))
}

fn integer(value: impl Into<i128>) -> Node {
    Node::made(Value::Number(value.into().to_string()))
}

fn text(value: &str) -> Node {
    Node::made(Value::String(value.to_owned()))
}

fn optional_text(value: Option<&str>) -> Node {
    value.map_or_else(null, text)
}

fn array(items: impl IntoIterator<Item = Node>) -> Node {
    Node::made(Value::Array(items.into_iter().collect()))
}

fn object<'a>(members: impl IntoIterator<Item = (&'a str, Node)>) -> Node {
    Node::made(Value::Object(
        members
            .into_iter()
            .map(|(name, value)| Member {
                name: name.to_owned(),
                value,
                at: json::Position { line: 0, column: 0 },
            })
            .collect(),
    ))
}

/// `node` as one line of compact JSON.
pub(crate) fn to_line(node: &Node) -> String {
    fn write(out: &mut String, node: &Node) {
        match &node.value {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(raw) => out.push_str(raw),
            Value::String(text) => json::write_string(out, text),
            Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(out, item);
                }
                out.push(']');
            }
            Value::Object(members) => {
                out.push('{');
                for (i, member) in members.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    json::write_string(out, &member.name);
                    out.push(':');
                    write(out, &member.value);
                }
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    write(&mut out, node);
    out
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

fn unix_ms(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn now_ms() -> i64 {
    unix_ms(SystemTime::now())
}

// --- methods --------------------------------------------------------------

/// A parameter's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParamKind {
    Text,
    Bool,
}

impl ParamKind {
    const fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Bool => "bool",
        }
    }
}

/// One parameter a method takes.
#[derive(Debug)]
struct Param {
    name: &'static str,
    kind: ParamKind,
    required: bool,
    doc: &'static str,
}

/// One method, as `bridge.info` lists it.
#[derive(Debug)]
struct Method {
    name: &'static str,
    access: Access,
    doc: &'static str,
    params: &'static [Param],
}

const ID: Param = Param {
    name: "id",
    kind: ParamKind::Text,
    required: true,
    doc: "the client: <server>/<account>, as clients lists it",
};

/// Every method but `auth`, which comes before them all.
const METHODS: &[Method] = &[
    Method {
        name: "bridge.info",
        access: Access::Read,
        doc: "versions, this bridge's access and budget, and every method with its parameters",
        params: &[],
    },
    Method {
        name: "clients",
        access: Access::Read,
        doc: "every client (saved account row): id, character, state, session, headless",
        params: &[],
    },
    Method {
        name: "client.status",
        access: Access::Read,
        doc: "one client's row and its newest session: status line, exit, stop, window",
        params: &[ID],
    },
    Method {
        name: "events.subscribe",
        access: Access::Read,
        doc: "event notifications: client.changed (a row changed) and client.finished (a stop or restart ended)",
        params: &[],
    },
    Method {
        name: "events.unsubscribe",
        access: Access::Read,
        doc: "no more event notifications",
        params: &[],
    },
    Method {
        name: "client.start",
        access: Access::Act,
        doc: "starts the client as the launcher's Play does; answers once its process runs",
        params: &[
            ID,
            Param {
                name: "character",
                kind: ParamKind::Text,
                required: false,
                doc: "one of the account's characters; default the row's selected one",
            },
            Param {
                name: "windowed",
                kind: ParamKind::Bool,
                required: false,
                doc: "with a game window; default the row's saved mode",
            },
        ],
    },
    Method {
        name: "client.stop",
        access: Access::Act,
        doc: "a graceful logout, then a kill after 30 s, as the launcher's Stop; client.finished reports the end",
        params: &[ID],
    },
    Method {
        name: "client.restart",
        access: Access::Act,
        doc: "stops the running client as client.stop, then starts the same character in the same mode",
        params: &[ID],
    },
    Method {
        name: "client.window",
        access: Access::Act,
        doc: "opens or closes the running client's game window without a restart",
        params: &[
            ID,
            Param {
                name: "open",
                kind: ParamKind::Bool,
                required: true,
                doc: "true: graphical; false: headless",
            },
        ],
    },
];

const EVENT_KINDS: &[&str] = &["client.changed", "client.finished"];

fn method(name: &str) -> Option<&'static Method> {
    METHODS.iter().find(|m| m.name == name)
}

/// A request's parameters, checked against its method: only known names,
/// each of its type; what the audit records is these, never the raw text.
#[derive(Debug, Default)]
struct Args {
    values: Vec<(&'static str, Value)>,
}

impl Args {
    /// The parameters of `params` that `method` takes and that have its
    /// types; the first problem is the error, the clean part is kept for
    /// the audit either way.
    fn read(method: &Method, params: Option<&Node>) -> (Self, Result<(), BridgeError>) {
        let mut args = Self::default();
        let mut problem = None;
        let members: &[Member] = match params.map(|p| &p.value) {
            None | Some(Value::Null) => &[],
            Some(Value::Object(members)) => members,
            Some(_) => {
                return (
                    args,
                    Err(BridgeError::bad_params("params must be an object")),
                );
            }
        };
        for m in members {
            let Some(param) = method.params.iter().find(|p| p.name == m.name) else {
                problem.get_or_insert_with(|| {
                    BridgeError::bad_params(format!(
                        "{} takes no parameter {}",
                        method.name, m.name
                    ))
                });
                continue;
            };
            let fits = match (&m.value.value, param.kind) {
                (Value::String(t), ParamKind::Text) => t.chars().count() <= MAX_TEXT_PARAM,
                (Value::Bool(_), ParamKind::Bool) => true,
                _ => false,
            };
            if fits {
                args.values.push((param.name, m.value.value.clone()));
            } else {
                problem.get_or_insert_with(|| {
                    BridgeError::bad_params(format!("{} must be {}", param.name, param.kind.name()))
                });
            }
        }
        for param in method.params.iter().filter(|p| p.required) {
            if args.get(param.name).is_none() {
                problem.get_or_insert_with(|| {
                    BridgeError::bad_params(format!("{} needs {}", method.name, param.name))
                });
            }
        }
        (args, problem.map_or(Ok(()), Err))
    }

    fn get(&self, name: &str) -> Option<&Value> {
        self.values.iter().find(|(n, _)| *n == name).map(|(_, v)| v)
    }

    fn text(&self, name: &str) -> Option<&str> {
        match self.get(name)? {
            Value::String(t) => Some(t),
            _ => None,
        }
    }

    fn flag(&self, name: &str) -> Option<bool> {
        match self.get(name)? {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn to_node(&self) -> Node {
        object(
            self.values
                .iter()
                .map(|(name, value)| (*name, Node::made(value.clone()))),
        )
    }
}

// --- the client table -----------------------------------------------------

/// A client's id: its server and account.
fn client_id(server: &str, account: &str) -> String {
    format!("{server}/{account}")
}

/// A saved mode's name here.
const fn mode_name(mode: LaunchMode) -> &'static str {
    match mode {
        LaunchMode::Gui => "windowed",
        LaunchMode::GuiSelect => "character_select",
        LaunchMode::Headless => "headless",
    }
}

const fn phase_name(state: LauncherActivityState) -> &'static str {
    match state {
        LauncherActivityState::Starting => "starting",
        LauncherActivityState::Running => "running",
        LauncherActivityState::Connected => "connected",
        LauncherActivityState::InWorld => "in_world",
        LauncherActivityState::Disconnected => "disconnected",
        LauncherActivityState::Stopping => "stopping",
        LauncherActivityState::Exited => "exited",
        LauncherActivityState::Failed => "failed",
        LauncherActivityState::Cancelled => "cancelled",
    }
}

/// `running`, `starting`, `stopping` or `stopped`.
fn run_state(session: Option<&LauncherSessionSnapshot>) -> &'static str {
    let Some(session) = session else {
        return "stopped";
    };
    match session.state {
        LauncherActivityState::Starting => "starting",
        LauncherActivityState::Running
        | LauncherActivityState::Connected
        | LauncherActivityState::InWorld
        | LauncherActivityState::Disconnected => "running",
        LauncherActivityState::Stopping => "stopping",
        LauncherActivityState::Exited
        | LauncherActivityState::Failed
        | LauncherActivityState::Cancelled => {
            if session.is_process_or_start_active() {
                "stopping"
            } else {
                "stopped"
            }
        }
    }
}

/// One client: a saved account and its newest play session.
struct Row<'a> {
    id: String,
    server: &'a str,
    account: &'a ac_launcher_core::orchestration::LauncherAccountSnapshot,
    session: Option<&'a LauncherSessionSnapshot>,
}

impl Row<'_> {
    fn state(&self) -> &'static str {
        run_state(self.session)
    }

    fn is_running(&self) -> bool {
        matches!(self.state(), "running" | "starting")
    }

    /// The running session, when there is one to stop or switch.
    fn live_session(&self) -> Option<&LauncherSessionSnapshot> {
        self.session.filter(|s| s.is_process_or_start_active())
    }

    fn character(&self) -> Option<&str> {
        self.live_session()
            .and_then(|s| s.character_name.as_deref())
            .or(self.account.selected_character.as_deref())
            .filter(|c| !c.trim().is_empty())
    }

    fn headless(&self) -> Option<bool> {
        self.live_session().map(|s| !s.window.shows_window())
    }

    /// What `clients` lists.
    fn summary(&self, action: Option<&str>) -> Node {
        let session = self.live_session();
        object([
            ("id", text(&self.id)),
            ("server", text(self.server)),
            ("account", text(&self.account.account_name)),
            ("character", optional_text(self.character())),
            (
                "characters",
                array(self.account.characters.iter().map(|c| text(&c.name))),
            ),
            (
                "saved_mode",
                optional_text(self.account.selected_launch_mode.map(mode_name)),
            ),
            ("state", text(self.state())),
            (
                "phase",
                optional_text(self.session.map(|s| phase_name(s.state))),
            ),
            (
                "session",
                optional_text(session.map(|s| s.session_id.as_str())),
            ),
            ("headless", self.headless().map_or_else(null, boolean)),
            (
                "window_switching_to",
                session
                    .and_then(|s| s.window.switching_to)
                    .map_or_else(null, |open| {
                        text(if open { "windowed" } else { "headless" })
                    }),
            ),
            (
                "status",
                text(session.map_or(self.account.activity_status.as_str(), |s| s.status.as_str())),
            ),
            (
                "not_responding",
                boolean(session.is_some_and(|s| s.not_responding)),
            ),
            ("bridge_action", optional_text(action)),
        ])
    }

    /// What `client.status` answers: the row and its newest session.
    fn detail(&self, action: Option<&str>) -> Node {
        let session = self.session.map_or_else(null, |s| {
            object([
                ("id", text(&s.session_id)),
                ("character", optional_text(s.character_name.as_deref())),
                ("mode", optional_text(s.launch_mode.map(mode_name))),
                ("phase", text(phase_name(s.state))),
                ("status", text(&s.status)),
                ("started_at", integer(unix_ms(s.created_at))),
                (
                    "live_process",
                    s.has_live_process.map_or_else(null, boolean),
                ),
                ("window_open", boolean(s.window.is_open)),
                ("window_error", optional_text(s.window.error.as_deref())),
                ("not_responding", boolean(s.not_responding)),
                ("exit_code", s.exit_code.map_or_else(null, integer)),
                ("exit_reason", optional_text(s.exit_reason.as_deref())),
                ("graceful", boolean(s.exited_gracefully)),
                ("error", optional_text(s.error.as_deref())),
                ("server_message", optional_text(s.server_message.as_deref())),
                ("account_in_use", boolean(s.account_in_use)),
                (
                    "stop",
                    optional_text(s.stop.map(|stop| match stop {
                        LauncherSessionStop::Requested => "requested",
                        LauncherSessionStop::Forced => "forced",
                    })),
                ),
                ("plugin_notice", optional_text(s.plugin_notice.as_deref())),
            ])
        });
        object([
            ("client", self.summary(action)),
            ("newest_session", session),
        ])
    }
}

fn rows(state: &LauncherStateSnapshot) -> Vec<Row<'_>> {
    state
        .servers
        .iter()
        .flat_map(|server| {
            server.accounts.iter().map(|account| {
                // Sessions are newest first.
                let session = state.sessions.iter().find(|s| {
                    s.kind == LauncherActivityKind::Play
                        && s.server_name == server.name
                        && s.account_name == account.account_name
                });
                Row {
                    id: client_id(&server.name, &account.account_name),
                    server: &server.name,
                    account,
                    session,
                }
            })
        })
        .collect()
}

fn find_row<'a>(state: &'a LauncherStateSnapshot, id: &str) -> Result<Row<'a>, BridgeError> {
    let mut found = rows(state).into_iter().filter(|r| r.id == id);
    match (found.next(), found.next()) {
        (Some(row), None) => Ok(row),
        (Some(_), Some(_)) => Err(BridgeError::new(
            codes::NO_CLIENT,
            format!("{id} names more than one client"),
        )),
        _ => Err(BridgeError::new(
            codes::NO_CLIENT,
            format!("no client {id}"),
        )),
    }
}

/// An action's answer.
fn verdict(ok: bool, status: &str, notice: &str) -> Node {
    object([
        ("ok", boolean(ok)),
        ("status", text(status)),
        ("notice", text(notice)),
    ])
}

/// `answer` with one more member.
fn with_member(answer: Node, name: &str, value: Node) -> Node {
    match answer.value {
        Value::Object(mut members) => {
            members.push(Member {
                name: name.into(),
                value,
                at: json::Position { line: 0, column: 0 },
            });
            Node::made(Value::Object(members))
        }
        other => Node::made(other),
    }
}

// --- the server -----------------------------------------------------------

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

/// Where the bridge says what went wrong (the launcher's log).
pub(crate) type Report = Arc<dyn Fn(&str) + Send + Sync>;

/// The audit file: one JSON line per action and per connection's coming,
/// authentication and going.
struct Audit {
    path: Option<PathBuf>,
    reported: bool,
    report: Report,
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
                (self.report)(&format!(
                    "launcher bridge: the audit file {} cannot be written: {error}",
                    path.display()
                ));
            }
            Err(_) => {}
        }
    }
}

/// A connection's writing half, shared by its answers and its events.
type Writer = Arc<Mutex<TcpStream>>;

fn send_line(writer: &Writer, node: &Node) -> bool {
    let mut line = to_line(node);
    line.push('\n');
    let mut stream = writer.lock().unwrap_or_else(PoisonError::into_inner);
    stream.write_all(line.as_bytes()).is_ok()
}

/// What the event thread is told.
enum Feed {
    /// The launcher's state changed.
    Changed,
    /// A background action ended: its client and how.
    Finished(Node),
}

/// What every connection shares.
struct Hub {
    options: BridgeOptions,
    fleet: Arc<dyn Fleet>,
    audit: Mutex<Audit>,
    budget: Mutex<Budget>,
    /// Background actions under way, by client id.
    actions: Mutex<HashMap<String, &'static str>>,
    subscribers: Mutex<Vec<(u64, Writer)>>,
    feed: Mutex<Sender<Feed>>,
    connections: AtomicUsize,
    next_connection: AtomicU64,
}

/// The bridge, listening. It runs until the process ends.
#[derive(Debug)]
pub(crate) struct Bridge {
    /// Where it listens (the port the system chose, for port 0).
    pub address: SocketAddr,
}

/// Starts the bridge over `fleet` when the environment turns it on; a
/// bridge that cannot start says why through `report` and the launcher
/// runs on without it.
pub(crate) fn start_from_env(
    fleet: Arc<dyn Fleet>,
    logs: Option<PathBuf>,
    report: Report,
) -> Option<Bridge> {
    let options = match BridgeOptions::from_env(|name| std::env::var(name).ok(), logs) {
        Ok(None) => return None,
        Ok(Some(options)) => options,
        Err(error) => {
            report(&format!("launcher bridge: not started: {error}"));
            return None;
        }
    };
    match start(options, fleet, Arc::clone(&report)) {
        Ok(bridge) => Some(bridge),
        Err(error) => {
            report(&format!("launcher bridge: not started: {error}"));
            None
        }
    }
}

/// Starts the bridge over `fleet` with `options`.
///
/// # Errors
/// The address cannot be listened on, or a thread cannot start.
pub(crate) fn start(
    options: BridgeOptions,
    fleet: Arc<dyn Fleet>,
    report: Report,
) -> Result<Bridge, String> {
    let listener = TcpListener::bind(options.address)
        .map_err(|error| format!("cannot listen on {}: {error}", options.address))?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    let (feed_to, feed) = mpsc::channel();
    let hub = Arc::new(Hub {
        audit: Mutex::new(Audit {
            path: options.audit.clone(),
            reported: false,
            report: Arc::clone(&report),
        }),
        budget: Mutex::new(Budget::new(options.actions_per_minute)),
        options,
        fleet,
        actions: Mutex::new(HashMap::new()),
        subscribers: Mutex::new(Vec::new()),
        feed: Mutex::new(feed_to.clone()),
        connections: AtomicUsize::new(0),
        next_connection: AtomicU64::new(1),
    });
    // The listener only pokes: the rows are read on the event thread, never
    // inside the orchestrator's notification.
    let poke = Mutex::new(feed_to);
    hub.fleet.subscribe(Arc::new(move || {
        let _ = poke
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .send(Feed::Changed);
    }));
    let events = Arc::clone(&hub);
    std::thread::Builder::new()
        .name("launcher-bridge-events".into())
        .spawn(move || fan_out_events(&events, &feed))
        .map_err(|e| e.to_string())?;
    let accepting = Arc::clone(&hub);
    std::thread::Builder::new()
        .name("launcher-bridge".into())
        .spawn(move || accept(&listener, &accepting))
        .map_err(|e| e.to_string())?;
    let bridge = Bridge { address };
    report(&format!(
        "launcher bridge: listening on {} (access {}, audit {})",
        bridge.address,
        hub.options.access.name(),
        hub.options
            .audit
            .as_ref()
            .map_or_else(|| "off".to_owned(), |p| p.display().to_string())
    ));
    Ok(bridge)
}

fn notification(sequence: u64, kind: &str, data: Node) -> Node {
    object([
        ("jsonrpc", text("2.0")),
        ("method", text("event")),
        (
            "params",
            object([
                ("seq", integer(sequence)),
                ("t", integer(now_ms())),
                ("kind", text(kind)),
                ("data", data),
            ]),
        ),
    ])
}

/// Sends every changed row and every finished action to the subscribers.
fn fan_out_events(hub: &Hub, feed: &Receiver<Feed>) {
    let mut sequence = 0u64;
    // Each row as last sent, by id.
    let mut last: HashMap<String, String> = hub
        .fleet
        .snapshot()
        .map(|state| {
            rows(&state)
                .iter()
                .map(|row| (row.id.clone(), to_line(&row.summary(None))))
                .collect()
        })
        .unwrap_or_default();
    while let Ok(first) = feed.recv() {
        // A burst of changes is one look at the rows.
        let mut items = vec![first];
        items.extend(feed.try_iter());
        let mut lines = Vec::new();
        let mut changed = false;
        for item in items {
            match item {
                Feed::Changed => changed = true,
                Feed::Finished(data) => {
                    sequence += 1;
                    lines.push(notification(sequence, "client.finished", data));
                    // The row's bridge action ended with it.
                    changed = true;
                }
            }
        }
        if changed && let Ok(state) = hub.fleet.snapshot() {
            let actions = hub
                .actions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let mut now = HashMap::new();
            for row in rows(&state) {
                let summary = row.summary(actions.get(&row.id).copied());
                let line = to_line(&summary);
                if last.get(&row.id) != Some(&line) {
                    sequence += 1;
                    lines.push(notification(sequence, "client.changed", summary));
                }
                now.insert(row.id.clone(), line);
            }
            last = now;
        }
        let mut subscribers = hub
            .subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        subscribers.retain(|(_, writer)| lines.iter().all(|line| send_line(writer, line)));
    }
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
                        &BridgeError::new(codes::INVALID_REQUEST, "too many connections"),
                    ),
                );
            }
            continue;
        }
        let connection = hub.next_connection.fetch_add(1, Ordering::SeqCst);
        let shared = Arc::clone(hub);
        let spawned = std::thread::Builder::new()
            .name(format!("launcher-bridge-connection-{connection}"))
            .spawn(move || {
                let hub = shared;
                serve_connection(stream, connection, &hub);
                hub.subscribers
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .retain(|(c, _)| *c != connection);
                hub.audit_event(connection, "disconnected", None);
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

fn serve_connection(stream: TcpStream, connection: u64, hub: &Arc<Hub>) {
    let Ok(write_half) = stream.try_clone() else {
        return;
    };
    let writer: Writer = Arc::new(Mutex::new(write_half));
    let peer = stream.peer_addr().ok();
    hub.audit_event(connection, "connected", peer.map(|p| text(&p.to_string())));
    let mut reader = BufReader::new(stream);
    let mut authenticated = false;
    let mut failures = 0;
    while let Some(line) = read_line(&mut reader) {
        if line.trim().is_empty() {
            continue;
        }
        let (id, answer) = match json::parse(line.as_bytes()) {
            Err(_) => (
                null(),
                Err(BridgeError::new(codes::PARSE_ERROR, "not JSON")),
            ),
            Ok(request) => {
                let id = member(&request, "id").cloned().unwrap_or_else(null);
                let answer = handle(hub, connection, &writer, &request, &mut authenticated);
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

fn error_answer(id: &Node, error: &BridgeError) -> Node {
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

fn handle(
    hub: &Arc<Hub>,
    connection: u64,
    writer: &Writer,
    request: &Node,
    authenticated: &mut bool,
) -> Result<Node, BridgeError> {
    if text_member(Some(request), "jsonrpc") != Some("2.0") {
        return Err(BridgeError::new(codes::INVALID_REQUEST, "not JSON-RPC 2.0"));
    }
    let Some(name) = text_member(Some(request), "method") else {
        return Err(BridgeError::new(codes::INVALID_REQUEST, "no method"));
    };
    let params = member(request, "params");
    if name == "auth" {
        let given = text_member(params, "token").unwrap_or_default();
        if same_token(given, &hub.options.token) {
            *authenticated = true;
            hub.audit_event(connection, "authenticated", None);
            return Ok(object([
                ("ok", boolean(true)),
                ("access", text(hub.options.access.name())),
            ]));
        }
        hub.audit_event(connection, "authentication refused", None);
        return Err(BridgeError::new(codes::NOT_AUTHENTICATED, "wrong token"));
    }
    if !*authenticated {
        return Err(BridgeError::new(
            codes::NOT_AUTHENTICATED,
            "present the token first (auth)",
        ));
    }
    let Some(method) = method(name) else {
        return Err(BridgeError::new(
            codes::NO_SUCH_METHOD,
            format!("no method {name}"),
        ));
    };
    let (args, checked) = Args::read(method, params);
    if method.access == Access::Read {
        checked?;
        return hub.read(method.name, &args, connection, writer);
    }
    let outcome = checked.and_then(|()| {
        if method.access > hub.options.access {
            Err(BridgeError::new(
                codes::NOT_PERMITTED,
                format!(
                    "{name} needs access {}; this bridge allows {}",
                    method.access.name(),
                    hub.options.access.name()
                ),
            ))
        } else if !hub
            .budget
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take(Instant::now())
        {
            Err(BridgeError::new(
                codes::BUDGET_SPENT,
                format!(
                    "the action budget ({} a minute) is spent; try again shortly",
                    hub.options.actions_per_minute
                ),
            ))
        } else {
            hub.act(method.name, &args, connection)
        }
    });
    hub.audit_action(connection, name, &args, &outcome);
    outcome
}

impl Hub {
    fn audit_event(&self, connection: u64, what: &str, detail: Option<Node>) {
        let entry = object([
            ("t", integer(now_ms())),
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
        method: &str,
        args: &Args,
        outcome: &Result<Node, BridgeError>,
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
                (
                    "notice",
                    member(result, "notice").cloned().unwrap_or_else(null),
                ),
            ]),
            Err(error) => object([
                ("ok", boolean(false)),
                ("error", integer(error.code)),
                ("message", text(&error.message)),
            ]),
        };
        let entry = object([
            ("t", integer(now_ms())),
            ("connection", integer(connection)),
            ("method", text(method)),
            ("params", args.to_node()),
            ("outcome", outcome),
        ]);
        self.audit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write(&entry);
    }

    fn state(&self) -> Result<LauncherStateSnapshot, BridgeError> {
        self.fleet.refresh();
        self.fleet.snapshot().map_err(|error| {
            BridgeError::new(
                codes::UNAVAILABLE,
                format!("the launcher cannot be read: {error}"),
            )
        })
    }

    fn action_on(&self, id: &str) -> Option<&'static str> {
        self.actions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .copied()
    }

    fn info(&self) -> Node {
        object([
            ("bridge_version", integer(BRIDGE_VERSION)),
            ("launcher_version", text(env!("CARGO_PKG_VERSION"))),
            ("access", text(self.options.access.name())),
            (
                "actions_per_minute",
                integer(self.options.actions_per_minute),
            ),
            ("events", array(EVENT_KINDS.iter().map(|k| text(k)))),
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
                                    ("type", text(p.kind.name())),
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

    fn read(
        &self,
        method: &str,
        args: &Args,
        connection: u64,
        writer: &Writer,
    ) -> Result<Node, BridgeError> {
        match method {
            "bridge.info" => Ok(self.info()),
            "clients" => {
                let state = self.state()?;
                Ok(array(
                    rows(&state)
                        .iter()
                        .map(|row| row.summary(self.action_on(&row.id))),
                ))
            }
            "client.status" => {
                let state = self.state()?;
                let row = find_row(&state, args.text("id").unwrap_or_default())?;
                Ok(row.detail(self.action_on(&row.id)))
            }
            "events.subscribe" => {
                let mut subscribers = self
                    .subscribers
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                subscribers.retain(|(c, _)| *c != connection);
                subscribers.push((connection, Arc::clone(writer)));
                Ok(object([(
                    "events",
                    array(EVENT_KINDS.iter().map(|k| text(k))),
                )]))
            }
            "events.unsubscribe" => {
                self.subscribers
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .retain(|(c, _)| *c != connection);
                Ok(object([("events", array([]))]))
            }
            _ => Err(BridgeError::new(
                codes::NO_SUCH_METHOD,
                format!("no method {method}"),
            )),
        }
    }

    fn act(
        self: &Arc<Self>,
        method: &str,
        args: &Args,
        connection: u64,
    ) -> Result<Node, BridgeError> {
        let state = self.state()?;
        let id = args.text("id").unwrap_or_default();
        let row = find_row(&state, id)?;
        if let Some(action) = self.action_on(&row.id) {
            return Ok(verdict(
                false,
                "busy",
                &format!("a {action} of this client is under way"),
            ));
        }
        match method {
            "client.start" => Ok(self.start(&row, args)),
            "client.stop" => Ok(self.stop(&row, connection)),
            "client.restart" => Ok(self.restart(&row, connection)),
            "client.window" => Ok(self.window(&row, args.flag("open").unwrap_or(true))),
            _ => Err(BridgeError::new(
                codes::NO_SUCH_METHOD,
                format!("no method {method}"),
            )),
        }
    }

    fn start(&self, row: &Row<'_>, args: &Args) -> Node {
        if row.account.has_running_activity || row.is_running() {
            return verdict(
                false,
                "running",
                "the account already has an active session",
            );
        }
        let character = match args.text("character") {
            Some(name) => {
                let Some(saved) = row
                    .account
                    .characters
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(name.trim()))
                else {
                    return verdict(
                        false,
                        "refused",
                        "not a saved character of this account (refresh its characters in the launcher)",
                    );
                };
                saved.name.clone()
            }
            None => match row
                .account
                .selected_character
                .as_deref()
                .filter(|c| !c.trim().is_empty())
            {
                Some(name) => name.to_owned(),
                None => {
                    return verdict(
                        false,
                        "refused",
                        "name a character, or select one on the launcher's row",
                    );
                }
            },
        };
        let windowed = args.flag("windowed").unwrap_or(matches!(
            row.account.selected_launch_mode,
            Some(LaunchMode::Gui | LaunchMode::GuiSelect)
        ));
        let mode = if windowed {
            LaunchMode::Gui
        } else {
            LaunchMode::Headless
        };
        launch(
            self.fleet.as_ref(),
            row.server,
            &row.account.account_name,
            &character,
            mode,
        )
    }

    fn stop(self: &Arc<Self>, row: &Row<'_>, connection: u64) -> Node {
        let Some(session) = row.live_session() else {
            return verdict(true, "stopped", "the client is not running");
        };
        let session_id = session.session_id.clone();
        let fleet = Arc::clone(&self.fleet);
        self.in_background(row, "stop", connection, move || {
            match fleet.stop(&session_id, GRACEFUL_STOP_TIMEOUT, &CancelToken::new()) {
                Ok(()) => verdict(true, "stopped", "the client has ended"),
                Err(error) => verdict(false, "refused", &error.to_string()),
            }
        })
        .unwrap_or_else(|| {
            verdict(
                true,
                "stopping",
                "logging out; client.finished reports the end",
            )
        })
    }

    fn restart(self: &Arc<Self>, row: &Row<'_>, connection: u64) -> Node {
        let Some(session) = row.live_session() else {
            return verdict(
                false,
                "not_running",
                "the client is not running: use client.start",
            );
        };
        let Some(character) = row.character().map(str::to_owned) else {
            return verdict(
                false,
                "refused",
                "the running client has no character to start again",
            );
        };
        let mode = if row.headless().unwrap_or(true) {
            LaunchMode::Headless
        } else {
            LaunchMode::Gui
        };
        let session_id = session.session_id.clone();
        let (server, account) = (row.server.to_owned(), row.account.account_name.clone());
        let id = row.id.clone();
        let fleet = Arc::clone(&self.fleet);
        self.in_background(row, "restart", connection, move || {
            if let Err(error) = fleet.stop(&session_id, GRACEFUL_STOP_TIMEOUT, &CancelToken::new())
            {
                return verdict(false, "refused", &error.to_string());
            }
            let still_running = fleet.snapshot().ok().is_some_and(|state| {
                find_row(&state, &id)
                    .is_ok_and(|row| row.account.has_running_activity || row.is_running())
            });
            if still_running {
                return verdict(
                    false,
                    "refused",
                    "the client did not end; not started again",
                );
            }
            launch(fleet.as_ref(), &server, &account, &character, mode)
        })
        .unwrap_or_else(|| {
            verdict(
                true,
                "restarting",
                "logging out, then starting again; client.finished reports the end",
            )
        })
    }

    fn window(&self, row: &Row<'_>, open: bool) -> Node {
        let Some(session) = row.live_session().filter(|_| row.state() == "running") else {
            return verdict(false, "not_running", "the client is not running");
        };
        if session.window.shows_window() == open {
            return verdict(
                true,
                "unchanged",
                if open {
                    "the client already has its window"
                } else {
                    "the client is already headless"
                },
            );
        }
        match self.fleet.set_window(&session.session_id, open) {
            Ok(()) => verdict(
                true,
                "switching",
                "asked; the client's own report finishes the switch (client.changed)",
            ),
            Err(error) => verdict(false, "refused", &error.to_string()),
        }
    }

    /// Runs `work` for `row` on its own thread, marking the client busy
    /// until it ends; its outcome goes to the audit file and to subscribers
    /// as `client.finished`. `Some` is the answer when the thread cannot
    /// start.
    fn in_background(
        self: &Arc<Self>,
        row: &Row<'_>,
        action: &'static str,
        connection: u64,
        work: impl FnOnce() -> Node + Send + 'static,
    ) -> Option<Node> {
        let id = row.id.clone();
        {
            let mut actions = self.actions.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(other) = actions.get(&id) {
                return Some(verdict(
                    false,
                    "busy",
                    &format!("a {other} of this client is under way"),
                ));
            }
            actions.insert(id.clone(), action);
        }
        let hub = Arc::clone(self);
        let thread_id = id.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("launcher-bridge-{action}"))
            .spawn(move || {
                let outcome = work();
                hub.actions
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&thread_id);
                hub.audit_event(
                    connection,
                    &format!("{action} finished"),
                    Some(with_member(outcome.clone(), "client", text(&thread_id))),
                );
                let data = with_member(
                    object([
                        ("action", text(action)),
                        ("ok", member(&outcome, "ok").cloned().unwrap_or_else(null)),
                        (
                            "status",
                            member(&outcome, "status").cloned().unwrap_or_else(null),
                        ),
                        (
                            "notice",
                            member(&outcome, "notice").cloned().unwrap_or_else(null),
                        ),
                    ]),
                    "client",
                    text(&thread_id),
                );
                let _ = hub
                    .feed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .send(Feed::Finished(data));
            });
        match spawned {
            Ok(_) => None,
            Err(error) => {
                self.actions
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                Some(verdict(false, "refused", &format!("cannot start: {error}")))
            }
        }
    }
}

/// Starts `character` as the row's Play does: refused while the server may
/// still hold the account, then launched through the orchestration.
fn launch(
    fleet: &dyn Fleet,
    server: &str,
    account: &str,
    character: &str,
    mode: LaunchMode,
) -> Node {
    match fleet.capability(server, account, mode) {
        Ok(capability) if capability.is_available => {}
        Ok(capability) => {
            return verdict(
                false,
                "refused",
                capability
                    .reason
                    .as_deref()
                    .unwrap_or("the launcher cannot start this client now"),
            );
        }
        Err(error) => return verdict(false, "refused", &error.to_string()),
    }
    match fleet.launch(server, account, character, mode, &CancelToken::new()) {
        Ok(session) => with_member(
            verdict(
                true,
                "started",
                "the client's process runs; it logs in next",
            ),
            "session",
            text(&session.session_id),
        ),
        Err(error) => verdict(false, "refused", &error.to_string()),
    }
}

#[cfg(test)]
#[path = "agent_bridge_tests.rs"]
mod tests;
