//! What the bridge tells and changes of the launcher itself: servers,
//! accounts, profiles, plugins, settings and updates.
//!
//! Each change goes through the function the window's own dialog calls, so
//! its rules and refusals are the window's. What the window asks the player
//! first ("remove this?", "this plugin may...") is asked here too: the first
//! call answers with the question and does nothing.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ac_agent_wire::RpcError;
use ac_host_core::json::Node;
use ac_host_core::json_line::{array, boolean, integer, null, number, object, optional, text};
use ac_launcher_core::cancel::CancelToken;
use ac_launcher_core::fsutil;
use ac_launcher_core::orchestration::LauncherAccountSnapshot;
use ac_launcher_core::plugins::{
    InstalledPluginSource, PermissionDeclaration, PluginReleaseChannel,
};
use ac_launcher_core::window::add_server::AddServerDialog;
use ac_launcher_core::window::agent::{SAVE_CHARACTERS, SettingsChange};
use ac_launcher_core::window::install_dialog::{
    InstallDialogRequest, PluginInstallDialog, describe_permission,
};
use ac_launcher_core::window::{
    FoundInstall, InstallSource, LauncherWindow, find_install, safe_display_error,
};

use super::clients::{MAX_LOG_LINES, client_id, find_row, mode_name, rows, wanted_lines};
use super::methods::Args;
use super::{Hub, NOT_FOUND, UNAVAILABLE, no_method, outcome, unconfirmed, verdict, with};

/// The most of the launcher's log read for `launcher.log`.
const LOG_TAIL_BYTES: u64 = 512 * 1024;

fn texts<'a>(items: impl IntoIterator<Item = &'a String>) -> Node {
    array(items.into_iter().map(|item| text(item)))
}

/// Whether `fields` have `search` in them, ignoring case; nothing to look
/// for finds everything.
fn has(search: Option<&str>, fields: &[&str]) -> bool {
    let search = search.unwrap_or_default().trim().to_lowercase();
    search.is_empty()
        || fields
            .iter()
            .any(|field| field.to_lowercase().contains(&search))
}

/// `1 character`, `3 characters`.
fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// The last `count` lines of the file at `path`.
fn tail(path: &std::path::Path, count: usize) -> std::io::Result<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    let start = length.saturating_sub(LOG_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(LOG_TAIL_BYTES).read_to_end(&mut bytes)?;
    let shown = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = shown.lines().collect();
    if start > 0 && !lines.is_empty() {
        // The cut fell inside a line.
        lines.remove(0);
    }
    Ok(
        lines[lines.len().saturating_sub(count.min(MAX_LOG_LINES))..]
            .iter()
            .map(|line| (*line).to_owned())
            .collect(),
    )
}

/// A permission as `accept_permissions` names it: with the hosts a network
/// permission reaches, so that agreeing to one host is not agreeing to
/// another.
fn permission_label(declared: &PermissionDeclaration) -> String {
    let name = declared.permission.name();
    if declared.hosts.is_empty() {
        name.to_owned()
    } else {
        format!("{name} ({})", declared.hosts.join(", "))
    }
}

/// What installing `reviewed` would mean, for the agent to show its user.
fn review(reviewed: &PluginInstallDialog, request: &InstallDialogRequest, why: &str) -> Node {
    let declared = &reviewed.displayed_permissions;
    let is_new = |permission: &PermissionDeclaration| {
        request.installed_permissions.as_ref().is_some_and(|old| {
            !old.iter()
                .any(|known| known.permission == permission.permission)
        })
    };
    with(
        verdict(
            false,
            "review",
            &format!(
                "{why} Nothing was installed. {}",
                reviewed.warning_text().replace('\n', " ")
            ),
        ),
        [
            ("plugin", text(&request.plugin_id)),
            ("name", text(reviewed.display_name())),
            (
                "version",
                optional(request.offered_version.as_deref(), text),
            ),
            ("from", text(&request.repo)),
            ("listed", boolean(request.is_listed)),
            ("update", boolean(request.is_update)),
            (
                "permissions",
                array(declared.iter().map(|permission| {
                    object([
                        ("permission", text(permission.permission.name())),
                        ("allows", text(describe_permission(permission.permission))),
                        ("hosts", texts(&permission.hosts)),
                        ("reason", text(&permission.note)),
                        ("new", boolean(is_new(permission))),
                    ])
                })),
            ),
            (
                "accept_permissions",
                array(declared.iter().map(|p| text(&permission_label(p)))),
            ),
            ("enabled_for", texts(&request.affected_characters)),
        ],
    )
}

/// Whether `accepted` agrees to all that `reviewed` declares.
fn is_accepted(reviewed: &PluginInstallDialog, accepted: &[String]) -> bool {
    reviewed.displayed_permissions.iter().all(|permission| {
        let label = permission_label(permission);
        accepted
            .iter()
            .any(|given| given.trim().eq_ignore_ascii_case(&label))
    })
}

fn channel(args: &Args) -> PluginReleaseChannel {
    match args.text("channel") {
        Some("beta") => PluginReleaseChannel::Beta,
        _ => PluginReleaseChannel::Stable,
    }
}

const fn channel_name(is_beta: bool) -> &'static str {
    if is_beta { "beta" } else { "stable" }
}

/// Text that goes into one line of a file or a client's input.
fn one_line(name: &str, value: Option<&str>) -> Result<(), RpcError> {
    if value.is_some_and(|value| value.chars().any(char::is_control)) {
        return Err(RpcError::bad_params(format!(
            "{name} must be one line of text"
        )));
    }
    Ok(())
}

fn account_node(id: &str, account: &LauncherAccountSnapshot, checked: Option<bool>) -> Node {
    object([
        ("client", text(id)),
        ("server", text(&account.server_name)),
        ("account", text(&account.account_name)),
        ("checked", optional(checked, boolean)),
        ("profiles", texts(&account.profiles)),
        ("plugins", texts(&account.plugins)),
        (
            "selected_character",
            optional(account.selected_character.as_deref(), text),
        ),
        (
            "saved_mode",
            optional(account.selected_launch_mode, |m| text(mode_name(m))),
        ),
        (
            "characters",
            array(account.characters.iter().map(|character| {
                object([
                    ("name", text(&character.name)),
                    ("plugins", texts(&character.plugins)),
                    ("own_plugins", boolean(character.has_own_plugins)),
                    ("profiles", texts(&character.profiles)),
                    (
                        "logon_commands",
                        integer(character.login_commands.len() as u64),
                    ),
                ])
            })),
        ),
    ])
}

fn status_node(window: &LauncherWindow) -> Node {
    object([
        ("launcher_version", text(&window.launcher_version_text())),
        ("client_version", text(&window.client_version_text())),
        (
            "ready",
            boolean(
                window
                    .snapshot()
                    .is_some_and(|state| state.is_installation_ready),
            ),
        ),
        ("installation", text(&window.installation_status())),
        ("doing", text(&window.operation_status)),
        ("last_error", optional(window.last_error.as_deref(), text)),
        ("busy", boolean(window.is_busy())),
        ("plugins_busy", boolean(window.plugins.is_busy)),
        ("closing", boolean(window.closing().is_some())),
        (
            // A dialog does not stop the bridge, only work on the same
            // plugin; a first-run setup is the player's to finish.
            "dialog_open",
            boolean(window.is_modal_open()),
        ),
        (
            "needs_first_run_setup",
            boolean(window.is_first_run_required()),
        ),
        (
            "waiting_update",
            optional(window.launcher_update_waiting.as_deref(), text),
        ),
        (
            "notice",
            optional(
                window
                    .self_update_notice
                    .as_deref()
                    .or(window.profile_migration_notice.as_deref()),
                text,
            ),
        ),
    ])
}

fn plugins_node(window: &LauncherWindow) -> Node {
    object([
        ("busy", boolean(window.plugins.is_busy)),
        ("error", optional(window.plugins.error.as_deref(), text)),
        (
            "installed",
            array(window.plugins.installed.iter().map(|row| {
                object([
                    ("id", text(&row.info.id)),
                    ("name", text(&row.info.display_name)),
                    ("version", text(&row.info.version)),
                    (
                        "source",
                        text(match row.info.source {
                            InstalledPluginSource::Managed => "managed",
                            InstalledPluginSource::Direct => "direct",
                            InstalledPluginSource::Bundled => "bundled",
                        }),
                    ),
                    ("repo", optional(row.info.repo.as_deref(), text)),
                    ("compatibility", text(&row.info.compatibility)),
                    ("refused", optional(row.info.refusal.as_deref(), text)),
                    ("blocked", optional(row.info.blocked.as_deref(), text)),
                    (
                        "channel",
                        if row.show_beta_toggle {
                            text(channel_name(row.is_beta_channel))
                        } else {
                            null()
                        },
                    ),
                    (
                        "permissions",
                        array(row.permissions.iter().map(|p| text(&permission_label(p)))),
                    ),
                    (
                        "update",
                        optional(row.update.as_ref(), |update| {
                            object([
                                ("version", text(&update.version)),
                                (
                                    "changes_permissions",
                                    boolean(row.update_permissions_changed),
                                ),
                            ])
                        }),
                    ),
                    (
                        "update_withheld",
                        optional(row.update_withheld_reason.as_deref(), text),
                    ),
                    ("can_remove", boolean(row.can_remove)),
                ])
            })),
        ),
    ])
}

fn catalog_node(window: &LauncherWindow, search: Option<&str>) -> Node {
    object([
        ("busy", boolean(window.plugins.is_busy)),
        (
            "still_checking",
            integer(window.plugins.discover_pending_count as u64),
        ),
        (
            "note",
            optional(window.plugins.discover_status_line.as_deref(), text),
        ),
        (
            "plugins",
            array(
                window
                    .plugins
                    .discover
                    .iter()
                    .filter(|row| {
                        has(
                            search,
                            &[
                                &row.entry.id,
                                &row.entry.name,
                                &row.entry.author,
                                &row.entry.description,
                            ],
                        )
                    })
                    .map(|row| {
                        object([
                            ("id", text(&row.entry.id)),
                            ("name", text(&row.entry.name)),
                            ("author", text(&row.entry.author)),
                            ("description", text(&row.entry.description)),
                            ("repo", text(&row.entry.repo)),
                            // Looked up by plugins.refresh.
                            ("version", optional(row.latest_version(), text)),
                            ("compatibility", optional(row.compatibility(), text)),
                        ])
                    }),
            ),
        ),
    ])
}

fn updates_node(window: &LauncherWindow) -> Node {
    let prompt = &window.update_prompt;
    object([
        ("launcher_version", text(&window.launcher_version_text())),
        ("client_version", text(&window.client_version_text())),
        ("checked", boolean(prompt.check.is_some())),
        (
            "offered_version",
            optional(prompt.check.as_ref(), |check| {
                text(check.manifest.version.value())
            }),
        ),
        (
            "client_update",
            boolean(prompt.is_client_update_available()),
        ),
        (
            "launcher_update",
            boolean(prompt.is_launcher_update_available()),
        ),
        ("busy", boolean(prompt.is_busy)),
        ("status", text(&prompt.status)),
        (
            "progress_percent",
            if prompt.is_busy && !prompt.is_progress_indeterminate {
                number(prompt.progress_percent.round())
            } else {
                null()
            },
        ),
        ("error", optional(prompt.error.as_deref(), text)),
    ])
}

impl Hub {
    pub(super) fn read_launcher(&self, method: &str, args: &Args) -> Result<Node, RpcError> {
        match method {
            "launcher.status" => self.window(|window| status_node(window)),
            "launcher.log" => {
                let lines = tail(&self.launcher.log_file, wanted_lines(args)).map_err(|error| {
                    RpcError::new(UNAVAILABLE, format!("the log cannot be read: {error}"))
                })?;
                Ok(object([("lines", texts(&lines))]))
            }
            "servers" => {
                let state = self.state()?;
                // Each server's health is on its rows.
                let health = self.window(|window| {
                    window
                        .accounts
                        .iter()
                        .flat_map(|group| &group.servers)
                        .map(|row| {
                            (
                                row.server_name.clone(),
                                row.is_server_online,
                                row.server_status_text.clone(),
                            )
                        })
                        .collect::<Vec<_>>()
                })?;
                Ok(array(state.servers.iter().map(|server| {
                    let seen = health.iter().find(|(name, _, _)| *name == server.name);
                    object([
                        ("name", text(&server.name)),
                        ("host", text(&server.host)),
                        ("port", integer(server.port)),
                        ("accounts", integer(server.accounts.len() as u64)),
                        ("online", optional(seen.and_then(|s| s.1), boolean)),
                        ("status", optional(seen.map(|s| s.2.as_str()), text)),
                    ])
                })))
            }
            "servers.known" => {
                let state = self.state()?;
                let dialog = self.known_servers()?;
                let search = args.text("search");
                Ok(object([
                    ("note", text(&dialog.list_status)),
                    (
                        "servers",
                        array(
                            dialog
                                .servers()
                                .into_iter()
                                .filter(|row| {
                                    has(search, &[row.name(), &row.endpoint(), row.about()])
                                })
                                .map(|row| {
                                    object([
                                        ("name", text(row.name())),
                                        ("host", text(&row.server.host)),
                                        ("port", integer(row.server.port)),
                                        ("type", text(row.server_type())),
                                        ("players", optional(row.server.player_count, integer)),
                                        ("about", text(row.about())),
                                        ("added", boolean(row.is_added)),
                                    ])
                                }),
                        ),
                    ),
                    ("saved", integer(state.servers.len() as u64)),
                ]))
            }
            "accounts" => {
                let state = self.state()?;
                let checked = self.window(|window| {
                    window
                        .accounts
                        .iter()
                        .flat_map(|group| &group.servers)
                        .map(|row| {
                            (
                                client_id(&row.server_name, &row.account_name),
                                row.is_checked,
                            )
                        })
                        .collect::<Vec<_>>()
                })?;
                let server = args.text("server");
                if let Some(name) = server
                    && !state.servers.iter().any(|server| server.name == name)
                {
                    return Err(no_server(name));
                }
                Ok(array(
                    rows(&state)
                        .iter()
                        .filter(|row| server.is_none_or(|name| row.server == name))
                        .map(|row| {
                            let checked = checked
                                .iter()
                                .find(|(id, _)| *id == row.id)
                                .map(|(_, checked)| *checked);
                            account_node(&row.id, row.account, checked)
                        }),
                ))
            }
            "profiles" => {
                let state = self.state()?;
                let selected = self.window(|window| window.profile_filter.clone())?;
                let carries = |tags: &[String], name: &str| {
                    tags.iter().any(|tag| tag.eq_ignore_ascii_case(name))
                };
                Ok(array(state.profiles.iter().map(|name| {
                    let rows = rows(&state);
                    object([
                        ("name", text(name)),
                        (
                            "selected",
                            boolean(
                                selected
                                    .as_deref()
                                    .is_some_and(|s| s.eq_ignore_ascii_case(name)),
                            ),
                        ),
                        (
                            "accounts",
                            array(
                                rows.iter()
                                    .filter(|row| carries(&row.account.profiles, name))
                                    .map(|row| text(&row.id)),
                            ),
                        ),
                        (
                            "characters",
                            array(rows.iter().flat_map(|row| {
                                row.account
                                    .characters
                                    .iter()
                                    .filter(|character| carries(&character.profiles, name))
                                    .map(|character| {
                                        object([
                                            ("client", text(&row.id)),
                                            ("character", text(&character.name)),
                                        ])
                                    })
                                    .collect::<Vec<_>>()
                            })),
                        ),
                    ])
                })))
            }
            "plugins" => self.window(|window| plugins_node(window)),
            "plugins.catalog" => {
                let search = args.text("search").map(str::to_owned);
                self.window(move |window| catalog_node(window, search.as_deref()))
            }
            "settings" => {
                let allowed = self.allowed();
                self.window(move |window| {
                    object([
                        (
                            "show_beta_plugins",
                            boolean(window.plugins.show_beta_plugins),
                        ),
                        (
                            "keep_checked_running",
                            boolean(window.relaunch_checked_clients_automatically()),
                        ),
                        (
                            "relaunch_delay_seconds",
                            optional(
                                window.relaunch_delay_seconds_text().parse::<u32>().ok(),
                                integer,
                            ),
                        ),
                        ("console_verbose", boolean(window.console_verbose())),
                        (
                            // Only the player changes these, in the window.
                            "ai_agent",
                            object([
                                ("access", text(allowed.access.name())),
                                ("client_access", text(allowed.clients.name())),
                            ]),
                        ),
                        (
                            "folders",
                            object(window.install_folder.iter().flat_map(|panel| {
                                std::iter::once(&panel.root)
                                    .chain(&panel.folders)
                                    .map(|row| (row.label, text(&row.path.display().to_string())))
                            })),
                        ),
                    ])
                })
            }
            "updates" => self.window(|window| updates_node(window)),
            _ => Err(no_method(method)),
        }
    }

    /// The Add a server dialog's list, loaded here.
    fn known_servers(&self) -> Result<AddServerDialog, RpcError> {
        let catalog = self
            .window(|window| window.known_server_catalog())?
            .ok_or_else(|| RpcError::new(UNAVAILABLE, "the known server list is not available"))?;
        let list = catalog
            .load(&CancelToken::new())
            .map_err(|error| RpcError::new(UNAVAILABLE, error.to_string()))?;
        let mut dialog = AddServerDialog::default();
        dialog.show_list(
            list.as_ref(),
            &self.state()?.servers,
            &ac_host_core::local_time::LocalZone::system(),
        );
        Ok(dialog)
    }

    pub(super) fn manage(
        self: &Arc<Self>,
        method: &str,
        args: &Args,
        connection: u64,
    ) -> Result<Node, RpcError> {
        match method {
            "servers.check" | "server.add" | "server.edit" | "server.remove" => {
                self.manage_servers(method, args, connection)
            }
            "plugins.refresh" | "plugin.install" | "plugin.update" | "plugin.remove"
            | "plugin.channel" => self.manage_plugins(method, args, connection),
            "settings.set" | "updates.check" | "update.install" | "update.cancel"
            | "files.verify" => self.manage_launcher(method, args, connection),
            "profile.create" => {
                let name = args.needed("name").trim();
                Ok(outcome(
                    self.launcher.orchestrator.create_profile(name),
                    "added",
                ))
            }
            "profile.delete" => {
                let name = args.needed("name").trim();
                let known = self
                    .state()?
                    .profiles
                    .into_iter()
                    .find(|known| known.eq_ignore_ascii_case(name))
                    .ok_or_else(|| RpcError::new(NOT_FOUND, format!("no profile {name}")))?;
                if args.flag("confirm") != Some(true) {
                    return Ok(unconfirmed(&format!(
                        "This deletes the profile {known} and takes it off every account and \
                         character."
                    )));
                }
                Ok(outcome(
                    self.launcher.orchestrator.delete_profile(&known),
                    "deleted",
                ))
            }
            _ => self.manage_accounts(method, args),
        }
    }

    fn manage_servers(
        self: &Arc<Self>,
        method: &str,
        args: &Args,
        connection: u64,
    ) -> Result<Node, RpcError> {
        let orchestrator = &self.launcher.orchestrator;
        if method == "servers.check" {
            return self.window_operation(
                "servers_check",
                None,
                connection,
                "asking every saved server; servers shows what was found",
                LauncherWindow::begin_server_check,
            );
        }
        let name = args.needed("name");
        one_line("name", Some(name))?;
        one_line("host", args.text("host"))?;
        if method == "server.add" {
            let (mut dialog, added) = match args.text("host") {
                Some(host) => {
                    let mut dialog = AddServerDialog::default();
                    dialog.for_program = true;
                    dialog.name = name.to_owned();
                    dialog.host = host.to_owned();
                    dialog.port = args.integer("port").unwrap_or(9000).to_string();
                    let added = dialog.add_own(orchestrator.as_ref());
                    (dialog, added)
                }
                None => {
                    let mut dialog = self.known_servers()?;
                    dialog.for_program = true;
                    let known = dialog
                        .servers()
                        .into_iter()
                        .find(|row| row.name().eq_ignore_ascii_case(name.trim()))
                        .map(|row| (row.name().to_owned(), row.is_added));
                    let added = match known {
                        Some((known, false)) => dialog.add_known(&known, orchestrator.as_ref()),
                        Some((known, true)) => {
                            dialog.error = Some(format!("{known} is already added."));
                            false
                        }
                        None => {
                            dialog.error = Some(format!(
                                "No known server is named {name}; give its host to add your own."
                            ));
                            false
                        }
                    };
                    (dialog, added)
                }
            };
            if !added {
                let why = dialog.error.take().unwrap_or_default();
                return Ok(verdict(false, "refused", &why));
            }
            // It shows at once, as one added in the dialog.
            let _ = self.window(LauncherWindow::show_added_server);
            return Ok(verdict(
                true,
                "done",
                &format!(
                    "{} It has no accounts: the saved ones are added to it only by the player, or \
                     with account.add.",
                    dialog.notice.take().unwrap_or_default()
                ),
            ));
        }
        let state = self.state()?;
        let server = state
            .servers
            .iter()
            .find(|server| server.name == name)
            .ok_or_else(|| no_server(name))?;
        if method == "server.remove" {
            if args.flag("confirm") != Some(true) {
                let characters = server.accounts.iter().map(|a| a.characters.len()).sum();
                return Ok(unconfirmed(&format!(
                    "This removes {name} with {} and {}, their passwords and everything saved \
                     on them.",
                    count(server.accounts.len(), "account"),
                    count(characters, "character"),
                )));
            }
            return Ok(outcome(orchestrator.remove_server(name), "removed"));
        }
        let new_name = args.text("new_name").unwrap_or(name).trim();
        one_line("new_name", Some(new_name))?;
        let port = match args.integer("port") {
            Some(port) => i32::try_from(port).unwrap_or(i32::MAX),
            None => server.port,
        };
        Ok(outcome(
            orchestrator.edit_server_for_program(
                name,
                new_name,
                args.text("host").unwrap_or(&server.host).trim(),
                port,
            ),
            "changed",
        ))
    }

    fn manage_accounts(&self, method: &str, args: &Args) -> Result<Node, RpcError> {
        let orchestrator = &self.launcher.orchestrator;
        one_line("account", args.text("account"))?;
        one_line("password", args.text("password"))?;
        // An error's words never hold the password given.
        let told = |result: Result<(), ac_launcher_core::orchestration::OrchestratorError>,
                    done: &str| {
            outcome(
                result
                    .map_err(|error| safe_display_error(&error.to_string(), args.text("password"))),
                done,
            )
        };
        let state = self.state()?;
        if method == "account.add" {
            let (server, account) = (args.needed("server"), args.needed("account").trim());
            if !state.servers.iter().any(|known| known.name == server) {
                return Err(no_server(server));
            }
            let added = orchestrator
                .add_account(server, account, args.needed("password"))
                .and_then(|()| match args.texts("profiles") {
                    Some(profiles) => {
                        orchestrator.edit_account(server, account, None, None, Some(&profiles))
                    }
                    None => Ok(()),
                });
            return Ok(with(
                told(
                    added,
                    &format!("added; it has no saved characters yet. {SAVE_CHARACTERS}"),
                ),
                [("client", text(&client_id(server, account)))],
            ));
        }
        let row = find_row(&state, args.needed("client"))?;
        let (server, account) = (row.server, row.account.account_name.as_str());
        match method {
            "account.edit" => {
                let name = args.text("account").map(str::trim);
                let profiles = args.texts("profiles");
                if name.is_none() && args.text("password").is_none() && profiles.is_none() {
                    return Err(RpcError::bad_params(
                        "account.edit needs account, password or profiles",
                    ));
                }
                let changed = orchestrator.edit_account(
                    server,
                    account,
                    name,
                    args.text("password"),
                    profiles.as_deref(),
                );
                Ok(with(
                    told(changed, "changed"),
                    [("client", text(&client_id(server, name.unwrap_or(account))))],
                ))
            }
            "account.remove" => {
                if args.flag("confirm") != Some(true) {
                    return Ok(unconfirmed(&format!(
                        "This removes {account} from {server} with its password, {} and \
                         everything saved on them.",
                        count(row.account.characters.len(), "character"),
                    )));
                }
                Ok(outcome(
                    orchestrator.remove_account(server, account),
                    "removed",
                ))
            }
            "account.plugins" => {
                let wanted = args.texts("plugins").unwrap_or_default();
                let (server, account) = (server.to_owned(), account.to_owned());
                let saved = row.account.plugins.clone();
                let orchestrator = Arc::clone(orchestrator);
                // On the window's thread, so that an Options dialog the
                // player saves is wholly before it or wholly after.
                let done = self.window(move |window| {
                    let plugins = window.plugin_list(&saved, &wanted)?;
                    orchestrator
                        .update_account_plugins(&server, &account, &plugins)
                        .map_err(|error| error.to_string())
                })?;
                Ok(outcome(
                    done,
                    "saved; running clients keep the plugins they started with",
                ))
            }
            "account.select" => {
                let (server, account) = (server.to_owned(), account.to_owned());
                let character = args.text("character").map(str::to_owned);
                let windowed = args.flag("windowed");
                let done = self.window(move |window| {
                    window.select_for_client(&server, &account, character.as_deref(), windowed)
                })?;
                Ok(outcome(done, "saved"))
            }
            "logon_commands" => Ok(array(row.account.characters.iter().map(|character| {
                object([
                    ("character", text(&character.name)),
                    ("commands", texts(&character.login_commands)),
                ])
            }))),
            "character.options" | "character.remove" | "logon_commands.set" => {
                let name = args.needed("character").trim();
                let character = row
                    .account
                    .characters
                    .iter()
                    .find(|character| character.name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| {
                        RpcError::new(NOT_FOUND, format!("no character {name} on {account}"))
                    })?;
                let name = character.name.as_str();
                if method == "character.remove" {
                    if args.flag("confirm") != Some(true) {
                        return Ok(unconfirmed(&format!(
                            "This removes {name} from {account} on {server}, with its own plugin \
                             list if it has one. The next login to the account brings the \
                             character back, using the account's plugins."
                        )));
                    }
                    return Ok(outcome(
                        orchestrator.remove_character(server, account, name),
                        "removed",
                    ));
                }
                if method == "logon_commands.set" {
                    self.needs_command("a logon command is typed into the game")?;
                    let commands: Vec<String> = args
                        .texts("commands")
                        .unwrap_or_default()
                        .into_iter()
                        .map(|command| command.trim().to_owned())
                        .collect();
                    for command in &commands {
                        one_line("each command", Some(command))?;
                    }
                    return Ok(outcome(
                        orchestrator.update_login_commands(server, account, name, &commands),
                        "saved; they run at the next login",
                    ));
                }
                let follows_account = args.flag("use_account_plugins") == Some(true);
                let wanted = args.texts("plugins");
                if wanted.is_some() && follows_account {
                    return Err(RpcError::bad_params(
                        "give plugins or use_account_plugins, not both",
                    ));
                }
                let own = character.has_own_plugins.then(|| character.plugins.clone());
                let profiles = args.texts("profiles");
                let (server, account, name) =
                    (server.to_owned(), account.to_owned(), name.to_owned());
                let mode = character.launch_mode;
                let orchestrator = Arc::clone(orchestrator);
                // As above: never in the middle of the player's own save.
                let done = self.window(move |window| {
                    let plugins = match wanted {
                        Some(wanted) => {
                            Some(window.plugin_list(own.as_deref().unwrap_or_default(), &wanted)?)
                        }
                        None if follows_account => None,
                        None => own,
                    };
                    orchestrator
                        .update_character_settings(
                            &server,
                            &account,
                            &name,
                            mode,
                            plugins.as_deref(),
                        )
                        .and_then(|()| match profiles {
                            Some(profiles) => orchestrator
                                .update_character_profiles(&server, &account, &name, &profiles),
                            None => Ok(()),
                        })
                        .map_err(|error| error.to_string())
                })?;
                Ok(outcome(done, "saved"))
            }
            _ => Err(no_method(method)),
        }
    }

    fn manage_plugins(
        self: &Arc<Self>,
        method: &str,
        args: &Args,
        connection: u64,
    ) -> Result<Node, RpcError> {
        let id = args.text("id").unwrap_or_default().trim().to_owned();
        match method {
            "plugins.refresh" => self.window_operation(
                "plugins_refresh",
                None,
                connection,
                "reading the plugin list and the releases",
                LauncherWindow::begin_plugin_check,
            ),
            "plugin.channel" => {
                let to = channel(args);
                self.window_operation(
                    "plugin_channel",
                    Some(&id.clone()),
                    connection,
                    "set; checking the plugin's releases again",
                    move |window, done| window.begin_plugin_channel(&id, to, done),
                )
            }
            "plugin.remove" => {
                let delete_files = args.flag("delete_files").unwrap_or(false);
                if args.flag("confirm") != Some(true) {
                    return Ok(unconfirmed(&format!(
                        "This removes the plugin {id} and turns it off for every account and \
                         character. Its saved files are {}.",
                        if delete_files { "deleted" } else { "kept" }
                    )));
                }
                self.window_operation(
                    "plugin_remove",
                    Some(&id.clone()),
                    connection,
                    "removed; reading the plugins again",
                    move |window, done| window.begin_plugin_remove(&id, delete_files, done),
                )
            }
            "plugin.update" => {
                let looked_up = id.clone();
                let request =
                    self.window(move |window| window.plugin_update_request(&looked_up))?;
                match request {
                    Ok(request) => self.install(request, args, connection),
                    Err(why) => Ok(verdict(false, "refused", &why)),
                }
            }
            "plugin.install" => {
                let source = match (args.text("zip"), args.text("url")) {
                    (Some(_), Some(_)) => {
                        return Err(RpcError::bad_params("give url or zip, not both"));
                    }
                    (Some(zip), None) => {
                        let path = PathBuf::from(zip.trim());
                        if let Err(why) = local_zip(&path) {
                            return Ok(verdict(false, "refused", why));
                        }
                        InstallSource::Zip(path)
                    }
                    (None, Some(url)) => InstallSource::Repository {
                        url: url.to_owned(),
                        id: (!id.is_empty()).then_some(id),
                        channel: channel(args),
                    },
                    (None, None) if id.is_empty() => {
                        return Err(RpcError::bad_params("plugin.install needs id, url or zip"));
                    }
                    (None, None) => InstallSource::Listed {
                        id,
                        channel: channel(args),
                    },
                };
                let (backend, client) = self.window(|window| {
                    (window.plugin_backend().cloned(), window.client_resolution())
                })?;
                let backend = backend.ok_or_else(|| {
                    RpcError::new(UNAVAILABLE, "this launcher manages no plugins")
                })?;
                match find_install(&backend, client.as_ref(), &self.state()?, &source) {
                    Ok(FoundInstall::One(request)) => self.install(*request, args, connection),
                    Ok(FoundInstall::Several(plugins)) => Ok(with(
                        verdict(
                            false,
                            "choose",
                            "The repository publishes several plugins; name one with id. Nothing \
                             was installed.",
                        ),
                        [(
                            "plugins",
                            array(plugins.iter().map(|(id, name, version)| {
                                object([
                                    ("id", text(id)),
                                    ("name", text(name)),
                                    ("version", text(version)),
                                ])
                            })),
                        )],
                    )),
                    Err(why) => Ok(verdict(false, "refused", &why)),
                }
            }
            _ => Err(no_method(method)),
        }
    }

    /// Installs `request` when its permissions were agreed to; otherwise
    /// answers what they are.
    fn install(
        self: &Arc<Self>,
        request: InstallDialogRequest,
        args: &Args,
        connection: u64,
    ) -> Result<Node, RpcError> {
        // The window's own review, without showing it.
        let mut reviewed = PluginInstallDialog::default();
        reviewed.open(request.clone());
        reviewed.keep_enabled = args.flag("keep_enabled").unwrap_or(false);
        let Some(accepted) = args.texts("accept_permissions") else {
            return Ok(review(
                &reviewed,
                &request,
                "Show your user what this plugin may do; if they agree, call it again with \
                 accept_permissions as listed here.",
            ));
        };
        if !is_accepted(&reviewed, &accepted) {
            return Ok(review(
                &reviewed,
                &request,
                "This release asks for more than accept_permissions agrees to.",
            ));
        }
        let action = if request.is_update {
            "plugin_update"
        } else {
            "plugin_install"
        };
        self.window_operation(
            action,
            Some(&request.plugin_id),
            connection,
            "downloading and checking it",
            move |window, done| window.begin_plugin_install(reviewed, done),
        )
    }

    fn manage_launcher(
        self: &Arc<Self>,
        method: &str,
        args: &Args,
        connection: u64,
    ) -> Result<Node, RpcError> {
        match method {
            "settings.set" => {
                let change = SettingsChange {
                    show_beta_plugins: args.flag("show_beta_plugins"),
                    keep_checked_running: args.flag("keep_checked_running"),
                    relaunch_delay_seconds: args.integer("relaunch_delay_seconds"),
                    console_verbose: args.flag("console_verbose"),
                };
                if change == SettingsChange::default() {
                    return Err(RpcError::bad_params("settings.set needs a setting"));
                }
                let done = self.window(move |window| window.change_settings(&change))?;
                Ok(outcome(done, "changed"))
            }
            "updates.check" => self.window_operation(
                "updates_check",
                None,
                connection,
                "reading the releases; updates shows what was found",
                LauncherWindow::begin_update_check,
            ),
            "update.install" => {
                let body = self.window(|window| window.update_prompt.body())?;
                if args.flag("confirm") != Some(true) && !body.is_empty() {
                    return Ok(unconfirmed(&body));
                }
                self.window_operation(
                    "update_install",
                    None,
                    connection,
                    "downloading; updates shows the progress",
                    LauncherWindow::begin_update_install,
                )
            }
            "update.cancel" => {
                self.window(|window| window.cancel_update())?;
                Ok(verdict(true, "done", "a download under way ends"))
            }
            "files.verify" => self.window_operation(
                "files_verify",
                None,
                connection,
                "checking the game data folder",
                LauncherWindow::begin_verify,
            ),
            _ => Err(no_method(method)),
        }
    }
}

/// Refuses what is no plugin ZIP on this computer. Opening a network path
/// would already log this user in to whichever machine it names.
fn local_zip(path: &Path) -> Result<(), &'static str> {
    use std::path::{Component, Prefix};
    const NOT_LOCAL: &str = "zip must be the whole path of a file on this computer, such as \
                             C:\\Plugins\\name.zip; a network path is not opened.";
    let on_this_computer = match path.components().next() {
        Some(Component::Prefix(prefix)) => matches!(prefix.kind(), Prefix::Disk(_)),
        Some(Component::RootDir) => !path.to_string_lossy().starts_with("//"),
        _ => false,
    };
    if !on_this_computer || !path.is_absolute() || fsutil::is_on_network_drive(path) {
        return Err(NOT_LOCAL);
    }
    if path
        .extension()
        .is_none_or(|extension| !extension.eq_ignore_ascii_case("zip"))
    {
        return Err("zip must name a .zip file.");
    }
    Ok(())
}

fn no_server(name: &str) -> RpcError {
    RpcError::new(NOT_FOUND, format!("no server {name}"))
}
