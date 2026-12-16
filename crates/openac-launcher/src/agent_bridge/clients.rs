//! The bridge's clients: what each saved account row and its session are,
//! and starting, stopping, restarting, watching and connecting to them.
//!
//! A client is a saved account row (one session per account at a time),
//! named `<server>/<account>`. A start is the row's Play, through the
//! window, so the row shows it and a row already starting refuses it. A stop
//! is the row's Stop: a graceful logout, then a kill after the same 30 s.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ac_agent_wire::{RpcError, codes};
use ac_host_core::json::{Member, Node, Value};
use ac_host_core::json_line::{
    array, bool_member, boolean, integer, null, object, optional, text, to_line,
};
use ac_launcher_core::cancel::CancelToken;
use ac_launcher_core::orchestration::{
    AgentConnection, LauncherAccountSnapshot, LauncherActivityKind, LauncherActivityState,
    LauncherSessionSnapshot, LauncherSessionStop, LauncherStateSnapshot, OrchestratorError,
};
use ac_launcher_core::profiles::{ClientAgentAccess, LaunchMode, same_account};
use ac_launcher_core::window::console::SessionConsole;
use ac_launcher_core::window::{GRACEFUL_STOP_TIMEOUT, LauncherWindow, Orchestration};

use super::methods::Args;
use super::{Hub, NOT_FOUND, UNAVAILABLE, no_method, verdict, with};

/// How long `client.start` waits for the client's process before it answers
/// that the start is under way.
const START_PATIENCE: Duration = Duration::from_secs(10);
/// How long `client.connect` waits for a client that has just started to
/// say where its bridge listens.
const CONNECT_PATIENCE: Duration = Duration::from_secs(5);
/// The most lines of a log one answer holds.
pub(super) const MAX_LOG_LINES: usize = 1000;
/// The lines of a log an answer holds when none are asked for.
pub(super) const DEFAULT_LOG_LINES: usize = 100;

/// A client's id: its server and account.
pub(super) fn client_id(server: &str, account: &str) -> String {
    format!("{server}/{account}")
}

/// How many lines of a log `args` ask for.
pub(super) fn wanted_lines(args: &Args) -> usize {
    args.integer("lines")
        .and_then(|lines| usize::try_from(lines).ok())
        .unwrap_or(DEFAULT_LOG_LINES)
        .clamp(1, MAX_LOG_LINES)
}

/// A saved mode's name here.
pub(super) const fn mode_name(mode: LaunchMode) -> &'static str {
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
pub(super) struct Row<'a> {
    pub(super) id: String,
    pub(super) server: &'a str,
    pub(super) account: &'a LauncherAccountSnapshot,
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

    /// What `clients` lists.
    fn summary(&self, action: Option<&str>) -> Node {
        let session = self.live_session();
        object([
            ("client", text(&self.id)),
            ("server", text(self.server)),
            ("account", text(&self.account.account_name)),
            ("character", optional(self.character(), text)),
            (
                "characters",
                array(self.account.characters.iter().map(|c| text(&c.name))),
            ),
            (
                "saved_mode",
                optional(self.account.selected_launch_mode, |m| text(mode_name(m))),
            ),
            ("state", text(self.state())),
            (
                "phase",
                optional(self.session, |s| text(phase_name(s.state))),
            ),
            ("session", optional(session, |s| text(&s.session_id))),
            (
                "headless",
                optional(session, |s| boolean(!s.window.shows_window())),
            ),
            (
                "window_switching_to",
                optional(session.and_then(|s| s.window.switching_to), |open| {
                    text(if open { "windowed" } else { "headless" })
                }),
            ),
            (
                "status",
                // As the window's row: also why the newest one ended. A
                // character refresh is no session of the row's.
                text(match self.session {
                    Some(session)
                        if session.is_process_or_start_active()
                            || !self.account.has_running_activity =>
                    {
                        session.row_status()
                    }
                    _ => self.account.activity_status.as_str(),
                }),
            ),
            (
                "not_responding",
                boolean(session.is_some_and(|s| s.not_responding)),
            ),
            ("underway", optional(action, text)),
        ])
    }

    /// What `client.status` answers: the row and its newest session.
    fn detail(&self, action: Option<&str>, agent: &str) -> Node {
        let session = optional(self.session, |s| {
            object([
                ("id", text(&s.session_id)),
                ("character", optional(s.character_name.as_deref(), text)),
                ("mode", optional(s.launch_mode, |m| text(mode_name(m)))),
                ("phase", text(phase_name(s.state))),
                ("status", text(&s.status)),
                ("started_at", integer(unix_ms(s.created_at))),
                ("live_process", optional(s.has_live_process, boolean)),
                ("window_open", boolean(s.window.is_open)),
                ("window_error", optional(s.window.error.as_deref(), text)),
                ("not_responding", boolean(s.not_responding)),
                ("exit_code", optional(s.exit_code, integer)),
                ("exit_reason", optional(s.exit_reason.as_deref(), text)),
                ("graceful", boolean(s.exited_gracefully)),
                ("error", optional(s.error.as_deref(), text)),
                (
                    "server_message",
                    optional(s.server_message.as_deref(), text),
                ),
                ("account_in_use", boolean(s.account_in_use)),
                (
                    "stop",
                    optional(s.stop, |stop| {
                        text(match stop {
                            LauncherSessionStop::Requested => "requested",
                            LauncherSessionStop::Forced => "forced",
                        })
                    }),
                ),
                ("plugin_notice", optional(s.plugin_notice.as_deref(), text)),
                ("agent_bridge", text(agent)),
            ])
        });
        let mut row = self.summary(action);
        if let Value::Object(members) = &mut row.value {
            members.push(Member {
                value: session,
                ..Member::made("newest_session", Value::Null)
            });
        }
        row
    }
}

fn unix_ms(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub(super) fn rows(state: &LauncherStateSnapshot) -> Vec<Row<'_>> {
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

pub(super) fn find_row<'a>(
    state: &'a LauncherStateSnapshot,
    id: &str,
) -> Result<Row<'a>, RpcError> {
    let mut found = rows(state).into_iter().filter(|r| r.id == id);
    match (found.next(), found.next()) {
        (Some(row), None) => Ok(row),
        (Some(_), Some(_)) => Err(RpcError::new(
            NOT_FOUND,
            format!("{id} names more than one client"),
        )),
        _ => Err(RpcError::new(NOT_FOUND, format!("no client {id}"))),
    }
}

/// The rows as the subscribers last heard of them.
pub(super) struct RowWatch {
    last: HashMap<String, String>,
}

impl RowWatch {
    pub(super) fn new(hub: &Hub) -> Self {
        let mut watch = Self {
            last: HashMap::new(),
        };
        // What is there already is not news.
        let _ = watch.changes(hub);
        watch
    }

    /// An event for every row that changed or went since the last look.
    pub(super) fn changes(&mut self, hub: &Hub) -> Vec<(&'static str, Node)> {
        let Ok(state) = hub.launcher.orchestrator.snapshot() else {
            return Vec::new();
        };
        let mut events = Vec::new();
        let mut now = HashMap::new();
        for row in rows(&state) {
            let summary = row.summary(hub.underway(&row.id).map(|(_, action)| action));
            let line = to_line(&summary);
            if self.last.remove(&row.id).as_ref() != Some(&line) {
                events.push(("client.changed", summary));
            }
            now.insert(row.id, line);
        }
        let mut gone: Vec<String> = std::mem::replace(&mut self.last, now).into_keys().collect();
        gone.sort();
        events.extend(
            gone.iter()
                .map(|id| ("client.removed", object([("client", text(id))]))),
        );
        events
    }
}

/// The end of a session's console, as the launcher's console shows it.
fn console_lines(
    orchestrator: &dyn Orchestration,
    session_id: &str,
    count: usize,
    verbose: bool,
) -> Vec<String> {
    let mut console = SessionConsole::new(session_id, "");
    console.refresh(orchestrator);
    let lines = console.lines(verbose);
    lines[lines.len().saturating_sub(count)..]
        .iter()
        .map(|runs| runs.iter().map(|run| run.text.as_str()).collect())
        .collect()
}

impl Hub {
    /// The launcher's state now, with what the clients last said.
    pub(super) fn state(&self) -> Result<LauncherStateSnapshot, RpcError> {
        // A status file that cannot be read now is read on the next look.
        let _ = self.launcher.orchestrator.poll_status();
        self.launcher.orchestrator.snapshot().map_err(|error| {
            RpcError::new(UNAVAILABLE, format!("the launcher cannot be read: {error}"))
        })
    }

    pub(super) fn read_clients(&self, method: &str, args: &Args) -> Result<Node, RpcError> {
        let state = self.state()?;
        let action = |row: &Row<'_>| self.underway(&row.id).map(|(_, action)| action);
        if method == "clients" {
            return Ok(array(
                rows(&state).iter().map(|row| row.summary(action(row))),
            ));
        }
        let row = find_row(&state, args.needed("client"))?;
        let orchestrator = &self.launcher.orchestrator;
        match method {
            "client.status" => {
                let agent = match row
                    .session
                    .map(|s| orchestrator.agent_connection(&s.session_id))
                {
                    Some(Ok(AgentConnection::Ready { .. })) => "ready",
                    Some(Ok(AgentConnection::Starting)) => "starting",
                    Some(Ok(AgentConnection::Failed(_))) => "failed",
                    _ => "none",
                };
                Ok(row.detail(action(&row), agent))
            }
            "client.log" => {
                let Some(session) = row.session else {
                    return Ok(object([("session", null()), ("lines", array([]))]));
                };
                let lines = console_lines(
                    orchestrator.as_ref(),
                    &session.session_id,
                    wanted_lines(args),
                    args.flag("verbose").unwrap_or(false),
                );
                Ok(object([
                    ("session", text(&session.session_id)),
                    ("lines", array(lines.iter().map(|line| text(line)))),
                ]))
            }
            _ => Err(no_method(method)),
        }
    }

    pub(super) fn act_on_clients(
        self: &Arc<Self>,
        method: &str,
        args: &Args,
        connection: u64,
    ) -> Result<Node, RpcError> {
        match method {
            "clients.stop_all" => return Ok(self.stop_all(connection)),
            "clients.cancel_starts" => {
                self.window(LauncherWindow::cancel_operation)?;
                return Ok(verdict(true, "done", "starts still on their way end"));
            }
            "clients.play_checked" => {
                return self.window_operation(
                    "play_checked",
                    None,
                    connection,
                    "starting the ticked clients",
                    |window, done| window.start_checked_clients(done).map(drop),
                );
            }
            "profile.select" => {
                let name = args.text("name").map(str::to_owned);
                let done = self.window(move |window| window.choose_profile(name.as_deref()))?;
                return Ok(super::outcome(done, "selected"));
            }
            _ => {}
        }
        let state = self.state()?;
        let row = find_row(&state, args.needed("client"))?;
        match method {
            "client.start" => self.start(&row, args, connection),
            "client.stop" => Ok(self.stop(&row, connection)),
            "client.restart" => Ok(self.restart(&row, connection)),
            "client.refresh_characters" => Ok(self.refresh_characters(&row, connection)),
            "client.window" => Ok(self.window_switch(&row, args.flag("open").unwrap_or(true))),
            "client.connect" => Ok(self.connect(&row)),
            "client.send" => self.send(&row, args.needed("line")),
            "client.check" => {
                let (server, account) = (row.server.to_owned(), row.account.account_name.clone());
                let checked = args.flag("checked").unwrap_or(true);
                let done =
                    self.window(move |window| window.check_client(&server, &account, checked))?;
                Ok(super::outcome(
                    done,
                    if checked { "ticked" } else { "unticked" },
                ))
            }
            _ => Err(no_method(method)),
        }
    }

    fn start(
        self: &Arc<Self>,
        row: &Row<'_>,
        args: &Args,
        connection: u64,
    ) -> Result<Node, RpcError> {
        if let Some((_, action)) = self.underway(&row.id) {
            return Ok(busy(action));
        }
        if row.account.has_running_activity || row.is_running() {
            return Ok(verdict(
                false,
                "running",
                "the account already has an active session",
            ));
        }
        let (server, account) = (row.server.to_owned(), row.account.account_name.clone());
        let character = args.text("character").map(str::to_owned);
        let windowed = args.flag("windowed");
        let (tell, told) = mpsc::channel();
        let started = self.window_operation(
            "start",
            Some(&row.id),
            connection,
            "its process is being started",
            move |window, done| {
                window.start_client(
                    &server,
                    &account,
                    character.as_deref(),
                    windowed,
                    Box::new(move |result| {
                        // Ended before it is answered: the next request
                        // about this client finds nothing under way.
                        done(result.clone());
                        let _ = tell.send(result);
                    }),
                )
            },
        )?;
        if bool_member(Some(&started), "ok") != Some(true) {
            return Ok(started);
        }
        Ok(match told.recv_timeout(START_PATIENCE) {
            Ok(Ok(_)) => {
                let session = self.state().ok().and_then(|state| {
                    find_row(&state, &row.id)
                        .ok()?
                        .live_session()
                        .map(|session| session.session_id.clone())
                });
                with(
                    verdict(
                        true,
                        "started",
                        "the client's process runs; it logs in next",
                    ),
                    [("session", optional(session.as_deref(), text))],
                )
            }
            Ok(Err(why)) => verdict(false, "refused", &why),
            // Still starting: its end is told as an event.
            Err(_) => started,
        })
    }

    fn stop(self: &Arc<Self>, row: &Row<'_>, connection: u64) -> Node {
        let orchestrator = Arc::clone(&self.launcher.orchestrator);
        if let Some(("refresh_characters", session)) = self
            .underway(&row.id)
            .and_then(|(_, action)| Some((action, self.refreshing(row)?)))
        {
            return self.stop_session(&row.id, session, connection);
        }
        if row.live_session().is_none() {
            let (server, account) = (row.server.to_owned(), row.account.account_name.clone());
            // Without the window its relaunches do not run either.
            let kept = self
                .window(move |window| window.keep_client_down(&server, &account))
                .unwrap_or_else(|_| {
                    orchestrator.cancel_restart(row.server, &row.account.account_name)
                });
            // It may have come up in the meantime.
            let came_up = self.state().ok().filter(|state| {
                find_row(state, &row.id).is_ok_and(|row| row.live_session().is_some())
            });
            if let Some(state) = came_up
                && let Ok(row) = find_row(&state, &row.id)
            {
                return self.stop_running(&row, connection);
            }
            return if kept {
                verdict(
                    true,
                    "stopped",
                    "it was about to start again; now it stays down",
                )
            } else {
                verdict(true, "stopped", "the client is not running")
            };
        }
        self.stop_running(row, connection)
    }

    fn stop_running(self: &Arc<Self>, row: &Row<'_>, connection: u64) -> Node {
        let Some(session) = row.live_session() else {
            return verdict(true, "stopped", "the client is not running");
        };
        if let Some((id, "stop")) = self.underway(&row.id) {
            return with(
                verdict(true, "stopping", "it is logging out already"),
                [("operation", integer(id))],
            );
        }
        self.stop_session(&row.id, session.session_id.clone(), connection)
    }

    fn stop_session(self: &Arc<Self>, client: &str, session_id: String, connection: u64) -> Node {
        let orchestrator = Arc::clone(&self.launcher.orchestrator);
        self.thread_operation(
            "stop",
            Some(client),
            connection,
            (
                "stopping",
                "logging out; operation.finished reports the end",
            ),
            move || {
                orchestrator
                    .stop_session(&session_id, GRACEFUL_STOP_TIMEOUT, &CancelToken::new())
                    .map(|()| "the client has ended".to_owned())
                    .map_err(|error| error.to_string())
            },
        )
    }

    /// Stop all. It works without the window too: a launcher that cannot
    /// draw must still let go of its clients.
    fn stop_all(self: &Arc<Self>, connection: u64) -> Node {
        let orchestrator = Arc::clone(&self.launcher.orchestrator);
        let sessions = self
            .window(LauncherWindow::drop_starts)
            .unwrap_or_else(|_| {
                orchestrator.cancel_restarts();
                orchestrator
                    .snapshot()
                    .map(|state| state.sessions)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(LauncherSessionSnapshot::is_process_or_start_active)
                    .map(|session| session.session_id)
                    .collect()
            });
        if sessions.is_empty() {
            return verdict(true, "stopped", "no client is running");
        }
        let notice = format!(
            "logging out {} clients; operation.finished reports the end",
            sessions.len()
        );
        self.thread_operation(
            "stop_all",
            None,
            connection,
            ("stopping", &notice),
            move || {
                let failures: Vec<String> = std::thread::scope(|scope| {
                    let stops: Vec<_> = sessions
                        .iter()
                        .map(|id| {
                            scope.spawn(|| {
                                orchestrator.stop_session(
                                    id,
                                    GRACEFUL_STOP_TIMEOUT,
                                    &CancelToken::new(),
                                )
                            })
                        })
                        .collect();
                    stops
                        .into_iter()
                        .filter_map(|stop| stop.join().ok()?.err())
                        .map(|error| error.to_string())
                        .collect()
                });
                if failures.is_empty() {
                    Ok("every client has ended".into())
                } else {
                    Err(failures.join(" "))
                }
            },
        )
    }

    fn restart(self: &Arc<Self>, row: &Row<'_>, connection: u64) -> Node {
        if let Some((_, action)) = self.underway(&row.id) {
            return busy(action);
        }
        let Some(session) = row.live_session() else {
            return verdict(
                false,
                "not_running",
                "the client is not running: use client.start",
            );
        };
        let orchestrator = Arc::clone(&self.launcher.orchestrator);
        let session_id = session.session_id.clone();
        self.thread_operation(
            "restart",
            Some(&row.id),
            connection,
            (
                "restarting",
                "logging out, then starting again once the server lets go of the account (30 s after \
                 a kill, and up to ten minutes while it says the account is in use); \
                 operation.finished reports the end",
            ),
            move || match orchestrator.restart_session(&session_id, GRACEFUL_STOP_TIMEOUT) {
                Ok(session) => Ok(format!(
                    "the client is back; session {}",
                    session.session_id
                )),
                Err(OrchestratorError::Cancelled) => {
                    Err("stopped meanwhile; the client stays down".into())
                }
                Err(error) => Err(error.to_string()),
            },
        )
    }

    /// The session that reads the account's characters now.
    fn refreshing(&self, row: &Row<'_>) -> Option<String> {
        let state = self.state().ok()?;
        state
            .sessions
            .into_iter()
            .find(|session| {
                session.kind == LauncherActivityKind::Probe
                    && session.is_process_or_start_active()
                    && session.server_name == row.server
                    && same_account(&session.account_name, &row.account.account_name)
            })
            .map(|session| session.session_id)
    }

    fn refresh_characters(self: &Arc<Self>, row: &Row<'_>, connection: u64) -> Node {
        if let Some((_, action)) = self.underway(&row.id) {
            return busy(action);
        }
        if row.account.has_running_activity || row.is_running() {
            return verdict(
                false,
                "running",
                "the client runs, which has saved the account's characters already",
            );
        }
        let orchestrator = Arc::clone(&self.launcher.orchestrator);
        let (server, account) = (row.server.to_owned(), row.account.account_name.clone());
        self.thread_operation(
            "refresh_characters",
            Some(&row.id),
            connection,
            (
                "started",
                "logging in to read the characters; operation.finished reports the end, then \
                 accounts lists them",
            ),
            move || match orchestrator.refresh_characters(&server, &account, GRACEFUL_STOP_TIMEOUT)
            {
                Ok(0) => Ok("the account has no characters on this server yet".into()),
                Ok(count) => Ok(format!("{count} saved; accounts lists them")),
                Err(OrchestratorError::Cancelled) => Err("stopped meanwhile".into()),
                Err(error) => Err(error.to_string()),
            },
        )
    }

    fn window_switch(&self, row: &Row<'_>, open: bool) -> Node {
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
        match self
            .launcher
            .orchestrator
            .set_session_window(&session.session_id, open)
        {
            Ok(()) => verdict(
                true,
                "switching",
                "asked; the client's own report finishes the switch (client.changed)",
            ),
            Err(error) => verdict(false, "refused", &error.to_string()),
        }
    }

    /// Where the client's own bridge is. The answer holds its token, so only
    /// `ok`, `status` and `notice` of it are ever audited.
    fn connect(&self, row: &Row<'_>) -> Node {
        let Some(session) = row.live_session() else {
            return verdict(
                false,
                "not_running",
                "the client is not running: use client.start",
            );
        };
        let orchestrator = &self.launcher.orchestrator;
        let deadline = Instant::now() + CONNECT_PATIENCE;
        loop {
            // A client says where it listens in its status file.
            let _ = orchestrator.poll_status();
            match orchestrator.agent_connection(&session.session_id) {
                Ok(AgentConnection::Ready { address, token }) => {
                    return with(
                        verdict(true, "ready", "present the token there first (auth)"),
                        [
                            ("address", text(&address)),
                            ("token", text(token.reveal())),
                            ("session", text(&session.session_id)),
                        ],
                    );
                }
                Ok(AgentConnection::Starting) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Ok(AgentConnection::Starting) => {
                    return verdict(
                        false,
                        "starting",
                        "the client has not said yet where it listens; try again in a moment (a \
                         client older than this launcher never says)",
                    );
                }
                Ok(AgentConnection::NotOffered) => {
                    return verdict(
                        false,
                        "restart_needed",
                        "the client was started before an AI agent was allowed; restart it to \
                         connect (client.restart)",
                    );
                }
                Ok(AgentConnection::Failed(why)) => {
                    return verdict(
                        false,
                        "restart_needed",
                        &format!("the client could not be given a bridge ({why}); restart it"),
                    );
                }
                Err(error) => return verdict(false, "refused", &error.to_string()),
            }
        }
    }

    /// Refuses what would type commands into the game (`why`) unless the
    /// player allows agents that there.
    pub(super) fn needs_command(&self, why: &str) -> Result<(), RpcError> {
        let allowed = self.allowed().clients;
        if allowed >= ClientAgentAccess::Command {
            return Ok(());
        }
        Err(RpcError::new(
            codes::NOT_PERMITTED,
            format!(
                "{why}: it needs access command in game clients; this launcher allows {}",
                allowed.name()
            ),
        ))
    }

    /// One console line. It can be any command, so it needs what the player
    /// allows agents in the game itself.
    fn send(&self, row: &Row<'_>, line: &str) -> Result<Node, RpcError> {
        self.needs_command("a console line can be any command")?;
        let line = line.trim();
        if line.is_empty() || line.chars().any(char::is_control) {
            return Err(RpcError::bad_params("line must be one line of text"));
        }
        let sent = row.live_session().is_some_and(|session| {
            self.launcher
                .orchestrator
                .try_send_console_line(&session.session_id, line)
        });
        Ok(if sent {
            verdict(true, "sent", "client.log shows what it answers")
        } else {
            verdict(
                false,
                "not_running",
                "not sent: the client is not running or takes no console input",
            )
        })
    }
}

fn busy(action: &str) -> Node {
    verdict(
        false,
        "busy",
        &format!("a {action} of this client is under way"),
    )
}
