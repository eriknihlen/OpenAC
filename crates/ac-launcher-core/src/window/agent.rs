//! What a program that manages the launcher through its API asks of the
//! window.
//!
//! The window is single-threaded state: its busy flags say what may run
//! beside what, and its rows, checks, plugin list and update prompt live
//! nowhere else. So the API does not keep state of its own next to it. A
//! [`WindowCaller`] hands a piece of work to the window's own thread, where
//! it runs through the functions below: the window's commands without the
//! window's dialogs. They use the same flags, so neither side can start what
//! the other's work forbids, and the player sees everything they change.
//!
//! An open dialog does not hold the API up, except where the dialog is about
//! the same thing (a plugin being reviewed for install, say).
//!
//! Work that takes long reports through a [`Done`] when it ends.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use super::accounts::{CHARACTER_SELECT, RowLaunchMode};
use super::install_dialog::{InstallDialogRequest, PluginInstallDialog};
use super::launcher::{LauncherWindow, merged_plugins};
use super::plugin_requests::update_request;
use super::plugins::PluginComposition;
use crate::orchestration::LauncherActivityKind;
use crate::plugins::{InstalledPluginSource, PluginReleaseChannel};
use crate::profiles::LaunchMode;
use crate::status::KnownServerCatalog;
use crate::updates::ClientVersionResolution;

/// Work for the window's thread.
pub(super) type WindowCall = Box<dyn FnOnce(&mut LauncherWindow) + Send>;

/// Told once when long work ends: what it did, or why it failed.
pub type Done = Box<dyn FnOnce(Result<String, String>) + Send>;

/// The window did not take the work up (the launcher is closing, say).
/// Nothing was done, and nothing will be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the launcher did not take the request in time; nothing was done")]
pub struct NotServed;

/// Runs work on the window's thread, from any other.
#[derive(Clone)]
pub struct WindowCaller {
    send: Arc<dyn Fn(WindowCall) -> bool + Send + Sync>,
}

impl std::fmt::Debug for WindowCaller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WindowCaller")
    }
}

impl WindowCaller {
    pub(super) fn new(send: Arc<dyn Fn(WindowCall) -> bool + Send + Sync>) -> Self {
        Self { send }
    }

    /// Runs `work` on the window's thread and returns what it gives. Work
    /// the window has not started on within `patience` is taken back: it
    /// will not run later, so asking again cannot do it twice. Never call it
    /// from the window's own thread.
    ///
    /// # Errors
    /// [`NotServed`].
    pub fn call<T: Send + 'static>(
        &self,
        patience: Duration,
        work: impl FnOnce(&mut LauncherWindow) -> T + Send + 'static,
    ) -> Result<T, NotServed> {
        // Whoever sets it first has the work.
        let taken = Arc::new(AtomicBool::new(false));
        let claim = Arc::clone(&taken);
        let (answer_to, answer) = mpsc::channel();
        let sent = (self.send)(Box::new(move |window| {
            if !claim.swap(true, Ordering::AcqRel) {
                let _ = answer_to.send(work(window));
            }
        }));
        if !sent {
            return Err(NotServed);
        }
        match answer.recv_timeout(patience) {
            Ok(result) => Ok(result),
            Err(RecvTimeoutError::Timeout) if taken.swap(true, Ordering::AcqRel) => {
                // It runs now, and nothing the window does itself is slow.
                answer.recv().map_err(|_| NotServed)
            }
            Err(_) => Err(NotServed),
        }
    }
}

/// Who waits for the window's long work.
#[derive(Default)]
pub(super) struct AgentWaits {
    /// By launch number.
    pub(super) launches: Vec<(u64, Done)>,
    pub(super) update_check: Vec<Done>,
    pub(super) update_install: Option<Done>,
    pub(super) plugin_check: Vec<Done>,
    pub(super) plugin_install: Option<(Box<PluginInstallDialog>, Done)>,
    pub(super) plugin_channel: Option<Done>,
    pub(super) verify: Option<Done>,
    pub(super) servers: Vec<Done>,
}

/// Tells everyone in `waiting` the same.
pub(super) fn tell_all(waiting: &mut Vec<Done>, result: &Result<String, String>) {
    for done in waiting.drain(..) {
        done(result.clone());
    }
}

/// What a change of the launcher's settings changes; what is `None` stays.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SettingsChange {
    /// Show beta plugins.
    pub show_beta_plugins: Option<bool>,
    /// Keep checked clients running.
    pub keep_checked_running: Option<bool>,
    /// The delay before a relaunch, seconds.
    pub relaunch_delay_seconds: Option<u32>,
    /// Session consoles show every line.
    pub console_verbose: Option<bool>,
}

const CLOSING: &str = "The launcher is closing.";
const BUSY: &str = "The launcher is busy; try again when it is done.";
const PLUGINS_BUSY: &str = "Plugin work is already running; try again when it is done.";
const PLUGIN_DIALOG: &str = "The player has a plugin dialog open in the launcher.";
/// How a program gets an account's characters saved: any login reports them,
/// and one without a character stops at the character screen.
pub const SAVE_CHARACTERS: &str = "Log in once to save the account's characters: client.start \
                                   with windowed true and no character; accounts then lists them.";
const NO_PLUGINS: &str = "This launcher manages no plugins.";
const NOT_IDLE: &str =
    "Every client must be stopped first, and no start, stop or restart under way.";

impl LauncherWindow {
    /// Why nothing that changes the launcher may start now.
    fn work_block(&self) -> Result<(), String> {
        if self.closing().is_some() {
            Err(CLOSING.into())
        } else if self.is_busy() {
            Err(BUSY.into())
        } else {
            Ok(())
        }
    }

    /// Runs `change` and returns the error it left for the player to see.
    fn told(&mut self, change: impl FnOnce(&mut Self)) -> Result<(), String> {
        let before = self.last_error.take();
        change(self);
        match &self.last_error {
            Some(error) => Err(error.clone()),
            None => {
                self.last_error = before;
                Ok(())
            }
        }
    }

    // --- Clients --------------------------------------------------------------------------

    /// Play for one account: the row's character and mode where none is
    /// given, not saved as the row's choice. `done` is told once its process
    /// runs or why it does not.
    pub fn start_client(
        &mut self,
        server: &str,
        account: &str,
        character: Option<&str>,
        windowed: Option<bool>,
        done: Done,
    ) -> Result<(), String> {
        self.work_block()?;
        let row = self.row(account, server).ok_or("No such client.")?;
        if self.is_row_starting(account, server) {
            return Err("This account is starting.".into());
        }
        let character = match character {
            Some(name) => Some(row_character(row, name)?),
            None => row.character_name().map(str::to_owned),
        };
        let windowed = windowed.unwrap_or(row.selected_launch_mode == RowLaunchMode::Graphical);
        if !windowed && character.is_none() {
            let saved = row
                .character_choices
                .iter()
                .any(|choice| choice != CHARACTER_SELECT);
            return Err(if saved {
                "Without a window it needs a character: name one of the account's.".into()
            } else {
                format!("This account has no saved characters yet. {SAVE_CHARACTERS}")
            });
        }
        let mode = match (windowed, &character) {
            (false, _) => LaunchMode::Headless,
            (true, Some(_)) => LaunchMode::Gui,
            (true, None) => LaunchMode::GuiSelect,
        };
        let start = (
            row.account_name.clone(),
            row.server_name.clone(),
            character,
            mode,
        );
        let launch = self.start_rows(vec![start]);
        self.agent_waits.launches.push((launch, done));
        Ok(())
    }

    /// Play selected: every checked row the profile filter shows. Answers
    /// how many it starts.
    pub fn start_checked_clients(&mut self, done: Done) -> Result<usize, String> {
        self.work_block()?;
        let rows = self.startable_checked_rows();
        if rows.is_empty() {
            return Err("No checked client can start now.".into());
        }
        let count = rows.len();
        let launch = self.start_rows(rows);
        self.agent_waits.launches.push((launch, done));
        Ok(count)
    }

    /// The first half of Stop all: starts on their way are cancelled,
    /// relaunches and restarts dropped. Answers the play sessions still
    /// running, which the caller stops.
    pub fn drop_starts(&mut self) -> Vec<String> {
        self.drop_pending_starts();
        self.orchestrator()
            .snapshot()
            .map(|snapshot| snapshot.sessions)
            .unwrap_or_default()
            .into_iter()
            .filter(|session| {
                session.kind == LauncherActivityKind::Play && session.is_process_or_start_active()
            })
            .map(|session| session.session_id)
            .collect()
    }

    /// Stop for a client that is down: whatever would start it again ends.
    /// False when nothing would have.
    pub fn keep_client_down(&mut self, server: &str, account: &str) -> bool {
        self.keep_down(server, account)
    }

    /// Ticks or unticks a client for Play selected and Keep checked clients
    /// running.
    pub fn check_client(
        &mut self,
        server: &str,
        account: &str,
        checked: bool,
    ) -> Result<(), String> {
        if self.row(account, server).is_none() {
            return Err("No such client.".into());
        }
        self.told(|window| window.set_row_checked(account, server, checked))
    }

    /// The character (an empty name: the character screen) and the mode a
    /// row starts with, saved as picking them in the row saves them.
    pub fn select_for_client(
        &mut self,
        server: &str,
        account: &str,
        character: Option<&str>,
        windowed: Option<bool>,
    ) -> Result<(), String> {
        let row = self.row(account, server).ok_or("No such client.")?;
        if row.is_active() || self.is_row_starting(account, server) {
            return Err("Stop the client before changing what its row starts.".into());
        }
        let character = match character {
            Some(name) if name.trim().is_empty() => Some(CHARACTER_SELECT.to_owned()),
            Some(name) => Some(row_character(row, name)?),
            None => None,
        };
        self.told(|window| {
            if let Some(character) = character {
                window.set_row_character(account, server, &character);
            }
            if let Some(windowed) = windowed {
                let mode = if windowed {
                    RowLaunchMode::Graphical
                } else {
                    RowLaunchMode::Headless
                };
                window.set_row_launch_mode(account, server, mode);
            }
        })
    }

    /// Picks a profile above the accounts (none: All): it shows, and Play
    /// selected starts, only what is in it, and each row there is set to its
    /// character in the profile.
    pub fn choose_profile(&mut self, profile: Option<&str>) -> Result<(), String> {
        let known = match profile {
            None => None,
            Some(name) => Some(
                self.profile_filters
                    .iter()
                    .filter_map(|chip| chip.profile.clone())
                    .find(|known| known.eq_ignore_ascii_case(name.trim()))
                    .ok_or_else(|| format!("No profile named '{name}'."))?,
            ),
        };
        self.told(|window| window.set_profile_filter(known.as_deref()))
    }

    // --- Servers and settings -------------------------------------------------------------

    /// The public server list, when there is one.
    pub fn known_server_catalog(&self) -> Option<Arc<KnownServerCatalog>> {
        self.known_servers.clone()
    }

    /// Shows a server the API added, as one added in the dialog.
    pub fn show_added_server(&mut self) {
        self.on_server_added();
    }

    /// Check servers.
    pub fn begin_server_check(&mut self, done: Done) -> Result<(), String> {
        if !self.can_check_servers() {
            return Err("This launcher cannot check servers.".into());
        }
        // One already running tells this one too.
        self.agent_waits.servers.push(done);
        self.check_servers();
        Ok(())
    }

    /// Changes the launcher's settings: all of them, or none when one is
    /// wrong.
    pub fn change_settings(&mut self, change: &SettingsChange) -> Result<(), String> {
        if let Some(seconds) = change.relaunch_delay_seconds
            && super::launcher::parse_relaunch_delay(&seconds.to_string()).is_none()
        {
            return Err(crate::orchestration::RelaunchDelayOutOfRange.to_string());
        }
        self.told(|window| {
            if let Some(show) = change.show_beta_plugins {
                window.set_show_beta_plugins(show);
            }
            if let Some(seconds) = change.relaunch_delay_seconds {
                window.set_relaunch_delay_seconds_text(&seconds.to_string());
            }
            if let Some(keep) = change.keep_checked_running {
                window.set_relaunch_checked_clients_automatically(keep);
            }
            if let Some(verbose) = change.console_verbose {
                window.set_console_verbose(verbose);
            }
        })
    }

    /// `wanted` as a plugin list to save over `saved`: each must be one the
    /// plugins dialog offers, or already saved.
    pub fn plugin_list(&self, saved: &[String], wanted: &[String]) -> Result<Vec<String>, String> {
        let choices = self.plugin_choices(saved);
        let chosen = wanted
            .iter()
            .map(|id| {
                choices
                    .iter()
                    .find(|choice| choice.id.eq_ignore_ascii_case(id.trim()))
                    .map(|choice| choice.id.clone())
                    .ok_or_else(|| {
                        format!("'{id}' is not an installed plugin that can be turned on.")
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(merged_plugins(saved, chosen))
    }

    // --- Updates --------------------------------------------------------------------------

    /// Check for updates, without opening what it finds.
    pub fn begin_update_check(&mut self, done: Done) -> Result<(), String> {
        self.work_block()?;
        if self.update_prompt.is_busy {
            return Err("An update check or install is already running.".into());
        }
        self.agent_waits.update_check.push(done);
        self.check_for_updates_at(false, Instant::now());
        Ok(())
    }

    /// The update prompt's Update: the launcher first, when it is newer
    /// (it restarts itself), else the client.
    pub fn begin_update_install(&mut self, done: Done) -> Result<(), String> {
        self.work_block()?;
        if self.update_prompt.is_busy {
            return Err("An update check or install is already running.".into());
        }
        if !self.update_prompt.has_something_to_update() {
            return Err("There is nothing to update; check for updates first.".into());
        }
        if !self.is_lifecycle_idle() {
            return Err(NOT_IDLE.into());
        }
        // The player sees it run, and can cancel it.
        if !self.is_modal_open() {
            self.update_prompt.open_available_update();
        }
        self.agent_waits.update_install = Some(done);
        if self.start_update_install() {
            Ok(())
        } else {
            self.agent_waits.update_install = None;
            Err("This launcher cannot install updates.".into())
        }
    }

    /// Verify files.
    pub fn begin_verify(&mut self, done: Done) -> Result<(), String> {
        self.work_block()?;
        if self.has_active_sessions() {
            return Err(NOT_IDLE.into());
        }
        self.agent_waits.verify = Some(done);
        if self.start_verify() {
            Ok(())
        } else {
            self.agent_waits.verify = None;
            Err("This launcher cannot verify the game files.".into())
        }
    }

    // --- Plugins --------------------------------------------------------------------------

    /// The installed client as plugins are judged against it.
    pub fn client_resolution(&self) -> Option<ClientVersionResolution> {
        (self.client_version)()
    }

    /// The plugin backend, when plugin work may start now.
    fn plugin_work(&self) -> Result<Arc<PluginComposition>, String> {
        self.work_block()?;
        let backend = self.plugin_backend().cloned().ok_or(NO_PLUGINS)?;
        if self.plugins.is_busy {
            return Err(PLUGINS_BUSY.into());
        }
        if self.plugins.install_dialog.is_open
            || self.plugins.is_remove_dialog_open
            || !self.plugins.add_from_url_choices.is_empty()
        {
            return Err(PLUGIN_DIALOG.into());
        }
        if !self.can_change_plugins() {
            return Err("Clients are starting; try again when they are up.".into());
        }
        Ok(backend)
    }

    /// Refresh list: the curated list, the installed plugins and their
    /// updates, and what each listed plugin's release is.
    pub fn begin_plugin_check(&mut self, done: Done) -> Result<(), String> {
        self.plugin_work()?;
        self.agent_waits.plugin_check.push(done);
        self.plugins.discover_details_requested = true;
        self.plugins_check_now();
        Ok(())
    }

    /// What updating an installed plugin would install.
    pub fn plugin_update_request(&self, id: &str) -> Result<InstallDialogRequest, String> {
        let row = self
            .plugins
            .installed
            .iter()
            .find(|row| row.info.id.eq_ignore_ascii_case(id))
            .ok_or_else(|| format!("'{id}' is not installed."))?;
        update_request(self.plugin_backend().map(Arc::as_ref), self.snapshot(), row).ok_or_else(
            || match &row.update_withheld_reason {
                Some(reason) => format!("No update: {reason}."),
                None => format!(
                    "'{}' has no update; refresh the plugins first.",
                    row.info.id
                ),
            },
        )
    }

    /// Installs what `reviewed` shows, as its Install button does. The
    /// caller has consent for the permissions it shows.
    pub fn begin_plugin_install(
        &mut self,
        reviewed: PluginInstallDialog,
        done: Done,
    ) -> Result<(), String> {
        self.plugin_work()?;
        if !reviewed.can_confirm() || reviewed.request.is_none() {
            return Err("That plugin was not looked up.".into());
        }
        self.plugins.is_busy = true;
        self.plugins.error = None;
        self.start_plugin_install(&reviewed);
        self.agent_waits.plugin_install = Some((Box::new(reviewed), done));
        Ok(())
    }

    /// Removes an installed plugin, and with `delete_files` what it saved.
    /// `done` is told once the plugin list is read again.
    pub fn begin_plugin_remove(
        &mut self,
        id: &str,
        delete_files: bool,
        done: Done,
    ) -> Result<(), String> {
        self.plugin_work()?;
        let target = self
            .plugins
            .installed
            .iter()
            .find(|row| row.info.id.eq_ignore_ascii_case(id))
            .ok_or_else(|| format!("'{id}' is not installed."))?;
        if !target.can_remove {
            return Err(match target.info.source {
                InstalledPluginSource::Bundled => {
                    "That plugin comes with the client and cannot be removed.".into()
                }
                _ => "That plugin cannot be removed.".into(),
            });
        }
        let target = target.info.clone();
        self.remove_plugin(&target, delete_files)?;
        self.agent_waits.plugin_check.push(Box::new(move |checked| {
            // The plugin is gone, whether or not the list could be read.
            done(checked.or(Ok(String::new())).map(|_| "removed".into()));
        }));
        Ok(())
    }

    /// Beta updates for one managed plugin.
    pub fn begin_plugin_channel(
        &mut self,
        id: &str,
        channel: PluginReleaseChannel,
        done: Done,
    ) -> Result<(), String> {
        self.plugin_work()?;
        let row = self
            .plugins
            .installed
            .iter()
            .find(|row| row.info.id.eq_ignore_ascii_case(id))
            .ok_or_else(|| format!("'{id}' is not installed."))?;
        if !row.show_beta_toggle {
            return Err("Only a plugin the launcher installed has an update channel.".into());
        }
        let id = row.info.id.clone();
        self.start_plugin_channel(&id, channel == PluginReleaseChannel::Beta)?;
        self.agent_waits.plugin_channel = Some(done);
        Ok(())
    }
}

/// The row's character `name` names, in any case.
fn row_character(row: &super::accounts::AccountServerRow, name: &str) -> Result<String, String> {
    row.character_choices
        .iter()
        .filter(|choice| choice.as_str() != CHARACTER_SELECT)
        .find(|choice| choice.eq_ignore_ascii_case(name.trim()))
        .cloned()
        .ok_or_else(|| {
            format!("'{name}' is not a saved character of this account. {SAVE_CHARACTERS}")
        })
}
