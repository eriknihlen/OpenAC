//! `openac agent-mcp`: the agent bridge as a Model Context Protocol server
//! on standard input and output, for AI clients that start their tools as
//! programs.
//!
//! It connects to a running client's bridge (`OPENAC_AGENT_BRIDGE`,
//! `OPENAC_AGENT_TOKEN`), offers every method the bridge allows as a tool
//! (a dot in a method name becomes an underscore, as tool names allow no
//! dots), and keeps the latest events of every session for the `events`
//! tool. It reads no game data and touches no folder of the client's.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ac_host::json::{Node, Value};
use ac_runtime::agent::{
    Access, METHODS, Method, ParamKind, array, boolean, integer, null, object, text, to_line,
};

use crate::agent_bridge::{BRIDGE_VARIABLE, TOKEN_VARIABLE};
use crate::stdio::errln;

/// The verb that runs it.
pub(crate) const VERB: &str = "agent-mcp";

/// The protocol revision answered when the client names none.
const DEFAULT_PROTOCOL: &str = "2025-06-18";
/// Events kept for the `events` tool.
const KEPT_EVENTS: usize = 1000;
/// How long a tool call waits for the bridge.
const PATIENCE: Duration = Duration::from_secs(10);

/// A method's tool name.
fn tool_name(method: &str) -> String {
    method.replace('.', "_")
}

/// The method a tool name stands for.
fn method_of(tool: &str) -> Option<&'static Method> {
    METHODS
        .iter()
        .chain(crate::agent_bridge::HOST_METHODS)
        .find(|m| tool_name(m.name) == tool)
}

/// A parameter's JSON schema.
fn schema(kind: ParamKind, doc: &str) -> Node {
    let typed = |name: &str| object([("type", text(name)), ("description", text(doc))]);
    match kind {
        ParamKind::Id | ParamKind::Integer => typed("integer"),
        ParamKind::Number => typed("number"),
        ParamKind::Text => typed("string"),
        ParamKind::Bool => typed("boolean"),
        ParamKind::Object => typed("object"),
        ParamKind::Choice(names) => object([
            ("type", text("string")),
            ("enum", array(names.iter().map(|n| text(n)))),
            ("description", text(doc)),
        ]),
        ParamKind::Ids => object([
            ("type", text("array")),
            ("items", object([("type", text("integer"))])),
            ("description", text(doc)),
        ]),
        ParamKind::Purchases => object([
            ("type", text("array")),
            (
                "items",
                object([
                    ("type", text("object")),
                    (
                        "properties",
                        object([
                            ("template", object([("type", text("integer"))])),
                            ("count", object([("type", text("integer"))])),
                        ]),
                    ),
                    ("required", array([text("template")])),
                ]),
            ),
            ("description", text(doc)),
        ]),
    }
}

/// The tools a connection allowed `access` is offered.
fn tools(access: Access) -> Node {
    let session = object([
        ("type", text("string")),
        (
            "description",
            text("The session id; leave it out when the client runs one session."),
        ),
    ]);
    let mut tools: Vec<Node> = METHODS
        .iter()
        .chain(crate::agent_bridge::HOST_METHODS)
        .filter(|m| m.access <= access)
        .map(|m| {
            let mut properties: Vec<(&str, Node)> = m
                .params
                .iter()
                .map(|p| (p.name, schema(p.kind, p.doc)))
                .collect();
            properties.push(("session", session.clone()));
            object([
                ("name", text(&tool_name(m.name))),
                ("description", text(m.doc)),
                (
                    "inputSchema",
                    object([
                        ("type", text("object")),
                        ("properties", object(properties)),
                        (
                            "required",
                            array(m.params.iter().filter(|p| p.required).map(|p| text(p.name))),
                        ),
                    ]),
                ),
            ])
        })
        .collect();
    tools.push(object([
        ("name", text("events")),
        (
            "description",
            text(
                "What happened in the sessions (chat, deaths, objects appearing and leaving, \
                 questions, portals, walks, vendors, trades), oldest first, after a number \
                 the last call returned.",
            ),
        ),
        (
            "inputSchema",
            object([
                ("type", text("object")),
                (
                    "properties",
                    object([
                        (
                            "after",
                            schema(ParamKind::Integer, "Only events after this number."),
                        ),
                        (
                            "max",
                            schema(ParamKind::Integer, "At most this many; default 50."),
                        ),
                    ]),
                ),
            ]),
        ),
    ]));
    array(tools)
}

/// The bridge, connected and authenticated.
pub(crate) struct Link {
    writer: TcpStream,
    answers: Receiver<Node>,
    events: Arc<Mutex<VecDeque<(u64, Node)>>>,
    next_id: u64,
}

impl Link {
    pub(crate) fn connect(
        address: &str,
        token: &str,
    ) -> Result<(Self, Access, Vec<String>), String> {
        let address = crate::agent_bridge::parse_address(address)?;
        let stream = TcpStream::connect(address)
            .map_err(|e| format!("cannot reach the agent bridge at {address}: {e}"))?;
        let reader = stream.try_clone().map_err(|e| e.to_string())?;
        let (answer_to, answers) = mpsc::channel();
        let events: Arc<Mutex<VecDeque<(u64, Node)>>> = Arc::default();
        let kept = Arc::clone(&events);
        std::thread::Builder::new()
            .name("agent-mcp-bridge".into())
            .spawn(move || {
                let mut counter: u64 = 0;
                for line in BufReader::new(reader).lines() {
                    let Ok(line) = line else { break };
                    let Ok(node) = ac_host::json::parse(line.as_bytes()) else {
                        continue;
                    };
                    if text_of(member(&node, "method")) == Some("event") {
                        counter += 1;
                        let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
                        if kept.len() >= KEPT_EVENTS {
                            kept.pop_front();
                        }
                        kept.push_back((
                            counter,
                            member(&node, "params").cloned().unwrap_or_else(null),
                        ));
                    } else if answer_to.send(node).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let mut link = Self {
            writer: stream,
            answers,
            events,
            next_id: 0,
        };
        let auth = link.call("auth", object([("token", text(token))]))?;
        let access = text_of(member(&auth, "access"))
            .and_then(Access::parse)
            .unwrap_or(Access::Read);
        let sessions = match link.call("sessions", object([]))?.value {
            Value::Array(ids) => ids
                .iter()
                .filter_map(|n| text_of(Some(n)).map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        };
        for session in &sessions {
            link.call("events.subscribe", object([("session", text(session))]))?;
        }
        Ok((link, access, sessions))
    }

    /// One request to the bridge and its answer: the result, or the
    /// error's words.
    pub(crate) fn call(&mut self, method: &str, params: Node) -> Result<Node, String> {
        self.next_id += 1;
        let id = self.next_id;
        let mut line = to_line(&object([
            ("jsonrpc", text("2.0")),
            ("id", integer(id)),
            ("method", text(method)),
            ("params", params),
        ]));
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .map_err(|e| format!("the agent bridge has gone: {e}"))?;
        loop {
            let answer = match self.answers.recv_timeout(PATIENCE) {
                Ok(answer) => answer,
                Err(RecvTimeoutError::Timeout) => {
                    return Err("the agent bridge did not answer".into());
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("the agent bridge has gone".into());
                }
            };
            // An answer to an earlier call that gave up waiting is skipped.
            if member(&answer, "id").map(ac_runtime::agent::to_line) != Some(id.to_string()) {
                continue;
            }
            if let Some(error) = member(&answer, "error") {
                return Err(text_of(member(error, "message"))
                    .unwrap_or("the bridge refused")
                    .to_owned());
            }
            return Ok(member(&answer, "result").cloned().unwrap_or_else(null));
        }
    }

    pub(crate) fn events(&self, after: u64, max: usize) -> Node {
        let kept = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        let picked: Vec<&(u64, Node)> = kept.iter().filter(|(n, _)| *n > after).take(max).collect();
        let last = picked.last().map_or(after, |(n, _)| *n);
        object([
            (
                "events",
                array(
                    picked
                        .iter()
                        .map(|(n, event)| object([("n", integer(*n)), ("event", event.clone())])),
                ),
            ),
            ("last", integer(last)),
        ])
    }
}

fn member<'a>(node: &'a Node, name: &str) -> Option<&'a Node> {
    match &node.value {
        Value::Object(members) => members.iter().find(|m| m.name == name).map(|m| &m.value),
        _ => None,
    }
}

fn text_of(node: Option<&Node>) -> Option<&str> {
    match &node?.value {
        Value::String(text) => Some(text),
        _ => None,
    }
}

fn number_of(node: Option<&Node>) -> Option<u64> {
    match &node?.value {
        Value::Number(text) => text.parse().ok(),
        _ => None,
    }
}

/// A tool's answer: its JSON as text, flagged when it is an error.
fn tool_result(body: &str, is_error: bool) -> Node {
    object([
        (
            "content",
            array([object([("type", text("text")), ("text", text(body))])]),
        ),
        ("isError", boolean(is_error)),
    ])
}

/// Answers one MCP request; none for a notification.
fn answer(link: &mut Link, access: Access, request: &Node) -> Option<Node> {
    let id = member(request, "id")?.clone();
    let method = text_of(member(request, "method")).unwrap_or_default();
    let params = member(request, "params");
    let result = match method {
        "initialize" => Ok(object([
            (
                "protocolVersion",
                text(
                    params
                        .and_then(|p| text_of(member(p, "protocolVersion")))
                        .unwrap_or(DEFAULT_PROTOCOL),
                ),
            ),
            ("capabilities", object([("tools", object([]))])),
            (
                "serverInfo",
                object([
                    ("name", text("openac")),
                    ("version", text(env!("CARGO_PKG_VERSION"))),
                ]),
            ),
            (
                "instructions",
                text(
                    "Play an OpenAC session: read `state`, `objects`, `hostiles` and `events`, \
                     then act (`go_to`, `use`, `attack`, `cast`, ...). Every action answers \
                     whether it was taken; its effect arrives as events.",
                ),
            ),
        ])),
        "ping" => Ok(object([])),
        "tools/list" => Ok(object([("tools", tools(access))])),
        "tools/call" => {
            let name = params
                .and_then(|p| text_of(member(p, "name")))
                .unwrap_or_default();
            let arguments = params
                .and_then(|p| member(p, "arguments"))
                .cloned()
                .unwrap_or_else(|| object([]));
            Ok(if name == "events" {
                let after = number_of(member(&arguments, "after")).unwrap_or(0);
                let max = number_of(member(&arguments, "max"))
                    .and_then(|m| usize::try_from(m).ok())
                    .unwrap_or(50);
                tool_result(&to_line(&link.events(after, max)), false)
            } else if let Some(method) = method_of(name).filter(|m| m.access <= access) {
                match link.call(method.name, arguments) {
                    Ok(result) => tool_result(&to_line(&result), false),
                    Err(error) => tool_result(&error, true),
                }
            } else {
                tool_result(&format!("no tool {name}"), true)
            })
        }
        _ => Err((-32601, format!("no method {method}"))),
    };
    Some(match result {
        Ok(result) => object([("jsonrpc", text("2.0")), ("id", id), ("result", result)]),
        Err((code, message)) => object([
            ("jsonrpc", text("2.0")),
            ("id", id),
            (
                "error",
                object([("code", integer(code)), ("message", text(&message))]),
            ),
        ]),
    })
}

/// Runs the adapter until standard input ends.
pub(crate) fn run() -> ExitCode {
    let address = std::env::var(BRIDGE_VARIABLE).unwrap_or_default();
    let token = std::env::var(TOKEN_VARIABLE).unwrap_or_default();
    if address.trim().is_empty() || token.trim().is_empty() {
        errln!(
            "openac agent-mcp: set {BRIDGE_VARIABLE} and {TOKEN_VARIABLE} to the running client's bridge"
        );
        return ExitCode::from(2);
    }
    let (mut link, access, sessions) = match Link::connect(address.trim(), token.trim()) {
        Ok(connected) => connected,
        Err(error) => {
            errln!("openac agent-mcp: {error}");
            return ExitCode::from(1);
        }
    };
    errln!(
        "openac agent-mcp: connected (access {}, sessions {})",
        access.name(),
        sessions.join(", ")
    );
    let stdout = std::io::stdout();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match ac_host::json::parse(line.as_bytes()) {
            Ok(request) => answer(&mut link, access, &request),
            Err(_) => Some(object([
                ("jsonrpc", text("2.0")),
                ("id", null()),
                (
                    "error",
                    object([("code", integer(-32700)), ("message", text("not JSON"))]),
                ),
            ])),
        };
        if let Some(reply) = reply {
            let mut out = to_line(&reply);
            out.push('\n');
            let mut stdout = stdout.lock();
            if stdout
                .write_all(out.as_bytes())
                .and_then(|()| stdout.flush())
                .is_err()
            {
                break;
            }
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_have_no_dots_and_map_back() {
        for m in METHODS {
            let name = tool_name(m.name);
            assert!(
                name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "{name}"
            );
            assert_eq!(method_of(&name).map(|m| m.name), Some(m.name));
        }
    }

    #[test]
    fn read_access_offers_no_actions() {
        let listed = to_line(&tools(Access::Read));
        assert!(listed.contains("\"state\""));
        assert!(!listed.contains("\"give\""));
        assert!(!listed.contains("\"command\""));
        let all = to_line(&tools(Access::Command));
        assert!(all.contains("\"vendor_buy\"") && all.contains("\"command\""));
        // Every schema reads back as JSON.
        assert!(ac_host::json::parse(all.as_bytes()).is_ok());
    }
}
