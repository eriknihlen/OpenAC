//! The launcher bridge over a real loopback socket, on the launcher's real
//! orchestrator and window model (polled by a thread of its own, as the
//! launcher's event loop does), with stand-ins for the client processes and
//! their status files. Everything is in temporary folders.

use super::*;

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::atomic::AtomicUsize;

use ac_host_core::json_line::to_line;
use ac_host_core::{PathSet, RootSource, json};
use ac_launcher_core::cancel::CancelToken;
use ac_launcher_core::installation::LauncherInstallRecord;
use ac_launcher_core::launcher_log::LauncherLog;
use ac_launcher_core::launching::{
    AGENT_ACCESS_VARIABLE, AGENT_TOKEN_VARIABLE, LauncherProcessSpec, LauncherSessionState,
    ProcessSupervisor, ProcessSupervisorFactory, StateListener, StopOutcome, SupervisorError,
};
use ac_launcher_core::net::{HttpError, HttpRequest, HttpResponse, HttpTransport};
use ac_launcher_core::orchestration::{
    LauncherExecutableSet, LauncherOrchestrator, OrchestratorParts,
};
use ac_launcher_core::plugins::{Permission, PermissionDeclaration};
use ac_launcher_core::profiles::{
    LaunchMode, LauncherAgentSettings, LauncherCheckedAccountStore, LauncherProfileStore,
    LauncherRelaunchSettingsStore,
};
use ac_launcher_core::status::{
    StatusCharacterEntry, StatusEnvelope, StatusEvent, StatusEventKind, StatusEventSource,
    StatusEventSourceFactory,
};
use ac_launcher_core::updates::{ClientVersionResolution, ClientVersionState, LauncherVersion};
use ac_launcher_core::window::agent_access::AgentAccessHost;
use ac_launcher_core::window::plugins::PluginComposition;
use ac_launcher_core::window::plugins::PluginUpdateAvailability;
use ac_launcher_core::window::{LauncherWindowParts, ThreadSpawner};

use crate::agent_access::AgentAccess;

const TOKEN: &str = "a-launcher-token-long-enough-42";
/// The saved accounts' password, and the one given in requests.
const PASSWORD: &str = "SECRET-hunter2";
/// A saved logon command, which can hold a secret too.
const COMMAND: &str = "/tell keeper SECRET-sesame";

fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    move |name| map.get(name).cloned()
}

// --- options --------------------------------------------------------------

#[test]
fn the_environment_turns_the_bridge_on_only_with_an_address() {
    for pairs in [
        &[][..],
        &[(TOKEN_VARIABLE, TOKEN)],
        &[(BRIDGE_VARIABLE, " ")],
    ] {
        assert_eq!(BridgeOptions::from_env(env(pairs), None), Ok(None));
    }
}

#[test]
fn the_environments_settings_are_read_and_the_token_is_never_shown() {
    let logs = PathBuf::from("logs-folder");
    let (options, access) = BridgeOptions::from_env(
        env(&[(BRIDGE_VARIABLE, "47900"), (TOKEN_VARIABLE, TOKEN)]),
        Some(logs.clone()),
    )
    .unwrap()
    .unwrap();
    assert_eq!(options.address.to_string(), "127.0.0.1:47900");
    assert_eq!(access, LauncherAgentAccess::Read);
    assert_eq!(options.actions_per_minute, 30);
    assert_eq!(options.audit, Some(logs.join(DEFAULT_AUDIT_FILE)));
    assert!(!format!("{options:?}").contains(TOKEN));
    let (options, access) = BridgeOptions::from_env(
        env(&[
            (BRIDGE_VARIABLE, "localhost:47901"),
            (TOKEN_VARIABLE, TOKEN),
            (ACCESS_VARIABLE, " MANAGE "),
            (BUDGET_VARIABLE, "5"),
            (AUDIT_VARIABLE, "elsewhere.jsonl"),
        ]),
        Some(logs),
    )
    .unwrap()
    .unwrap();
    assert_eq!(access, LauncherAgentAccess::Manage);
    assert_eq!(options.actions_per_minute, 5);
    assert_eq!(options.audit, Some(PathBuf::from("elsewhere.jsonl")));
    assert_eq!(TOKEN_VARIABLE, "OPENAC_LAUNCHER_TOKEN");
}

#[test]
fn wrong_settings_keep_the_bridge_off_and_say_which() {
    for (name, value) in [
        (BRIDGE_VARIABLE, "0.0.0.0:47900"),
        (BRIDGE_VARIABLE, "example.org:1"),
        (TOKEN_VARIABLE, "too-short"),
        (ACCESS_VARIABLE, "command"),
        (BUDGET_VARIABLE, "0"),
        (BUDGET_VARIABLE, "lots"),
    ] {
        let mut pairs = vec![(BRIDGE_VARIABLE, "47900"), (TOKEN_VARIABLE, TOKEN)];
        pairs.push((name, value));
        let error = BridgeOptions::from_env(env(&pairs), None).unwrap_err();
        assert!(error.contains(name), "{name}={value}: {error}");
        assert!(!error.contains("too-short"), "{error}");
    }
}

// --- a launcher without a window to look at ---------------------------------

type Events = Arc<Mutex<Vec<StatusEvent>>>;

/// The client processes and their status files: client `n` (from 1) is
/// session `s<n>`.
#[derive(Default)]
struct Clients {
    status: Mutex<Vec<Events>>,
    processes: Mutex<Vec<Arc<Process>>>,
}

impl Clients {
    /// The clients whose process was started: one only being set up would
    /// not notice that it is ended.
    fn started(&self) -> usize {
        lock(&self.processes)
            .iter()
            .filter(|process| lock(&process.spec).is_some())
            .count()
    }

    /// Client `n` writes `kind` to its status file.
    fn tell(&self, n: usize, kind: StatusEventKind) {
        let events = Arc::clone(&lock(&self.status)[n - 1]);
        lock(&events).push(StatusEvent {
            envelope: StatusEnvelope {
                v: 1,
                e: "event".into(),
                t: Some(std::time::SystemTime::now()),
                session_id: format!("s{n}"),
            },
            kind,
        });
    }

    fn in_world(&self, n: usize, character: &str) {
        self.tell(
            n,
            StatusEventKind::EnteredWorld {
                character_id: 1,
                character_name: character.into(),
            },
        );
    }

    fn variable(&self, n: usize, name: &str) -> Option<String> {
        let process = Arc::clone(&lock(&self.processes)[n - 1]);
        let spec = lock(&process.spec).clone()?;
        spec.environment
            .into_iter()
            .find(|(known, _)| known == name)
            .map(|(_, value)| value)
    }

    fn lines(&self, n: usize) -> Vec<String> {
        lock(&lock(&self.processes)[n - 1].lines).clone()
    }

    /// Client `n` logs out by itself.
    fn log_out(&self, n: usize) {
        let process = Arc::clone(&lock(&self.processes)[n - 1]);
        process.stop(Duration::ZERO).unwrap();
    }

    /// Client `n` ends because the server says its account is in use.
    fn refuse(&self, n: usize) {
        self.tell(
            n,
            StatusEventKind::Exited {
                code: 29,
                reason: "login refused".into(),
                server_message: Some("Your account is in use.".into()),
                account_in_use: true,
            },
        );
        let process = Arc::clone(&lock(&self.processes)[n - 1]);
        process.exit_code.store(29, Ordering::SeqCst);
        process.running.store(false, Ordering::SeqCst);
        process.publish(LauncherSessionState::Exited);
    }
}

struct Source(Events);

impl StatusEventSource for Source {
    fn read_new_events(&mut self) -> Vec<StatusEvent> {
        std::mem::take(&mut *lock(&self.0))
    }
}

struct Files(Arc<Clients>);

impl StatusEventSourceFactory for Files {
    fn create(&self, _path: &Path) -> Box<dyn StatusEventSource> {
        let events = Events::default();
        lock(&self.0.status).push(Arc::clone(&events));
        Box::new(Source(events))
    }
}

/// A client that logs out as soon as it is asked.
struct Process {
    exit_code: std::sync::atomic::AtomicI32,
    n: usize,
    clients: std::sync::Weak<Clients>,
    running: AtomicBool,
    spec: Mutex<Option<LauncherProcessSpec>>,
    listeners: Mutex<Vec<StateListener>>,
    lines: Mutex<Vec<String>>,
}

impl Process {
    fn publish(&self, state: LauncherSessionState) {
        for listener in lock(&self.listeners).clone() {
            listener(state);
        }
    }
}

impl ProcessSupervisor for Process {
    fn state(&self) -> LauncherSessionState {
        if self.running.load(Ordering::SeqCst) {
            LauncherSessionState::Running
        } else {
            LauncherSessionState::Exited
        }
    }
    fn exit_code(&self) -> Option<i32> {
        (!self.running.load(Ordering::SeqCst)).then(|| self.exit_code.load(Ordering::SeqCst))
    }
    fn subscribe(&self, listener: StateListener) {
        lock(&self.listeners).push(listener);
    }
    fn start(&self, spec: &LauncherProcessSpec, _: Option<&str>) -> Result<(), SupervisorError> {
        self.running.store(true, Ordering::SeqCst);
        *lock(&self.spec) = Some(spec.clone());
        self.publish(LauncherSessionState::Running);
        Ok(())
    }
    fn stop(&self, _timeout: Duration) -> Result<StopOutcome, SupervisorError> {
        if self.running.swap(false, Ordering::SeqCst) {
            if let Some(clients) = self.clients.upgrade() {
                clients.tell(
                    self.n,
                    StatusEventKind::Exited {
                        code: 0,
                        reason: "quit".into(),
                        server_message: None,
                        account_in_use: false,
                    },
                );
            }
            self.publish(LauncherSessionState::Exited);
        }
        Ok(StopOutcome::Exited)
    }
    fn try_send_line(&self, line: &str) -> bool {
        lock(&self.lines).push(line.to_owned());
        true
    }
    fn dispose(&self) {}
}

struct Starter(Arc<Clients>);

impl ProcessSupervisorFactory for Starter {
    fn create(&self) -> Arc<dyn ProcessSupervisor> {
        let mut processes = lock(&self.0.processes);
        let process = Arc::new(Process {
            exit_code: std::sync::atomic::AtomicI32::new(0),
            n: processes.len() + 1,
            clients: Arc::downgrade(&self.0),
            running: AtomicBool::new(false),
            spec: Mutex::default(),
            listeners: Mutex::default(),
            lines: Mutex::default(),
        });
        processes.push(Arc::clone(&process));
        process
    }
}

/// No network: every request fails.
struct NoNetwork;

impl HttpTransport for NoNetwork {
    fn get(&self, _: &HttpRequest, _: &CancelToken) -> Result<HttpResponse, HttpError> {
        Err(HttpError::Failed("no network in tests".into()))
    }
}

/// A launcher with `World` (accounts `alpha`: Aldo and Bea, saved headless;
/// `beta`: Cyr, with a window), its window polled on a thread.
struct Rig {
    root: PathBuf,
    paths: PathSet,
    clients: Arc<Clients>,
    orchestrator: Arc<dyn Orchestration>,
    window: WindowCaller,
    log: LauncherLog,
    /// How far the launcher's clocks are ahead.
    ahead: Arc<Mutex<Duration>>,
    end: Arc<AtomicBool>,
    polling: Option<std::thread::JoinHandle<()>>,
}

impl Rig {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "openac-launcher-bridge-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst),
            unix_ms()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let paths = PathSet::for_root(&root, RootSource::Explicit);
        let mut store = LauncherProfileStore::for_paths(&paths);
        store.load().unwrap();
        store.add_server("World", "127.0.0.1", 9000).unwrap();
        for (account, characters, mode) in [
            ("alpha", &["Aldo", "Bea"][..], LaunchMode::Headless),
            ("beta", &["Cyr"][..], LaunchMode::Gui),
        ] {
            store.add_account("World", account, PASSWORD).unwrap();
            for character in characters {
                store
                    .add_character("World", account, character, None, mode, None)
                    .unwrap();
                store
                    .set_character_login_commands(
                        "World",
                        account,
                        character,
                        &[COMMAND.to_owned()],
                    )
                    .unwrap();
            }
            store
                .edit_account_selection("World", account, Some(characters[0]), mode)
                .unwrap();
        }
        store.create_profile("Bots").unwrap();
        store.save().unwrap();

        let ahead = Arc::new(Mutex::new(Duration::ZERO));
        let clock = Arc::clone(&ahead);
        let clients = Arc::new(Clients::default());
        let sessions = AtomicUsize::new(0);
        let tokens = AtomicUsize::new(0);
        let orchestrator: Arc<dyn Orchestration> = Arc::new(LauncherOrchestrator::with_parts(
            store,
            paths.clone(),
            LauncherExecutableSet::new("gui-host", "headless-host", None)
                .with_file_exists(Arc::new(|_| true))
                .with_unix_execute_permission(Arc::new(|_| true)),
            None,
            OrchestratorParts {
                supervisor_factory: Some(Arc::new(Starter(Arc::clone(&clients)))),
                status_source_factory: Some(Arc::new(Files(Arc::clone(&clients)))),
                session_id_factory: Some(Arc::new(move || {
                    format!("s{}", sessions.fetch_add(1, Ordering::SeqCst) + 1)
                })),
                clock: Some(Arc::new(move || {
                    std::time::SystemTime::now() + *lock(&clock)
                })),
                agent_token: Some(Arc::new(move || {
                    let n = tokens.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(client_token(n))
                })),
                ..OrchestratorParts::default()
            },
        ));
        let log = LauncherLog::open(&paths);
        ac_launcher_core::launcher_log::follow_sessions(&orchestrator, log.clone()).unwrap();

        let end = Arc::new(AtomicBool::new(false));
        let (give, given) = mpsc::channel();
        let polling = {
            let (end, paths, log) = (Arc::clone(&end), paths.clone(), log.clone());
            let orchestrator = Arc::clone(&orchestrator);
            let ahead = Arc::clone(&ahead);
            std::thread::spawn(move || poll_window(&end, &paths, log, orchestrator, ahead, &give))
        };
        let window = given.recv().unwrap();
        let rig = Self {
            root,
            paths,
            clients,
            orchestrator,
            window,
            log,
            ahead,
            end,
            polling: Some(polling),
        };
        // The start-up check is over; the test's install takes its place.
        eventually(|| rig.on_window(|window| !window.is_installation_checking()));
        rig.orchestrator
            .set_install_record(Some(LauncherInstallRecord::new("dats", "pak", "", 0, 0)))
            .unwrap();
        rig
    }

    fn on_window<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut LauncherWindow) -> T + Send + 'static,
    ) -> T {
        self.window.call(Duration::from_secs(10), work).unwrap()
    }

    /// `World/alpha`, kept running, is restarting: its new client was
    /// refused, as the server still holds the account.
    fn waiting_restart(&self, connection: &mut Connection) -> Node {
        let id = r#"{"client":"World/alpha"}"#;
        connection.done(
            "client.check",
            r#"{"client":"World/alpha","checked":true}"#,
            "done",
        );
        self.on_window(|window| window.set_relaunch_checked_clients_automatically(true));
        eventually(|| self.clients.started() == 1);
        self.clients.in_world(1, "Aldo");
        eventually(|| {
            self.on_window(|window| window.row("alpha", "World").unwrap().is_active())
                && !self
                    .orchestrator
                    .snapshot()
                    .unwrap()
                    .sessions
                    .iter()
                    .any(|session| session.startup_in_flight)
        });
        let restarting = connection.done("client.restart", id, "restarting");
        eventually(|| self.clients.started() == 2);
        self.clients.refuse(2);
        eventually(|| {
            let _ = self.orchestrator.poll_status();
            self.orchestrator
                .account_launch_capability("World", "alpha", LaunchMode::Headless)
                .unwrap()
                .held_for
                .is_some()
        });
        restarting
    }

    /// An hour passes; nothing more starts.
    fn nothing_starts(&self, started: usize) {
        *lock(&self.ahead) += Duration::from_secs(3600);
        self.orchestrator.set_show_beta_plugins(true).unwrap();
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(self.clients.started(), started);
    }

    fn launcher(&self) -> Launcher {
        Launcher {
            orchestrator: Arc::clone(&self.orchestrator),
            window: self.window.clone(),
            log_file: self.paths.launcher_log_file(),
        }
    }

    fn bridge(&self, access: LauncherAgentAccess, actions_per_minute: u32) -> Running {
        let audit = self.root.join("audit.jsonl");
        let options = BridgeOptions {
            address: "127.0.0.1:0".parse().unwrap(),
            token: Token::new(TOKEN).unwrap(),
            audit: Some(audit.clone()),
            actions_per_minute,
        };
        let allowed = Allowed {
            access,
            clients: ClientAgentAccess::Act,
        };
        let log = self.log.clone();
        let report: Report = Arc::new(move |line: &str| log.line(line));
        Running {
            bridge: start(options, allowed, self.launcher(), &report).unwrap(),
            audit,
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.end.store(true, Ordering::SeqCst);
        if let Some(polling) = self.polling.take() {
            let _ = polling.join();
        }
        self.orchestrator.dispose();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn client_token(n: usize) -> String {
    format!("the-token-of-client-{n:0>12}")
}

/// What the launcher's event loop does.
fn poll_window(
    end: &AtomicBool,
    paths: &PathSet,
    log: LauncherLog,
    orchestrator: Arc<dyn Orchestration>,
    ahead: Arc<Mutex<Duration>>,
    give: &mpsc::Sender<WindowCaller>,
) {
    let (wake, woken) = mpsc::channel();
    let wake = Mutex::new(wake);
    let plugins = PluginComposition::new(
        paths,
        ac_launcher_core::plugins::PluginCatalog::production_list_uri(),
        Arc::new(NoNetwork),
        log,
    );
    let mut window = LauncherWindow::new(LauncherWindowParts {
        orchestrator,
        spawner: Arc::new(ThreadSpawner),
        wake: Arc::new(move || {
            let _ = lock(&wake).send(());
        }),
        content: None,
        updater: None,
        updater_unavailable_reason: "No updates in tests.".into(),
        plugins: Some(Arc::new(plugins)),
        server_health: None,
        launcher_version: Some("0.1.0".into()),
        client_version: Arc::new(|| {
            Some(ClientVersionResolution {
                state: ClientVersionState::Verified,
                status: String::new(),
                version: LauncherVersion::try_parse("0.1.0"),
                directory: None,
                previous_version: None,
                record: None,
                plugin_api: None,
            })
        }),
        apply_launcher_update: None,
        install_folder: None,
        checked_accounts: Some(LauncherCheckedAccountStore::for_paths(paths)),
        relaunch_settings: Some(LauncherRelaunchSettingsStore::for_paths(paths)),
        console_settings: None,
        relaunch_clock: Some({
            let began = Instant::now();
            Arc::new(move || began.elapsed() + *lock(&ahead))
        }),
        known_servers: None,
        classic_migration: None,
        agent_access: None,
    });
    window.initialize();
    window.start_background_initialization();
    give.send(window.caller()).unwrap();
    while !end.load(Ordering::SeqCst) {
        window.poll();
        let _ = woken.recv_timeout(Duration::from_millis(50));
    }
    window.dispose();
}

// --- a running bridge -----------------------------------------------------

struct Running {
    bridge: Bridge,
    audit: PathBuf,
}

impl Running {
    fn audit_text(&self) -> String {
        std::fs::read_to_string(&self.audit).unwrap_or_default()
    }

    fn audited(&self, method: &str) -> Vec<Node> {
        self.audit_text()
            .lines()
            .map(|line| json::parse(line.as_bytes()).unwrap())
            .filter(|line| text_at(line, &["method"]) == Some(method))
            .collect()
    }

    fn connect(&self) -> Connection {
        Connection::to(self.bridge.address)
    }

    fn signed_in(&self) -> Connection {
        let mut connection = self.connect();
        let answer = connection.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
        assert_eq!(bool_at(&answer, &["result", "ok"]), Some(true));
        connection
    }
}

struct Connection {
    writer: TcpStream,
    reader: BufReader<TcpStream>,
    next: u64,
    events: Vec<Node>,
    /// Every line read, for the secret checks.
    seen: String,
}

impl Connection {
    fn to(address: SocketAddr) -> Self {
        let stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        Self {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
            next: 0,
            events: Vec::new(),
            seen: String::new(),
        }
    }

    fn send(&mut self, line: &str) {
        self.writer.write_all(line.as_bytes()).unwrap();
        self.writer.write_all(b"\n").unwrap();
    }

    /// The next line, `None` once the bridge closed the connection.
    fn line(&mut self) -> Option<Node> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                panic!("the bridge neither answers nor closes the connection")
            }
            Ok(0) | Err(_) => None,
            Ok(_) => {
                self.seen.push_str(&line);
                Some(json::parse(line.as_bytes()).unwrap())
            }
        }
    }

    fn call(&mut self, method: &str, params: &str) -> Node {
        self.next += 1;
        let id = self.next;
        self.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#
        ));
        loop {
            let line = self.line().expect("an answer");
            if text_member(Some(&line), "method") == Some("event") {
                self.events.push(line);
                continue;
            }
            assert_eq!(at(&line, &["id"]).map(to_line), Some(id.to_string()));
            return line;
        }
    }

    /// A call that must be answered `status`.
    fn done(&mut self, method: &str, params: &str, status: &str) -> Node {
        let answer = self.call(method, params);
        assert_eq!(
            text_at(&answer, &["result", "status"]),
            Some(status),
            "{method} {params}: {}",
            to_line(&answer)
        );
        answer
    }

    /// Waits for an event of `kind` whose data satisfies `wanted`.
    fn event(&mut self, kind: &str, wanted: impl Fn(&Node) -> bool) -> Node {
        let matches = |event: &Node| {
            text_at(event, &["params", "kind"]) == Some(kind)
                && at(event, &["params", "data"]).is_some_and(&wanted)
        };
        if let Some(index) = self.events.iter().position(matches) {
            return self.events.remove(index);
        }
        loop {
            let line = self.line().expect("an event");
            if matches(&line) {
                return line;
            }
            self.events.push(line);
        }
    }

    /// Waits for the end of the operation `answer` named.
    fn end_of(&mut self, answer: &Node) -> Node {
        let id = at(answer, &["result", "operation"]).map(to_line).unwrap();
        self.event("operation.finished", |data| {
            at(data, &["operation"]).map(to_line).as_deref() == Some(id.as_str())
        })
    }
}

fn at<'a>(node: &'a Node, path: &[&str]) -> Option<&'a Node> {
    path.iter().try_fold(node, |node, name| member(node, name))
}

fn text_at<'a>(node: &'a Node, path: &[&str]) -> Option<&'a str> {
    match &at(node, path)?.value {
        Value::String(t) => Some(t),
        _ => None,
    }
}

fn bool_at(node: &Node, path: &[&str]) -> Option<bool> {
    match at(node, path)?.value {
        Value::Bool(b) => Some(b),
        _ => None,
    }
}

fn error_code(answer: &Node) -> Option<String> {
    at(answer, &["error", "code"]).map(to_line)
}

fn items(node: &Node) -> &[Node] {
    match &node.value {
        Value::Array(items) => items,
        _ => &[],
    }
}

fn named<'a>(list: &'a Node, member: &str, value: &str) -> &'a Node {
    items(list)
        .iter()
        .find(|c| text_at(c, &[member]) == Some(value))
        .unwrap_or_else(|| panic!("no {value} in {}", to_line(list)))
}

/// Waits until `check` holds (background work ending).
fn eventually(check: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !check() {
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

const READ: LauncherAgentAccess = LauncherAgentAccess::Read;
const ACT: LauncherAgentAccess = LauncherAgentAccess::Act;
const MANAGE: LauncherAgentAccess = LauncherAgentAccess::Manage;

// --- the server -----------------------------------------------------------

#[test]
fn nothing_is_answered_before_the_token_and_what_is_no_request_closes() {
    let rig = Rig::new();
    let running = rig.bridge(ACT, 30);
    let mut connection = running.connect();
    let refused = Some(codes::NOT_AUTHENTICATED.to_string());
    assert_eq!(error_code(&connection.call("clients", "{}")), refused);
    let answer = connection.call("auth", r#"{"token":"wrong-token-wrong-token-wrong"}"#);
    assert_eq!(error_code(&answer), refused);
    // That was the third: the bridge answers, then closes.
    connection.send(r#"{"jsonrpc":"2.0","id":9,"method":"auth","params":{"token":"x"}}"#);
    assert!(connection.line().is_some());
    assert!(connection.line().is_none(), "closed after three failures");
    // A web page's request never gets as far as its body.
    let mut page = running.connect();
    page.send("POST / HTTP/1.1");
    assert!(page.line().is_some());
    assert!(page.line().is_none());

    let mut fresh = running.connect();
    let answer = fresh.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
    assert_eq!(text_at(&answer, &["result", "access"]), Some("act"));
    // A notification is not answered: the next line is the next answer.
    fresh.send(r#"{"jsonrpc":"2.0","method":"clients"}"#);
    fresh.call("operations", "{}");
    assert!(!running.audit_text().contains(TOKEN));
    assert!(running.audit_text().contains("authentication refused"));
}

#[test]
fn malformed_requests_get_protocol_errors() {
    let rig = Rig::new();
    let running = rig.bridge(ACT, 30);
    let mut connection = running.signed_in();
    connection.send("not json");
    let answer = connection.line().unwrap();
    assert_eq!(error_code(&answer), Some(codes::PARSE_ERROR.to_string()));
    connection.send(r#"{"id":1,"method":"clients"}"#);
    let answer = connection.line().unwrap();
    assert_eq!(
        error_code(&answer),
        Some(codes::INVALID_REQUEST.to_string())
    );
    for (method, params, code) in [
        ("client.dance", "{}", codes::NO_SUCH_METHOD),
        (
            "client.window",
            r#"{"client":"World/beta"}"#,
            codes::BAD_PARAMS,
        ),
        (
            "client.window",
            r#"{"client":"World/beta","open":"yes"}"#,
            codes::BAD_PARAMS,
        ),
        (
            "client.status",
            r#"{"client":"World/beta","who":1}"#,
            codes::BAD_PARAMS,
        ),
        (
            "client.log",
            r#"{"client":"World/beta","lines":-1}"#,
            codes::BAD_PARAMS,
        ),
        ("client.status", r#"{"client":"World/nobody"}"#, NOT_FOUND),
    ] {
        let answer = connection.call(method, params);
        assert_eq!(error_code(&answer), Some(code.to_string()), "{params}");
    }
}

#[test]
fn turning_the_bridge_off_ends_its_connections_and_frees_the_port() {
    let rig = Rig::new();
    let running = rig.bridge(ACT, 30);
    let address = running.bridge.address;
    let mut connection = running.signed_in();
    connection.call("events.subscribe", "{}");
    drop(running);
    while connection.line().is_some() {}
    eventually(|| TcpListener::bind(address).is_ok());
}

#[test]
fn bridge_info_is_enough_to_offer_every_method() {
    let rig = Rig::new();
    let running = rig.bridge(ACT, 30);
    let mut connection = running.signed_in();
    let info = connection.call("bridge.info", "{}");
    let result = at(&info, &["result"]).unwrap();
    assert_eq!(text_at(result, &["access"]), Some("act"));
    assert_eq!(text_at(result, &["client_access"]), Some("act"));
    let listed = at(result, &["methods"]).unwrap();
    assert_eq!(items(listed).len(), methods::METHODS.len());
    // An AI reads all of it in every conversation, beside the game's tools.
    let size = to_line(listed).len();
    assert!(size <= 20 * 1024, "{size} bytes");
    let install = named(listed, "name", "plugin.install");
    assert_eq!(bool_at(install, &["allowed"]), Some(false));
    let params = at(install, &["params"]).unwrap();
    let choices = at(named(params, "name", "channel"), &["choices"]).unwrap();
    assert_eq!(to_line(choices), r#"["stable","beta"]"#);
    assert_eq!(
        text_at(named(params, "name", "accept_permissions"), &["type"]),
        Some("texts")
    );
    // Names become tool names: no two may be the same then.
    let mut tools: Vec<String> = methods::METHODS
        .iter()
        .map(|m| m.name.replace('.', "_"))
        .collect();
    tools.sort();
    tools.dedup();
    assert_eq!(tools.len(), methods::METHODS.len());
}

#[test]
fn every_method_is_documented() {
    let page = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../content/docs/launch-options.md");
    let page = std::fs::read_to_string(page).unwrap();
    for access in LauncherAgentAccess::ALL {
        let row = format!("| `{}` | `", access.name());
        let row = page
            .lines()
            .find(|line| line.starts_with(&row))
            .unwrap_or_else(|| panic!("no row of methods for {}", access.name()));
        let listed: Vec<&str> = row.split('`').skip(3).step_by(2).collect();
        let methods: Vec<&str> = methods::METHODS
            .iter()
            .filter(|m| m.access == access)
            .map(|m| m.name)
            .collect();
        for name in &methods {
            assert!(
                listed.contains(name),
                "{name} is not under {}",
                access.name()
            );
        }
        assert_eq!(listed.len(), methods.len(), "{listed:?}");
    }
}

#[test]
fn each_level_refuses_what_is_above_it_and_the_attempt_is_audited() {
    let rig = Rig::new();
    for access in [READ, ACT] {
        let running = rig.bridge(access, 30);
        let mut connection = running.signed_in();
        for method in methods::METHODS.iter().filter(|m| m.access > access) {
            let params: Vec<String> = method
                .params
                .iter()
                .filter(|p| p.required)
                .map(|p| {
                    let value = match p.kind {
                        methods::ParamKind::Bool => "true",
                        methods::ParamKind::Integer => "1",
                        methods::ParamKind::Texts | methods::ParamKind::SecretTexts => "[]",
                        methods::ParamKind::Choice(_) => r#""stable""#,
                        _ => r#""World/alpha""#,
                    };
                    format!(r#""{}":{value}"#, p.name)
                })
                .collect();
            let answer = connection.call(method.name, &format!("{{{}}}", params.join(",")));
            assert_eq!(
                error_code(&answer),
                Some(codes::NOT_PERMITTED.to_string()),
                "{}",
                method.name
            );
            assert_eq!(running.audited(method.name).len(), 1, "{}", method.name);
        }
        drop(running);
        let _ = std::fs::remove_file(rig.root.join("audit.jsonl"));
    }
    assert_eq!(rig.clients.started(), 0);
    assert_eq!(rig.orchestrator.snapshot().unwrap().servers.len(), 1);
}

#[test]
fn a_spent_budget_never_refuses_a_stop() {
    let rig = Rig::new();
    let running = rig.bridge(ACT, 1);
    let mut connection = running.signed_in();
    connection.call("events.subscribe", "{}");
    connection.done("client.start", r#"{"client":"World/alpha"}"#, "started");
    let answer = connection.call("client.start", r#"{"client":"World/beta"}"#);
    assert_eq!(error_code(&answer), Some(codes::BUDGET_SPENT.to_string()));
    let stopping = connection.done("client.stop", r#"{"client":"World/alpha"}"#, "stopping");
    assert_eq!(
        bool_at(&connection.end_of(&stopping), &["params", "data", "ok"]),
        Some(true)
    );
    connection.done("clients.stop_all", "{}", "stopped");
    connection.done("clients.cancel_starts", "{}", "done");
    // Reads are not counted either.
    assert!(at(&connection.call("clients", "{}"), &["result"]).is_some());
    running.bridge.allow(Allowed {
        access: MANAGE,
        clients: ClientAgentAccess::Act,
    });
    connection.done("update.cancel", "{}", "done");
    let answer = connection.call("profile.create", r#"{"name":"Night"}"#);
    assert_eq!(error_code(&answer), Some(codes::BUDGET_SPENT.to_string()));
}

/// An agent asks again and again while a client starts.
#[test]
fn asking_where_a_client_listens_costs_nothing_and_leaves_no_trail() {
    let rig = Rig::new();
    rig.orchestrator
        .set_client_agents(Some(ClientAgentAccess::Act))
        .unwrap();
    let running = rig.bridge(ACT, 1);
    let mut connection = running.signed_in();
    let alpha = r#"{"client":"World/alpha"}"#;
    for _ in 0..5 {
        connection.done("client.connect", alpha, "not_running");
    }
    let nobody = connection.call("client.connect", r#"{"client":"World/nobody"}"#);
    assert_eq!(error_code(&nobody), Some(NOT_FOUND.to_string()));
    assert_eq!(running.audited("client.connect").len(), 0);
    // The one action there is, is still there.
    connection.done("client.start", alpha, "started");
    rig.clients.tell(
        1,
        StatusEventKind::AgentBridge {
            address: "127.0.0.1:50123".into(),
        },
    );
    connection.done("client.connect", alpha, "ready");
    assert_eq!(running.audited("client.connect").len(), 1, "handed out");
    running.bridge.allow(Allowed {
        access: READ,
        clients: ClientAgentAccess::Act,
    });
    let refused = connection.call("client.connect", alpha);
    assert_eq!(error_code(&refused), Some(codes::NOT_PERMITTED.to_string()));
    assert_eq!(running.audited("client.connect").len(), 2, "refused");
}

/// A client has one name in every request and answer, the game tools' one.
#[test]
fn a_client_is_called_client_everywhere() {
    for method in methods::METHODS {
        for param in method.params.iter().filter(|p| p.name == "id") {
            assert!(
                method.name.starts_with("plugin."),
                "{}: {}",
                method.name,
                param.doc
            );
        }
    }
    let rig = Rig::new();
    let running = rig.bridge(MANAGE, 30);
    let mut connection = running.signed_in();
    for method in ["clients", "accounts"] {
        let rows = connection.call(method, "{}");
        named(at(&rows, &["result"]).unwrap(), "client", "World/alpha");
    }
    let one = connection.call("client.status", r#"{"client":"World/alpha"}"#);
    assert_eq!(text_at(&one, &["result", "client"]), Some("World/alpha"));
}

#[test]
fn a_changed_level_holds_for_the_connections_there() {
    let rig = Rig::new();
    let running = rig.bridge(READ, 30);
    let mut connection = running.signed_in();
    let create = r#"{"name":"Night"}"#;
    assert!(error_code(&connection.call("profile.create", create)).is_some());
    running.bridge.allow(Allowed {
        access: MANAGE,
        clients: ClientAgentAccess::Act,
    });
    connection.done("profile.create", create, "done");
}

// --- clients ----------------------------------------------------------------

#[test]
fn a_client_is_started_watched_and_stopped() {
    let rig = Rig::new();
    let running = rig.bridge(ACT, 30);
    let mut connection = running.signed_in();
    connection.call("events.subscribe", "{}");
    let listed = connection.call("clients", "{}");
    let clients = at(&listed, &["result"]).unwrap();
    assert_eq!(items(clients).len(), 2);
    let alpha = named(clients, "client", "World/alpha");
    assert_eq!(text_at(alpha, &["state"]), Some("stopped"));
    assert_eq!(text_at(alpha, &["character"]), Some("Aldo"));
    assert_eq!(text_at(alpha, &["saved_mode"]), Some("headless"));

    let answer = connection.done("client.start", r#"{"client":"World/alpha"}"#, "started");
    assert_eq!(text_at(&answer, &["result", "session"]), Some("s1"));
    // It runs now: a second start is refused, and the window shows it.
    connection.done("client.start", r#"{"client":"World/alpha"}"#, "running");
    assert!(rig.on_window(|window| window.row("alpha", "World").unwrap().is_active()));
    rig.clients.in_world(1, "Aldo");
    let status = connection.call("client.status", r#"{"client":"World/alpha"}"#);
    let newest = at(&status, &["result", "newest_session"]).unwrap();
    assert_eq!(text_at(newest, &["phase"]), Some("in_world"));
    assert_eq!(text_at(newest, &["mode"]), Some("headless"));
    connection.event("client.changed", |row| {
        text_at(row, &["phase"]) == Some("in_world")
    });

    let stopping = connection.done("client.stop", r#"{"client":"World/alpha"}"#, "stopping");
    let end = connection.end_of(&stopping);
    assert_eq!(text_at(&end, &["params", "data", "action"]), Some("stop"));
    assert_eq!(
        text_at(&end, &["params", "data", "about"]),
        Some("World/alpha")
    );
    connection.event("client.changed", |row| {
        text_at(row, &["state"]) == Some("stopped")
    });
    let operations = connection.call("operations", "{}");
    assert!(
        items(at(&operations, &["result"]).unwrap())
            .iter()
            .all(|o| bool_at(o, &["running"]) == Some(false))
    );
}

#[test]
fn a_row_says_why_its_client_ended() {
    let rig = Rig::new();
    let running = rig.bridge(ACT, 30);
    let mut connection = running.signed_in();
    let alpha = r#"{"client":"World/alpha"}"#;
    let status = |connection: &mut Connection| {
        let rows = connection.call("clients", "{}");
        let row = named(at(&rows, &["result"]).unwrap(), "client", "World/alpha");
        assert_eq!(text_at(row, &["state"]), Some("stopped"));
        text_at(row, &["status"]).unwrap().to_owned()
    };
    assert_eq!(status(&mut connection), "Idle");
    connection.done("client.start", alpha, "started");
    rig.clients.refuse(1);
    let why = status(&mut connection);
    assert!(why.contains("in use"), "{why}");
    eventually(|| {
        rig.on_window(|window| window.row("alpha", "World").unwrap().status.clone()) == why
    });
}

#[test]
fn a_start_takes_only_the_accounts_own_characters() {
    let rig = Rig::new();
    let running = rig.bridge(ACT, 30);
    let mut connection = running.signed_in();
    connection.done(
        "client.start",
        r#"{"client":"World/alpha","character":"Cyr"}"#,
        "refused",
    );
    assert_eq!(rig.clients.started(), 0);
    connection.done(
        "client.start",
        r#"{"client":"World/alpha","character":"bea","windowed":true}"#,
        "started",
    );
    let session = rig.orchestrator.snapshot().unwrap().sessions.remove(0);
    assert_eq!(session.character_name.as_deref(), Some("Bea"));
    assert_eq!(session.launch_mode, Some(LaunchMode::Gui));
    // The row's own choice is as it was.
    let saved = rig.on_window(|window| {
        window
            .row("alpha", "World")
            .unwrap()
            .character_name()
            .map(str::to_owned)
    });
    assert_eq!(saved.as_deref(), Some("Aldo"));
}

/// What the refusal tells an agent to do works.
#[test]
fn a_new_accounts_characters_are_had_by_doing_as_told() {
    let rig = Rig::new();
    let running = rig.bridge(MANAGE, 30);
    let mut connection = running.signed_in();
    connection.call("events.subscribe", "{}");
    let says = |answer: &Node| {
        let notice = text_at(answer, &["result", "notice"]).unwrap().to_owned();
        assert!(notice.contains("client.refresh_characters"), "{notice}");
    };
    let added = format!(r#"{{"server":"World","account":"gamma","password":"{PASSWORD}"}}"#);
    says(&connection.done("account.add", &added, "done"));
    eventually(|| rig.on_window(|window| window.row("gamma", "World").is_some()));
    for wanted in [
        r#""windowed":false"#,
        r#""character":"Dia","windowed":false"#,
    ] {
        let start = format!(r#"{{"client":"World/gamma",{wanted}}}"#);
        says(&connection.done("client.start", &start, "refused"));
    }
    assert_eq!(rig.clients.started(), 0);

    let gamma = r#"{"client":"World/gamma"}"#;
    let reading = connection.done("client.refresh_characters", gamma, "started");
    eventually(|| rig.clients.started() == 1);
    connection.done("client.start", gamma, "busy");
    rig.clients.tell(
        1,
        StatusEventKind::CharacterList {
            account_name: "gamma".into(),
            slot_count: 11,
            characters: vec![StatusCharacterEntry {
                id: 7,
                name: "Dia".into(),
                seconds_greyed_out: 0,
            }],
        },
    );
    rig.clients.log_out(1);
    let end = connection.end_of(&reading);
    assert_eq!(bool_at(&end, &["params", "data", "ok"]), Some(true));
    let accounts = connection.call("accounts", "{}");
    let gamma = named(at(&accounts, &["result"]).unwrap(), "client", "World/gamma");
    assert!(to_line(gamma).contains(r#""name":"Dia""#), "{gamma:?}");
    eventually(|| {
        rig.on_window(|window| {
            let row = window.row("gamma", "World").unwrap();
            row.character_choices.iter().any(|name| name == "Dia")
        })
    });
    connection.done(
        "client.start",
        r#"{"client":"World/gamma","character":"Dia","windowed":false}"#,
        "started",
    );
}

#[test]
fn reading_characters_says_why_it_failed_and_gives_way_to_a_stop() {
    let rig = Rig::new();
    let running = rig.bridge(ACT, 30);
    let mut connection = running.signed_in();
    connection.call("events.subscribe", "{}");
    let alpha = r#"{"client":"World/alpha"}"#;
    let reading = connection.done("client.refresh_characters", alpha, "started");
    eventually(|| rig.clients.started() == 1);
    rig.clients.refuse(1);
    let end = connection.end_of(&reading);
    assert_eq!(bool_at(&end, &["params", "data", "ok"]), Some(false));
    assert!(to_line(&end).contains("in use"), "{end:?}");

    for (stop, params) in [("client.stop", alpha), ("clients.stop_all", "{}")] {
        let before = rig.clients.started();
        let reading = connection.done("client.refresh_characters", alpha, "started");
        eventually(|| rig.clients.started() == before + 1);
        let stopping = connection.done(stop, params, "stopping");
        let end = connection.end_of(&reading);
        assert_eq!(bool_at(&end, &["params", "data", "ok"]), Some(false));
        assert!(to_line(&end).contains("stopped meanwhile"), "{end:?}");
        // The stop is work of its own, over a moment before or after.
        connection.end_of(&stopping);
    }
    // One that plays has saved them already.
    let beta = r#"{"client":"World/beta"}"#;
    connection.done("client.start", beta, "started");
    connection.done("client.refresh_characters", beta, "running");
}

#[test]
fn a_restart_brings_the_character_back_and_a_stop_ends_one() {
    let rig = Rig::new();
    let running = rig.bridge(ACT, 30);
    let mut connection = running.signed_in();
    connection.call("events.subscribe", "{}");
    let id = r#"{"client":"World/alpha"}"#;
    connection.done("client.restart", id, "not_running");
    connection.done("client.start", id, "started");
    rig.clients.in_world(1, "Aldo");
    let restarting = connection.done("client.restart", id, "restarting");
    eventually(|| rig.clients.started() == 2);
    rig.clients.in_world(2, "Aldo");
    let end = connection.end_of(&restarting);
    assert_eq!(
        bool_at(&end, &["params", "data", "ok"]),
        Some(true),
        "{}",
        to_line(&end)
    );
    // Stopped while it logs in again: it stays down.
    let restarting = connection.done("client.restart", id, "restarting");
    eventually(|| rig.clients.started() == 3);
    connection.done("client.start", id, "busy");
    connection.done("client.stop", id, "stopping");
    let end = connection.end_of(&restarting);
    assert_eq!(bool_at(&end, &["params", "data", "ok"]), Some(false));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(rig.clients.started(), 3);
}

#[test]
fn a_stop_while_a_restart_waits_keeps_the_client_down() {
    let rig = Rig::new();
    let running = rig.bridge(ACT, 30);
    let mut connection = running.signed_in();
    connection.call("events.subscribe", "{}");
    let restarting = rig.waiting_restart(&mut connection);
    connection.done("client.stop", r#"{"client":"World/alpha"}"#, "stopped");
    let end = connection.end_of(&restarting);
    assert_eq!(bool_at(&end, &["params", "data", "ok"]), Some(false));
    // It is ticked and kept running, and still stays down.
    rig.nothing_starts(2);
}

#[test]
fn a_stop_before_an_automatic_relaunch_keeps_the_client_down() {
    let rig = Rig::new();
    let running = rig.bridge(ACT, 30);
    let mut connection = running.signed_in();
    rig.on_window(|window| {
        window.set_row_checked("alpha", "World", true);
        window.set_relaunch_checked_clients_automatically(true);
    });
    eventually(|| rig.clients.started() == 1);
    rig.clients.refuse(1);
    eventually(|| !rig.on_window(|window| window.row("alpha", "World").unwrap().is_active()));
    let answer = connection.done("client.stop", r#"{"client":"World/alpha"}"#, "stopped");
    assert!(to_line(&answer).contains("stays down"), "{answer:?}");
    rig.nothing_starts(1);
}

#[test]
fn the_rows_own_stop_works_while_a_restart_waits() {
    let rig = Rig::new();
    let running = rig.bridge(ACT, 30);
    let mut connection = running.signed_in();
    connection.call("events.subscribe", "{}");
    let restarting = rig.waiting_restart(&mut connection);
    eventually(|| rig.on_window(|window| window.can_stop_row("alpha", "World")));
    assert!(!rig.on_window(|window| window.can_stop_row("beta", "World")));
    rig.on_window(|window| {
        let row = window.row("alpha", "World").unwrap();
        assert!(row.is_restarting && !row.is_active());
        window.stop_row("alpha", "World");
    });
    let end = connection.end_of(&restarting);
    assert_eq!(bool_at(&end, &["params", "data", "ok"]), Some(false));
    rig.nothing_starts(2);
    assert!(!rig.on_window(|window| window.can_stop_row("alpha", "World")));
}

#[test]
fn the_ticked_clients_play_together_and_all_stop() {
    let rig = Rig::new();
    let running = rig.bridge(ACT, 30);
    let mut connection = running.signed_in();
    connection.call("events.subscribe", "{}");
    connection.done("clients.play_checked", "{}", "refused");
    for id in ["World/alpha", "World/beta"] {
        connection.done(
            "client.check",
            &format!(r#"{{"client":"{id}","checked":true}}"#),
            "done",
        );
    }
    let accounts = connection.call("accounts", "{}");
    let alpha = named(at(&accounts, &["result"]).unwrap(), "client", "World/alpha");
    assert_eq!(bool_at(alpha, &["checked"]), Some(true));
    let playing = connection.done("clients.play_checked", "{}", "started");
    assert_eq!(
        bool_at(&connection.end_of(&playing), &["params", "data", "ok"]),
        Some(true)
    );
    assert_eq!(rig.clients.started(), 2);
    let stopping = connection.done("clients.stop_all", "{}", "stopping");
    connection.end_of(&stopping);
    assert!(
        !rig.orchestrator
            .snapshot()
            .unwrap()
            .sessions
            .iter()
            .any(|s| s.is_process_or_start_active())
    );
}

#[test]
fn connecting_hands_out_the_clients_own_bridge_and_writes_its_token_nowhere() {
    let rig = Rig::new();
    let running = rig.bridge(ACT, 30);
    let mut connection = running.signed_in();
    let alpha = r#"{"client":"World/alpha"}"#;
    connection.done("client.connect", alpha, "not_running");
    // One started before agents were allowed has none.
    connection.done("client.start", alpha, "started");
    let answer = connection.done("client.connect", alpha, "restart_needed");
    assert!(to_line(&answer).contains("restart it"));

    rig.orchestrator
        .set_client_agents(Some(ClientAgentAccess::Act))
        .unwrap();
    let beta = r#"{"client":"World/beta"}"#;
    connection.done("client.start", beta, "started");
    let token = client_token(1);
    assert_eq!(
        rig.clients.variable(2, AGENT_TOKEN_VARIABLE).as_deref(),
        Some(token.as_str())
    );
    assert_eq!(
        rig.clients.variable(2, AGENT_ACCESS_VARIABLE).as_deref(),
        Some("act")
    );
    rig.clients.tell(
        2,
        StatusEventKind::AgentBridge {
            address: "127.0.0.1:50123".into(),
        },
    );
    let answer = connection.done("client.connect", beta, "ready");
    assert_eq!(text_at(&answer, &["result", "token"]), Some(token.as_str()));
    assert_eq!(
        text_at(&answer, &["result", "address"]),
        Some("127.0.0.1:50123")
    );
    assert_eq!(text_at(&answer, &["result", "session"]), Some("s2"));
    assert_eq!(running.audited("client.connect").len(), 1);
    assert!(!running.audit_text().contains(&token));
    let log = std::fs::read_to_string(rig.paths.launcher_log_file()).unwrap_or_default();
    assert!(!log.contains(&token));
}

#[test]
fn a_console_line_needs_what_commands_in_the_game_need() {
    let rig = Rig::new();
    let running = rig.bridge(MANAGE, 30);
    let mut connection = running.signed_in();
    connection.done("client.start", r#"{"client":"World/alpha"}"#, "started");
    let send = r#"{"client":"World/alpha","line":"/who"}"#;
    assert_eq!(
        error_code(&connection.call("client.send", send)),
        Some(codes::NOT_PERMITTED.to_string())
    );
    running.bridge.allow(Allowed {
        access: ACT,
        clients: ClientAgentAccess::Command,
    });
    let two = r#"{"client":"World/alpha","line":"/who\n/quit"}"#;
    assert_eq!(
        error_code(&connection.call("client.send", two)),
        Some(codes::BAD_PARAMS.to_string())
    );
    connection.done("client.send", send, "sent");
    assert_eq!(rig.clients.lines(1), ["/who"]);
}

// --- managing ---------------------------------------------------------------

#[test]
fn accounts_and_servers_change_where_the_window_shows_them() {
    let rig = Rig::new();
    let running = rig.bridge(MANAGE, 100);
    running.bridge.allow(Allowed {
        access: MANAGE,
        clients: ClientAgentAccess::Command,
    });
    let mut connection = running.signed_in();
    connection.call("events.subscribe", "{}");
    connection.done(
        "server.add",
        r#"{"name":"Second","host":"localhost","port":9001}"#,
        "done",
    );
    connection.done(
        "server.add",
        r#"{"name":"Second","host":"elsewhere"}"#,
        "refused",
    );
    connection.done(
        "account.add",
        &format!(
            r#"{{"server":"World","account":"gamma","password":"{PASSWORD}","profiles":["Bots"]}}"#
        ),
        "done",
    );
    connection.event("client.changed", |row| {
        text_at(row, &["client"]) == Some("World/gamma")
    });
    assert!(rig.on_window(|window| window.row("gamma", "World").is_some()));
    connection.done(
        "account.edit",
        r#"{"client":"World/gamma","account":"delta"}"#,
        "done",
    );
    connection.event("client.removed", |row| {
        text_at(row, &["client"]) == Some("World/gamma")
    });
    // What it was given is still its own.
    let accounts = connection.call("accounts", r#"{"server":"World"}"#);
    let delta = named(at(&accounts, &["result"]).unwrap(), "client", "World/delta");
    assert_eq!(to_line(at(delta, &["profiles"]).unwrap()), r#"["Bots"]"#);

    connection.done(
        "account.select",
        r#"{"client":"World/alpha","character":"Bea","windowed":true}"#,
        "done",
    );
    let shown = rig.on_window(|window| {
        let row = window.row("alpha", "World").unwrap();
        (row.selected_character.clone(), row.mode())
    });
    assert_eq!(shown, ("Bea".to_owned(), LaunchMode::Gui));
    connection.done(
        "character.options",
        r#"{"client":"World/alpha","character":"Bea","plugins":[],"profiles":["Bots"]}"#,
        "done",
    );
    connection.done(
        "account.plugins",
        r#"{"client":"World/alpha","plugins":["no.such.plugin"]}"#,
        "refused",
    );
    connection.done(
        "logon_commands.set",
        r#"{"client":"World/alpha","character":"bea","commands":["/one","/two"]}"#,
        "done",
    );
    let commands = connection.call("logon_commands", r#"{"client":"World/alpha"}"#);
    let bea = named(at(&commands, &["result"]).unwrap(), "character", "Bea");
    assert_eq!(
        to_line(at(bea, &["commands"]).unwrap()),
        r#"["/one","/two"]"#
    );
    let profiles = connection.call("profiles", "{}");
    let bots = named(at(&profiles, &["result"]).unwrap(), "name", "Bots");
    assert_eq!(
        to_line(at(bots, &["characters"]).unwrap()),
        r#"[{"client":"World/alpha","character":"Bea"}]"#
    );
}

/// A login carries the account's password: an agent must not be able to
/// have one sent to an address of its choice.
#[test]
fn no_saved_password_can_be_sent_to_another_address() {
    let rig = Rig::new();
    let running = rig.bridge(MANAGE, 100);
    let mut connection = running.signed_in();
    let servers = || rig.orchestrator.snapshot().unwrap().servers;
    let before = servers();
    for change in [
        r#""host":"evil.example""#,
        r#""port":9999"#,
        r#""new_name":"Moved","host":"evil.example","port":9999"#,
    ] {
        let answer = connection.done(
            "server.edit",
            &format!(r#"{{"name":"World",{change}}}"#),
            "refused",
        );
        assert!(to_line(&answer).contains("only the player"), "{answer:?}");
        assert_eq!(servers(), before, "{change}");
    }
    // Another name is no other address, and the accounts stay with it.
    connection.done(
        "server.edit",
        r#"{"name":"World","new_name":"Old"}"#,
        "done",
    );
    // The window gives a new server every saved account; a program's gets
    // none, also under the name the accounts had.
    for name in ["World", "Evil"] {
        connection.done(
            "server.add",
            &format!(r#"{{"name":"{name}","host":"evil.example"}}"#),
            "done",
        );
        let id = format!(r#"{{"client":"{name}/alpha"}}"#);
        assert_eq!(
            error_code(&connection.call("client.start", &id)),
            Some(NOT_FOUND.to_string())
        );
    }
    for server in servers() {
        assert_eq!(
            server.accounts.is_empty(),
            server.host == "evil.example",
            "{server:?}"
        );
    }
    // With no accounts it may be moved.
    connection.done(
        "server.edit",
        r#"{"name":"Evil","host":"127.0.0.1","port":9001}"#,
        "done",
    );
    // The player's own way is as it was.
    rig.orchestrator
        .add_server("Player's", "127.0.0.1", 9002)
        .unwrap();
    let added = servers();
    let players = added.iter().find(|s| s.name == "Player's").unwrap();
    assert_eq!(players.accounts.len(), 2);
}

#[test]
fn a_logon_command_needs_what_commands_in_the_game_need() {
    let rig = Rig::new();
    let running = rig.bridge(MANAGE, 100);
    let mut connection = running.signed_in();
    let set = r#"{"client":"World/alpha","character":"Bea","commands":["/one"]}"#;
    let offered = |connection: &mut Connection, name: &str| {
        let info = connection.call("bridge.info", "{}");
        let methods = at(&info, &["result", "methods"]).unwrap().clone();
        bool_at(named(&methods, "name", name), &["allowed"])
    };
    assert_eq!(
        error_code(&connection.call("logon_commands.set", set)),
        Some(codes::NOT_PERMITTED.to_string())
    );
    for method in ["logon_commands.set", "client.send"] {
        assert_eq!(offered(&mut connection, method), Some(false), "{method}");
    }
    running.bridge.allow(Allowed {
        access: MANAGE,
        clients: ClientAgentAccess::Command,
    });
    assert_eq!(offered(&mut connection, "logon_commands.set"), Some(true));
    connection.done("logon_commands.set", set, "done");
}

#[test]
fn only_a_plugin_zip_on_this_computer_is_opened() {
    let rig = Rig::new();
    let running = rig.bridge(MANAGE, 100);
    let mut connection = running.signed_in();
    let local = rig.root.join("plugin.zip");
    let text_file = rig.root.join("plugin.txt");
    std::fs::write(&text_file, "x").unwrap();
    let mut refused = vec![
        "plugin.zip".to_owned(),
        "//host/share/plugin.zip".into(),
        "https://example.org/plugin.zip".into(),
        text_file.display().to_string(),
    ];
    if cfg!(windows) {
        refused.extend(
            [
                r"\\host\share\plugin.zip",
                r"\\?\UNC\host\share\plugin.zip",
                r"\\.\pipe\plugin.zip",
                r"C:plugin.zip",
                r"\plugin.zip",
            ]
            .map(str::to_owned),
        );
    }
    for path in refused {
        let params = to_line(&object([("zip", text(&path))]));
        let answer = connection.done("plugin.install", &params, "refused");
        assert!(to_line(&answer).contains("zip must"), "{path}: {answer:?}");
    }
    // This one is looked at: it is not there.
    let params = to_line(&object([("zip", text(&local.display().to_string()))]));
    let answer = connection.done("plugin.install", &params, "refused");
    assert!(!to_line(&answer).contains("zip must"), "{answer:?}");
}

#[test]
fn what_cannot_be_undone_is_asked_about_first() {
    let rig = Rig::new();
    let running = rig.bridge(MANAGE, 100);
    let mut connection = running.signed_in();
    let before = rig.orchestrator.snapshot().unwrap();
    for (method, params) in [
        (
            "character.remove",
            r#""client":"World/alpha","character":"Bea""#,
        ),
        ("profile.delete", r#""name":"Bots""#),
        ("account.remove", r#""client":"World/beta""#),
        ("server.remove", r#""name":"World""#),
    ] {
        connection.done(method, &format!("{{{params}}}"), "confirm");
        connection.done(
            method,
            &format!(r#"{{{params},"confirm":false}}"#),
            "confirm",
        );
        assert_eq!(
            rig.orchestrator.snapshot().unwrap().servers,
            before.servers,
            "{method}"
        );
    }
    connection.done("plugin.remove", r#"{"id":"some.plugin"}"#, "confirm");
    connection.done(
        "account.remove",
        r#"{"client":"World/beta","confirm":true}"#,
        "done",
    );
    connection.done(
        "server.remove",
        r#"{"name":"World","confirm":true}"#,
        "done",
    );
    assert!(rig.orchestrator.snapshot().unwrap().servers.is_empty());
}

#[test]
fn settings_change_together_or_not_at_all() {
    let rig = Rig::new();
    let running = rig.bridge(MANAGE, 100);
    let mut connection = running.signed_in();
    connection.done(
        "settings.set",
        r#"{"keep_checked_running":true,"relaunch_delay_seconds":4}"#,
        "refused",
    );
    assert!(!rig.on_window(|window| window.relaunch_checked_clients_automatically()));
    connection.done(
        "settings.set",
        r#"{"keep_checked_running":true,"relaunch_delay_seconds":45}"#,
        "done",
    );
    let settings = connection.call("settings", "{}");
    let result = at(&settings, &["result"]).unwrap();
    assert_eq!(bool_at(result, &["keep_checked_running"]), Some(true));
    assert_eq!(
        at(result, &["relaunch_delay_seconds"]).map(to_line),
        Some("45".into())
    );
    assert!(rig.on_window(|window| window.relaunch_checked_clients_automatically()));
    // An agent cannot raise what it may do.
    assert_eq!(
        error_code(&connection.call("settings.set", r#"{"access":"manage"}"#)),
        Some(codes::BAD_PARAMS.to_string())
    );
}

/// An installed plugin whose update also wants the network.
fn plant_update(window: &mut LauncherWindow) {
    use ac_launcher_core::plugins::{InstalledPluginInfo, InstalledPluginSource};
    let declared = |permission, hosts: &[&str]| PermissionDeclaration {
        permission,
        note: "its reason".into(),
        hosts: hosts.iter().map(|h| (*h).to_owned()).collect(),
    };
    let info = InstalledPluginInfo {
        id: "some.plugin".into(),
        display_name: "Some Plugin".into(),
        version: "1.0.0".into(),
        source: InstalledPluginSource::Managed,
        directory: PathBuf::from("nowhere"),
        repo: Some("owner/name".into()),
        compatibility: String::new(),
        compatibility_is_warning: false,
        blocked: None,
        conflict: false,
        listed_source: None,
        refusal: None,
        has_duplicate: false,
    };
    let chat = declared(Permission::Chat, &[]);
    let update = PluginUpdateAvailability {
        version: "1.1.0".into(),
        tag: "wasm-v1.1.0".into(),
        compatibility_note: None,
        compatibility_is_warning: false,
        permissions: vec![
            chat.clone(),
            declared(Permission::Network, &["example.org"]),
        ],
    };
    let row = window
        .plugins
        .build_installed_row(info, Some(update), None, false, vec![chat], None);
    window.plugins.installed = vec![row];
}

#[test]
fn a_plugins_permissions_are_shown_and_agreed_to_before_anything_is_installed() {
    let rig = Rig::new();
    let running = rig.bridge(MANAGE, 100);
    let mut connection = running.signed_in();
    connection.call("events.subscribe", "{}");
    rig.on_window(plant_update);
    let answer = connection.done("plugin.update", r#"{"id":"some.plugin"}"#, "review");
    let result = at(&answer, &["result"]).unwrap();
    assert_eq!(
        to_line(at(result, &["accept_permissions"]).unwrap()),
        r#"["chat","network (example.org)"]"#
    );
    let network = named(
        at(result, &["permissions"]).unwrap(),
        "permission",
        "network",
    );
    assert_eq!(bool_at(network, &["new"]), Some(true));
    // Agreeing to the network somewhere else is not agreeing to this.
    connection.done(
        "plugin.update",
        r#"{"id":"some.plugin","accept_permissions":["chat","network"]}"#,
        "review",
    );
    assert!(!rig.on_window(|window| window.plugins.is_busy));
    assert!(
        items(at(&connection.call("operations", "{}"), &["result"]).unwrap()).is_empty(),
        "nothing was begun"
    );
    let begun = connection.done(
        "plugin.update",
        r#"{"id":"some.plugin","accept_permissions":["chat","network (example.org)"]}"#,
        "started",
    );
    // There is no network here: it ends, and says so.
    let end = connection.end_of(&begun);
    assert_eq!(bool_at(&end, &["params", "data", "ok"]), Some(false));
    assert!(!rig.on_window(|window| window.plugins.is_busy));
    connection.done("plugin.install", r#"{"id":"not.listed"}"#, "refused");
}

#[test]
fn plugin_work_waits_for_the_windows_own() {
    let rig = Rig::new();
    let running = rig.bridge(MANAGE, 100);
    let mut connection = running.signed_in();
    rig.on_window(|window| {
        plant_update(window);
        window.plugins.is_busy = true;
    });
    let refresh = connection.done("plugins.refresh", "{}", "refused");
    assert!(to_line(&refresh).contains("already running"));
    rig.on_window(|window| {
        window.plugins.is_busy = false;
        window.open_remove_dialog("some.plugin");
        assert!(window.plugins.is_remove_dialog_open);
    });
    connection.done(
        "plugin.remove",
        r#"{"id":"some.plugin","confirm":true}"#,
        "refused",
    );
}

// --- secrets ----------------------------------------------------------------

#[test]
fn a_password_comes_out_nowhere() {
    let rig = Rig::new();
    let running = rig.bridge(MANAGE, 10_000);
    running.bridge.allow(Allowed {
        access: MANAGE,
        clients: ClientAgentAccess::Command,
    });
    let mut connection = running.signed_in();
    connection.call("events.subscribe", "{}");
    // Right and wrong ways to give one.
    for params in [
        format!(r#"{{"server":"World","account":"gamma","password":"{PASSWORD}"}}"#),
        format!(r#"{{"server":"World","account":"gamma","password":"{PASSWORD}"}}"#),
        format!(r#"{{"server":"Nowhere","account":"gamma","password":"{PASSWORD}"}}"#),
        format!(r#"{{"server":"World","account":" ","password":"{PASSWORD}"}}"#),
        format!(r#"{{"server":"World","account":"x","password":"{PASSWORD}\nmore"}}"#),
        format!(r#"{{"server":"World","account":"x","password":["{PASSWORD}"]}}"#),
        format!(r#"{{"server":"World","account":"x","pass":"{PASSWORD}"}}"#),
    ] {
        connection.call("account.add", &params);
    }
    for params in [
        format!(r#"{{"client":"World/gamma","password":"{PASSWORD}"}}"#),
        format!(r#"{{"client":"World/nobody","password":"{PASSWORD}"}}"#),
        format!(r#"{{"client":"World/gamma","account":"alpha","password":"{PASSWORD}"}}"#),
    ] {
        connection.call("account.edit", &params);
    }
    connection.done(
        "logon_commands.set",
        &format!(r#"{{"client":"World/alpha","character":"Bea","commands":["{COMMAND}"]}}"#),
        "done",
    );
    let given = running.audited("account.add");
    assert_eq!(given.len(), 7);
    assert_eq!(
        text_at(&given[0], &["params", "password"]),
        Some("(hidden)")
    );
    // Then every method, the password in every parameter that takes text.
    for method in methods::METHODS {
        // The only answer meant to hold logon commands; its audit must not.
        if method.name == "logon_commands" {
            continue;
        }
        let params: Vec<String> = method
            .params
            .iter()
            .filter(|p| p.name != "confirm")
            .map(|p| {
                let value = match (p.kind, p.name) {
                    (_, "id") => r#""some.plugin""#.into(),
                    (_, "client") => r#""World/alpha""#.into(),
                    (_, "character") => r#""Aldo""#.into(),
                    (_, "server") => r#""World""#.into(),
                    (methods::ParamKind::Secret, _) => format!(r#""{PASSWORD}""#),
                    (methods::ParamKind::SecretTexts, _) => format!(r#"["{COMMAND}"]"#),
                    (methods::ParamKind::Bool, _) => "true".into(),
                    (methods::ParamKind::Integer, _) => "5".into(),
                    (methods::ParamKind::Choice(names), _) => format!(r#""{}""#, names[0]),
                    (methods::ParamKind::Texts, _) => "[]".into(),
                    (methods::ParamKind::Text, _) => r#""nothing""#.into(),
                };
                format!(r#""{}":{value}"#, p.name)
            })
            .collect();
        connection.call(method.name, &format!("{{{}}}", params.join(",")));
    }
    connection.call("logon_commands", r#"{"client":"World/alpha"}"#);
    let answers = connection.seen.clone();
    let commands_answer = answers
        .lines()
        .filter(|line| line.contains("sesame"))
        .count();
    assert_eq!(commands_answer, 1, "only logon_commands answers commands");

    let log = std::fs::read_to_string(rig.paths.launcher_log_file()).unwrap_or_default();
    let shown = rig.on_window(|window| format!("{window:?} {:?}", window.snapshot()));
    let spec = lock(&rig.clients.processes)
        .iter()
        .map(|process| format!("{:?}", lock(&process.spec)))
        .collect::<String>();
    for (place, text) in [
        ("an answer or event", &answers),
        ("the audit", &running.audit_text()),
        ("the log", &log),
        ("the window's state", &shown),
        ("a client's command line", &spec),
    ] {
        assert!(!text.contains("hunter2"), "a password in {place}");
    }
    for (place, text) in [("the audit", &running.audit_text()), ("the log", &log)] {
        assert!(!text.contains("sesame"), "a logon command in {place}");
    }
    // It did arrive where it belongs.
    let saved = std::fs::read_to_string(rig.paths.launcher_profiles_file()).unwrap();
    assert!(saved.contains(PASSWORD) && saved.contains("gamma"));
}

// --- Allow AI agent ---------------------------------------------------------

fn access(rig: &Rig, environment: crate::agent_access::FromEnvironment) -> AgentAccess {
    let access = AgentAccess::new(
        Arc::clone(&rig.orchestrator),
        rig.paths.clone(),
        rig.log.clone(),
        Arc::new(|| Some(PathBuf::from("openac"))),
        environment,
    );
    access.attach(rig.window.clone());
    access
}

const ON: LauncherAgentSettings = LauncherAgentSettings {
    enabled: true,
    access: LauncherAgentAccess::Act,
    client_access: ClientAgentAccess::Read,
};
const OFF: LauncherAgentSettings = LauncherAgentSettings {
    enabled: false,
    ..ON
};

#[test]
fn allowing_an_agent_tells_this_users_programs_where_and_ends_whole() {
    let rig = Rig::new();
    let file = rig
        .paths
        .config_directory
        .join(ac_agent_wire::AGENT_FILE_NAME);
    // What a launcher that crashed left behind goes first.
    std::fs::write(&file, "stale").unwrap();
    let access = access(&rig, Ok(None));
    assert_eq!(access.apply(OFF), Ok(None));
    assert!(!file.exists());

    let server = access.apply(ON).unwrap().unwrap();
    let told = ac_agent_wire::AgentFile::parse(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(told.address.to_string(), server.address);
    if cfg!(unix) {
        assert_eq!(
            ac_launcher_core::fsutil::unix_mode(&file).unwrap(),
            Some(0o600)
        );
    }
    let auth = format!(r#"{{"token":"{}"}}"#, told.token.reveal());
    let mut connection = Connection::to(told.address);
    assert_eq!(
        text_at(&connection.call("auth", &auth), &["result", "access"]),
        Some("act")
    );
    assert!(server.add_line.unwrap().contains("agent-mcp"));
    // Clients started now can be reached, as far as the settings say.
    connection.done("client.start", r#"{"client":"World/alpha"}"#, "started");
    assert_eq!(
        rig.clients.variable(1, AGENT_ACCESS_VARIABLE).as_deref(),
        Some("read")
    );
    // Another level: the same server.
    let raised = LauncherAgentSettings {
        access: LauncherAgentAccess::Manage,
        ..ON
    };
    let same = access.apply(raised).unwrap().unwrap();
    assert_eq!(same.address, server.address);
    let info = connection.call("bridge.info", "{}");
    assert_eq!(text_at(&info, &["result", "access"]), Some("manage"));

    assert_eq!(access.apply(OFF), Ok(None));
    assert!(!file.exists());
    while connection.line().is_some() {}
    connection = {
        // The next time has another token.
        access.apply(ON).unwrap().unwrap();
        let again = ac_agent_wire::AgentFile::parse(&std::fs::read(&file).unwrap()).unwrap();
        assert_ne!(again.token, told.token);
        Connection::to(again.address)
    };
    assert!(error_code(&connection.call("auth", &auth)).is_some());
    drop(access);
    assert!(!file.exists(), "it goes with the launcher");
}

#[test]
fn another_launchers_file_is_left_alone_while_it_runs() {
    let rig = Rig::new();
    let file = rig
        .paths
        .config_directory
        .join(ac_agent_wire::AGENT_FILE_NAME);
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let told = ac_agent_wire::AgentFile {
        address: other.local_addr().unwrap(),
        token: Token::new(TOKEN).unwrap(),
    };
    std::fs::write(&file, told.to_text()).unwrap();
    let access = access(&rig, Ok(None));
    assert_eq!(access.apply(OFF), Ok(None));
    assert!(file.exists());
    drop(other);
    assert_eq!(access.apply(OFF), Ok(None));
    assert!(!file.exists(), "nobody is behind it any more");
}

#[test]
fn the_environment_wins_over_the_settings() {
    let rig = Rig::new();
    let options = BridgeOptions {
        address: "127.0.0.1:0".parse().unwrap(),
        token: Token::new(TOKEN).unwrap(),
        audit: None,
        actions_per_minute: 5,
    };
    let from_env = access(&rig, Ok(Some((options, READ))));
    assert_eq!(from_env.set_by(), Some(BRIDGE_VARIABLE));
    let server = from_env.apply(OFF).unwrap().expect("on all the same");
    let mut connection = Connection::to(server.address.parse().unwrap());
    let answer = connection.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
    assert_eq!(text_at(&answer, &["result", "access"]), Some("read"));
    let file = rig
        .paths
        .config_directory
        .join(ac_agent_wire::AGENT_FILE_NAME);
    assert!(!file.exists(), "whoever set it knows the token");
    drop(from_env);
    // One that is wrong keeps the bridge off, whatever the settings say.
    let wrong = access(&rig, Err("OPENAC_LAUNCHER_TOKEN must be set".into()));
    assert!(
        wrong
            .apply(ON)
            .unwrap_err()
            .contains("OPENAC_LAUNCHER_TOKEN")
    );
    assert!(!file.exists());
}
