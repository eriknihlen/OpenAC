//! The launcher bridge over a real loopback socket, with a stand-in for the
//! launcher's orchestration that keeps a small client table.

use super::*;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::atomic::AtomicU32;

use ac_launcher_core::orchestration::{
    LauncherAccountSnapshot, LauncherCharacterSnapshot, LauncherPlatformCapabilities,
    LauncherServerSnapshot, LauncherSessionWindow,
};

const TOKEN: &str = "a-launcher-token-long-enough-42";
/// Planted in every place a secret could leak from: the server's host, the
/// logon commands, a parameter an agent sends.
const SECRET: &str = "SECRET-hunter2";

fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    move |name| map.get(name).cloned()
}

// --- options --------------------------------------------------------------

#[test]
fn the_bridge_is_off_unless_an_address_is_set() {
    assert_eq!(BridgeOptions::from_env(env(&[]), None), Ok(None));
    assert_eq!(
        BridgeOptions::from_env(env(&[(TOKEN_VARIABLE, TOKEN)]), None),
        Ok(None)
    );
    assert_eq!(
        BridgeOptions::from_env(env(&[(BRIDGE_VARIABLE, "  ")]), None),
        Ok(None)
    );
}

#[test]
fn the_bridge_listens_on_this_computer_only() {
    for address in [
        "0.0.0.0:47900",
        "192.168.1.5:47900",
        "[::]:47900",
        "example.org:1",
        "localhost:notaport",
        "70000",
    ] {
        let error = BridgeOptions::from_env(
            env(&[(BRIDGE_VARIABLE, address), (TOKEN_VARIABLE, TOKEN)]),
            None,
        )
        .unwrap_err();
        assert!(error.contains(BRIDGE_VARIABLE), "{address}: {error}");
    }
    for (address, expected) in [
        ("47900", "127.0.0.1:47900"),
        ("localhost:47901", "127.0.0.1:47901"),
        ("127.0.0.1:47902", "127.0.0.1:47902"),
        ("[::1]:47903", "[::1]:47903"),
    ] {
        let options = BridgeOptions::from_env(
            env(&[(BRIDGE_VARIABLE, address), (TOKEN_VARIABLE, TOKEN)]),
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(options.address.to_string(), expected);
    }
}

#[test]
fn a_long_token_is_required_and_never_shown() {
    let short = BridgeOptions::from_env(
        env(&[(BRIDGE_VARIABLE, "47900"), (TOKEN_VARIABLE, "too-short")]),
        None,
    );
    assert!(short.unwrap_err().contains(TOKEN_VARIABLE));
    assert!(BridgeOptions::from_env(env(&[(BRIDGE_VARIABLE, "47900")]), None).is_err());
    let options = BridgeOptions::from_env(
        env(&[(BRIDGE_VARIABLE, "47900"), (TOKEN_VARIABLE, TOKEN)]),
        None,
    )
    .unwrap()
    .unwrap();
    assert!(!format!("{options:?}").contains(TOKEN));
    assert_eq!(TOKEN_VARIABLE, "OPENAC_LAUNCHER_TOKEN");
}

#[test]
fn defaults_are_read_access_thirty_actions_and_the_audit_in_the_log_folder() {
    let logs = PathBuf::from("logs-folder");
    let options = BridgeOptions::from_env(
        env(&[(BRIDGE_VARIABLE, "47900"), (TOKEN_VARIABLE, TOKEN)]),
        Some(logs.clone()),
    )
    .unwrap()
    .unwrap();
    assert_eq!(options.access, Access::Read);
    assert_eq!(options.actions_per_minute, 30);
    assert_eq!(options.audit, Some(logs.join(DEFAULT_AUDIT_FILE)));
    let options = BridgeOptions::from_env(
        env(&[
            (BRIDGE_VARIABLE, "47900"),
            (TOKEN_VARIABLE, TOKEN),
            (ACCESS_VARIABLE, " ACT "),
            (BUDGET_VARIABLE, "5"),
            (AUDIT_VARIABLE, "elsewhere.jsonl"),
        ]),
        Some(logs),
    )
    .unwrap()
    .unwrap();
    assert_eq!(options.access, Access::Act);
    assert_eq!(options.actions_per_minute, 5);
    assert_eq!(options.audit, Some(PathBuf::from("elsewhere.jsonl")));
}

#[test]
fn wrong_settings_keep_the_bridge_off_and_say_which() {
    for (name, value) in [
        (ACCESS_VARIABLE, "command"),
        (ACCESS_VARIABLE, "write"),
        (BUDGET_VARIABLE, "0"),
        (BUDGET_VARIABLE, "-3"),
        (BUDGET_VARIABLE, "lots"),
    ] {
        let error = BridgeOptions::from_env(
            env(&[
                (BRIDGE_VARIABLE, "47900"),
                (TOKEN_VARIABLE, TOKEN),
                (name, value),
            ]),
            None,
        )
        .unwrap_err();
        assert!(error.contains(name), "{name}={value}: {error}");
    }
}

// --- a stand-in for the launcher ------------------------------------------

/// One launch the stand-in saw: server, account, character, mode.
type Launch = (String, String, String, LaunchMode);

struct FakeFleet {
    state: Mutex<LauncherStateSnapshot>,
    capability: Mutex<LauncherCapability>,
    launches: Mutex<Vec<Launch>>,
    stops: Mutex<Vec<(String, Duration)>>,
    windows: Mutex<Vec<(String, bool)>>,
    listeners: Mutex<Vec<StateChangedListener>>,
    /// While set, a stop waits for a message (a slow logout).
    stop_gate: Mutex<Option<Receiver<()>>>,
}

fn character(account: &str, name: &str) -> LauncherCharacterSnapshot {
    LauncherCharacterSnapshot {
        server_name: "World".into(),
        account_name: account.into(),
        name: name.into(),
        id: None,
        launch_mode: LaunchMode::Headless,
        plugins: Vec::new(),
        login_commands: vec![format!("/tell someone {SECRET}")],
        profiles: Vec::new(),
        has_running_session: false,
        session_status: "Not running".into(),
        has_own_plugins: false,
    }
}

fn account(name: &str, characters: &[&str], mode: LaunchMode) -> LauncherAccountSnapshot {
    LauncherAccountSnapshot {
        server_name: "World".into(),
        account_name: name.into(),
        characters: characters.iter().map(|c| character(name, c)).collect(),
        has_running_activity: false,
        activity_status: "Idle".into(),
        selected_character: characters.first().map(|c| (*c).to_owned()),
        selected_launch_mode: Some(mode),
        plugins: Vec::new(),
        profiles: Vec::new(),
        login_commands: vec![format!("/say {SECRET}")],
    }
}

fn session(id: &str, account: &str, character: &str, windowed: bool) -> LauncherSessionSnapshot {
    LauncherSessionSnapshot {
        session_id: id.into(),
        kind: LauncherActivityKind::Play,
        server_name: "World".into(),
        account_name: account.into(),
        character_name: Some(character.into()),
        launch_mode: Some(if windowed {
            LaunchMode::Gui
        } else {
            LaunchMode::Headless
        }),
        state: LauncherActivityState::InWorld,
        status: "In world".into(),
        exit_code: None,
        ending: None,
        error: None,
        created_at: UNIX_EPOCH + Duration::from_secs(1_000),
        exit_reason: None,
        exited_gracefully: false,
        server_message: None,
        account_in_use: false,
        stop: None,
        not_responding: false,
        plugin_notice: None,
        has_live_process: Some(true),
        startup_in_flight: false,
        window: LauncherSessionWindow {
            is_open: windowed,
            switching_to: None,
            error: None,
        },
    }
}

/// `alpha` is stopped (Aldo, Bea; saved headless); `beta` runs Cyr with a
/// window.
fn fleet() -> Arc<FakeFleet> {
    let mut beta = account("beta", &["Cyr"], LaunchMode::Gui);
    beta.has_running_activity = true;
    Arc::new(FakeFleet {
        state: Mutex::new(LauncherStateSnapshot {
            servers: vec![LauncherServerSnapshot {
                name: "World".into(),
                host: format!("{SECRET}.example"),
                port: 9000,
                accounts: vec![
                    account("alpha", &["Aldo", "Bea"], LaunchMode::Headless),
                    beta,
                ],
            }],
            sessions: vec![session("s-beta", "beta", "Cyr", true)],
            platform: LauncherPlatformCapabilities::for_operating_system(true, false, false),
            is_installation_ready: true,
            installation_status: "ready".into(),
            show_beta_plugins: false,
            profiles: Vec::new(),
        }),
        capability: Mutex::new(LauncherCapability::AVAILABLE),
        launches: Mutex::default(),
        stops: Mutex::default(),
        windows: Mutex::default(),
        listeners: Mutex::default(),
        stop_gate: Mutex::new(None),
    })
}

impl FakeFleet {
    fn changed(&self) {
        let listeners = self.listeners.lock().unwrap().clone();
        for listener in listeners {
            listener();
        }
    }

    fn set_activity(state: &mut LauncherStateSnapshot, account: &str, active: bool) {
        for a in &mut state.servers[0].accounts {
            if a.account_name == account {
                a.has_running_activity = active;
            }
        }
    }
}

impl Fleet for FakeFleet {
    fn refresh(&self) {}
    fn snapshot(&self) -> Result<LauncherStateSnapshot, OrchestratorError> {
        Ok(self.state.lock().unwrap().clone())
    }
    fn capability(
        &self,
        _server: &str,
        _account: &str,
        _mode: LaunchMode,
    ) -> Result<LauncherCapability, OrchestratorError> {
        Ok(self.capability.lock().unwrap().clone())
    }
    fn launch(
        &self,
        server: &str,
        account: &str,
        character: &str,
        mode: LaunchMode,
        _cancel: &CancelToken,
    ) -> Result<LauncherSessionSnapshot, OrchestratorError> {
        let mut launches = self.launches.lock().unwrap();
        launches.push((server.into(), account.into(), character.into(), mode));
        let started = session(
            &format!("s-{account}-{}", launches.len()),
            account,
            character,
            mode == LaunchMode::Gui,
        );
        {
            let mut state = self.state.lock().unwrap();
            state.sessions.insert(0, started.clone());
            Self::set_activity(&mut state, account, true);
        }
        self.changed();
        Ok(started)
    }
    fn stop(
        &self,
        session_id: &str,
        timeout: Duration,
        _cancel: &CancelToken,
    ) -> Result<(), OrchestratorError> {
        if let Some(gate) = self.stop_gate.lock().unwrap().take() {
            let _ = gate.recv_timeout(Duration::from_secs(10));
        }
        self.stops
            .lock()
            .unwrap()
            .push((session_id.into(), timeout));
        {
            let mut state = self.state.lock().unwrap();
            let mut account = None;
            for s in &mut state.sessions {
                if s.session_id == session_id {
                    s.state = LauncherActivityState::Exited;
                    s.has_live_process = Some(false);
                    s.exit_code = Some(0);
                    s.exited_gracefully = true;
                    s.stop = Some(LauncherSessionStop::Requested);
                    account = Some(s.account_name.clone());
                }
            }
            if let Some(account) = account {
                Self::set_activity(&mut state, &account, false);
            }
        }
        self.changed();
        Ok(())
    }
    fn set_window(&self, session_id: &str, open: bool) -> Result<(), OrchestratorError> {
        self.windows.lock().unwrap().push((session_id.into(), open));
        for s in &mut self.state.lock().unwrap().sessions {
            if s.session_id == session_id {
                s.window.switching_to = Some(open);
            }
        }
        self.changed();
        Ok(())
    }
    fn subscribe(&self, listener: StateChangedListener) {
        self.listeners.lock().unwrap().push(listener);
    }
}

// --- a running bridge -----------------------------------------------------

struct Running {
    fleet: Arc<FakeFleet>,
    address: SocketAddr,
    audit: PathBuf,
}

fn scratch_audit() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let folder = std::env::temp_dir().join(format!(
        "openac-launcher-bridge-test-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst),
        now_ms()
    ));
    folder.join(DEFAULT_AUDIT_FILE)
}

fn running(access: Access, actions_per_minute: u32) -> Running {
    let fleet = fleet();
    let audit = scratch_audit();
    let options = BridgeOptions {
        address: "127.0.0.1:0".parse().unwrap(),
        token: TOKEN.into(),
        access,
        audit: Some(audit.clone()),
        actions_per_minute,
    };
    let as_fleet: Arc<dyn Fleet> = Arc::clone(&fleet) as Arc<dyn Fleet>;
    let bridge = start(options, as_fleet, Arc::new(|_: &str| {})).unwrap();
    Running {
        fleet,
        address: bridge.address,
        audit,
    }
}

impl Running {
    fn audit_text(&self) -> String {
        std::fs::read_to_string(&self.audit).unwrap_or_default()
    }

    fn audit_lines(&self) -> Vec<Node> {
        self.audit_text()
            .lines()
            .map(|line| json::parse(line.as_bytes()).unwrap())
            .collect()
    }

    fn connect(&self) -> Connection {
        let stream = TcpStream::connect(self.address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Connection {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
            next: 0,
            events: Vec::new(),
            seen: String::new(),
        }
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
    fn send(&mut self, line: &str) {
        self.writer.write_all(line.as_bytes()).unwrap();
        self.writer.write_all(b"\n").unwrap();
    }

    /// The next line, `None` once the bridge closed the connection.
    fn line(&mut self) -> Option<Node> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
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

fn client<'a>(clients: &'a Node, id: &str) -> &'a Node {
    items(clients)
        .iter()
        .find(|c| text_at(c, &["id"]) == Some(id))
        .unwrap()
}

/// Waits until `check` holds (a background action ending).
fn eventually(check: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// --- the server -----------------------------------------------------------

#[test]
fn nothing_is_answered_before_the_token_and_three_wrong_ones_close() {
    let bridge = running(Access::Act, 30);
    let mut connection = bridge.connect();
    let answer = connection.call("clients", "{}");
    assert_eq!(
        error_code(&answer),
        Some(codes::NOT_AUTHENTICATED.to_string())
    );
    let answer = connection.call("auth", r#"{"token":"wrong-token-wrong-token-wrong"}"#);
    assert_eq!(
        error_code(&answer),
        Some(codes::NOT_AUTHENTICATED.to_string())
    );
    // That was the third: the bridge answers, then closes.
    connection.send(r#"{"jsonrpc":"2.0","id":9,"method":"auth","params":{"token":"x"}}"#);
    assert!(connection.line().is_some());
    assert!(connection.line().is_none(), "closed after three failures");

    let mut fresh = bridge.connect();
    let answer = fresh.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
    assert_eq!(text_at(&answer, &["result", "access"]), Some("act"));
    assert!(!bridge.audit_text().contains(TOKEN));
    assert!(bridge.audit_text().contains("authentication refused"));
}

#[test]
fn malformed_requests_get_protocol_errors() {
    let bridge = running(Access::Act, 30);
    let mut connection = bridge.signed_in();
    connection.send("not json");
    let answer = connection.line().unwrap();
    assert_eq!(error_code(&answer), Some(codes::PARSE_ERROR.to_string()));
    connection.send(r#"{"id":1,"method":"clients"}"#);
    let answer = connection.line().unwrap();
    assert_eq!(
        error_code(&answer),
        Some(codes::INVALID_REQUEST.to_string())
    );
    let answer = connection.call("client.dance", "{}");
    assert_eq!(error_code(&answer), Some(codes::NO_SUCH_METHOD.to_string()));
    let answer = connection.call("client.window", r#"{"id":"World/beta"}"#);
    assert_eq!(error_code(&answer), Some(codes::BAD_PARAMS.to_string()));
    let answer = connection.call("client.window", r#"{"id":"World/beta","open":"yes"}"#);
    assert_eq!(error_code(&answer), Some(codes::BAD_PARAMS.to_string()));
    let answer = connection.call("client.status", r#"{"id":"World/nobody"}"#);
    assert_eq!(error_code(&answer), Some(codes::NO_CLIENT.to_string()));
    assert!(bridge.fleet.windows.lock().unwrap().is_empty());
}

#[test]
fn bridge_info_lists_versions_access_and_every_method() {
    let bridge = running(Access::Read, 30);
    let mut connection = bridge.signed_in();
    let info = connection.call("bridge.info", "{}");
    let result = at(&info, &["result"]).unwrap();
    assert_eq!(text_at(result, &["access"]), Some("read"));
    assert_eq!(
        at(result, &["bridge_version"]).map(to_line),
        Some("1".into())
    );
    let methods = items(at(result, &["methods"]).unwrap());
    let names: Vec<_> = methods
        .iter()
        .filter_map(|m| text_at(m, &["name"]))
        .collect();
    for name in [
        "bridge.info",
        "clients",
        "client.status",
        "events.subscribe",
        "events.unsubscribe",
        "client.start",
        "client.stop",
        "client.restart",
        "client.window",
    ] {
        assert!(names.contains(&name), "{name}");
    }
    let allowed = |name: &str| {
        let m = methods
            .iter()
            .find(|m| text_at(m, &["name"]) == Some(name))
            .unwrap();
        bool_at(m, &["allowed"])
    };
    assert_eq!(allowed("clients"), Some(true));
    assert_eq!(allowed("client.start"), Some(false));
    let window = methods
        .iter()
        .find(|m| text_at(m, &["name"]) == Some("client.window"))
        .unwrap();
    let params = items(at(window, &["params"]).unwrap());
    assert!(
        params
            .iter()
            .any(|p| text_at(p, &["name"]) == Some("open")
                && bool_at(p, &["required"]) == Some(true))
    );
}

#[test]
fn clients_lists_every_row_with_its_state() {
    let bridge = running(Access::Read, 30);
    let mut connection = bridge.signed_in();
    let answer = connection.call("clients", "{}");
    let clients = at(&answer, &["result"]).unwrap();
    assert_eq!(items(clients).len(), 2);
    let alpha = client(clients, "World/alpha");
    assert_eq!(text_at(alpha, &["state"]), Some("stopped"));
    assert_eq!(text_at(alpha, &["character"]), Some("Aldo"));
    assert_eq!(text_at(alpha, &["saved_mode"]), Some("headless"));
    assert_eq!(at(alpha, &["session"]).map(to_line), Some("null".into()));
    assert_eq!(at(alpha, &["headless"]).map(to_line), Some("null".into()));
    let beta = client(clients, "World/beta");
    assert_eq!(text_at(beta, &["state"]), Some("running"));
    assert_eq!(text_at(beta, &["phase"]), Some("in_world"));
    assert_eq!(text_at(beta, &["session"]), Some("s-beta"));
    assert_eq!(bool_at(beta, &["headless"]), Some(false));

    let status = connection.call("client.status", r#"{"id":"World/beta"}"#);
    let newest = at(&status, &["result", "newest_session"]).unwrap();
    assert_eq!(text_at(newest, &["status"]), Some("In world"));
    assert_eq!(text_at(newest, &["mode"]), Some("windowed"));
    assert_eq!(bool_at(newest, &["window_open"]), Some(true));
    let status = connection.call("client.status", r#"{"id":"World/alpha"}"#);
    assert_eq!(
        at(&status, &["result", "newest_session"]).map(to_line),
        Some("null".into())
    );
}

#[test]
fn read_access_refuses_every_action_and_audits_the_attempt() {
    let bridge = running(Access::Read, 30);
    let mut connection = bridge.signed_in();
    for (method, params) in [
        ("client.start", r#"{"id":"World/alpha"}"#),
        ("client.stop", r#"{"id":"World/beta"}"#),
        ("client.restart", r#"{"id":"World/beta"}"#),
        ("client.window", r#"{"id":"World/beta","open":false}"#),
    ] {
        let answer = connection.call(method, params);
        assert_eq!(
            error_code(&answer),
            Some(codes::NOT_PERMITTED.to_string()),
            "{method}"
        );
    }
    assert!(bridge.fleet.launches.lock().unwrap().is_empty());
    assert!(bridge.fleet.stops.lock().unwrap().is_empty());
    assert!(bridge.fleet.windows.lock().unwrap().is_empty());
    let refused: Vec<_> = bridge
        .audit_lines()
        .into_iter()
        .filter(|line| at(line, &["method"]).is_some())
        .collect();
    assert_eq!(refused.len(), 4);
    for line in &refused {
        assert_eq!(bool_at(line, &["outcome", "ok"]), Some(false));
        assert_eq!(
            at(line, &["outcome", "error"]).map(to_line),
            Some(codes::NOT_PERMITTED.to_string())
        );
    }
}

#[test]
fn start_launches_the_saved_character_in_the_saved_mode() {
    let bridge = running(Access::Act, 30);
    let mut connection = bridge.signed_in();
    let answer = connection.call("client.start", r#"{"id":"World/alpha"}"#);
    assert_eq!(bool_at(&answer, &["result", "ok"]), Some(true));
    assert_eq!(text_at(&answer, &["result", "status"]), Some("started"));
    assert_eq!(
        bridge.fleet.launches.lock().unwrap().as_slice(),
        &[(
            "World".into(),
            "alpha".into(),
            "Aldo".into(),
            LaunchMode::Headless
        )]
    );
    // It runs now: a second start is refused.
    let again = connection.call("client.start", r#"{"id":"World/alpha"}"#);
    assert_eq!(bool_at(&again, &["result", "ok"]), Some(false));
    assert_eq!(text_at(&again, &["result", "status"]), Some("running"));
    assert_eq!(bridge.fleet.launches.lock().unwrap().len(), 1);
    let audited: Vec<_> = bridge
        .audit_lines()
        .into_iter()
        .filter(|l| text_at(l, &["method"]) == Some("client.start"))
        .collect();
    assert_eq!(audited.len(), 2);
    assert_eq!(text_at(&audited[0], &["params", "id"]), Some("World/alpha"));
    assert_eq!(
        text_at(&audited[0], &["outcome", "status"]),
        Some("started")
    );
    assert_eq!(
        text_at(&audited[1], &["outcome", "status"]),
        Some("running")
    );
}

#[test]
fn start_takes_another_saved_character_and_a_window_but_nothing_else() {
    let bridge = running(Access::Act, 30);
    let mut connection = bridge.signed_in();
    let answer = connection.call(
        "client.start",
        r#"{"id":"World/alpha","character":"Mallory","windowed":true}"#,
    );
    assert_eq!(text_at(&answer, &["result", "status"]), Some("refused"));
    assert!(bridge.fleet.launches.lock().unwrap().is_empty());
    let answer = connection.call(
        "client.start",
        r#"{"id":"World/alpha","character":"bea","windowed":true}"#,
    );
    assert_eq!(text_at(&answer, &["result", "status"]), Some("started"));
    assert_eq!(
        bridge.fleet.launches.lock().unwrap().last(),
        Some(&(
            "World".into(),
            "alpha".into(),
            "Bea".into(),
            LaunchMode::Gui
        ))
    );
}

#[test]
fn start_says_why_when_the_server_may_still_hold_the_account() {
    let bridge = running(Access::Act, 30);
    *bridge.fleet.capability.lock().unwrap() = LauncherCapability {
        is_available: false,
        reason: Some("The server may still hold this account for 42 s.".into()),
        held_for: Some(Duration::from_secs(42)),
    };
    let mut connection = bridge.signed_in();
    let answer = connection.call("client.start", r#"{"id":"World/alpha"}"#);
    assert_eq!(bool_at(&answer, &["result", "ok"]), Some(false));
    assert!(
        text_at(&answer, &["result", "notice"])
            .unwrap()
            .contains("42 s")
    );
    assert!(bridge.fleet.launches.lock().unwrap().is_empty());
}

#[test]
fn stop_logs_out_in_the_background_and_reports_the_end() {
    let bridge = running(Access::Act, 30);
    let mut connection = bridge.signed_in();
    connection.call("events.subscribe", "{}");
    let answer = connection.call("client.stop", r#"{"id":"World/beta"}"#);
    assert_eq!(bool_at(&answer, &["result", "ok"]), Some(true));
    assert_eq!(text_at(&answer, &["result", "status"]), Some("stopping"));
    let finished = connection.event("client.finished", |data| {
        text_at(data, &["client"]) == Some("World/beta")
    });
    assert_eq!(
        text_at(&finished, &["params", "data", "status"]),
        Some("stopped")
    );
    assert_eq!(
        bridge.fleet.stops.lock().unwrap().as_slice(),
        &[("s-beta".into(), GRACEFUL_STOP_TIMEOUT)]
    );
    connection.event("client.changed", |data| {
        text_at(data, &["id"]) == Some("World/beta") && text_at(data, &["state"]) == Some("stopped")
    });
    // A stopped client stops at once.
    let again = connection.call("client.stop", r#"{"id":"World/beta"}"#);
    assert_eq!(text_at(&again, &["result", "status"]), Some("stopped"));
    assert_eq!(bridge.fleet.stops.lock().unwrap().len(), 1);
    eventually(|| bridge.audit_text().contains("stop finished"));
}

#[test]
fn a_client_with_an_action_under_way_is_busy() {
    let bridge = running(Access::Act, 30);
    let (release, gate) = mpsc::channel();
    *bridge.fleet.stop_gate.lock().unwrap() = Some(gate);
    let mut connection = bridge.signed_in();
    let answer = connection.call("client.stop", r#"{"id":"World/beta"}"#);
    assert_eq!(text_at(&answer, &["result", "status"]), Some("stopping"));
    let clients = connection.call("clients", "{}");
    assert_eq!(
        text_at(
            client(at(&clients, &["result"]).unwrap(), "World/beta"),
            &["bridge_action"]
        ),
        Some("stop")
    );
    for (method, params) in [
        ("client.stop", r#"{"id":"World/beta"}"#),
        ("client.restart", r#"{"id":"World/beta"}"#),
        ("client.window", r#"{"id":"World/beta","open":false}"#),
    ] {
        let busy = connection.call(method, params);
        assert_eq!(
            text_at(&busy, &["result", "status"]),
            Some("busy"),
            "{method}"
        );
    }
    release.send(()).unwrap();
    eventually(|| bridge.fleet.stops.lock().unwrap().len() == 1);
    eventually(|| bridge.audit_text().contains("stop finished"));
}

#[test]
fn restart_stops_then_starts_the_same_character_in_the_same_mode() {
    let bridge = running(Access::Act, 30);
    let mut connection = bridge.signed_in();
    connection.call("events.subscribe", "{}");
    let answer = connection.call("client.restart", r#"{"id":"World/beta"}"#);
    assert_eq!(text_at(&answer, &["result", "status"]), Some("restarting"));
    let finished = connection.event("client.finished", |data| {
        text_at(data, &["action"]) == Some("restart")
    });
    assert_eq!(
        text_at(&finished, &["params", "data", "status"]),
        Some("started")
    );
    assert_eq!(bridge.fleet.stops.lock().unwrap()[0].0, "s-beta");
    assert_eq!(
        bridge.fleet.launches.lock().unwrap().as_slice(),
        &[("World".into(), "beta".into(), "Cyr".into(), LaunchMode::Gui)]
    );
    let stopped = connection.call("client.restart", r#"{"id":"World/alpha"}"#);
    assert_eq!(
        text_at(&stopped, &["result", "status"]),
        Some("not_running")
    );
}

#[test]
fn window_switches_a_running_client_as_the_row_does() {
    let bridge = running(Access::Act, 30);
    let mut connection = bridge.signed_in();
    let same = connection.call("client.window", r#"{"id":"World/beta","open":true}"#);
    assert_eq!(text_at(&same, &["result", "status"]), Some("unchanged"));
    let answer = connection.call("client.window", r#"{"id":"World/beta","open":false}"#);
    assert_eq!(text_at(&answer, &["result", "status"]), Some("switching"));
    assert_eq!(
        bridge.fleet.windows.lock().unwrap().as_slice(),
        &[("s-beta".into(), false)]
    );
    let clients = connection.call("clients", "{}");
    let beta = client(at(&clients, &["result"]).unwrap(), "World/beta");
    assert_eq!(text_at(beta, &["window_switching_to"]), Some("headless"));
    assert_eq!(bool_at(beta, &["headless"]), Some(true));
    let stopped = connection.call("client.window", r#"{"id":"World/alpha","open":true}"#);
    assert_eq!(
        text_at(&stopped, &["result", "status"]),
        Some("not_running")
    );
}

#[test]
fn the_budget_caps_actions_across_connections_and_refusals_are_audited() {
    let bridge = running(Access::Act, 2);
    let mut first = bridge.signed_in();
    let mut second = bridge.signed_in();
    let a = first.call("client.window", r#"{"id":"World/beta","open":true}"#);
    assert!(at(&a, &["result"]).is_some());
    let b = second.call("client.window", r#"{"id":"World/beta","open":true}"#);
    assert!(at(&b, &["result"]).is_some());
    let c = first.call("client.start", r#"{"id":"World/alpha"}"#);
    assert_eq!(error_code(&c), Some(codes::BUDGET_SPENT.to_string()));
    // Reads are not counted.
    let clients = second.call("clients", "{}");
    assert!(at(&clients, &["result"]).is_some());
    assert!(bridge.fleet.launches.lock().unwrap().is_empty());
    let spent = bridge
        .audit_lines()
        .into_iter()
        .filter(|l| {
            at(l, &["outcome", "error"]).map(to_line) == Some(codes::BUDGET_SPENT.to_string())
        })
        .count();
    assert_eq!(spent, 1);
}

#[test]
fn at_most_four_connections() {
    let bridge = running(Access::Read, 30);
    let _held: Vec<_> = (0..4).map(|_| bridge.signed_in()).collect();
    let mut fifth = bridge.connect();
    let refused = fifth.line().expect("a refusal");
    assert_eq!(
        error_code(&refused),
        Some(codes::INVALID_REQUEST.to_string())
    );
}

#[test]
fn no_secret_reaches_an_answer_an_event_or_the_audit() {
    let bridge = running(Access::Act, 30);
    let mut connection = bridge.signed_in();
    connection.call("events.subscribe", "{}");
    connection.call("bridge.info", "{}");
    connection.call("clients", "{}");
    connection.call("client.status", r#"{"id":"World/alpha"}"#);
    connection.call("client.status", r#"{"id":"World/beta"}"#);
    // A secret an agent sends where it does not belong is refused and not
    // written down.
    let answer = connection.call(
        "client.start",
        &format!(r#"{{"id":"World/alpha","password":"{SECRET}"}}"#),
    );
    assert_eq!(error_code(&answer), Some(codes::BAD_PARAMS.to_string()));
    connection.call("client.start", r#"{"id":"World/alpha"}"#);
    connection.call("client.stop", r#"{"id":"World/beta"}"#);
    connection.event("client.finished", |_| true);
    eventually(|| bridge.audit_text().contains("stop finished"));
    connection.call("clients", "{}");
    for (what, text) in [
        ("answers", &connection.seen),
        ("audit", &bridge.audit_text()),
    ] {
        assert!(!text.is_empty(), "{what}");
        assert!(!text.contains(SECRET), "{what} holds a secret: {text}");
        assert!(!text.contains(TOKEN), "{what} holds the token");
        assert!(!text.contains(".example"), "{what} holds the server's host");
    }
    // The refused start is audited with only the parameters it takes.
    let refused = bridge
        .audit_lines()
        .into_iter()
        .find(|l| at(l, &["outcome", "error"]).map(to_line) == Some(codes::BAD_PARAMS.to_string()))
        .unwrap();
    assert_eq!(
        to_line(at(&refused, &["params"]).unwrap()),
        r#"{"id":"World/alpha"}"#
    );
}
