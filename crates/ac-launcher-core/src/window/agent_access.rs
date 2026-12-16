//! The settings' Allow AI agent section: whether a program on this computer
//! may use the launcher and its clients, how much it may do, and how to add
//! it to Claude Code. The server itself is the launcher program's
//! ([`AgentAccessHost`]); this remembers what the player chose and says how
//! that went.

use std::path::PathBuf;
use std::sync::Arc;

use super::launcher::LauncherWindow;
use crate::profiles::{
    ClientAgentAccess, LauncherAgentAccess, LauncherAgentSettings, LauncherAgentSettingsStore,
};

/// The server an agent connects to while one is allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentServer {
    /// Where it listens: a loopback address.
    pub address: String,
    /// The line that adds it to Claude Code; none while no client is
    /// installed to run it.
    pub add_line: Option<String>,
    /// Where what agents did is written.
    pub audit: Option<PathBuf>,
}

/// Runs the server an agent connects to.
pub trait AgentAccessHost: Send + Sync {
    /// Makes the server fit `settings`: starts it, changes what it allows or
    /// ends it, its connections included. `None` while no agent is allowed.
    ///
    /// # Errors
    /// Why it could not start.
    fn apply(&self, settings: LauncherAgentSettings) -> Result<Option<AgentServer>, String>;
}

/// What the section is built from.
pub struct AgentAccessParts {
    /// Remembers the choice.
    pub store: LauncherAgentSettingsStore,
    /// Runs the server.
    pub host: Arc<dyn AgentAccessHost>,
    /// The environment variable that turned the server on, when one did: it
    /// wins, and the switch does nothing.
    pub set_by: Option<&'static str>,
}

impl std::fmt::Debug for AgentAccessParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentAccessParts")
            .field("store", &self.store)
            .field("set_by", &self.set_by)
            .finish_non_exhaustive()
    }
}

/// The section's state.
pub struct AgentAccessPanel {
    store: LauncherAgentSettingsStore,
    host: Arc<dyn AgentAccessHost>,
    settings: LauncherAgentSettings,
    /// The server, while it runs.
    pub server: Option<AgentServer>,
    /// Why it does not run, or the choice could not be saved.
    pub error: Option<String>,
    /// The environment variable that decides instead.
    pub set_by: Option<&'static str>,
}

impl std::fmt::Debug for AgentAccessPanel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentAccessPanel")
            .field("settings", &self.settings)
            .field("server", &self.server)
            .finish_non_exhaustive()
    }
}

impl AgentAccessPanel {
    /// The section, with nobody allowed until [`start`](Self::start).
    pub fn new(parts: AgentAccessParts) -> Self {
        Self {
            store: parts.store,
            host: parts.host,
            settings: LauncherAgentSettings::default(),
            server: None,
            error: None,
            set_by: parts.set_by,
        }
    }

    /// Takes the remembered choice and starts the server when it says so.
    /// A settings file that cannot be read allows nobody.
    pub fn start(&mut self) {
        match self.store.load() {
            Ok(settings) => self.settings = settings,
            Err(error) => self.error = Some(error.0),
        }
        // Also when nobody is allowed: what an earlier run left is cleared.
        self.apply();
    }

    /// What is chosen.
    pub fn settings(&self) -> LauncherAgentSettings {
        self.settings
    }

    /// An agent is allowed.
    pub fn is_on(&self) -> bool {
        self.settings.enabled || self.set_by.is_some()
    }

    /// Allow AI agent, on or off.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.change(LauncherAgentSettings {
            enabled,
            ..self.settings
        });
    }

    /// How much an agent may do in the launcher; at once, for connections
    /// there already too.
    pub fn set_access(&mut self, access: LauncherAgentAccess) {
        self.change(LauncherAgentSettings {
            access,
            ..self.settings
        });
    }

    /// How much an agent may do in the clients started from now on.
    pub fn set_client_access(&mut self, client_access: ClientAgentAccess) {
        self.change(LauncherAgentSettings {
            client_access,
            ..self.settings
        });
    }

    fn change(&mut self, settings: LauncherAgentSettings) {
        if settings == self.settings {
            return;
        }
        self.settings = settings;
        self.error = None;
        self.apply();
        if let Err(error) = self.store.save(settings) {
            self.error = Some(error.0);
        }
    }

    fn apply(&mut self) {
        match self.host.apply(self.settings) {
            Ok(server) => self.server = server,
            Err(error) => {
                self.server = None;
                self.error = Some(error);
            }
        }
    }
}

/// What a level of access to the launcher allows, for the player.
pub const fn describe_launcher_access(access: LauncherAgentAccess) -> &'static str {
    match access {
        LauncherAgentAccess::Read => "Read: sees your clients, accounts, plugins and settings.",
        LauncherAgentAccess::Act => "Act: also starts, stops and connects to clients.",
        LauncherAgentAccess::Manage => {
            "Manage: also changes accounts, servers, plugins and settings, and installs updates."
        }
    }
}

/// What a level of access to a game client allows, for the player.
pub const fn describe_client_access(access: ClientAgentAccess) -> &'static str {
    match access {
        ClientAgentAccess::Read => "Read: sees the game.",
        ClientAgentAccess::Act => "Act: also plays: moves, fights, loots, trades, speaks.",
        ClientAgentAccess::Command => {
            "Command: also types any command, plugin and server ones too."
        }
    }
}

impl LauncherWindow {
    /// Starts what the Allow AI agent section says. Call it once the
    /// section's host can reach the window.
    pub fn start_agent_access(&mut self) {
        if let Some(panel) = self.agent_access.as_mut() {
            panel.start();
        }
    }
}
