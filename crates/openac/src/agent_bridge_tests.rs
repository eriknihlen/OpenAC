//! The agent bridge over a real loopback socket, with a stand-in session
//! thread that answers the bridge's calls as a session would.

use super::*;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::mpsc::Receiver;
use std::time::{SystemTime, UNIX_EPOCH};

use ac_agent_wire::AUTH_PATIENCE;
use ac_host::json_line::to_line;

const TOKEN: &str = "a-test-token-long-enough-1234";

fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    move |name| map.get(name).cloned()
}

#[test]
fn the_bridge_is_off_unless_an_address_is_set() {
    assert_eq!(BridgeOptions::from_env(env(&[]), None), Ok(None));
    assert_eq!(
        BridgeOptions::from_env(env(&[(BRIDGE_VARIABLE, " ")]), None),
        Ok(None)
    );
}

#[test]
fn the_bridge_listens_on_this_computer_only() {
    for address in [
        "0.0.0.0:47800",
        "10.0.0.5:47800",
        "[::]:47800",
        "example.org:1",
    ] {
        let error = BridgeOptions::from_env(
            env(&[(BRIDGE_VARIABLE, address), (TOKEN_VARIABLE, TOKEN)]),
            None,
        )
        .unwrap_err();
        assert!(error.contains(BRIDGE_VARIABLE), "{address}: {error}");
    }
    for (address, expected) in [
        ("47800", "127.0.0.1:47800"),
        ("localhost:47801", "127.0.0.1:47801"),
        ("[::1]:47802", "[::1]:47802"),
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
fn a_token_is_required_and_never_shown() {
    let short = BridgeOptions::from_env(
        env(&[(BRIDGE_VARIABLE, "47800"), (TOKEN_VARIABLE, "short")]),
        None,
    );
    assert!(short.unwrap_err().contains(TOKEN_VARIABLE));
    let none = BridgeOptions::from_env(env(&[(BRIDGE_VARIABLE, "47800")]), None);
    assert!(none.is_err());
    let options = BridgeOptions::from_env(
        env(&[(BRIDGE_VARIABLE, "47800"), (TOKEN_VARIABLE, TOKEN)]),
        None,
    )
    .unwrap()
    .unwrap();
    assert!(!format!("{options:?}").contains(TOKEN));
}

#[test]
fn defaults_are_read_access_a_budget_and_the_audit_in_the_log_folder() {
    let options = BridgeOptions::from_env(
        env(&[(BRIDGE_VARIABLE, "47800"), (TOKEN_VARIABLE, TOKEN)]),
        Some(PathBuf::from("logs")),
    )
    .unwrap()
    .unwrap();
    assert_eq!(options.access, Access::Read);
    assert_eq!(options.actions_per_minute, DEFAULT_BUDGET);
    assert_eq!(
        options.audit,
        Some(PathBuf::from("logs").join(DEFAULT_AUDIT_FILE))
    );
    let options = BridgeOptions::from_env(
        env(&[
            (BRIDGE_VARIABLE, "47800"),
            (TOKEN_VARIABLE, TOKEN),
            (ACCESS_VARIABLE, "ACT"),
            (BUDGET_VARIABLE, "10"),
            (AUDIT_VARIABLE, "/tmp/a.jsonl"),
        ]),
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(options.access, Access::Act);
    assert_eq!(options.actions_per_minute, 10);
    assert_eq!(options.audit, Some(PathBuf::from("/tmp/a.jsonl")));
    for (name, value) in [(ACCESS_VARIABLE, "admin"), (BUDGET_VARIABLE, "0")] {
        let result = BridgeOptions::from_env(
            env(&[
                (BRIDGE_VARIABLE, "47800"),
                (TOKEN_VARIABLE, TOKEN),
                (name, value),
            ]),
            None,
        );
        assert!(result.is_err(), "{name}={value}");
    }
}

#[test]
fn tokens_compare_whole() {
    assert!(same_token(TOKEN, TOKEN));
    assert!(!same_token("a-test-token-long-enough-1235", TOKEN));
    assert!(!same_token("", TOKEN));
    assert!(!same_token(&format!("{TOKEN}x"), TOKEN));
}

#[test]
fn the_budget_refills_as_the_minute_passes() {
    let mut budget = Budget::new(2);
    let start = Instant::now();
    assert!(budget.take(start));
    assert!(budget.take(start + Duration::from_secs(1)));
    assert!(!budget.take(start + Duration::from_secs(2)));
    assert!(budget.take(start + Duration::from_secs(60)));
    assert!(!budget.take(start + Duration::from_secs(60)));
}

/// A stand-in session: answers every call with what it was asked, and
/// hands the test the bridge's event listener once it asks for one.
fn stand_in_session() -> (Sender<SessionCommand>, Receiver<Option<AgentEar>>) {
    let (commands, from_bridge) = mpsc::channel::<SessionCommand>();
    let (listener_to, listener) = mpsc::channel();
    std::thread::spawn(move || {
        for command in from_bridge {
            match command {
                SessionCommand::AgentListen(ear) => {
                    let _ = listener_to.send(ear);
                }
                SessionCommand::Agent(call) => {
                    let answer = match call.request {
                        AgentRequest::State => object([("in_world", boolean(true))]),
                        other => object([
                            ("ok", boolean(true)),
                            ("status", text("started")),
                            ("asked", text(&format!("{other:?}"))),
                        ]),
                    };
                    let _ = call.reply.send(Ok(answer));
                }
                _ => {}
            }
        }
    });
    (commands, listener)
}

struct Client {
    writer: TcpStream,
    reader: BufReader<TcpStream>,
    next: u64,
}

impl Client {
    fn connect(address: SocketAddr) -> Self {
        let stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Self {
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: stream,
            next: 0,
        }
    }

    fn line(&mut self) -> Node {
        let mut line = String::new();
        self.reader.read_line(&mut line).unwrap();
        ac_host::json::parse(line.as_bytes()).unwrap_or_else(|e| panic!("{e}: {line}"))
    }

    fn call(&mut self, method: &str, params: &str) -> Node {
        self.next += 1;
        writeln!(
            self.writer,
            r#"{{"jsonrpc":"2.0","id":{},"method":"{method}","params":{params}}}"#,
            self.next
        )
        .unwrap();
        // Events may come first; the answer carries the id.
        loop {
            let answer = self.line();
            if member(&answer, "id").map(to_line) == Some(self.next.to_string()) {
                return answer;
            }
        }
    }
}

fn error_code(answer: &Node) -> Option<i32> {
    match &member(member(answer, "error")?, "code")?.value {
        Value::Number(n) => n.parse().ok(),
        _ => None,
    }
}

fn audit_path(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "openac-agent-{name}-{}-{nanos}.jsonl",
        std::process::id()
    ))
}

fn bridge(
    access: Access,
    budget: u32,
    audit: &std::path::Path,
) -> (Bridge, Receiver<Option<AgentEar>>) {
    let (session, listener) = stand_in_session();
    let options = BridgeOptions {
        address: "127.0.0.1:0".parse().unwrap(),
        token: TOKEN.to_owned(),
        access,
        audit: Some(audit.to_owned()),
        actions_per_minute: budget,
    };
    let bridge = start(options, vec![("alpha".to_owned(), session)]).unwrap();
    (bridge, listener)
}

#[test]
fn nothing_is_answered_before_the_token() {
    let audit = audit_path("auth");
    let (bridge, _listener) = bridge(Access::Read, 10, &audit);
    let mut client = Client::connect(bridge.address);
    let answer = client.call("state", "{}");
    assert_eq!(error_code(&answer), Some(codes::NOT_AUTHENTICATED));
    let answer = client.call("auth", r#"{"token":"wrong-token-wrong-token-wrong"}"#);
    assert_eq!(error_code(&answer), Some(codes::NOT_AUTHENTICATED));
    let answer = client.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
    assert!(member(&answer, "result").is_some(), "{}", to_line(&answer));
    let answer = client.call("state", "{}");
    assert_eq!(
        to_line(member(&answer, "result").unwrap()),
        r#"{"in_world":true}"#
    );
    // The token is in no audit line.
    let written = std::fs::read_to_string(&audit).unwrap();
    assert!(written.contains("authentication refused"));
    assert!(written.contains("\"authenticated\""));
    assert!(!written.contains(TOKEN));
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn three_wrong_tokens_close_the_connection() {
    let audit = audit_path("close");
    let (bridge, _listener) = bridge(Access::Read, 10, &audit);
    let mut client = Client::connect(bridge.address);
    for _ in 0..3 {
        let answer = client.call("auth", r#"{"token":"nope"}"#);
        assert_eq!(error_code(&answer), Some(codes::NOT_AUTHENTICATED));
    }
    let mut rest = String::new();
    assert_eq!(client.reader.read_line(&mut rest).unwrap_or(0), 0);
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn read_access_refuses_actions_and_audits_them() {
    let audit = audit_path("read");
    let (bridge, _listener) = bridge(Access::Read, 10, &audit);
    let mut client = Client::connect(bridge.address);
    client.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
    let answer = client.call("give", r#"{"item":5,"target":6}"#);
    assert_eq!(error_code(&answer), Some(codes::NOT_PERMITTED));
    let answer = client.call("objects", r#"{"max_distance":10,"session":"alpha"}"#);
    assert!(member(&answer, "result").is_some(), "{}", to_line(&answer));
    let answer = client.call("state", r#"{"session":"beta"}"#);
    assert_eq!(error_code(&answer), Some(codes::NO_SESSION));
    let written = std::fs::read_to_string(&audit).unwrap();
    let give: Vec<&str> = written.lines().filter(|l| l.contains("\"give\"")).collect();
    assert_eq!(give.len(), 1, "{written}");
    assert!(give[0].contains(&codes::NOT_PERMITTED.to_string()));
    // Reads are not audited.
    assert!(!written.contains("\"objects\""));
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn actions_reach_the_session_within_the_budget() {
    let audit = audit_path("act");
    let (bridge, _listener) = bridge(Access::Act, 1, &audit);
    let mut client = Client::connect(bridge.address);
    client.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
    let answer = client.call("give", r#"{"item":5,"target":6,"amount":2}"#);
    let result = to_line(member(&answer, "result").unwrap());
    assert!(result.contains("Give"), "{result}");
    // The budget of one a minute is spent; reads still work.
    let answer = client.call("drop", r#"{"item":5}"#);
    assert_eq!(error_code(&answer), Some(codes::BUDGET_SPENT));
    assert!(member(&client.call("state", "{}"), "result").is_some());
    // A command line needs more than act.
    let answer = client.call("command", r#"{"line":"/vt start"}"#);
    assert_eq!(error_code(&answer), Some(codes::NOT_PERMITTED));
    let written = std::fs::read_to_string(&audit).unwrap();
    assert_eq!(
        written.lines().filter(|l| l.contains("\"method\"")).count(),
        3,
        "{written}"
    );
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn info_lists_the_methods_and_what_is_allowed() {
    let audit = audit_path("info");
    let (bridge, _listener) = bridge(Access::Act, 10, &audit);
    let mut client = Client::connect(bridge.address);
    client.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
    let info = to_line(member(&client.call("bridge.info", "{}"), "result").unwrap());
    assert!(info.contains(r#""access":"act""#), "{info}");
    assert!(info.contains(r#""sessions":["alpha"]"#), "{info}");
    assert!(info.contains(r#""name":"command","access":"command","allowed":false"#));
    assert!(info.contains(r#""name":"go_to","access":"act","allowed":true"#));
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn subscribers_hear_the_sessions_events() {
    let audit = audit_path("events");
    let (bridge, listener) = bridge(Access::Read, 10, &audit);
    let mut client = Client::connect(bridge.address);
    client.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
    let ear = heard(&listener).expect("the session is asked to tell");
    let answer = client.call("events.subscribe", "{}");
    assert!(member(&answer, "result").is_some(), "{}", to_line(&answer));
    assert!(!ear.object_updates);
    ear.feed
        .send(AgentFeed::Status("You are too encumbered.".into()))
        .unwrap();
    let event = client.line();
    let line = to_line(&event);
    assert!(line.contains(r#""method":"event""#), "{line}");
    assert!(line.contains(r#""session":"alpha""#), "{line}");
    assert!(line.contains(r#""kind":"status""#), "{line}");
    assert!(line.contains("encumbered"), "{line}");
    let _ = std::fs::remove_file(&audit);
}

fn heard(listener: &Receiver<Option<AgentEar>>) -> Option<AgentEar> {
    listener.recv_timeout(Duration::from_secs(5)).unwrap()
}

fn authenticated(address: SocketAddr) -> Client {
    let mut client = Client::connect(address);
    let answer = client.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
    assert!(member(&answer, "result").is_some(), "{}", to_line(&answer));
    client
}

#[test]
fn the_session_tells_only_what_someone_listens_to() {
    let audit = audit_path("audience");
    let (bridge, listener) = bridge(Access::Read, 10, &audit);
    // Asked from the start, so what happens while nobody listens is kept.
    assert!(!heard(&listener).unwrap().object_updates);
    let mut quiet = authenticated(bridge.address);
    let mut busy = authenticated(bridge.address);
    quiet.call("events.subscribe", "{}");
    busy.call("events.subscribe", r#"{"object_updates":true}"#);
    assert!(heard(&listener).unwrap().object_updates);
    // The one that wanted every move leaves, then the last.
    drop(busy);
    assert!(!heard(&listener).unwrap().object_updates);
    quiet.call("events.unsubscribe", "{}");
    assert!(listener.try_recv().is_err(), "it still tells");
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn a_listener_that_stops_reading_holds_up_nobody() {
    let audit = audit_path("stalled");
    let (bridge, listener) = bridge(Access::Read, 10, &audit);
    let mut stalled = authenticated(bridge.address);
    stalled.call("events.subscribe", "{}");
    let ear = heard(&listener).unwrap();
    let mut reading = authenticated(bridge.address);
    reading.call("events.subscribe", "{}");
    // Far more than the socket and the queue hold for the one that does not
    // read; the other is handed every one of them all the same.
    let words = "x".repeat(4096);
    for n in 0..12_000 {
        ear.feed
            .send(AgentFeed::Status(format!("{n} {words}")))
            .unwrap();
        let event = to_line(&reading.line());
        assert!(event.contains(&format!("\"{n} x")), "{n}");
    }
    let state = reading.call("state", "{}");
    assert!(member(&state, "result").is_some());
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn what_is_not_the_protocol_ends_the_connection_before_the_token() {
    let audit = audit_path("http");
    let (bridge, _listener) = bridge(Access::Read, 10, &audit);
    // What a web page could make a browser send: the body never counts.
    let mut page = Client::connect(bridge.address);
    write!(
        page.writer,
        "POST / HTTP/1.1\r\nHost: localhost\r\n\r\n\
         {{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"auth\",\"params\":{{\"token\":\"{TOKEN}\"}}}}\n"
    )
    .unwrap();
    assert_eq!(error_code(&page.line()), Some(codes::PARSE_ERROR));
    let mut rest = String::new();
    assert_eq!(page.reader.read_line(&mut rest).unwrap_or(0), 0, "{rest}");
    // One that says nothing gives its place back.
    let mut silent = Client::connect(bridge.address);
    let waited = Instant::now();
    assert_eq!(silent.reader.read_line(&mut rest).unwrap_or(0), 0, "{rest}");
    assert!(waited.elapsed() >= AUTH_PATIENCE - Duration::from_millis(500));
    // One that presented the token may stay silent longer.
    let mut patient = authenticated(bridge.address);
    std::thread::sleep(AUTH_PATIENCE + Duration::from_millis(500));
    assert!(member(&patient.call("state", "{}"), "result").is_some());
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn a_spent_budget_still_lets_the_agent_stop() {
    let audit = audit_path("stop");
    let (bridge, _listener) = bridge(Access::Act, 1, &audit);
    let mut client = authenticated(bridge.address);
    assert!(member(&client.call("attack", r#"{"target":5}"#), "result").is_some());
    let again = client.call("attack", r#"{"target":6}"#);
    assert_eq!(error_code(&again), Some(codes::BUDGET_SPENT));
    for stop in ["attack.stop", "stop"] {
        let answer = client.call(stop, "{}");
        assert!(member(&answer, "result").is_some(), "{}", to_line(&answer));
    }
    let _ = std::fs::remove_file(&audit);
}

/// A session entry whose commands the test reads itself.
fn entry() -> (SessionEntry, Receiver<SessionCommand>) {
    let (commands, read) = mpsc::channel();
    let entry = SessionEntry {
        id: "alpha".into(),
        commands: commands.clone(),
        audience: Arc::new(Audience {
            session: "alpha".into(),
            commands,
            feed: mpsc::channel().0,
            // Asked already, as it is from the start.
            heard: Mutex::new(Heard {
                asked: Some(false),
                ..Heard::default()
            }),
        }),
        actors: Mutex::default(),
    };
    (entry, read)
}

#[test]
fn a_request_that_timed_out_is_never_carried_out() {
    let (entry, commands) = entry();
    let give = AgentRequest::Give {
        item: 5,
        target: 6,
        amount: 0,
    };
    let error = ask(&entry, give, Duration::from_millis(20)).unwrap_err();
    assert_eq!(error.code, codes::TIMED_OUT);
    assert!(error.message.contains("nothing was done"), "{error}");
    let Ok(SessionCommand::Agent(call)) = commands.try_recv() else {
        panic!("the request was sent");
    };
    assert!(!call.take(), "the session must leave it");
}

#[test]
fn the_last_agent_to_leave_ends_what_it_had_under_way() {
    let (entry, commands) = entry();
    entry.actors.lock().unwrap().extend([1, 2]);
    assert!(!entry.left_by(3), "one that only read");
    assert!(!entry.left_by(1), "another that acts is still there");
    assert!(commands.try_recv().is_err());
    assert!(entry.left_by(2));
    assert!(matches!(
        commands.try_recv(),
        Ok(SessionCommand::Agent(call)) if call.request == AgentRequest::LetGo
    ));
}

#[test]
fn a_request_without_an_id_is_not_answered() {
    let audit = audit_path("notification");
    let (bridge, _listener) = bridge(Access::Read, 10, &audit);
    let mut client = authenticated(bridge.address);
    for method in ["state", "events.subscribe"] {
        writeln!(client.writer, r#"{{"jsonrpc":"2.0","method":"{method}"}}"#).unwrap();
    }
    // The next line is the answer to the next request.
    writeln!(
        client.writer,
        r#"{{"jsonrpc":"2.0","id":77,"method":"sessions"}}"#
    )
    .unwrap();
    assert_eq!(
        member(&client.line(), "id").map(to_line).as_deref(),
        Some("77")
    );
    let _ = std::fs::remove_file(&audit);
}

/// Waits until the session's newest event is number `sequence`.
fn until_newest(client: &mut Client, sequence: u64) {
    let wanted = format!(r#""newest":{{"alpha":{sequence}}}"#);
    for _ in 0..500 {
        if to_line(&client.call("bridge.info", "{}")).contains(&wanted) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("event {sequence} never came");
}

fn derived(kind: EventKind) -> AgentFeed {
    AgentFeed::Derived {
        kind,
        data: object([]),
    }
}

fn object_change(kind: ac_plugin::abi::world::ObjectChangeKind) -> AgentFeed {
    AgentFeed::Plugin(Box::new(ac_plugin::abi::Event::ObjectChanged(
        ac_plugin::abi::world::ObjectChange {
            object_id: 9,
            kind,
            ..Default::default()
        },
    )))
}

fn result(answer: &Node) -> &Node {
    member(answer, "result").unwrap_or_else(|| panic!("{}", to_line(answer)))
}

/// The numbers of the events an answer lists.
fn listed(answer: &Node) -> Vec<u64> {
    let Value::Array(events) = &member(result(answer), "events").unwrap().value else {
        panic!("{}", to_line(answer));
    };
    events.iter().map(sequence_of).collect()
}

fn sequence_of(event: &Node) -> u64 {
    to_line(member(event, "seq").unwrap()).parse().unwrap()
}

fn flag(answer: &Node, name: &str) -> bool {
    bool_member(Some(result(answer)), name).unwrap()
}

#[test]
fn a_reconnecting_agent_replays_what_it_missed() {
    let audit = audit_path("replay");
    let (bridge, listener) = bridge(Access::Read, 10, &audit);
    let feed = heard(&listener).unwrap().feed;
    let mut client = authenticated(bridge.address);
    // Nobody listens: the events are kept all the same.
    feed.send(AgentFeed::Status("first".into())).unwrap();
    feed.send(derived(EventKind::LevelUp)).unwrap();
    feed.send(AgentFeed::Status("third".into())).unwrap();
    until_newest(&mut client, 3);
    let all = client.call("events.replay", "{}");
    assert_eq!(listed(&all), [1, 2, 3]);
    assert!(!flag(&all, "missed") && !flag(&all, "more"));
    assert_eq!(
        listed(&client.call("events.replay", r#"{"after":1}"#)),
        [2, 3]
    );
    let page = client.call("events.replay", r#"{"after":1,"limit":1}"#);
    assert_eq!(listed(&page), [2]);
    assert!(flag(&page, "more"));
    assert_eq!(
        listed(&client.call("events.replay", r#"{"kinds":["level_up"]}"#)),
        [2]
    );
    // A number this run never gave: what came before it is unknown.
    let other = client.call("events.replay", r#"{"after":900}"#);
    assert_eq!(listed(&other), [1, 2, 3]);
    assert!(flag(&other, "missed"));
    for bad in [
        r#"{"kinds":"level_up"}"#,
        r#"{"after":-1}"#,
        r#"{"after":"1"}"#,
    ] {
        let answer = client.call("events.replay", bad);
        assert_eq!(error_code(&answer), Some(codes::BAD_PARAMS), "{bad}");
    }
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn every_answer_about_events_says_which_run_and_how_far_it_is() {
    let audit = audit_path("epoch");
    let (bridge, listener) = bridge(Access::Read, 10, &audit);
    let feed = heard(&listener).unwrap().feed;
    let mut client = authenticated(bridge.address);
    feed.send(AgentFeed::Status("one".into())).unwrap();
    until_newest(&mut client, 1);
    let info = to_line(result(&client.call("bridge.info", "{}")));
    let run = format!(r#""epoch":{}"#, epoch());
    assert!(epoch() > 1_700_000_000_000, "{run}");
    assert!(info.contains(&run), "{info}");
    for method in ["events.replay", "events.subscribe"] {
        let answer = to_line(result(&client.call(method, "{}")));
        assert!(
            answer.contains(&format!(r#"{run},"newest":1,"missed":false"#)),
            "{method}: {answer}"
        );
    }
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn what_no_agent_is_told_takes_no_number() {
    use ac_plugin::abi::world::ObjectChangeKind;
    let audit = audit_path("numbers");
    let (bridge, listener) = bridge(Access::Read, 10, &audit);
    let feed = heard(&listener).unwrap().feed;
    let mut client = authenticated(bridge.address);
    feed.send(AgentFeed::Plugin(Box::new(
        ac_plugin::abi::Event::WindowAttached(true),
    )))
    .unwrap();
    // A move still on its way when the last who wanted moves left.
    feed.send(object_change(ObjectChangeKind::Moved)).unwrap();
    feed.send(AgentFeed::Status("told".into())).unwrap();
    until_newest(&mut client, 1);
    assert_eq!(listed(&client.call("events.replay", "{}")), [1]);
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn a_crowd_pushes_out_no_death_and_what_is_gone_is_said() {
    use ac_plugin::abi::world::ObjectChangeKind;
    let mut recent = Recent::default();
    recent.keep(
        0,
        "object.appraised",
        object_change(ObjectChangeKind::IdentReceived),
    );
    recent.keep(0, "level_up", derived(EventKind::LevelUp));
    for _ in 0..REPLAY_KEPT {
        recent.keep(
            0,
            "object.created",
            object_change(ObjectChangeKind::Created),
        );
    }
    recent.keep(0, "stuck", derived(EventKind::Stuck));
    let replay = |after, kinds: &[&str]| {
        let kinds = kinds.iter().map(|k| (*k).to_owned()).collect();
        let filter = EventFilter::new(kinds, false).unwrap();
        let replay = recent.replay("alpha", after, usize::MAX, &filter);
        let numbers: Vec<u64> = replay.events.iter().map(sequence_of).collect();
        (numbers, replay.missed)
    };
    let last = u64::try_from(REPLAY_KEPT).unwrap() + 3;
    // Both sorts, in the order they came; the first one is gone.
    assert_eq!(replay(0, &[]), ((2..=last).collect(), true));
    assert!(!replay(1, &[]).1, "it was read before");
    // Nothing of these kinds is gone.
    assert_eq!(replay(0, &["level_up", "stuck"]), (vec![2, last], false));
    assert!(!replay(0, &["object.created"]).1);
    assert!(replay(0, &["object"]).1);
}

/// Events come all the while an agent subscribes with the last number it
/// knows: what its answer lists and what it is sent after it are one row
/// without a gap or a repeat, and the answer comes first.
#[test]
fn subscribing_after_a_number_loses_and_repeats_nothing() {
    const EVENTS: u64 = 1500;
    let audit = audit_path("after");
    let (bridge, listener) = bridge(Access::Read, 10, &audit);
    let feed = heard(&listener).unwrap().feed;
    let feeder = std::thread::spawn(move || {
        for n in 0..EVENTS {
            feed.send(AgentFeed::Status(n.to_string())).unwrap();
            if n % 16 == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    });
    let mut client = authenticated(bridge.address);
    let mut after = 0;
    for round in 0..20 {
        writeln!(
            client.writer,
            r#"{{"jsonrpc":"2.0","id":"s{round}","method":"events.subscribe","params":{{"after":{after}}}}}"#
        )
        .unwrap();
        // Until the answer: what the last subscription still sends.
        let answer = loop {
            let line = client.line();
            if member(&line, "id").is_some() {
                break line;
            }
        };
        assert!(!flag(&answer, "missed"));
        let numbers = listed(&answer);
        let newest = to_line(member(result(&answer), "newest").unwrap());
        let newest: u64 = newest.parse().unwrap();
        assert_eq!(numbers, (after + 1..=newest).collect::<Vec<_>>());
        after = newest;
        for _ in 0..3 {
            if after == EVENTS {
                break;
            }
            let event = client.line();
            after += 1;
            assert_eq!(sequence_of(member(&event, "params").unwrap()), after);
        }
    }
    while after < EVENTS {
        let event = client.line();
        after += 1;
        assert_eq!(sequence_of(member(&event, "params").unwrap()), after);
    }
    feeder.join().unwrap();
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn a_kind_list_keeps_a_subscriber_to_those_kinds() {
    let audit = audit_path("kinds");
    let (bridge, listener) = bridge(Access::Read, 10, &audit);
    let feed = heard(&listener).unwrap().feed;
    let mut client = authenticated(bridge.address);
    client.call("events.subscribe", r#"{"kinds":["vital_low"]}"#);
    feed.send(AgentFeed::Status("not this".into())).unwrap();
    feed.send(derived(EventKind::VitalLow)).unwrap();
    let line = to_line(&client.line());
    assert!(line.contains(r#""kind":"vital_low""#), "{line}");
    let info = to_line(&client.call("bridge.info", "{}"));
    assert!(info.contains(r#""kind":"combat.hit""#), "{info}");
    // A misspelled kind is refused by its name, and changes nothing.
    let refused = client.call("events.subscribe", r#"{"kinds":["chat","vital_lost"]}"#);
    assert_eq!(error_code(&refused), Some(codes::BAD_PARAMS));
    assert!(to_line(&refused).contains("vital_lost"));
    feed.send(AgentFeed::Status("nor this".into())).unwrap();
    feed.send(derived(EventKind::VitalLow)).unwrap();
    let line = to_line(&client.line());
    assert!(line.contains(r#""kind":"vital_low""#), "{line}");
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn naming_object_moves_is_asking_for_them() {
    use ac_plugin::abi::world::ObjectChangeKind;
    let audit = audit_path("moves");
    let (bridge, listener) = bridge(Access::Read, 10, &audit);
    assert!(!heard(&listener).unwrap().object_updates);
    let mut client = authenticated(bridge.address);
    client.call("events.subscribe", r#"{"kinds":["object.moved"]}"#);
    let ear = heard(&listener).unwrap();
    assert!(ear.object_updates);
    ear.feed
        .send(object_change(ObjectChangeKind::Updated))
        .unwrap();
    ear.feed
        .send(object_change(ObjectChangeKind::Moved))
        .unwrap();
    let line = to_line(&client.line());
    assert!(line.contains(r#""kind":"object.moved""#), "{line}");
    let _ = std::fs::remove_file(&audit);
}

/// The answer to request `id`, whatever is answered before it.
fn answer_to(client: &mut Client, id: u64) -> Node {
    loop {
        let line = client.line();
        if member(&line, "id").map(to_line) == Some(id.to_string()) {
            return line;
        }
    }
}

/// Sends a request without waiting for its answer; its id.
fn send(client: &mut Client, method: &str, params: &str) -> u64 {
    client.next += 1;
    let id = client.next;
    writeln!(
        client.writer,
        r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#
    )
    .unwrap();
    id
}

#[test]
fn a_wait_is_answered_by_its_event_while_the_connection_goes_on() {
    let audit = audit_path("wait");
    let (bridge, listener) = bridge(Access::Read, 10, &audit);
    let ear = heard(&listener).unwrap();
    let mut client = authenticated(bridge.address);
    let started = Instant::now();
    let wait = send(
        &mut client,
        "events.wait",
        r#"{"kinds":["died","level_up"],"timeout":60}"#,
    );
    // The connection is read and answered meanwhile.
    let state = send(&mut client, "state", "{}");
    let first = client.line();
    assert_eq!(member(&first, "id").map(to_line), Some(state.to_string()));
    ear.feed.send(derived(EventKind::ItemGained)).unwrap();
    ear.feed.send(derived(EventKind::LevelUp)).unwrap();
    let answer = answer_to(&mut client, wait);
    let events = to_line(member(result(&answer), "events").unwrap());
    assert!(
        events.contains(r#""seq":2"#) && events.contains("level_up"),
        "{events}"
    );
    assert!(!events.contains("item_gained"), "{events}");
    assert!(started.elapsed() < Duration::from_secs(30));
    // What came before the question answers it at once, by its number.
    let answer = client.call("events.wait", r#"{"kinds":["item_gained"],"after":0}"#);
    assert_eq!(listed(&answer), [1]);
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn a_wait_ends_empty_when_its_time_is_up_or_another_takes_its_place() {
    let audit = audit_path("wait-over");
    let (bridge, listener) = bridge(Access::Read, 10, &audit);
    let ear = heard(&listener).unwrap();
    let mut client = authenticated(bridge.address);
    let answer = client.call("events.wait", r#"{"kinds":["died"],"timeout":0.2}"#);
    assert!(listed(&answer).is_empty() && !flag(&answer, "replaced"));

    let first = send(&mut client, "events.wait", r#"{"kinds":["died"]}"#);
    let second = send(&mut client, "events.wait", r#"{"kinds":["kill"]}"#);
    let replaced = answer_to(&mut client, first);
    assert!(listed(&replaced).is_empty() && flag(&replaced, "replaced"));
    // The first one's event is nobody's now; the second's still comes.
    ear.feed.send(derived(EventKind::Died)).unwrap();
    ear.feed.send(derived(EventKind::Kill)).unwrap();
    assert_eq!(listed(&answer_to(&mut client, second)), [2]);

    for wrong in [
        "{}",
        r#"{"kinds":["deaths"]}"#,
        r#"{"kinds":["died"],"timeout":-1}"#,
        r#"{"kinds":["died"],"timeout":"long"}"#,
    ] {
        let answer = client.call("events.wait", wrong);
        assert_eq!(error_code(&answer), Some(codes::BAD_PARAMS), "{wrong}");
    }
    assert_eq!(
        wait_patience(Some(&integer(900))).unwrap(),
        WAIT_LONGEST,
        "never longer than that"
    );
    let _ = std::fs::remove_file(&audit);
}

/// A wait for object moves has the session tell them, for as long as it
/// lasts; one whose connection goes leaves nothing behind.
#[test]
fn a_wait_asks_the_session_for_what_it_waits_for() {
    use ac_plugin::abi::world::ObjectChangeKind;
    let audit = audit_path("wait-moves");
    let (bridge, listener) = bridge(Access::Read, 10, &audit);
    assert!(!heard(&listener).unwrap().object_updates);
    let mut client = authenticated(bridge.address);
    let moved = |ear: &AgentEar| {
        ear.feed
            .send(object_change(ObjectChangeKind::Moved))
            .unwrap();
    };
    let wait = send(&mut client, "events.wait", r#"{"kinds":["object.moved"]}"#);
    let ear = heard(&listener).unwrap();
    assert!(ear.object_updates);
    moved(&ear);
    let answer = answer_to(&mut client, wait);
    assert!(!flag(&answer, "missed"));
    let last = listed(&answer)[0];
    assert!(!heard(&listener).unwrap().object_updates);
    // Moves since then were not told, which the answer says; it still waits
    // for the next one, as nothing would ever be told otherwise.
    let params = format!(r#"{{"kinds":["object.moved"],"after":{last}}}"#);
    let wait = send(&mut client, "events.wait", &params);
    let ear = heard(&listener).unwrap();
    assert!(ear.object_updates);
    moved(&ear);
    let answer = answer_to(&mut client, wait);
    assert!(flag(&answer, "missed") && listed(&answer).len() == 1);
    assert!(!heard(&listener).unwrap().object_updates);
    send(&mut client, "events.wait", r#"{"kinds":["object.moved"]}"#);
    assert!(heard(&listener).unwrap().object_updates);
    drop(client);
    assert!(!heard(&listener).unwrap().object_updates);
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn the_players_hold_is_audited() {
    let audit = audit_path("hold");
    let (bridge, listener) = bridge(Access::Act, 10, &audit);
    let ear = heard(&listener).unwrap();
    let mut client = authenticated(bridge.address);
    for (held, by) in [(true, "player"), (false, "player"), (true, "agent")] {
        ear.feed
            .send(AgentFeed::Derived {
                kind: EventKind::Agent,
                data: object([("held", boolean(held)), ("changed_by", text(by))]),
            })
            .unwrap();
    }
    until_newest(&mut client, 3);
    let written = std::fs::read_to_string(&audit).unwrap();
    let lines: Vec<&str> = written
        .lines()
        .filter(|l| l.contains("by the player"))
        .collect();
    assert_eq!(lines.len(), 2, "{written}");
    assert!(lines[0].contains("paused") && lines[0].contains("alpha"));
    assert!(lines[1].contains("resumed"));
    let _ = std::fs::remove_file(&audit);
}

/// Objects moving are told only while someone asks for them, so one that
/// asked, went and came back has not heard those in between, and is told
/// that it has not.
#[test]
fn moves_nobody_asked_for_are_missed_by_who_comes_back_for_them() {
    use ac_plugin::abi::world::ObjectChangeKind;
    const MOVES: &str = r#""object_updates":true"#;
    let audit = audit_path("untold");
    let (bridge, listener) = bridge(Access::Read, 10, &audit);
    assert!(!heard(&listener).unwrap().object_updates);
    let subscribe = |client: &mut Client, after: Option<u64>, more: &str| {
        let after = after.map_or_else(|| "null".to_owned(), |n| n.to_string());
        let answer = client.call("events.subscribe", &format!(r#"{{"after":{after}{more}}}"#));
        let newest = to_line(member(result(&answer), "newest").unwrap());
        (newest.parse::<u64>().unwrap(), flag(&answer, "missed"))
    };
    let moves = format!(",{MOVES}");
    let mut first = authenticated(bridge.address);
    let (newest, missed) = subscribe(&mut first, None, &moves);
    assert!(!missed);
    let ear = heard(&listener).unwrap();
    assert!(ear.object_updates);
    // Nothing has come since: it is told everything, and misses nothing.
    let (same, missed) = subscribe(&mut first, Some(newest), &moves);
    assert_eq!((same, missed), (newest, false));
    ear.feed
        .send(object_change(ObjectChangeKind::Moved))
        .unwrap();
    let last = sequence_of(member(&first.line(), "params").unwrap());
    drop(first);
    assert!(!heard(&listener).unwrap().object_updates);
    // While nobody asks, a replay of them is not whole either.
    let mut again = authenticated(bridge.address);
    let replay = again.call("events.replay", &format!(r#"{{"after":{last},{MOVES}}}"#));
    assert!(flag(&replay, "missed"));
    // Nothing else came meanwhile, so no number tells of the gap.
    assert!(!subscribe(&mut again, Some(last), "").1, "no moves wanted");
    let (newest, missed) = subscribe(&mut again, Some(last), &moves);
    assert!(missed);
    // From there on it has been told everything, also by a connection that
    // comes while another keeps them coming.
    let mut other = authenticated(bridge.address);
    assert!(!subscribe(&mut other, Some(newest), &moves).1);
    assert!(subscribe(&mut other, Some(last), &moves).1);
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn a_port_the_system_chose_is_told_in_the_status_file_without_the_token() {
    let audit = audit_path("address");
    let status = audit_path("address-status");
    let (bridge, _listener) = bridge(Access::Read, 10, &audit);
    bridge.report_address([("alpha", Some(status.as_path())), ("beta", None)]);
    let told = std::fs::read_to_string(&status).unwrap();
    let line = ac_host::json::parse(told.trim().as_bytes()).unwrap();
    assert_eq!(text_member(Some(&line), "e"), Some("agentBridge"));
    assert_eq!(text_member(Some(&line), "sessionId"), Some("alpha"));
    assert_eq!(
        text_member(Some(&line), "address"),
        Some(bridge.address.to_string().as_str())
    );
    assert!(!told.contains(TOKEN));
    // Whoever named the port knows it: nothing is written.
    std::fs::remove_file(&status).unwrap();
    let named = Bridge {
        address: bridge.address,
        chosen: false,
    };
    named.report_address([("alpha", Some(status.as_path()))]);
    assert!(!status.exists());
    let _ = std::fs::remove_file(&audit);
}
