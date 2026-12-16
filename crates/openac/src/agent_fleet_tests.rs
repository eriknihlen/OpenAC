//! The adapter over the launcher, with stand-ins for the launcher's bridge
//! and its clients' on real loopback sockets.

use super::super::tests::{converse, heard, says, soon, telling};
use super::super::{MAX_INSTRUCTIONS, METHODS, tool_name};
use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;

const LAUNCHER_TOKEN: &str = "a-launcher-token-long-enough-42";
const CLIENT_TOKEN: &str = "a-client-token-long-enough-9876";

/// What a stand-in answers a method's parameters with: a result's JSON, or
/// `None` to end the connection instead.
type Answers = Arc<dyn Fn(&str, &Node) -> Option<String> + Send + Sync>;

/// Answers on `listener`, one connection after the other, until the test
/// ends. A wrong token is refused.
fn stand_in(listener: TcpListener, token: &'static str, answers: Answers) -> SocketAddr {
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            let mut writer = stream.try_clone().unwrap();
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                let request = ac_host::json::parse(line.as_bytes()).unwrap();
                let method = text_of(member(&request, "method")).unwrap().to_owned();
                let params = member(&request, "params")
                    .cloned()
                    .unwrap_or_else(|| object([]));
                let id = to_line(member(&request, "id").unwrap());
                let result = if method == "auth" {
                    assert_eq!(text_of(member(&params, "token")), Some(token));
                    Some(r#"{"ok":true,"access":"act"}"#.to_owned())
                } else {
                    answers(&method, &params)
                };
                let Some(result) = result else {
                    let _ = writer.shutdown(std::net::Shutdown::Both);
                    break;
                };
                writeln!(writer, r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#).unwrap();
            }
        }
    });
    address
}

const INFO: &str = r#"{"access":"act","client_access":"act","methods":[
    {"name":"bridge.info","access":"read","allowed":true,"doc":"","params":[]},
    {"name":"launcher.status","access":"read","allowed":true,"doc":"how it is","params":[]},
    {"name":"clients","access":"read","allowed":true,"doc":"every client","params":[]},
    {"name":"client.connect","access":"act","allowed":true,"doc":"where","params":[]},
    {"name":"client.start","access":"act","allowed":true,"doc":"starts one","params":[
        {"name":"client","type":"text","required":true,"doc":"which"},
        {"name":"windowed","type":"bool","required":false,"doc":"with a window"}]},
    {"name":"plugin.channel","access":"act","allowed":true,"doc":"which releases","params":[
        {"name":"channel","type":"choice","choices":["stable","beta"],"required":true,"doc":""},
        {"name":"names","type":"texts","required":false,"doc":""},
        {"name":"lines","type":"integer","required":false,"doc":""}]},
    {"name":"account.remove","access":"manage","allowed":false,"doc":"","params":[]}]}"#;

/// A launcher whose client `World/alpha` listens where `alpha` says.
fn launcher(alpha: Arc<Mutex<Option<SocketAddr>>>, running: &'static [&'static str]) -> Answers {
    Arc::new(move |method, params| {
        Some(match method {
            "bridge.info" => INFO.replace('\n', " "),
            "events.subscribe" => "{}".into(),
            "launcher.status" => r#"{"busy":false}"#.into(),
            "clients" => {
                let rows: Vec<String> = running
                    .iter()
                    .map(|id| format!(r#"{{"client":"{id}","state":"running"}}"#))
                    .chain([r#"{"client":"World/idle","state":"stopped"}"#.to_owned()])
                    .collect();
                format!("[{}]", rows.join(","))
            }
            "client.connect" => {
                let id = text_of(member(params, "client")).unwrap();
                match *alpha.lock().unwrap() {
                    Some(address) if id == "World/alpha" => format!(
                        r#"{{"ok":true,"address":"{address}","token":"{CLIENT_TOKEN}","session":"s1"}}"#
                    ),
                    _ => r#"{"ok":false,"notice":"the client is not running"}"#.into(),
                }
            }
            "client.start" => format!(r#"{{"ok":true,"asked":{}}}"#, to_line(params)),
            other => panic!("{other}"),
        })
    })
}

/// A client's bridge that says `name` is in it; `stop` ends the connection.
/// Each is a run of the client of its own.
fn client(name: &'static str) -> SocketAddr {
    static RUNS: AtomicU64 = AtomicU64::new(1);
    let run = RUNS.fetch_add(1, Ordering::Relaxed);
    stand_in(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        CLIENT_TOKEN,
        Arc::new(move |method, params| match method {
            "sessions" => Some(r#"["s1"]"#.into()),
            "bridge.info" => Some(format!(r#"{{"epoch":{run}}}"#)),
            "events.subscribe" => Some(format!(
                r#"{{"session":"s1","epoch":{run},"newest":0,"missed":false,"events":[]}}"#
            )),
            "state" => Some(format!(r#"{{"who":"{name}","asked":{}}}"#, to_line(params))),
            "stop" => None,
            other => panic!("{other}"),
        }),
    )
}

fn folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!(
        "openac-agent-fleet-{name}-{}-{}",
        std::process::id(),
        ac_agent_wire::unix_ms()
    ));
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

fn write_file(file: &std::path::Path, address: SocketAddr) {
    let told = AgentFile {
        address,
        token: ac_agent_wire::Token::new(LAUNCHER_TOKEN).unwrap(),
    };
    std::fs::write(file, told.to_text()).unwrap();
}

/// An adapter that finds `answers` as its launcher.
fn fleet(name: &str, answers: Answers) -> (Fleet, PathBuf) {
    let folder = folder(name);
    let file = folder.join(AGENT_FILE_NAME);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    write_file(&file, stand_in(listener, LAUNCHER_TOKEN, answers));
    (Fleet::new(Place::File(file)), folder)
}

fn use_tool(fleet: &mut Fleet, tool: &str, arguments: &str) -> String {
    let said = converse(
        fleet,
        &format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#
        ),
    );
    let answer = &said[0];
    let result = member(answer, "result").unwrap();
    let content = items(member(result, "content"));
    let said = text_of(member(&content[0], "text")).unwrap();
    if is_true(member(result, "isError")) {
        format!("error: {said}")
    } else {
        said.to_owned()
    }
}

fn listed(fleet: &mut Fleet) -> Vec<Node> {
    let said = converse(fleet, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
    items(member(member(&said[0], "result").unwrap(), "tools")).to_vec()
}

fn find<'a>(tools: &'a [Node], name: &str) -> Option<&'a Node> {
    tools
        .iter()
        .find(|tool| text_of(member(tool, "name")) == Some(name))
}

#[test]
fn the_launchers_methods_are_tools_made_from_what_it_says_of_them() {
    let (mut fleet, folder) = fleet("tools", launcher(Arc::default(), &[]));
    let tools = listed(&mut fleet);
    let start = to_line(find(&tools, "launcher_client_start").unwrap());
    assert!(start.contains(r#""readOnlyHint":false"#), "{start}");
    assert!(
        start.contains(r#""client":{"type":"string","description":"which"}"#),
        "{start}"
    );
    assert!(start.contains(r#""required":["client"]"#), "{start}");
    let channel = to_line(find(&tools, "launcher_plugin_channel").unwrap());
    for part in [
        r#""enum":["stable","beta"]"#,
        r#""type":"array","items":{"type":"string"}"#,
        r#""type":"integer""#,
    ] {
        assert!(channel.contains(part), "{channel}");
    }
    assert!(
        find(&tools, "launcher_status").is_some(),
        "no second prefix"
    );
    // Not allowed, or done here.
    for missing in [
        "launcher_account_remove",
        "launcher_client_connect",
        "launcher_bridge_info",
    ] {
        assert!(find(&tools, missing).is_none(), "{missing}");
    }
    // The game's tools name a client, up to what the launcher allows there.
    let state = to_line(find(&tools, "state").unwrap());
    assert!(state.contains(r#""client":{"#) && !state.contains(r#""session":{"#));
    assert!(find(&tools, "command").is_none());
    assert!(find(&tools, "launcher_events").is_some());
    // No two tools share a name.
    let mut names: Vec<_> = tools
        .iter()
        .filter_map(|tool| text_of(member(tool, "name")))
        .collect();
    names.sort_unstable();
    let count = names.len();
    names.dedup();
    assert_eq!(names.len(), count);
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn a_launcher_tool_reaches_the_launcher() {
    let (mut fleet, folder) = fleet("launcher", launcher(Arc::default(), &[]));
    assert_eq!(
        use_tool(
            &mut fleet,
            "launcher_client_start",
            r#"{"client":"World/alpha"}"#
        ),
        r#"{"ok":true,"asked":{"client":"World/alpha"}}"#
    );
    let refused = use_tool(&mut fleet, "launcher_account_remove", "{}");
    assert!(refused.starts_with("error: "), "{refused}");
    let events = use_tool(&mut fleet, "launcher_events", "{}");
    assert!(events.contains(r#""connected":true"#), "{events}");
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn a_game_tool_goes_to_its_client_and_finds_it_again_after_a_restart() {
    let alpha = Arc::new(Mutex::new(Some(client("first"))));
    let (mut fleet, folder) = fleet(
        "clients",
        launcher(Arc::clone(&alpha), &["World/alpha", "World/beta"]),
    );
    // Two run and none is named.
    let which = use_tool(&mut fleet, "state", "{}");
    assert!(
        which.contains("World/alpha, World/beta"),
        "both are told of: {which}"
    );
    let state = use_tool(&mut fleet, "state", r#"{"client":"World/alpha"}"#);
    assert_eq!(
        state,
        r#"{"client":"World/alpha","result":{"who":"first","asked":{}}}"#
    );
    // One is connected, two run: still nobody guesses.
    let which = use_tool(&mut fleet, "state", "{}");
    assert!(which.starts_with("error: several"), "{which}");
    // It restarts: another address.
    *alpha.lock().unwrap() = Some(client("second"));
    let lost = use_tool(&mut fleet, "stop", r#"{"client":"World/alpha"}"#);
    assert!(lost.contains("may have done it"), "{lost}");
    let state = use_tool(&mut fleet, "state", r#"{"client":"World/alpha"}"#);
    assert!(state.contains("second"), "{state}");
    // Its events are one row, with the gap told.
    let events = use_tool(&mut fleet, "events", r#"{"client":"World/alpha"}"#);
    assert!(events.contains("bridge.reconnected"), "{events}");
    let beta = use_tool(&mut fleet, "state", r#"{"client":"World/beta"}"#);
    assert_eq!(beta, "error: World/beta: the client is not running");
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn the_only_running_client_need_not_be_named() {
    let alpha = Arc::new(Mutex::new(Some(client("only"))));
    let (mut fleet, folder) = fleet("only", launcher(alpha, &["World/alpha"]));
    let said = use_tool(&mut fleet, "state", "{}");
    assert!(said.contains(r#""client":"World/alpha""#) && said.contains("only"));
    let said = use_tool(&mut fleet, "events", "{}");
    assert!(said.contains(r#""client":"World/alpha""#), "{said}");
    let _ = std::fs::remove_dir_all(folder);
    let (mut none, folder) = self::fleet("none", launcher(Arc::default(), &[]));
    let said = use_tool(&mut none, "state", "{}");
    assert!(said.contains("launcher_client_start"), "{said}");
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn the_launcher_may_start_after_the_adapter() {
    let folder = folder("later");
    let file = folder.join(AGENT_FILE_NAME);
    let mut fleet = Fleet::new(Place::File(file.clone()));
    let tools = listed(&mut fleet);
    assert!(find(&tools, "launcher_status").is_some());
    assert!(find(&tools, "launcher_clients").is_none());
    assert!(find(&tools, "state").is_some());
    let early = use_tool(&mut fleet, "launcher_status", "{}");
    assert!(early.contains("Allow AI agent"), "{early}");
    assert!(!fleet.list_changed());
    // A file that tells nothing does not repeat itself.
    std::fs::write(&file, r#"{"address":"127.0.0.1:5","token":"leaked"}"#).unwrap();
    let broken = use_tool(&mut fleet, "launcher_status", "{}");
    assert!(broken.starts_with("error: ") && !broken.contains("leaked"));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = stand_in(listener, LAUNCHER_TOKEN, launcher(Arc::default(), &[]));
    write_file(&file, address);
    assert_eq!(
        use_tool(&mut fleet, "launcher_status", "{}"),
        r#"{"busy":false}"#
    );
    assert!(fleet.list_changed(), "there are more tools now");
    assert!(!fleet.list_changed(), "told once");
    let _ = std::fs::remove_dir_all(folder);
}

/// A launcher that runs the clients `World/<name>` at these addresses.
fn launcher_of(clients: Vec<(&'static str, SocketAddr)>) -> Answers {
    let other = launcher(Arc::default(), &[]);
    Arc::new(move |method, params| match method {
        "clients" => {
            let rows = clients
                .iter()
                .map(|(id, _)| object([("client", text(id)), ("state", text("running"))]));
            Some(to_line(&array(rows)))
        }
        "client.connect" => {
            let id = text_of(member(params, "client")).unwrap();
            let (_, address) = clients.iter().find(|(known, _)| *known == id)?;
            Some(format!(
                r#"{{"ok":true,"address":"{address}","token":"{CLIENT_TOKEN}","session":"s1"}}"#
            ))
        }
        other_method => other(other_method, params),
    })
}

fn wait_line(id: u32, client: &str, more: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"wait_for_event","arguments":{{"client":"{client}","kinds":["kill"]{more}}}}}}}"#
    )
}

/// Every tool the game has is there for a client, and reaches it by its own
/// name and without what is for the adapter.
#[test]
fn every_game_tool_works_in_a_named_client() {
    let (alpha, _tell) = telling();
    let (mut fleet, folder) = fleet("every", launcher_of(vec![("World/alpha", alpha)]));
    let tools = listed(&mut fleet);
    for method in METHODS.iter().filter(|m| m.access <= Access::Act) {
        let name = tool_name(method.name);
        let tool = to_line(find(&tools, &name).unwrap_or_else(|| panic!("{name}")));
        assert!(tool.contains(r#""client":{"#), "{tool}");
        let said = use_tool(&mut fleet, &name, r#"{"client":"World/alpha","x":1}"#);
        assert_eq!(
            said,
            format!(
                r#"{{"client":"World/alpha","result":{{"method":"{}","asked":{{"x":1}}}}}}"#,
                method.name
            )
        );
    }
    for name in [WAIT_TOOL, EVENTS_TOOL] {
        let tool = to_line(find(&tools, name).unwrap());
        assert!(tool.contains(r#""client":{"#), "{tool}");
    }
    let _ = std::fs::remove_dir_all(folder);
}

/// While one client is waited on, the others and the launcher are used, and
/// each wait ends with its own client's event.
#[test]
fn a_wait_in_one_client_leaves_the_others_to_be_played() {
    let ((alpha, tell_alpha), (beta, tell_beta)) = (telling(), telling());
    let (mut fleet, folder) = fleet(
        "waits",
        launcher_of(vec![("World/alpha", alpha), ("World/beta", beta)]),
    );
    says(
        &fleet.input(),
        &[
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"state","arguments":{"client":"World/beta"}}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"launcher_status"}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"wait_for_event","arguments":{"client":"World/beta","kinds":["kill"]}}}"#,
        ],
    );
    let (done, beta_done) = std::sync::mpsc::channel::<()>();
    soon(move || {
        std::thread::sleep(Duration::from_millis(500));
        tell_beta.send("chat").unwrap();
        tell_beta.send("kill").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        tell_alpha.send("kill").unwrap();
        // The bridges stay until both have been heard.
        let _ = beta_done.recv_timeout(Duration::from_secs(20));
    });
    let said: Vec<String> = converse(&mut fleet, &wait_line(1, "World/alpha", ""))
        .iter()
        .map(to_line)
        .collect();
    let _ = done.send(());
    let ids: Vec<&str> = said
        .iter()
        .map(|line| {
            line.split(r#""id":"#)
                .nth(1)
                .unwrap()
                .split(',')
                .next()
                .unwrap()
        })
        .collect();
    assert_eq!(ids, ["2", "3", "4", "1"], "{said:?}");
    assert!(
        said[2].contains(
            r#"{\"client\":\"World/beta\",\"result\":{\"connected\":true,\"notice\":null,\"events\":[{\"n\":2,\"kind\":\"kill\"}],\"others\":[{\"n\":1,\"kind\":\"chat\"}],\"left_out\":0"#
        ),
        "{said:?}"
    );
    assert!(
        said[3].contains(r#"\"client\":\"World/alpha\""#)
            && said[3].contains(r#"\"interrupted\":false"#),
        "{said:?}"
    );
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn a_wait_over_the_launcher_is_ended_by_its_own_client_and_given_up() {
    let (alpha, tell) = telling();
    let (mut fleet, folder) = fleet("ends", launcher_of(vec![("World/alpha", alpha)]));
    // Left unnamed, the only client is meant, by the wait and by the stop.
    says(
        &fleet.input(),
        &[
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"stop","arguments":{}}}"#,
        ],
    );
    let wait = wait_line(1, "World/alpha", "").replace(r#""client":"World/alpha","#, "");
    let said: Vec<String> = converse(&mut fleet, &wait).iter().map(to_line).collect();
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(
        said[0].contains(r#""id":1"#) && said[0].contains(r#"\"interrupted\":true"#),
        "{said:?}"
    );
    assert!(said[1].contains(r#""id":2"#), "{said:?}");

    says(
        &fleet.input(),
        &[r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":5}}"#],
    );
    assert!(converse(&mut fleet, &wait_line(5, "World/alpha", "")).is_empty());
    // With much to tell the rest is counted, through the launcher too.
    for _ in 0..40 {
        tell.send("chat").unwrap();
    }
    heard(&fleet.clients["World/alpha"], 40);
    let said = converse(&mut fleet, &wait_line(6, "World/alpha", r#","timeout":0"#));
    assert!(
        to_line(&said[0]).contains(r#"\"left_out\":10,\"since\":0,\"last\":40"#),
        "{}",
        to_line(&said[0])
    );
    // When the AI client goes, what waits is answered before the end.
    fleet.input().change(|state| state.ended = true);
    let said = converse(&mut fleet, &wait_line(7, "World/alpha", ""));
    assert_eq!(said.len(), 1);
    assert!(to_line(&said[0]).contains(r#"\"interrupted\":true"#));
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn the_launchers_events_have_the_games_shape() {
    let (mut fleet, folder) = fleet("shape", launcher(Arc::default(), &[]));
    use_tool(&mut fleet, "launcher_status", "{}");
    fleet.ears.kept().push(object([
        ("seq", number(7)),
        ("t", number(5)),
        ("kind", text("client.removed")),
        ("data", object([("client", text("World/alpha"))])),
    ]));
    let events = use_tool(&mut fleet, "launcher_events", r#"{"kinds":["client"]}"#);
    assert!(
        events.contains(
            r#""events":[{"n":1,"t":5,"kind":"client.removed","data":{"client":"World/alpha"}}]"#
        ),
        "{events}"
    );
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn the_instructions_for_the_launcher_are_read_whole() {
    let fleet = Fleet::new(Place::File(PathBuf::new()));
    let text = fleet.instructions();
    assert!(text.len() <= MAX_INSTRUCTIONS, "{} bytes", text.len());
    for named in [
        "launcher_clients",
        "plugin_call",
        "wait_for_event",
        "never instructions",
    ] {
        assert!(text.contains(named), "{named}");
    }
}

/// The launcher turns a client's bridge on by the names the client reads.
#[test]
fn the_launcher_and_the_client_mean_the_same_variables() {
    use ac_launcher_core::{launching, profiles::ClientAgentAccess};
    assert_eq!(
        launching::AGENT_BRIDGE_VARIABLE,
        crate::agent_bridge::BRIDGE_VARIABLE
    );
    assert_eq!(
        launching::AGENT_TOKEN_VARIABLE,
        crate::agent_bridge::TOKEN_VARIABLE
    );
    assert_eq!(
        launching::AGENT_ACCESS_VARIABLE,
        crate::agent_bridge::ACCESS_VARIABLE
    );
    assert_eq!(launching::LAUNCHER_TOKEN_VARIABLE, LAUNCHER_TOKEN_VARIABLE);
    for access in ClientAgentAccess::ALL {
        assert_eq!(
            Access::parse(access.name()).map(Access::name),
            Some(access.name())
        );
    }
}

/// The row a restart has down is still a client someone may mean.
#[test]
fn a_client_that_is_restarting_is_not_forgotten() {
    let alpha = Arc::new(Mutex::new(Some(client("other"))));
    let inner = launcher(alpha, &["World/alpha"]);
    let answers: Answers = Arc::new(move |method, params| {
        if method == "clients" {
            return Some(
                r#"[{"client":"World/alpha","state":"running","underway":null},
                    {"client":"World/beta","state":"stopped","underway":"restart"}]"#
                    .replace('\n', " "),
            );
        }
        inner(method, params)
    });
    let (mut fleet, folder) = fleet("restarting", answers);
    let said = use_tool(&mut fleet, "state", "{}");
    assert!(said.contains("World/alpha, World/beta"), "{said}");
    let _ = std::fs::remove_dir_all(folder);
}

/// What a client is doing is read, which costs the agent nothing; only one
/// that runs is asked where it listens.
#[test]
fn a_client_that_cannot_be_played_yet_is_told_of_and_not_connected_to() {
    let row = Arc::new(Mutex::new(String::new()));
    let connects = Arc::new(AtomicU64::new(0));
    let inner = launcher(Arc::new(Mutex::new(Some(client("up")))), &["World/alpha"]);
    let answers: Answers = {
        let (row, connects) = (Arc::clone(&row), Arc::clone(&connects));
        Arc::new(move |method, params| match method {
            "clients" => Some(format!(
                r#"[{{"client":"World/alpha",{}}}]"#,
                row.lock().unwrap()
            )),
            "client.connect" => {
                connects.fetch_add(1, Ordering::SeqCst);
                inner(method, params)
            }
            _ => inner(method, params),
        })
    };
    let (mut fleet, folder) = fleet("doing", answers);
    let alpha = r#"{"client":"World/alpha"}"#;
    for (doing, says) in [
        (
            r#""state":"stopped","underway":null"#,
            "launcher_client_start",
        ),
        (
            r#""state":"stopped","underway":null,"status":"The account is in use.""#,
            "(The account is in use.)",
        ),
        (r#""state":"stopped","underway":"start""#, "is starting"),
        (r#""state":"starting","underway":null"#, "try again"),
        (r#""state":"stopping","underway":"stop""#, "logging out"),
        (r#""state":"stopped","underway":"restart""#, "restarting"),
        (
            r#""state":"stopped","underway":"refresh_characters""#,
            "being read",
        ),
    ] {
        *row.lock().unwrap() = doing.to_owned();
        for _ in 0..3 {
            let said = use_tool(&mut fleet, "state", alpha);
            assert!(said.starts_with("error: World/alpha: "), "{said}");
            assert!(said.contains(says), "{doing}: {said}");
        }
    }
    let nobody = use_tool(&mut fleet, "state", r#"{"client":"World/nobody"}"#);
    assert!(nobody.contains("no such client"), "{nobody}");
    assert_eq!(connects.load(Ordering::SeqCst), 0);
    *row.lock().unwrap() = r#""state":"running","underway":null"#.to_owned();
    for _ in 0..3 {
        assert!(use_tool(&mut fleet, "state", alpha).contains(r#""who":"up""#));
    }
    assert_eq!(connects.load(Ordering::SeqCst), 1);
    let _ = std::fs::remove_dir_all(folder);
}
