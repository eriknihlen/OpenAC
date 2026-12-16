//! The launcher bridge: a program on this computer (an AI agent, a test, a
//! script) does in the launcher what its window can do, through a JSON-RPC
//! 2.0 endpoint shaped like the client's agent bridge and built from the
//! same parts (`ac-agent-wire`).
//!
//! Off unless the player allows an AI agent in the launcher's settings, or
//! `OPENAC_LAUNCHER_BRIDGE` names a loopback address to listen on. Every
//! connection first presents the token (`auth`). What a connection may do is
//! capped by an access level ([`LauncherAgentAccess`]), actions are limited
//! to so many a minute, and every action, refused or not, is appended to the
//! audit file.
//!
//! The wire is one JSON object per line, both ways: requests and answers as
//! JSON-RPC 2.0, and, after `events.subscribe`, `event` notifications.
//! [`methods::METHODS`] lists what can be asked; [`clients`] and [`manage`]
//! carry it out through the launcher's own orchestration and window, with
//! the rules those have. What takes long is an operation: the answer names
//! it, and its end is told as an event.
//!
//! A password goes in and never comes out: the audit has its name only, and
//! nothing the launcher shows of an account holds it.

mod clients;
mod manage;
mod methods;

use std::collections::{HashMap, VecDeque};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ac_agent_wire::{
    Audit, Budget, MAX_CONNECTIONS, MINIMUM_TOKEN_LENGTH, Outlet, Report, RpcError, Token, codes,
    unix_ms,
};
use ac_host_core::json::{Member, Node, Value};
use ac_host_core::json_line::{
    array, bool_member, boolean, integer, member, null, object, optional, text, text_member,
};
use ac_launcher_core::profiles::{ClientAgentAccess, LauncherAgentAccess};
use ac_launcher_core::window::agent::{Done, WindowCaller};
use ac_launcher_core::window::{LauncherWindow, Orchestration};

use methods::{Args, Cost};

/// Turns the bridge on: the loopback address (or just the port, on
/// 127.0.0.1) to listen on.
pub(crate) const BRIDGE_VARIABLE: &str = "OPENAC_LAUNCHER_BRIDGE";
/// The token every connection presents first.
pub(crate) const TOKEN_VARIABLE: &str = ac_launcher_core::launching::LAUNCHER_TOKEN_VARIABLE;
/// The most a connection may do: `read`, `act` or `manage`.
pub(crate) const ACCESS_VARIABLE: &str = "OPENAC_LAUNCHER_ACCESS";
/// Where the audit lines go.
pub(crate) const AUDIT_VARIABLE: &str = "OPENAC_LAUNCHER_AUDIT";
/// How many actions all connections together may take in a minute.
pub(crate) const BUDGET_VARIABLE: &str = "OPENAC_LAUNCHER_ACTIONS_PER_MINUTE";

/// Actions a minute when the setting is left out: starting and stopping
/// clients is slow work, so fewer than a client bridge's game actions.
pub(crate) const DEFAULT_BUDGET: u32 = 30;
/// The bridge's protocol version; additions keep it, renames and removals
/// raise it.
const BRIDGE_VERSION: u32 = 1;
/// How long the window has to take a request up. It looks whenever it is
/// woken, so only a launcher that hangs or closes takes this long.
const WINDOW_PATIENCE: Duration = Duration::from_secs(5);
/// Ended operations kept for `operations`.
const KEPT_OPERATIONS: usize = 50;

/// The audit file's name in the launcher's log folder when none is set.
pub(crate) const DEFAULT_AUDIT_FILE: &str = "launcher-agent-audit.jsonl";

/// No client, server, account or plugin by that name.
const NOT_FOUND: i32 = -32004;
/// The launcher could not be read, or did not take the request.
const UNAVAILABLE: i32 = -32005;

/// The bridge's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BridgeOptions {
    /// Where it listens (always a loopback address).
    pub address: SocketAddr,
    /// What opens it.
    pub token: Token,
    /// Where the audit lines go (none: not kept).
    pub audit: Option<PathBuf>,
    /// Actions a minute, all connections together.
    pub actions_per_minute: u32,
}

impl BridgeOptions {
    /// The settings `read` finds (an environment variable lookup) with the
    /// access they allow, none when the environment does not turn the bridge
    /// on; `logs` is the folder the audit file goes to by default.
    ///
    /// # Errors
    /// A setting that is there but wrong: the bridge stays off and the
    /// launcher runs on.
    pub(crate) fn from_env(
        read: impl Fn(&str) -> Option<String>,
        logs: Option<PathBuf>,
    ) -> Result<Option<(Self, LauncherAgentAccess)>, String> {
        let read = |name: &str| read(name).filter(|value| !value.trim().is_empty());
        let Some(address) = read(BRIDGE_VARIABLE) else {
            return Ok(None);
        };
        let address =
            ac_agent_wire::parse_address(BRIDGE_VARIABLE, "launcher bridge", address.trim())?;
        let token = read(TOKEN_VARIABLE)
            .and_then(|token| Token::new(&token))
            .ok_or_else(|| {
                format!(
                    "{TOKEN_VARIABLE} must be set to a token of at least {MINIMUM_TOKEN_LENGTH} \
                     characters"
                )
            })?;
        let access = match read(ACCESS_VARIABLE) {
            None => LauncherAgentAccess::Read,
            Some(level) => LauncherAgentAccess::parse(&level)
                .ok_or_else(|| format!("{ACCESS_VARIABLE} must be read, act or manage"))?,
        };
        let audit = match read(AUDIT_VARIABLE) {
            Some(path) => Some(PathBuf::from(path.trim())),
            None => logs.map(|logs| logs.join(DEFAULT_AUDIT_FILE)),
        };
        let actions_per_minute = match read(BUDGET_VARIABLE) {
            None => DEFAULT_BUDGET,
            Some(value) => value
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|v| *v > 0)
                .ok_or_else(|| format!("{BUDGET_VARIABLE} must be a whole number above 0"))?,
        };
        Ok(Some((
            Self {
                address,
                token,
                audit,
                actions_per_minute,
            },
            access,
        )))
    }
}

/// What connections may do; it can change while they are there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Allowed {
    /// In the launcher.
    pub access: LauncherAgentAccess,
    /// In the game clients.
    pub clients: ClientAgentAccess,
}

/// The launcher the bridge works on.
#[derive(Clone)]
pub(crate) struct Launcher {
    /// Its sessions, accounts and servers.
    pub orchestrator: Arc<dyn Orchestration>,
    /// Its window, where everything else lives.
    pub window: WindowCaller,
    /// Its log file.
    pub log_file: PathBuf,
}

/// An action's answer.
fn verdict(ok: bool, status: &str, notice: &str) -> Node {
    object([
        ("ok", boolean(ok)),
        ("status", text(status)),
        ("notice", text(notice)),
    ])
}

/// An action that was done at once, or why it was not.
fn outcome(result: Result<(), impl std::fmt::Display>, done: &str) -> Node {
    match result {
        Ok(()) => verdict(true, "done", done),
        Err(why) => verdict(false, "refused", &why.to_string()),
    }
}

/// What a destructive action answers until it is confirmed.
fn unconfirmed(what: &str) -> Node {
    verdict(
        false,
        "confirm",
        &format!("{what} Nothing was done; call it again with confirm: true to do it."),
    )
}

/// `answer` with more members.
fn with(answer: Node, more: impl IntoIterator<Item = (&'static str, Node)>) -> Node {
    match answer.value {
        Value::Object(mut members) => {
            members.extend(more.into_iter().map(|(name, value)| Member {
                value,
                ..Member::made(name, Value::Null)
            }));
            Node::made(Value::Object(members))
        }
        other => Node::made(other),
    }
}

/// Long work, under way or ended.
#[derive(Debug, Clone)]
struct Operation {
    id: u64,
    action: &'static str,
    /// The client, plugin or other thing it is about.
    about: Option<String>,
    started: i64,
    connection: u64,
    /// How it ended: whether it did what it should, and its words.
    ended: Option<(bool, String)>,
}

impl Operation {
    fn to_node(&self) -> Node {
        object([
            ("operation", integer(self.id)),
            ("action", text(self.action)),
            ("about", optional(self.about.as_deref(), text)),
            ("started", integer(self.started)),
            ("running", boolean(self.ended.is_none())),
            ("ok", optional(self.ended.as_ref(), |e| boolean(e.0))),
            ("notice", optional(self.ended.as_ref(), |e| text(&e.1))),
        ])
    }
}

/// What the event thread is told.
enum Feed {
    /// The launcher's state changed.
    Changed,
    /// An operation ended.
    Finished(Operation),
    /// The bridge ends.
    End,
}

/// What every connection shares.
struct Hub {
    launcher: Launcher,
    options: BridgeOptions,
    allowed: Mutex<Allowed>,
    audit: Mutex<Audit>,
    budget: Mutex<Budget>,
    /// The operations under way, then those that ended, oldest first.
    operations: Mutex<VecDeque<Operation>>,
    next_operation: AtomicU64,
    connections: Mutex<HashMap<u64, Arc<Outlet>>>,
    next_connection: AtomicU64,
    subscribers: Mutex<Vec<(u64, Arc<Outlet>)>>,
    feed: Sender<Feed>,
    ended: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The bridge, listening until it is dropped.
pub(crate) struct Bridge {
    /// Where it listens (the port the system chose, for port 0).
    pub address: SocketAddr,
    hub: Arc<Hub>,
}

impl std::fmt::Debug for Bridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bridge")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

impl Bridge {
    /// Changes what connections may do, those there already included.
    pub(crate) fn allow(&self, allowed: Allowed) {
        *lock(&self.hub.allowed) = allowed;
    }

    /// Where its audit lines go.
    pub(crate) fn audit(&self) -> Option<PathBuf> {
        self.hub.options.audit.clone()
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.hub.ended.store(true, Ordering::Release);
        for outlet in lock(&self.hub.connections).values() {
            outlet.close();
        }
        let _ = self.hub.feed.send(Feed::End);
        // Wakes the listening thread, which then lets go of the port.
        let _ = TcpStream::connect_timeout(&self.address, Duration::from_secs(1));
    }
}

/// Starts the bridge over `launcher` with `options`.
///
/// # Errors
/// The address cannot be listened on, or a thread cannot start.
pub(crate) fn start(
    options: BridgeOptions,
    allowed: Allowed,
    launcher: Launcher,
    report: &Report,
) -> Result<Bridge, String> {
    let listener = TcpListener::bind(options.address)
        .map_err(|error| format!("cannot listen on {}: {error}", options.address))?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    let (feed, from_feed) = mpsc::channel();
    let hub = Arc::new(Hub {
        audit: Mutex::new(Audit::new(
            options.audit.clone(),
            "launcher bridge",
            Arc::clone(report),
        )),
        budget: Mutex::new(Budget::new(options.actions_per_minute)),
        launcher,
        options,
        allowed: Mutex::new(allowed),
        operations: Mutex::default(),
        next_operation: AtomicU64::new(1),
        connections: Mutex::default(),
        next_connection: AtomicU64::new(1),
        subscribers: Mutex::default(),
        feed: feed.clone(),
        ended: AtomicBool::new(false),
    });
    // The listener only pokes: the rows are read on the event thread, never
    // inside the orchestrator's notification.
    let poke = Mutex::new(feed);
    hub.launcher.orchestrator.subscribe(Arc::new(move || {
        let _ = lock(&poke).send(Feed::Changed);
    }));
    let events = Arc::clone(&hub);
    std::thread::Builder::new()
        .name("launcher-bridge-events".into())
        .spawn(move || fan_out_events(&events, &from_feed))
        .map_err(|e| e.to_string())?;
    let accepting = Arc::clone(&hub);
    std::thread::Builder::new()
        .name("launcher-bridge".into())
        .spawn(move || accept(&listener, &accepting))
        .map_err(|e| e.to_string())?;
    report(&format!(
        "launcher bridge: listening on {address} (access {}, audit {})",
        allowed.access.name(),
        hub.options
            .audit
            .as_ref()
            .map_or_else(|| "off".to_owned(), |p| p.display().to_string())
    ));
    Ok(Bridge { address, hub })
}

fn notification(sequence: u64, kind: &str, data: Node) -> Node {
    object([
        ("jsonrpc", text("2.0")),
        ("method", text("event")),
        (
            "params",
            object([
                ("seq", integer(sequence)),
                ("t", integer(unix_ms())),
                ("kind", text(kind)),
                ("data", data),
            ]),
        ),
    ])
}

/// Sends every changed row and every ended operation to the subscribers.
fn fan_out_events(hub: &Hub, feed: &Receiver<Feed>) {
    let mut sequence = 0u64;
    let mut rows = clients::RowWatch::new(hub);
    while let Ok(first) = feed.recv() {
        // A burst of changes is one look at the rows.
        let mut events = Vec::new();
        for item in std::iter::once(first).chain(feed.try_iter()) {
            match item {
                Feed::Changed => {}
                Feed::Finished(operation) => {
                    events.push(("operation.finished", operation.to_node()));
                }
                Feed::End => return,
            }
        }
        events.extend(rows.changes(hub));
        let lines: Vec<Node> = events
            .into_iter()
            .map(|(kind, data)| {
                sequence += 1;
                notification(sequence, kind, data)
            })
            .collect();
        lock(&hub.subscribers).retain(|(_, outlet)| lines.iter().all(|line| outlet.send(line)));
    }
}

fn accept(listener: &TcpListener, hub: &Arc<Hub>) {
    for stream in listener.incoming() {
        if hub.ended.load(Ordering::Acquire) {
            return;
        }
        let Ok(stream) = stream else { continue };
        let _ = stream.set_nodelay(true);
        let connection = hub.next_connection.fetch_add(1, Ordering::SeqCst);
        let outlet = {
            let mut connections = lock(&hub.connections);
            if connections.len() >= MAX_CONNECTIONS {
                ac_agent_wire::refuse(&stream);
                continue;
            }
            let Ok(outlet) = stream
                .try_clone()
                .and_then(|write_half| Outlet::new(write_half, connection))
            else {
                continue;
            };
            connections.insert(connection, Arc::clone(&outlet));
            outlet
        };
        // One that came while the bridge was ending ends too.
        if hub.ended.load(Ordering::Acquire) {
            outlet.close();
        }
        let shared = Arc::clone(hub);
        let spawned = std::thread::Builder::new()
            .name(format!("launcher-bridge-connection-{connection}"))
            .spawn(move || {
                let hub = shared;
                let peer = stream.peer_addr().ok();
                hub.audit_event(connection, "connected", peer.map(|p| text(&p.to_string())));
                ac_agent_wire::serve(stream, &outlet, |request, authenticated| {
                    handle(&hub, connection, &outlet, request, authenticated).map(Some)
                });
                lock(&hub.subscribers).retain(|(c, _)| *c != connection);
                hub.audit_event(connection, "disconnected", None);
                lock(&hub.connections).remove(&connection);
            });
        if spawned.is_err() {
            // The thread never ran: give its place back.
            lock(&hub.connections).remove(&connection);
        }
    }
}

fn handle(
    hub: &Arc<Hub>,
    connection: u64,
    outlet: &Arc<Outlet>,
    request: &Node,
    authenticated: &mut bool,
) -> Result<Node, RpcError> {
    if text_member(Some(request), "jsonrpc") != Some("2.0") {
        return Err(RpcError::new(codes::INVALID_REQUEST, "not JSON-RPC 2.0"));
    }
    let Some(name) = text_member(Some(request), "method") else {
        return Err(RpcError::new(codes::INVALID_REQUEST, "no method"));
    };
    let params = member(request, "params");
    let allowed = *lock(&hub.allowed);
    if name == "auth" {
        let given = text_member(params, "token").unwrap_or_default();
        if hub.options.token.is(given) {
            *authenticated = true;
            hub.audit_event(connection, "authenticated", None);
            return Ok(object([
                ("ok", boolean(true)),
                ("access", text(allowed.access.name())),
            ]));
        }
        hub.audit_event(connection, "authentication refused", None);
        return Err(RpcError::new(codes::NOT_AUTHENTICATED, "wrong token"));
    }
    if !*authenticated {
        return Err(RpcError::new(
            codes::NOT_AUTHENTICATED,
            "present the token first (auth)",
        ));
    }
    let Some(method) = methods::find(name) else {
        return Err(RpcError::new(
            codes::NO_SUCH_METHOD,
            format!("no method {name}"),
        ));
    };
    let (args, checked) = Args::read(method, params);
    if method.access == LauncherAgentAccess::Read {
        checked?;
        return hub.read(method.name, &args, connection, outlet);
    }
    let outcome = checked.and_then(|()| {
        if method.access > allowed.access {
            Err(RpcError::new(
                codes::NOT_PERMITTED,
                format!(
                    "{name} needs access {}; this launcher allows {}",
                    method.access.name(),
                    allowed.access.name()
                ),
            ))
        } else if method.cost == Cost::Action && !lock(&hub.budget).take(Instant::now()) {
            Err(RpcError::new(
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
    let told = match (&outcome, method.cost) {
        (Ok(answer), Cost::Look) => bool_member(Some(answer), "ok") == Some(true),
        (Err(error), Cost::Look) => error.code == codes::NOT_PERMITTED,
        _ => true,
    };
    if told {
        hub.audit_action(connection, name, &args, &outcome);
    }
    outcome
}

impl Hub {
    fn audit_event(&self, connection: u64, what: &str, detail: Option<Node>) {
        lock(&self.audit).event(connection, what, detail);
    }

    /// Of an answer only whether and how it was done is kept: some answers
    /// hold a client's token.
    fn audit_action(
        &self,
        connection: u64,
        method: &str,
        args: &Args,
        outcome: &Result<Node, RpcError>,
    ) {
        let part = |result: &Node, name| member(result, name).cloned().unwrap_or_else(null);
        let outcome = match outcome {
            Ok(result) => object([
                (
                    "ok",
                    member(result, "ok")
                        .cloned()
                        .unwrap_or_else(|| boolean(true)),
                ),
                ("status", part(result, "status")),
                ("notice", part(result, "notice")),
                ("operation", part(result, "operation")),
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
            ("method", text(method)),
            ("params", args.to_node()),
            ("outcome", outcome),
        ]);
        lock(&self.audit).write(&entry);
    }

    fn allowed(&self) -> Allowed {
        *lock(&self.allowed)
    }

    /// Runs `work` on the window's thread.
    fn window<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut LauncherWindow) -> T + Send + 'static,
    ) -> Result<T, RpcError> {
        self.launcher
            .window
            .call(WINDOW_PATIENCE, work)
            .map_err(|error| RpcError::new(UNAVAILABLE, error.to_string()))
    }

    // --- operations -----------------------------------------------------------------------

    /// Notes long work as begun and answers its id.
    fn begin(&self, action: &'static str, about: Option<&str>, connection: u64) -> u64 {
        let id = self.next_operation.fetch_add(1, Ordering::SeqCst);
        let mut operations = lock(&self.operations);
        let ended = operations.iter().filter(|o| o.ended.is_some()).count();
        if ended >= KEPT_OPERATIONS
            && let Some(oldest) = operations.iter().position(|o| o.ended.is_some())
        {
            operations.remove(oldest);
        }
        operations.push_back(Operation {
            id,
            action,
            about: about.map(str::to_owned),
            started: unix_ms(),
            connection,
            ended: None,
        });
        id
    }

    /// Notes operation `id` as ended; what it was, to be told.
    fn end(&self, id: u64, result: Result<String, String>) -> Option<Operation> {
        let mut operations = lock(&self.operations);
        let operation = operations.iter_mut().find(|o| o.id == id)?;
        operation.ended = Some(match result {
            Ok(notice) => (true, notice),
            Err(why) => (false, why),
        });
        Some(operation.clone())
    }

    /// Tells of an ended operation, in the audit and to the subscribers.
    fn tell_end(&self, ended: Operation) {
        self.audit_event(
            ended.connection,
            "operation finished",
            Some(ended.to_node()),
        );
        let _ = self.feed.send(Feed::Finished(ended));
    }

    /// Forgets an operation that did not begin after all.
    fn forget(&self, id: u64) {
        lock(&self.operations).retain(|o| o.id != id);
    }

    /// The operation under way about `about`, if any.
    fn underway(&self, about: &str) -> Option<(u64, &'static str)> {
        lock(&self.operations)
            .iter()
            .find(|o| o.ended.is_none() && o.about.as_deref() == Some(about))
            .map(|o| (o.id, o.action))
    }

    /// Long work the window does: `begin` starts it there, told what to call
    /// when it ends. `notice` is the answer's while it runs.
    fn window_operation(
        self: &Arc<Self>,
        action: &'static str,
        about: Option<&str>,
        connection: u64,
        notice: &str,
        begin: impl FnOnce(&mut LauncherWindow, Done) -> Result<(), String> + Send + 'static,
    ) -> Result<Node, RpcError> {
        let id = self.begin(action, about, connection);
        let hub = Arc::clone(self);
        let begun = self.window(move |window| {
            begin(
                window,
                Box::new(move |result| {
                    let Some(ended) = hub.end(id, result) else {
                        return;
                    };
                    // The window's thread does not wait for the audit file.
                    let there = Arc::clone(&hub);
                    let told = ended.clone();
                    let spawned = std::thread::Builder::new()
                        .name("launcher-bridge-finish".into())
                        .spawn(move || there.tell_end(told));
                    if spawned.is_err() {
                        hub.tell_end(ended);
                    }
                }),
            )
        });
        match begun {
            Ok(Ok(())) => Ok(with(
                verdict(true, "started", notice),
                [("operation", integer(id))],
            )),
            Ok(Err(why)) => {
                self.forget(id);
                Ok(verdict(false, "refused", &why))
            }
            Err(error) => {
                self.forget(id);
                Err(error)
            }
        }
    }

    /// Long work on a thread of its own.
    fn thread_operation(
        self: &Arc<Self>,
        action: &'static str,
        about: Option<&str>,
        connection: u64,
        (status, notice): (&str, &str),
        work: impl FnOnce() -> Result<String, String> + Send + 'static,
    ) -> Node {
        let id = self.begin(action, about, connection);
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name(format!("launcher-bridge-{action}"))
            .spawn(move || {
                if let Some(ended) = hub.end(id, work()) {
                    hub.tell_end(ended);
                }
            });
        match spawned {
            Ok(_) => with(verdict(true, status, notice), [("operation", integer(id))]),
            Err(error) => {
                self.forget(id);
                verdict(false, "refused", &format!("cannot start: {error}"))
            }
        }
    }

    // --- methods --------------------------------------------------------------------------

    fn info(&self) -> Node {
        let allowed = self.allowed();
        object([
            ("bridge_version", integer(BRIDGE_VERSION)),
            ("launcher_version", text(env!("CARGO_PKG_VERSION"))),
            ("access", text(allowed.access.name())),
            ("client_access", text(allowed.clients.name())),
            (
                "actions_per_minute",
                integer(self.options.actions_per_minute),
            ),
            ("events", event_kinds()),
            ("methods", methods::describe(allowed)),
        ])
    }

    fn read(
        self: &Arc<Self>,
        method: &str,
        args: &Args,
        connection: u64,
        outlet: &Arc<Outlet>,
    ) -> Result<Node, RpcError> {
        match method {
            "bridge.info" => Ok(self.info()),
            "operations" => Ok(array(lock(&self.operations).iter().map(Operation::to_node))),
            "events.subscribe" => {
                let mut subscribers = lock(&self.subscribers);
                subscribers.retain(|(c, _)| *c != connection);
                subscribers.push((connection, Arc::clone(outlet)));
                Ok(object([("events", event_kinds())]))
            }
            "events.unsubscribe" => {
                lock(&self.subscribers).retain(|(c, _)| *c != connection);
                Ok(object([("events", array([]))]))
            }
            "clients" | "client.status" | "client.log" => self.read_clients(method, args),
            _ => self.read_launcher(method, args),
        }
    }

    fn act(self: &Arc<Self>, method: &str, args: &Args, connection: u64) -> Result<Node, RpcError> {
        if method.starts_with("client.")
            || method.starts_with("clients.")
            || method == "profile.select"
        {
            self.act_on_clients(method, args, connection)
        } else {
            self.manage(method, args, connection)
        }
    }
}

fn event_kinds() -> Node {
    array(
        ["client.changed", "client.removed", "operation.finished"]
            .iter()
            .map(|k| text(k)),
    )
}

fn no_method(method: &str) -> RpcError {
    RpcError::new(codes::NO_SUCH_METHOD, format!("no method {method}"))
}

#[cfg(test)]
mod tests;
