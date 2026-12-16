//! The adapter over the launcher, with stand-ins for the launcher's bridge
//! and its clients' on real loopback sockets.

use super::super::tests::converse;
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
        {"name":"id","type":"text","required":true,"doc":"which"},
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
                    .map(|id| format!(r#"{{"id":"{id}","state":"running"}}"#))
                    .chain([r#"{"id":"World/idle","state":"stopped"}"#.to_owned()])
                    .collect();
                format!("[{}]", rows.join(","))
            }
            "client.connect" => {
                let id = text_of(member(params, "id")).unwrap();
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
        start.contains(r#""id":{"type":"string","description":"which"}"#),
        "{start}"
    );
    assert!(start.contains(r#""required":["id"]"#), "{start}");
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
            r#"{"id":"World/alpha"}"#
        ),
        r#"{"ok":true,"asked":{"id":"World/alpha"}}"#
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
                r#"[{"id":"World/alpha","state":"running","underway":null},
                    {"id":"World/beta","state":"stopped","underway":"restart"}]"#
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
