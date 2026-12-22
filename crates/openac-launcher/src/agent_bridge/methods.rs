//! What the launcher bridge can be asked: every method with what it needs,
//! what it does and its parameters, and the parameters as a request gave
//! them. `bridge.info` lists this table, which is all an adapter needs to
//! offer the methods to an AI.

use ac_agent_wire::RpcError;
use ac_host_core::json::{Member, Node, Value};
use ac_host_core::json_line::{array, boolean, object, text};
use ac_launcher_core::profiles::{ClientAgentAccess, LauncherAgentAccess as Access};

/// The longest text parameter taken.
const MAX_TEXT_PARAM: usize = 1024;
/// The most entries a list parameter may have.
const MAX_LIST_PARAM: usize = 256;

/// What a parameter holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ParamKind {
    Text,
    /// Text that is never written anywhere: not in the audit, not in an
    /// error.
    Secret,
    Bool,
    /// A whole number, 0 or more.
    Integer,
    /// A list of texts.
    Texts,
    /// A list of texts that can hold secrets, as logon commands can: never
    /// written anywhere either.
    SecretTexts,
    /// One of the names.
    Choice(&'static [&'static str]),
}

impl ParamKind {
    /// Its name in `bridge.info`.
    const fn name(self) -> &'static str {
        match self {
            Self::Text | Self::Secret => "text",
            Self::Bool => "bool",
            Self::Integer => "integer",
            Self::Texts | Self::SecretTexts => "texts",
            Self::Choice(_) => "choice",
        }
    }

    /// What a value must be instead, for an error.
    fn wanted(self) -> String {
        match self {
            Self::Text | Self::Secret => format!("text of at most {MAX_TEXT_PARAM} characters"),
            Self::Bool => "true or false".into(),
            Self::Integer => "a whole number, 0 or more".into(),
            Self::Texts | Self::SecretTexts => format!("a list of at most {MAX_LIST_PARAM} texts"),
            Self::Choice(names) => format!("one of {}", names.join(", ")),
        }
    }

    fn fits(self, value: &Value) -> bool {
        let short = |text: &String| text.chars().count() <= MAX_TEXT_PARAM;
        match (self, value) {
            (Self::Text | Self::Secret, Value::String(text)) => short(text),
            (Self::Bool, Value::Bool(_)) => true,
            (Self::Integer, Value::Number(raw)) => raw.parse::<u32>().is_ok(),
            (Self::Texts | Self::SecretTexts, Value::Array(items)) => {
                items.len() <= MAX_LIST_PARAM
                    && items
                        .iter()
                        .all(|item| matches!(&item.value, Value::String(text) if short(text)))
            }
            (Self::Choice(names), Value::String(text)) => names.contains(&text.as_str()),
            _ => false,
        }
    }
}

/// One parameter a method takes.
#[derive(Debug)]
pub(super) struct Param {
    pub name: &'static str,
    pub kind: ParamKind,
    pub required: bool,
    pub doc: &'static str,
}

/// What a method above `read` takes of the action budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cost {
    /// One action.
    Action,
    /// Nothing: it only ends what is under way, and an agent that has spent
    /// its budget must still be able to stop.
    Stop,
    /// Nothing: it changes nothing. It is asked for over and over while a
    /// client starts, so only what it handed out, and a refusal for the
    /// access, is audited.
    Look,
}

/// One method, as `bridge.info` lists it.
#[derive(Debug)]
pub(super) struct Method {
    pub name: &'static str,
    pub access: Access,
    /// Whether the action budget counts it and refuses it.
    pub cost: Cost,
    pub doc: &'static str,
    pub params: &'static [Param],
}

const fn need(name: &'static str, kind: ParamKind, doc: &'static str) -> Param {
    Param {
        name,
        kind,
        required: true,
        doc,
    }
}

const fn may(name: &'static str, kind: ParamKind, doc: &'static str) -> Param {
    Param {
        name,
        kind,
        required: false,
        doc,
    }
}

const fn method(
    name: &'static str,
    access: Access,
    doc: &'static str,
    params: &'static [Param],
) -> Method {
    Method {
        name,
        access,
        cost: Cost::Action,
        doc,
        params,
    }
}

const fn stop(name: &'static str, doc: &'static str, params: &'static [Param]) -> Method {
    Method {
        name,
        access: Access::Act,
        cost: Cost::Stop,
        doc,
        params,
    }
}

use Access::{Act, Manage, Read};
use ParamKind::{Bool, Choice, Integer, Secret, SecretTexts, Text, Texts};

const CLIENT: Param = need("client", Text, "<server>/<account>, as clients lists it");
const PLUGIN: Param = need("id", Text, "the plugin id, as plugins lists it");
const CHARACTER: Param = need("character", Text, "one of the account's characters");
const CONFIRM: Param = may(
    "confirm",
    Bool,
    "must be true to do it; without it the answer says what would go",
);
const ACCEPT: Param = may(
    "accept_permissions",
    Texts,
    "the permissions agreed to, as the answer without this lists them; nothing is installed \
     without it. Ask your user first",
);
const CHANNELS: &[&str] = &["stable", "beta"];

/// Every method but `auth`, which comes before them all.
pub(super) const METHODS: &[Method] = &[
    method(
        "bridge.info",
        Read,
        "versions, what this bridge allows, its budget, and every method with its parameters",
        &[],
    ),
    method(
        "launcher.status",
        Read,
        "versions, the installation, what the launcher is doing, its last error, and whether a \
         dialog waits for the player",
        &[],
    ),
    method(
        "launcher.log",
        Read,
        "the newest lines of the launcher's log",
        &[may("lines", Integer, "how many; default 100, at most 1000")],
    ),
    method(
        "operations",
        Read,
        "long work under way and the latest that ended, each with its operation id and outcome",
        &[],
    ),
    method(
        "events.subscribe",
        Read,
        "event notifications: client.changed, client.removed (a row) and operation.finished",
        &[],
    ),
    method(
        "events.unsubscribe",
        Read,
        "no more event notifications",
        &[],
    ),
    // --- clients
    method(
        "clients",
        Read,
        "every client (saved account row): id, character, state, session, headless",
        &[],
    ),
    method(
        "client.status",
        Read,
        "one client's row and its newest session: status line, exit, stop, window",
        &[CLIENT],
    ),
    method(
        "client.log",
        Read,
        "the newest lines of a client's console: chat, the status box, typed lines and answers",
        &[
            CLIENT,
            may("lines", Integer, "how many; default 100, at most 1000"),
            may("verbose", Bool, "every line the client wrote, its log too"),
        ],
    ),
    method(
        "client.start",
        Act,
        "starts the client as the launcher's Play does; answers once its process runs. Without a \
         character, given or selected, it opens the character screen, which needs a window",
        &[
            CLIENT,
            may(
                "character",
                Text,
                "one of the account's characters; default the row's selected one",
            ),
            may(
                "windowed",
                Bool,
                "with a game window; default the row's saved mode",
            ),
        ],
    ),
    stop(
        "client.stop",
        "a graceful logout, then a kill after 30 s, as the launcher's Stop; also ends a restart \
         and a relaunch, so that the client stays down. \
         operation.finished reports the end",
        &[CLIENT],
    ),
    method(
        "client.restart",
        Act,
        "stops the running client and starts the same character the same way, waiting out the \
         server's hold on the account; any Stop ends it. operation.finished reports the end",
        &[CLIENT],
    ),
    method(
        "client.refresh_characters",
        Act,
        "logs the stopped client in without a character, saves the characters the server lists, \
         and logs it out; operation.finished reports the end",
        &[CLIENT],
    ),
    method(
        "client.window",
        Act,
        "opens or closes the running client's game window without a restart",
        &[
            CLIENT,
            need("open", Bool, "true: graphical; false: headless"),
        ],
    ),
    Method {
        name: "client.connect",
        access: Act,
        cost: Cost::Look,
        doc: "where the running client's own agent bridge listens, its token and its session, to \
              play in it",
        params: &[CLIENT],
    },
    method(
        "client.send",
        Act,
        "types one line into the client's console; only when game clients allow commands",
        &[CLIENT, need("line", Text, "the line")],
    ),
    method(
        "client.check",
        Act,
        "ticks or unticks the client for clients.play_checked and for keeping checked clients \
         running (which starts it when that is on)",
        &[CLIENT, need("checked", Bool, "ticked or not")],
    ),
    method(
        "clients.play_checked",
        Act,
        "Play selected: starts every ticked client the chosen profile shows that is ready",
        &[],
    ),
    stop(
        "clients.stop_all",
        "Stop all: cancels starts, restarts and relaunches on their way and logs every client out",
        &[],
    ),
    stop(
        "clients.cancel_starts",
        "Cancel: starts still on their way do not happen; running clients stay",
        &[],
    ),
    method(
        "profile.select",
        Act,
        "picks a profile above the accounts: clients.play_checked starts only what is in it, and \
         each row there is set to its character in it",
        &[may("name", Text, "the profile; left out: all accounts")],
    ),
    // --- servers
    method(
        "servers",
        Read,
        "the saved servers, with whether each answered the last check and its players",
        &[],
    ),
    method(
        "servers.known",
        Read,
        "the public server list: name, address, type, players, description",
        &[may(
            "search",
            Text,
            "only those whose name, address or description has this",
        )],
    ),
    method(
        "servers.check",
        Act,
        "checks whether the saved servers answer; servers shows what was found",
        &[],
    ),
    method(
        "server.add",
        Manage,
        "adds a server, without accounts: one of servers.known by its name alone, or your own with \
         host and port",
        &[
            need("name", Text, "its name"),
            may("host", Text, "host name or address"),
            may("port", Integer, "default 9000"),
        ],
    ),
    method(
        "server.edit",
        Manage,
        "changes a server's name, host or port; its clients must be stopped. One that has accounts \
         stays at its address: only the player moves it, in the launcher",
        &[
            need("name", Text, "the server"),
            may("new_name", Text, "another name"),
            may("host", Text, "another host"),
            may("port", Integer, "another port"),
        ],
    ),
    method(
        "server.remove",
        Manage,
        "removes a server with every account and character saved under it",
        &[need("name", Text, "the server"), CONFIRM],
    ),
    // --- accounts
    method(
        "accounts",
        Read,
        "the saved accounts: profiles, plugins, what the row starts, and each character with its \
         plugins and profiles. Passwords are never shown",
        &[may("server", Text, "only this server's")],
    ),
    method(
        "account.add",
        Manage,
        "adds an account to a server; client.refresh_characters then saves its characters",
        &[
            need("server", Text, "the server"),
            need("account", Text, "the account name"),
            need("password", Secret, "its password; never shown again"),
            may("profiles", Texts, "its profiles"),
        ],
    ),
    method(
        "account.edit",
        Manage,
        "changes an account's name (its client must be stopped), password or profiles",
        &[
            CLIENT,
            may("account", Text, "another name"),
            may("password", Secret, "another password; never shown again"),
            may("profiles", Texts, "its profiles, all of them"),
        ],
    ),
    method(
        "account.remove",
        Manage,
        "removes an account from its server with its characters and their settings",
        &[CLIENT, CONFIRM],
    ),
    method(
        "account.plugins",
        Manage,
        "the plugins every character on the account starts with, unless it has its own list",
        &[CLIENT, need("plugins", Texts, "plugin ids, all of them")],
    ),
    method(
        "account.select",
        Manage,
        "what the client's row starts; its client must be stopped",
        &[
            CLIENT,
            may(
                "character",
                Text,
                "one of the account's characters; empty: the character screen",
            ),
            may("windowed", Bool, "with a game window, or headless"),
        ],
    ),
    method(
        "character.options",
        Manage,
        "a character's own plugin list, or its account's, and the profiles it is in",
        &[
            CLIENT,
            CHARACTER,
            may(
                "plugins",
                Texts,
                "a list of its own: plugin ids, all of them",
            ),
            may(
                "use_account_plugins",
                Bool,
                "true: back to its account's list",
            ),
            may("profiles", Texts, "its profiles, all of them"),
        ],
    ),
    method(
        "character.remove",
        Manage,
        "forgets a character and its settings; the next login to the account brings it back",
        &[CLIENT, CHARACTER, CONFIRM],
    ),
    method(
        "logon_commands",
        Manage,
        "the commands each of the account's characters runs after it logs in",
        &[CLIENT],
    ),
    method(
        "logon_commands.set",
        Manage,
        "sets the commands a character runs, in order, after it logs in; needs the command access \
         in the game, as client.send does",
        &[
            CLIENT,
            CHARACTER,
            need("commands", SecretTexts, "the commands, all of them"),
        ],
    ),
    method(
        "profiles",
        Read,
        "every profile with the accounts and characters in it, and which is selected",
        &[],
    ),
    method(
        "profile.create",
        Manage,
        "adds an empty profile",
        &[need("name", Text, "its name")],
    ),
    method(
        "profile.delete",
        Manage,
        "deletes a profile from the list and from every account and character",
        &[need("name", Text, "the profile"), CONFIRM],
    ),
    // --- plugins
    method(
        "plugins",
        Read,
        "the installed plugins: version, source, permissions, and the update each has",
        &[],
    ),
    method(
        "plugins.catalog",
        Read,
        "the plugin list: what can be installed",
        &[may(
            "search",
            Text,
            "only those whose id, name, author or description has this",
        )],
    ),
    method(
        "plugins.refresh",
        Act,
        "Refresh list: reads the plugin list and the installed plugins' releases again",
        &[],
    ),
    method(
        "plugin.install",
        Manage,
        "installs a plugin and turns it on for every account. Without accept_permissions it only \
         answers what the plugin may do",
        &[
            may(
                "id",
                Text,
                "a plugin of plugins.catalog, or which one of a repository with several",
            ),
            may("url", Text, "a repository, https://github.com/owner/name"),
            may(
                "zip",
                Text,
                "the whole path of a plugin .zip on this computer, not on a network",
            ),
            may("channel", Choice(CHANNELS), "default stable"),
            ACCEPT,
        ],
    ),
    method(
        "plugin.update",
        Manage,
        "updates an installed plugin. Without accept_permissions it only answers what the new \
         version may do",
        &[
            PLUGIN,
            ACCEPT,
            may(
                "keep_enabled",
                Bool,
                "when the update changes its permissions: true keeps it on where it is on, \
                 otherwise it is turned off everywhere",
            ),
        ],
    ),
    method(
        "plugin.remove",
        Manage,
        "removes a plugin's code and takes it off every account and character",
        &[
            PLUGIN,
            may("delete_files", Bool, "also delete what it saved"),
            CONFIRM,
        ],
    ),
    method(
        "plugin.channel",
        Manage,
        "which releases an installed plugin is updated to",
        &[PLUGIN, need("channel", Choice(CHANNELS), "stable or beta")],
    ),
    // --- settings and updates
    method(
        "settings",
        Read,
        "the launcher's settings, what agents may do, and its folders",
        &[],
    ),
    method(
        "settings.set",
        Manage,
        "changes the launcher's settings; what is left out stays",
        &[
            may("show_beta_plugins", Bool, "offer beta plugins"),
            may(
                "keep_checked_running",
                Bool,
                "start ticked clients, and again when they crash or exit",
            ),
            may(
                "relaunch_delay_seconds",
                Integer,
                "how long after they ended, 5 to 3600",
            ),
            may(
                "console_verbose",
                Bool,
                "the launcher's consoles show every line",
            ),
        ],
    ),
    method(
        "updates",
        Read,
        "what the last update check found for the client and the launcher, and an install's \
         progress",
        &[],
    ),
    method(
        "updates.check",
        Act,
        "Check for updates: the client, the launcher and the plugins",
        &[],
    ),
    method(
        "update.install",
        Manage,
        "installs the update found: a newer launcher first, which restarts itself (the connection \
         ends), else the client. Every client must be stopped",
        &[CONFIRM],
    ),
    Method {
        name: "update.cancel",
        access: Manage,
        cost: Cost::Stop,
        doc: "cancels an update being downloaded",
        params: &[],
    },
    method(
        "files.verify",
        Manage,
        "Verify files: checks the game data folder again. Every client must be stopped",
        &[],
    ),
];

/// The method `name`.
pub(super) fn find(name: &str) -> Option<&'static Method> {
    METHODS.iter().find(|m| m.name == name)
}

/// The methods that type commands into the game, so that they also need
/// what the player allows agents there.
const TYPES_COMMANDS: [&str; 2] = ["client.send", "logon_commands.set"];

/// Every method as `bridge.info` lists it, to a connection that is `allowed`
/// so much.
pub(super) fn describe(allowed: super::Allowed) -> Node {
    array(METHODS.iter().map(|m| {
        object([
            ("name", text(m.name)),
            ("access", text(m.access.name())),
            (
                "allowed",
                boolean(
                    m.access <= allowed.access
                        && (allowed.clients >= ClientAgentAccess::Command
                            || !TYPES_COMMANDS.contains(&m.name)),
                ),
            ),
            ("doc", text(m.doc)),
            (
                "params",
                array(m.params.iter().map(|p| {
                    let mut members = vec![
                        ("name", text(p.name)),
                        ("type", text(p.kind.name())),
                        ("required", boolean(p.required)),
                        ("doc", text(p.doc)),
                    ];
                    if let ParamKind::Choice(names) = p.kind {
                        members.push(("choices", array(names.iter().map(|n| text(n)))));
                    }
                    object(members)
                })),
            ),
        ])
    }))
}

/// A request's parameters, checked against its method: only known names,
/// each of its type. What the audit records is these, never the raw text.
#[derive(Default)]
pub(super) struct Args {
    values: Vec<(&'static str, ParamKind, Value)>,
}

impl std::fmt::Debug for Args {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.values.iter().map(|(name, _, _)| name))
            .finish()
    }
}

impl Args {
    /// The parameters of `params` that `method` takes and that have its
    /// types; the first problem is the error, the clean part is kept for
    /// the audit either way. An error never repeats a value.
    pub(super) fn read(method: &Method, params: Option<&Node>) -> (Self, Result<(), RpcError>) {
        let mut args = Self::default();
        let mut problem = None;
        let members: &[Member] = match params.map(|p| &p.value) {
            None | Some(Value::Null) => &[],
            Some(Value::Object(members)) => members,
            Some(_) => {
                return (args, Err(RpcError::bad_params("params must be an object")));
            }
        };
        for m in members {
            let Some(param) = method.params.iter().find(|p| p.name == m.name) else {
                problem.get_or_insert_with(|| {
                    RpcError::bad_params(format!(
                        "{} has no such parameter; it takes: {}",
                        method.name,
                        method
                            .params
                            .iter()
                            .map(|p| p.name)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                });
                continue;
            };
            // A parameter that may be left out may also be null.
            if matches!(m.value.value, Value::Null) && !param.required {
                continue;
            }
            if param.kind.fits(&m.value.value) {
                args.values
                    .push((param.name, param.kind, m.value.value.clone()));
            } else {
                problem.get_or_insert_with(|| {
                    RpcError::bad_params(format!("{} must be {}", param.name, param.kind.wanted()))
                });
            }
        }
        for param in method.params.iter().filter(|p| p.required) {
            if args.get(param.name).is_none() {
                problem.get_or_insert_with(|| {
                    RpcError::bad_params(format!("{} needs {}", method.name, param.name))
                });
            }
        }
        (args, problem.map_or(Ok(()), Err))
    }

    fn get(&self, name: &str) -> Option<&Value> {
        self.values
            .iter()
            .find(|(n, _, _)| *n == name)
            .map(|(_, _, v)| v)
    }

    pub(super) fn text(&self, name: &str) -> Option<&str> {
        match self.get(name)? {
            Value::String(t) => Some(t),
            _ => None,
        }
    }

    /// A parameter the method cannot be called without.
    pub(super) fn needed(&self, name: &str) -> &str {
        self.text(name).unwrap_or_default()
    }

    pub(super) fn flag(&self, name: &str) -> Option<bool> {
        match self.get(name)? {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub(super) fn integer(&self, name: &str) -> Option<u32> {
        match self.get(name)? {
            Value::Number(raw) => raw.parse().ok(),
            _ => None,
        }
    }

    pub(super) fn texts(&self, name: &str) -> Option<Vec<String>> {
        match self.get(name)? {
            Value::Array(items) => Some(
                items
                    .iter()
                    .filter_map(|item| match &item.value {
                        Value::String(text) => Some(text.clone()),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        }
    }

    /// What the audit keeps: every parameter, a secret's value replaced.
    pub(super) fn to_node(&self) -> Node {
        object(self.values.iter().map(|(name, kind, value)| {
            let shown = match kind {
                ParamKind::Secret | ParamKind::SecretTexts => text("(hidden)"),
                _ => Node::made(value.clone()),
            };
            (*name, shown)
        }))
    }
}
