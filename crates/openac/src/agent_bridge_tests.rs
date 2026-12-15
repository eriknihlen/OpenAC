//! The agent bridge over a real loopback socket, with a stand-in session
//! thread that answers the bridge's calls as a session would.

use super::*;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::mpsc::Receiver;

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
/// hands the test the bridge's event listener.
fn stand_in_session() -> (Sender<SessionCommand>, Receiver<Sender<AgentFeed>>) {
    let (commands, from_bridge) = mpsc::channel::<SessionCommand>();
    let (listener_to, listener) = mpsc::channel();
    std::thread::spawn(move || {
        for command in from_bridge {
            match command {
                SessionCommand::AgentListen(Some(feed)) => {
                    let _ = listener_to.send(feed);
                }
                SessionCommand::Agent(call) => {
                    let answer = match call.request {
                        AgentRequest::State => object([("in_world", boolean(true))]),
                        // Object 66 is a player, 99 is not known;
                        // inventory item 7 is dear.
                        AgentRequest::Object(99) => null(),
                        AgentRequest::Object(id) => object([
                            ("id", integer(id)),
                            ("class", text(if id == 66 { "player" } else { "monster" })),
                        ]),
                        AgentRequest::Inventory => array([object([
                            ("id", integer(7)),
                            ("name", text("Dear Sword")),
                            ("value", integer(90_000)),
                        ])]),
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
) -> (Bridge, Receiver<Sender<AgentFeed>>) {
    let (session, listener) = stand_in_session();
    let options = BridgeOptions {
        address: "127.0.0.1:0".parse().unwrap(),
        token: TOKEN.to_owned(),
        access,
        audit: Some(audit.to_owned()),
        actions_per_minute: budget,
        world: None,
        knowledge: None,
        scopes: Vec::new(),
        act_with_window: false,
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
    let feed = listener.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut client = Client::connect(bridge.address);
    client.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
    let answer = client.call("events.subscribe", "{}");
    assert!(member(&answer, "result").is_some(), "{}", to_line(&answer));
    feed.send(AgentFeed::Status("You are too encumbered.".into()))
        .unwrap();
    let event = client.line();
    let line = to_line(&event);
    assert!(line.contains(r#""method":"event""#), "{line}");
    assert!(line.contains(r#""session":"alpha""#), "{line}");
    assert!(line.contains(r#""kind":"status""#), "{line}");
    assert!(line.contains("encumbered"), "{line}");
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn a_reconnecting_agent_replays_what_it_missed_and_filters_by_kind() {
    let audit = audit_path("replay");
    let (bridge, listener) = bridge(Access::Read, 10, &audit);
    let feed = listener.recv_timeout(Duration::from_secs(5)).unwrap();
    // Nobody listens yet: the events are kept all the same.
    feed.send(AgentFeed::Status("first".into())).unwrap();
    feed.send(AgentFeed::Derived {
        kind: "level_up",
        data: object([("from", integer(4)), ("to", integer(5))]),
    })
    .unwrap();
    feed.send(AgentFeed::Status("third".into())).unwrap();
    let mut client = Client::connect(bridge.address);
    client.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
    let mut line = String::new();
    for _ in 0..50 {
        line = to_line(&client.call("events.replay", "{}"));
        if line.contains("third") {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(line.contains(r#""oldest_kept":1"#), "{line}");
    assert!(
        line.contains("first") && line.contains("level_up"),
        "{line}"
    );
    let after = to_line(&client.call("events.replay", r#"{"after":1}"#));
    assert!(
        !after.contains("first") && after.contains("third"),
        "{after}"
    );
    let levels = to_line(&client.call("events.replay", r#"{"kinds":["level_up"]}"#));
    assert!(levels.contains(r#""to":5"#), "{levels}");
    assert!(!levels.contains("third"), "{levels}");
    let bad = to_line(&client.call("events.replay", r#"{"kinds":"level_up"}"#));
    assert!(bad.contains("-32602"), "{bad}");
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn a_kind_list_keeps_a_subscriber_to_those_kinds() {
    let audit = audit_path("kinds");
    let (bridge, listener) = bridge(Access::Read, 10, &audit);
    let feed = listener.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut client = Client::connect(bridge.address);
    client.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
    client.call("events.subscribe", r#"{"kinds":["vital_low"]}"#);
    feed.send(AgentFeed::Status("not this".into())).unwrap();
    feed.send(AgentFeed::Derived {
        kind: "vital_low",
        data: object([("vital", text("health"))]),
    })
    .unwrap();
    let line = to_line(&client.line());
    assert!(line.contains(r#""kind":"vital_low""#), "{line}");
    let info = to_line(&client.call("bridge.info", "{}"));
    assert!(info.contains(r#""kind":"teleported""#), "{info}");
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn the_world_file_is_read_handed_to_the_sessions_and_read_again_on_request() {
    let audit = audit_path("world");
    let world = audit.with_extension("world.json");
    std::fs::write(
        &world,
        r#"{"version":1,"places":[{"id":"a","name":"Somewhere","cell":"0x10100001","east_west":0,"north_south":0}]}"#,
    )
    .unwrap();
    let (commands, from_bridge) = mpsc::channel::<SessionCommand>();
    let options = BridgeOptions {
        address: "127.0.0.1:0".parse().unwrap(),
        token: TOKEN.to_owned(),
        access: Access::Read,
        audit: Some(audit.clone()),
        actions_per_minute: 10,
        world: Some(world.clone()),
        knowledge: None,
        scopes: Vec::new(),
        act_with_window: false,
    };
    let bridge = start(options, vec![("alpha".to_owned(), commands)]).unwrap();
    // The session is handed the world before it is listened to.
    let first = from_bridge.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        matches!(&first, SessionCommand::AgentWorld(Some(w)) if w.places.len() == 1),
        "{first:?}"
    );
    let mut client = Client::connect(bridge.address);
    client.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
    let info = to_line(&client.call("bridge.info", "{}"));
    assert!(
        info.contains(r#""loaded":true,"places":1,"links":0"#),
        "{info}"
    );
    std::fs::write(&world, "not json").unwrap();
    let refused = to_line(&client.call("world.reload", "{}"));
    assert!(refused.contains("not JSON"), "{refused}");
    std::fs::write(
        &world,
        r#"{"places":[{"id":"a","cell":1,"east_west":0,"north_south":0},{"id":"b","cell":1,"east_west":0,"north_south":0}]}"#,
    )
    .unwrap();
    let again = to_line(&client.call("world.reload", "{}"));
    assert!(again.contains(r#""places":2"#), "{again}");
    let handed = from_bridge
        .try_iter()
        .filter(|c| matches!(c, SessionCommand::AgentWorld(Some(_))))
        .count();
    assert_eq!(handed, 1, "the reload reached the session");
    let _ = std::fs::remove_file(&world);
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn the_knowledge_pack_answers_lookups_and_plans() {
    let audit = audit_path("knowledge");
    let pack = audit.with_extension("pack.jsonl");
    std::fs::write(
        &pack,
        "{\"kind\":\"vendor\",\"name\":\"Old Grocer\",\"place\":\"grocer\",\"sells\":[\"Mana Stone\"]}\n\
         {\"kind\":\"creature\",\"name\":\"Cave Rat\",\"level\":5}\n",
    )
    .unwrap();
    let (session, _listener) = stand_in_session();
    let options = BridgeOptions {
        address: "127.0.0.1:0".parse().unwrap(),
        token: TOKEN.to_owned(),
        access: Access::Read,
        audit: Some(audit.clone()),
        actions_per_minute: 10,
        world: None,
        knowledge: Some(pack.clone()),
        scopes: Vec::new(),
        act_with_window: false,
    };
    let bridge = start(options, vec![("alpha".to_owned(), session)]).unwrap();
    let mut client = Client::connect(bridge.address);
    client.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
    let info = to_line(&client.call("bridge.info", "{}"));
    assert!(info.contains(r#""vendor":1"#), "{info}");
    assert!(info.contains(r#""name":"world.lookup""#), "{info}");
    let found = to_line(&client.call("world.lookup", r#"{"name":"grocer"}"#));
    assert!(found.contains(r#""name":"Old Grocer""#), "{found}");
    let plan = to_line(&client.call("plan", r#"{"buy":"mana stone"}"#));
    assert!(plan.contains(r#""kind":"shop""#), "{plan}");
    let both = to_line(&client.call("plan", r#"{"buy":"x","quest":"y"}"#));
    assert_eq!(
        error_code(&ac_host::json::parse(both.as_bytes()).unwrap()),
        Some(-32602),
        "{both}"
    );
    std::fs::write(&pack, "{").unwrap();
    let refused = to_line(&client.call("knowledge.reload", "{}"));
    assert!(refused.contains("line 1"), "{refused}");
    let _ = std::fs::remove_file(&pack);
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn a_scenario_never_runs_where_its_worlds_are_not() {
    use crate::agent_scenario::{Evidence, Scenario, run_scenario};
    let audit = audit_path("scenario");
    let (bridge, _listener) = bridge(Access::Act, 10, &audit);
    let (mut link, _, _) =
        crate::agent_mcp::Link::connect(&bridge.address.to_string(), TOKEN).unwrap();
    let scenario = Scenario::parse(
        r#"{"worlds":["A Test World"],"steps":[{"call":"command","params":{"line":"@x"}}]}"#,
    )
    .unwrap();
    // The stand-in session answers state with no character: not in the
    // world, so nothing runs (not even the first step's command).
    let failures = run_scenario(&mut link, &scenario, &mut Evidence(None));
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].contains("not run"), "{failures:?}");
    let written = std::fs::read_to_string(&audit).unwrap_or_default();
    assert!(!written.contains(r#""method":"command""#), "{written}");
    let _ = std::fs::remove_file(&audit);
}

fn scoped_bridge(scopes: &str, audit: &std::path::Path) -> (Bridge, Receiver<Sender<AgentFeed>>) {
    let (session, listener) = stand_in_session();
    let options = BridgeOptions {
        address: "127.0.0.1:0".parse().unwrap(),
        token: String::new(),
        access: Access::Read,
        audit: Some(audit.to_owned()),
        actions_per_minute: 100,
        world: None,
        knowledge: None,
        scopes: crate::agent_policy::parse_scopes(scopes, offers).unwrap(),
        act_with_window: false,
    };
    let bridge = start(options, vec![("alpha".to_owned(), session)]).unwrap();
    (bridge, listener)
}

const PLANNER: &str = "planner-token-long-enough-0001";
const WATCHER: &str = "watcher-token-long-enough-0002";

fn scopes_file() -> String {
    format!(
        r#"{{"tokens":[
            {{"name":"planner","token":"{PLANNER}","access":"act","deny":["drop"],
              "budgets":{{"give":2}},"never_give_to_players":true,"max_sell_value":1000}},
            {{"name":"watcher","token":"{WATCHER}","allow":["state","plan"]}}
        ]}}"#
    )
}

#[test]
fn each_token_gets_its_own_scope_and_lists() {
    let audit = audit_path("scopes");
    let (bridge, _listener) = scoped_bridge(&scopes_file(), &audit);
    let mut watcher = Client::connect(bridge.address);
    let auth = to_line(&watcher.call("auth", &format!(r#"{{"token":"{WATCHER}"}}"#)));
    assert!(
        auth.contains(r#""scope":"watcher","access":"read""#),
        "{auth}"
    );
    assert!(member(&watcher.call("state", "{}"), "result").is_some());
    // Not on its allow list, though read access would allow it.
    assert_eq!(error_code(&watcher.call("inventory", "{}")), Some(-32002));
    let info = to_line(&watcher.call("bridge.info", "{}"));
    assert!(info.contains(r#""scope":"watcher""#), "{info}");
    assert!(
        info.contains(r#""name":"inventory","access":"read","allowed":false"#),
        "{info}"
    );
    let mut planner = Client::connect(bridge.address);
    planner.call("auth", &format!(r#"{{"token":"{PLANNER}"}}"#));
    // Denied though act access would allow it; audited with the scope.
    assert_eq!(
        error_code(&planner.call("drop", r#"{"item":5}"#)),
        Some(-32002)
    );
    let written = std::fs::read_to_string(&audit).unwrap();
    assert!(
        written
            .lines()
            .any(|l| l.contains(r#""scope":"planner""#) && l.contains(r#""method":"drop""#)),
        "{written}"
    );
    assert!(
        !written.contains(PLANNER) && !written.contains(WATCHER),
        "no token in the audit"
    );
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn a_scope_never_gives_to_players_or_sells_dear_items_and_keeps_method_budgets() {
    let audit = audit_path("rules");
    let (bridge, _listener) = scoped_bridge(&scopes_file(), &audit);
    let mut planner = Client::connect(bridge.address);
    planner.call("auth", &format!(r#"{{"token":"{PLANNER}"}}"#));
    let to_player = to_line(&planner.call("give", r#"{"item":5,"target":66}"#));
    assert!(to_player.contains("never gives to players"), "{to_player}");
    let to_creature = planner.call("give", r#"{"item":5,"target":67}"#);
    assert!(
        member(&to_creature, "result").is_some(),
        "{}",
        to_line(&to_creature)
    );
    // Two gives a minute: the refused one counted too, the third is out.
    assert_eq!(
        error_code(&planner.call("give", r#"{"item":5,"target":67}"#)),
        Some(-32003)
    );
    let dear = to_line(&planner.call("vendor.sell", r#"{"items":[7]}"#));
    assert!(dear.contains("worth more than 1000"), "{dear}");
    let quest = to_line(&planner.call(
        "goal.start",
        r#"{"kind":"quest","spec":{"steps":[{"give":"Key","to":"Someone"}]}}"#,
    ));
    assert!(quest.contains("never gives to players"), "{quest}");
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn content_rules_refuse_what_they_cannot_check() {
    let audit = audit_path("closed");
    let (bridge, _listener) = scoped_bridge(&scopes_file(), &audit);
    let mut planner = Client::connect(bridge.address);
    planner.call("auth", &format!(r#"{{"token":"{PLANNER}"}}"#));
    // A target the session cannot describe may be a player.
    let unknown = to_line(&planner.call("give", r#"{"item":5,"target":99}"#));
    assert!(unknown.contains("cannot be told apart"), "{unknown}");
    // An item that cannot be valued is not sold under a sale limit.
    let unvalued = to_line(&planner.call("vendor.sell", r#"{"items":[8]}"#));
    assert!(unvalued.contains("not in the inventory"), "{unvalued}");
    // A trade is always with a player.
    let trade = to_line(&planner.call("trade.add", r#"{"id":5}"#));
    assert!(trade.contains("a trade is with a player"), "{trade}");
    let written = std::fs::read_to_string(&audit).unwrap();
    assert!(
        written
            .lines()
            .any(|l| l.contains(r#""method":"trade.add""#) && l.contains(r#""ok":false"#)),
        "the refusal is audited: {written}"
    );
    let _ = std::fs::remove_file(&audit);
}

#[test]
fn the_agent_pauses_itself_on_its_session() {
    let audit = audit_path("pause");
    let (commands, from_bridge) = mpsc::channel::<SessionCommand>();
    let options = BridgeOptions {
        address: "127.0.0.1:0".parse().unwrap(),
        token: TOKEN.to_owned(),
        access: Access::Act,
        audit: Some(audit.clone()),
        actions_per_minute: 10,
        world: None,
        knowledge: None,
        scopes: Vec::new(),
        act_with_window: true,
    };
    let bridge = start(options, vec![("alpha".to_owned(), commands)]).unwrap();
    let mut client = Client::connect(bridge.address);
    client.call("auth", &format!(r#"{{"token":"{TOKEN}"}}"#));
    let paused = to_line(&client.call("agent.pause", r#"{"paused":true}"#));
    assert!(paused.contains(r#""status":"paused""#), "{paused}");
    assert_eq!(error_code(&client.call("agent.pause", "{}")), Some(-32602));
    let sent: Vec<SessionCommand> = from_bridge.try_iter().collect();
    use ac_runtime::agent::AgentPause;
    assert!(sent.iter().any(|c| matches!(
        c,
        SessionCommand::AgentPause(AgentPause::ActWithWindow(true))
    )));
    assert!(
        sent.iter()
            .any(|c| matches!(c, SessionCommand::AgentPause(AgentPause::Agent(true))))
    );
    let _ = std::fs::remove_file(&audit);
}
