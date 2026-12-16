//! `openac agent-mcp` over the launcher: what an AI client gets when the
//! player allowed an AI agent in the launcher's settings.
//!
//! It finds the launcher's bridge in `agent.json` in the settings folder and
//! offers the launcher's methods as tools (`launcher_*`, made from what
//! `bridge.info` says of them, so this client knows nothing of the launcher)
//! beside the game's own tools, each with a `client` parameter. A client is
//! connected to on its first use, through the launcher, and again after it
//! restarted: its address and token are new then.
//!
//! The launcher may start later, end and start again. Until it is found only
//! `launcher_status` stands for its tools; the AI client is told when the
//! list is another.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use ac_agent_wire::{AGENT_FILE_NAME, AgentFile};
use ac_host::json::{Member, Node, Value};
use ac_host::{PathOverrides, PathSet, SystemPlatform};
use ac_runtime::agent::{Access, array, boolean, object, text, to_line};

use super::{
    Adapter, EVENTS_TOOL, Ears, Failure, INSTRUCTIONS, Input, Link, Results, Served, VERB,
    WAIT_TOOL, listing, member, method_of, serve, text_of, told, tools, wanted,
};
use crate::stdio::errln;

/// The launcher's bridge, when the environment names it instead of the file.
const LAUNCHER_BRIDGE_VARIABLE: &str = "OPENAC_LAUNCHER_BRIDGE";
const LAUNCHER_TOKEN_VARIABLE: &str = "OPENAC_LAUNCHER_TOKEN";

/// How long the launcher may take to answer: starting a client and looking
/// a plugin up take a while.
const LAUNCHER_PATIENCE: Duration = Duration::from_secs(90);

/// What every launcher tool's name starts with.
const PREFIX: &str = "launcher_";
/// The launcher's events, kept here.
const LAUNCHER_EVENTS_TOOL: &str = "launcher_events";
/// The one launcher tool offered before the launcher was found.
const STATUS_METHOD: &str = "launcher.status";
/// What is done here and not offered: the events are kept for
/// [`LAUNCHER_EVENTS_TOOL`], and a client's token is nothing for a conversation.
const NOT_OFFERED: &[&str] = &[
    "bridge.info",
    "events.subscribe",
    "events.unsubscribe",
    "client.connect",
];

const FLEET_INSTRUCTIONS: &str = "Uses the OpenAC launcher (Asheron's Call) and plays in the game \
    clients it starts. First `launcher_clients`: every saved account as a client \
    <server>/<account>, running or not. `launcher_client_start` starts one, \
    `launcher_client_stop` logs it out; long work answers an operation, whose end comes as \
    `operation.finished` in `launcher_events` and in `launcher_operations`. Every other tool \
    plays in one client: name it with `client` (it may be left out while only one runs); the \
    answer is `{client, result}` and says which one it was. What \
    cannot be undone, and what a plugin may do, the launcher asks about first: show the answer \
    to your user and call again only when they agree. In a client: ";

/// Where the launcher's bridge is found.
enum Place {
    /// The file the launcher writes.
    File(PathBuf),
    /// Named by the environment.
    Named { address: String, token: String },
}

impl Place {
    fn find(&self) -> Result<(String, String), String> {
        match self {
            Self::Named { address, token } => Ok((address.clone(), token.clone())),
            Self::File(path) => {
                let bytes = std::fs::read(path).map_err(|error| {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        "no launcher that allows an AI agent is running".to_owned()
                    } else {
                        format!("{} cannot be read: {error}", path.display())
                    }
                })?;
                let file = AgentFile::parse(&bytes)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                Ok((file.address.to_string(), file.token.reveal().to_owned()))
            }
        }
    }
}

/// A launcher method as a tool, from `bridge.info`.
struct LauncherTool {
    method: String,
    tool: Node,
}

/// The tool name of the launcher's `method`.
fn launcher_tool_name(method: &str) -> String {
    let name = method.replace('.', "_");
    if name.starts_with(PREFIX) {
        name
    } else {
        format!("{PREFIX}{name}")
    }
}

/// A launcher parameter's JSON schema.
fn parameter(node: &Node) -> Node {
    let doc = text_of(member(node, "doc")).unwrap_or_default();
    let mut members = match text_of(member(node, "type")).unwrap_or_default() {
        "bool" => vec![("type", text("boolean"))],
        "integer" => vec![("type", text("integer")), ("minimum", number(0))],
        "texts" => vec![
            ("type", text("array")),
            ("items", object([("type", text("string"))])),
        ],
        "choice" => vec![
            ("type", text("string")),
            (
                "enum",
                member(node, "choices")
                    .cloned()
                    .unwrap_or_else(|| array([])),
            ),
        ],
        _ => vec![("type", text("string"))],
    };
    members.push(("description", text(doc)));
    object(members)
}

fn number(value: u32) -> Node {
    Node::made(Value::Number(value.to_string()))
}

fn items(node: Option<&Node>) -> &[Node] {
    match node.map(|node| &node.value) {
        Some(Value::Array(items)) => items,
        _ => &[],
    }
}

fn is_true(node: Option<&Node>) -> bool {
    matches!(node.map(|node| &node.value), Some(Value::Bool(true)))
}

fn tool(name: &str, doc: &str, reads: bool, properties: Node, required: Node) -> Node {
    object([
        ("name", text(name)),
        ("description", text(doc)),
        ("annotations", object([("readOnlyHint", boolean(reads))])),
        (
            "inputSchema",
            object([
                ("type", text("object")),
                ("properties", properties),
                ("required", required),
            ]),
        ),
    ])
}

/// The tools for the methods `info` lists and allows.
fn launcher_tools(info: &Node) -> Vec<LauncherTool> {
    items(member(info, "methods"))
        .iter()
        .filter(|method| is_true(member(method, "allowed")))
        .filter_map(|method| {
            let name = text_of(member(method, "name"))?;
            if NOT_OFFERED.contains(&name) {
                return None;
            }
            let params = items(member(method, "params"));
            let names = |only_required: bool| {
                params
                    .iter()
                    .filter(move |param| !only_required || is_true(member(param, "required")))
                    .filter_map(|param| Some((text_of(member(param, "name"))?, param)))
            };
            Some(LauncherTool {
                method: name.to_owned(),
                tool: tool(
                    &launcher_tool_name(name),
                    text_of(member(method, "doc")).unwrap_or_default(),
                    text_of(member(method, "access")) == Some("read"),
                    object(names(false).map(|(name, param)| (name, parameter(param)))),
                    array(names(true).map(|(name, _)| text(name))),
                ),
            })
        })
        .collect()
}

/// `node` with its member `name` changed by `change`.
fn change_member(node: &mut Node, name: &str, change: impl FnOnce(&mut Node)) {
    if let Value::Object(members) = &mut node.value
        && let Some(member) = members.iter_mut().find(|m| m.name == name)
    {
        change(&mut member.value);
    }
}

/// The game's tools, each with the client it is for. A client of the
/// launcher's runs one session, so there is none to name.
fn game_tools(access: Access) -> Vec<Node> {
    let client = object([
        ("type", text("string")),
        (
            "description",
            text(
                "Which game client, <server>/<account> as launcher_clients lists it; leave it \
                 out while only one runs.",
            ),
        ),
    ]);
    let Value::Array(mut all) = tools(access).value else {
        return Vec::new();
    };
    for tool in &mut all {
        change_member(tool, "inputSchema", |schema| {
            change_member(schema, "properties", |properties| {
                if let Value::Object(members) = &mut properties.value {
                    members.retain(|m| m.name != "session");
                    members.push(Member {
                        value: client.clone(),
                        ..Member::made("client", Value::Null)
                    });
                }
            });
        });
    }
    all
}

/// `arguments` without `client`, which is for this adapter.
fn without_client(arguments: &Node) -> Node {
    match &arguments.value {
        Value::Object(members) => Node::made(Value::Object(
            members
                .iter()
                .filter(|m| m.name != "client")
                .cloned()
                .collect(),
        )),
        _ => arguments.clone(),
    }
}

/// The launcher, connected or not, and the clients used so far.
struct Fleet {
    place: Place,
    link: Option<Link>,
    /// What the launcher offered when last connected.
    offered: Vec<LauncherTool>,
    /// What it lets agents do in the game.
    game_access: Access,
    ears: Ears,
    /// It has been connected before.
    found_once: bool,
    /// By the launcher's id. One that ended stays for its events.
    clients: BTreeMap<String, Adapter>,
    /// The tools as the AI client last heard of them.
    listed: Option<String>,
    changed: bool,
}

impl Fleet {
    fn new(place: Place) -> Self {
        Self {
            place,
            link: None,
            offered: Vec::new(),
            game_access: Access::Command,
            ears: Ears::default(),
            found_once: false,
            clients: BTreeMap::new(),
            listed: None,
            changed: false,
        }
    }

    /// The connection to the launcher, made now when there is none.
    fn launcher(&mut self) -> Result<&mut Link, String> {
        if self
            .link
            .as_ref()
            .is_some_and(|link| link.gone.load(Ordering::Acquire))
        {
            self.link = None;
        }
        if self.link.is_none() {
            let link = self.connect().map_err(|why| {
                format!(
                    "no connection to the OpenAC launcher ({why}). Ask your user to start the \
                     launcher and turn on Settings, Allow AI agent; then call again."
                )
            })?;
            self.link = Some(link);
        }
        Ok(self.link.as_mut().expect("connected above"))
    }

    fn connect(&mut self) -> Result<Link, String> {
        let (address, token) = self.place.find()?;
        let (mut link, _) = Link::open(&address, &token, &self.ears)?;
        let mut ask = |method: &str| {
            link.call_for(method, object([]), LAUNCHER_PATIENCE)
                .map_err(|(Failure::NotSent(why) | Failure::Said(why))| why)
        };
        let info = ask("bridge.info")?;
        ask("events.subscribe")?;
        self.offered = launcher_tools(&info);
        self.game_access = text_of(member(&info, "client_access"))
            .and_then(Access::parse)
            .unwrap_or(Access::Read);
        errln!(
            "openac agent-mcp: connected to the launcher (access {}, in the game {})",
            text_of(member(&info, "access")).unwrap_or("unknown"),
            self.game_access.name()
        );
        if self.found_once {
            self.ears.kept().reconnect();
        }
        self.found_once = true;
        let now = to_line(&self.all_tools());
        if self.listed.as_ref().is_some_and(|listed| *listed != now) {
            self.listed = Some(now);
            self.changed = true;
        }
        Ok(link)
    }

    /// One launcher call, over a new connection when the last one had gone
    /// before the request was out.
    fn ask_launcher(&mut self, method: &str, params: &Node) -> Result<Node, String> {
        for _ in 0..2 {
            match self
                .launcher()?
                .call_for(method, params.clone(), LAUNCHER_PATIENCE)
            {
                Ok(result) => return Ok(result),
                Err(Failure::Said(why)) => return Err(why),
                Err(Failure::NotSent(_)) => self.link = None,
            }
        }
        Err("the launcher closes the connection at once; nothing was done".into())
    }

    fn all_tools(&self) -> Node {
        let mut all: Vec<Node> = self.offered.iter().map(|t| t.tool.clone()).collect();
        if all.is_empty() {
            all.push(tool(
                &launcher_tool_name(STATUS_METHOD),
                "Whether the launcher is there, and what it is doing. The launcher's other tools \
                 are listed once it is found.",
                true,
                object([]),
                array([]),
            ));
        }
        let game = game_tools(self.game_access);
        // The events tool is the game's, over the launcher's own events.
        if let Some(events) = game
            .iter()
            .find(|tool| text_of(member(tool, "name")) == Some("events"))
        {
            let mut events = events.clone();
            change_member(&mut events, "name", |name| {
                *name = text(LAUNCHER_EVENTS_TOOL)
            });
            change_member(&mut events, "description", |doc| {
                *doc = text(
                    "What happened in the launcher, oldest first: client.changed (a row), \
                     client.removed, operation.finished. Without `after`: the latest. With it: \
                     what came after that number; pass the `last` of the answer before.",
                );
            });
            change_member(&mut events, "inputSchema", |schema| {
                change_member(schema, "properties", |properties| {
                    if let Value::Object(members) = &mut properties.value {
                        members.retain(|m| m.name != "client");
                    }
                });
            });
            all.push(events);
        }
        all.extend(game);
        array(all)
    }

    /// The ids of the clients a game tool may be for: those running, and
    /// those on their way up or down.
    fn running(&mut self) -> Result<Vec<String>, String> {
        let clients = self.ask_launcher("clients", &object([]))?;
        Ok(items(Some(&clients))
            .iter()
            .filter(|row| {
                text_of(member(row, "state")) != Some("stopped")
                    || text_of(member(row, "underway")).is_some()
            })
            .filter_map(|row| text_of(member(row, "id")).map(str::to_owned))
            .collect())
    }

    /// The client a tool is for: the one named, or the only one there is.
    /// Asked of the launcher every time: that only one is connected says
    /// nothing, another may have started since.
    fn which(&mut self, arguments: &Node) -> Result<String, String> {
        if let Some(id) = text_of(member(arguments, "client")) {
            return Ok(id.to_owned());
        }
        match self.running()?.as_slice() {
            [only] => Ok(only.clone()),
            [] => Err(
                "no game client is running: launcher_clients lists them, launcher_client_start \
                 starts one"
                    .into(),
            ),
            several => Err(format!(
                "several game clients run: name one with client ({})",
                several.join(", ")
            )),
        }
    }

    /// The client `id`, connected: through the launcher when it was not, or
    /// when its last connection ended.
    fn client(&mut self, id: &str) -> Result<&mut Adapter, String> {
        if !self.clients.get(id).is_some_and(is_connected) {
            let answer = self.ask_launcher("client.connect", &object([("id", text(id))]))?;
            let told = |name| text_of(member(&answer, name));
            let (Some(address), Some(token)) = (told("address"), told("token")) else {
                return Err(told("notice")
                    .unwrap_or("the launcher does not say where the client is")
                    .to_owned());
            };
            let input = &self.ears.input;
            let adapter = self
                .clients
                .entry(id.to_owned())
                .or_insert_with(|| Adapter::new(address, token, Arc::clone(input)));
            address.clone_into(&mut adapter.address);
            token.clone_into(&mut adapter.token);
            adapter.link = None;
            adapter.link()?;
        }
        Ok(self.clients.get_mut(id).expect("connected above"))
    }

    /// What a launcher tool answers.
    fn launcher_tool(&mut self, name: &str, arguments: &Node) -> Result<Node, String> {
        if name == LAUNCHER_EVENTS_TOOL {
            let trouble = self.launcher().err();
            let wanted = wanted(arguments)?;
            return Ok(listing(&self.ears.kept().pick(&wanted), trouble.as_deref()));
        }
        // Connecting says which tools there are.
        self.launcher()?;
        let method = self
            .offered
            .iter()
            .map(|offered| offered.method.clone())
            .find(|method| launcher_tool_name(method) == name)
            .ok_or_else(|| format!("the launcher has no tool {name}, or does not allow it"))?;
        self.ask_launcher(&method, arguments)
    }

    /// What a game tool answers in client `id`, connected first; none for a
    /// wait that has begun.
    fn game_tool(
        &mut self,
        call: &Node,
        id: &str,
        name: &str,
        arguments: &Node,
    ) -> Option<Result<Node, String>> {
        let arguments = without_client(arguments);
        if let Err(why) = self.client(id) {
            // The events of one that has ended are still here.
            let ended = self.clients.get_mut(id).filter(|_| name == EVENTS_TOOL);
            let Some(ended) = ended else {
                return Some(Err(why));
            };
            let wanted = match wanted(&arguments) {
                Ok(wanted) => wanted,
                Err(why) => return Some(Err(why)),
            };
            return Some(Ok(listing(&ended.ears.kept().pick(&wanted), Some(&why))));
        }
        self.clients.get_mut(id)?.used(call, name, &arguments)
    }
}

/// `result` with the client it is of, always: the caller may not have named
/// it.
fn of_client(id: &str, result: Result<Node, String>) -> Result<Node, String> {
    result
        .map(|result| object([("client", text(id)), ("result", result)]))
        .map_err(|why| format!("{id}: {why}"))
}

fn is_connected(adapter: &Adapter) -> bool {
    adapter
        .link
        .as_ref()
        .is_some_and(|link| !link.gone.load(Ordering::Acquire))
}

impl Served for Fleet {
    fn instructions(&self) -> String {
        format!("{FLEET_INSTRUCTIONS}{INSTRUCTIONS}")
    }

    fn list(&mut self) -> Node {
        let _ = self.launcher();
        let all = self.all_tools();
        self.listed = Some(to_line(&all));
        self.changed = false;
        all
    }

    fn use_tool(&mut self, id: &Node, name: &str, arguments: &Node, out: &mut Results) {
        if name.starts_with(PREFIX) {
            out.push((id.clone(), told(self.launcher_tool(name, arguments))));
            return;
        }
        if method_of(name).is_none() && name != EVENTS_TOOL && name != WAIT_TOOL {
            out.push((id.clone(), told(Err(format!("no tool {name}")))));
            return;
        }
        let client = match self.which(arguments) {
            Ok(client) => client,
            Err(why) => {
                out.push((id.clone(), told(Err(why))));
                return;
            }
        };
        // A call in another client leaves this one's wait alone.
        let ended = self.clients.get_mut(&client).and_then(|c| c.end_wait(true));
        out.extend(ended.map(|(id, answer)| (id, told(of_client(&client, Ok(answer))))));
        if let Some(result) = self.game_tool(id, &client, name, arguments) {
            out.push((id.clone(), told(of_client(&client, result))));
        }
    }

    fn settle(&mut self, all: bool, out: &mut Results) {
        for (client, adapter) in &mut self.clients {
            let ended = adapter.end_wait(all);
            out.extend(ended.map(|(id, answer)| (id, told(of_client(client, Ok(answer))))));
        }
    }

    fn give_up(&mut self, id: &str) {
        for adapter in self.clients.values_mut() {
            adapter.give_up(id);
        }
    }

    fn due(&self) -> Option<Instant> {
        self.clients.values().filter_map(Served::due).min()
    }

    fn input(&self) -> Arc<Input> {
        Arc::clone(&self.ears.input)
    }

    fn list_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }
}

/// Runs the adapter over the launcher until standard input ends.
pub(super) fn run(arguments: &[String]) -> ExitCode {
    let overrides = match arguments {
        [] => PathOverrides::default(),
        [flag, folder] if flag == "--config-dir" => PathOverrides {
            config_directory: Some(folder.clone()),
            ..PathOverrides::default()
        },
        _ => {
            errln!(
                "openac {VERB}: the only option is --config-dir <the launcher's settings folder>"
            );
            return ExitCode::from(2);
        }
    };
    let named = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let place = match (
        named(LAUNCHER_BRIDGE_VARIABLE),
        named(LAUNCHER_TOKEN_VARIABLE),
    ) {
        (Some(address), Some(token)) => Place::Named { address, token },
        _ => match PathSet::resolve(&overrides, &SystemPlatform) {
            Ok(paths) => Place::File(paths.config_directory.join(AGENT_FILE_NAME)),
            Err(error) => {
                errln!("openac {VERB}: {error}");
                return ExitCode::from(2);
            }
        },
    };
    let mut fleet = Fleet::new(place);
    if let Err(why) = fleet.launcher() {
        // Not the end: the launcher may start later.
        errln!("openac {VERB}: {why}");
    }
    serve(&mut fleet)
}

#[cfg(test)]
#[path = "agent_fleet_tests.rs"]
mod tests;
