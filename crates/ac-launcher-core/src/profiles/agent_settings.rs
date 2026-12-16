//! Whether an AI agent on this computer may use the launcher and the
//! clients it starts, and how much it may do, remembered across restarts
//! (`launcher-agent.json` in the settings folder). The token is not here: it
//! is made anew each time the launcher turns its bridge on.

use std::path::{Path, PathBuf};

use ac_host_core::PathSet;
use ac_host_core::json::{self as host_json, ObjectReader};

use crate::fsutil;
use crate::json::{self, ObjectBuilder, Out};

/// The file's name in the settings folder.
pub const AGENT_SETTINGS_FILE_NAME: &str = "launcher-agent.json";

/// How much an agent may do in the launcher. Ordered: each level may do
/// what the ones before it may.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LauncherAgentAccess {
    /// Reads what the window shows; changes nothing.
    Read,
    /// Starts, stops and restarts clients, opens and closes their windows,
    /// and connects to them.
    Act,
    /// Changes servers, accounts, plugins, settings and installed versions.
    Manage,
}

impl LauncherAgentAccess {
    /// Every level, the least first.
    pub const ALL: [Self; 3] = [Self::Read, Self::Act, Self::Manage];

    /// Its name in settings and answers.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Act => "act",
            Self::Manage => "manage",
        }
    }

    /// The level a setting names, in any case.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|level| level.name().eq_ignore_ascii_case(text.trim()))
    }
}

/// How much an agent may do in a game client: the access the client's own
/// agent bridge is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ClientAgentAccess {
    /// Reads the game; changes nothing.
    Read,
    /// Plays: moves, fights, uses things, trades, speaks.
    Act,
    /// Also types any line into the chat box: client commands, plugin
    /// verbs and server commands.
    Command,
}

impl ClientAgentAccess {
    /// Every level, the least first.
    pub const ALL: [Self; 3] = [Self::Read, Self::Act, Self::Command];

    /// Its name, as the client's bridge knows it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Act => "act",
            Self::Command => "command",
        }
    }

    /// The level a setting names, in any case.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|level| level.name().eq_ignore_ascii_case(text.trim()))
    }
}

/// The remembered settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LauncherAgentSettings {
    /// An agent is allowed.
    pub enabled: bool,
    /// What it may do in the launcher.
    pub access: LauncherAgentAccess,
    /// What it may do in the clients.
    pub client_access: ClientAgentAccess,
}

impl Default for LauncherAgentSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            access: LauncherAgentAccess::Act,
            client_access: ClientAgentAccess::Act,
        }
    }
}

/// Why the settings could not be read or written.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct AgentSettingsError(pub String);

/// Reads and writes the agent settings file.
#[derive(Debug, Clone)]
pub struct LauncherAgentSettingsStore {
    file_path: PathBuf,
}

impl LauncherAgentSettingsStore {
    /// A store for `file_path`.
    pub fn new(file_path: &Path) -> Self {
        Self {
            file_path: fsutil::full_path(file_path),
        }
    }

    /// The store in the settings folder.
    pub fn for_paths(paths: &PathSet) -> Self {
        Self::new(&paths.config_directory.join(AGENT_SETTINGS_FILE_NAME))
    }

    /// The file.
    pub fn file_path(&self) -> &Path {
        &self.file_path
    }

    /// Reads the file; a missing one is the default (no agent allowed). A
    /// file that does not say all three settings is an error, is left as it
    /// is, and allows nobody.
    pub fn load(&self) -> Result<LauncherAgentSettings, AgentSettingsError> {
        let bytes = match std::fs::read(&self.file_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(LauncherAgentSettings::default());
            }
            Err(error) => return Err(AgentSettingsError(error.to_string())),
        };
        let invalid = |detail: &dyn std::fmt::Display| {
            AgentSettingsError(format!("The AI agent settings file is invalid: {detail}"))
        };
        let root = host_json::parse(&bytes).map_err(|error| invalid(&error))?;
        let mut object = ObjectReader::new(&root).map_err(|error| invalid(&error))?;
        let enabled = object
            .required("enabled")
            .and_then(host_json::boolean)
            .map_err(|error| invalid(&error))?;
        let mut level = |name: &'static str| {
            object
                .required(name)
                .and_then(host_json::string_or_null)
                .map(Option::unwrap_or_default)
                .map_err(|error| invalid(&error))
        };
        let (access, client_access) = (level("access")?, level("clientAccess")?);
        object.finish().map_err(|error| invalid(&error))?;
        Ok(LauncherAgentSettings {
            enabled,
            access: LauncherAgentAccess::parse(&access)
                .ok_or_else(|| invalid(&"access must be read, act or manage."))?,
            client_access: ClientAgentAccess::parse(&client_access)
                .ok_or_else(|| invalid(&"clientAccess must be read, act or command."))?,
        })
    }

    /// Writes `settings`.
    pub fn save(&self, settings: LauncherAgentSettings) -> Result<(), AgentSettingsError> {
        let document = ObjectBuilder::new()
            .member("enabled", Out::Bool(settings.enabled))
            .member("access", Out::Str(settings.access.name().to_owned()))
            .member(
                "clientAccess",
                Out::Str(settings.client_access.name().to_owned()),
            )
            .build();
        fsutil::write_via_tmp(
            &self.file_path,
            json::to_pretty(&document).as_bytes(),
            false,
        )
        .map_err(|error| AgentSettingsError(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> (PathBuf, LauncherAgentSettingsStore) {
        let folder = std::env::temp_dir().join(format!(
            "openac-agent-settings-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let store = LauncherAgentSettingsStore::new(&folder.join(AGENT_SETTINGS_FILE_NAME));
        (folder, store)
    }

    #[test]
    fn nobody_is_allowed_until_it_is_turned_on() {
        let (folder, store) = store("missing");
        let settings = store.load().unwrap();
        assert!(!settings.enabled);
        assert_eq!(settings.client_access, ClientAgentAccess::Act);
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn the_settings_are_remembered() {
        let (folder, store) = store("round-trip");
        for access in LauncherAgentAccess::ALL {
            for client_access in ClientAgentAccess::ALL {
                let settings = LauncherAgentSettings {
                    enabled: true,
                    access,
                    client_access,
                };
                store.save(settings).unwrap();
                assert_eq!(store.load().unwrap(), settings);
            }
        }
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn a_file_that_names_no_level_allows_nobody() {
        let (folder, store) = store("invalid");
        for text in [
            r#"{"enabled": true}"#,
            r#"{"enabled": true, "access": "all", "clientAccess": "act"}"#,
            r#"{"enabled": true, "access": "act", "clientAccess": null}"#,
            "[]",
        ] {
            std::fs::write(store.file_path(), text).unwrap();
            let error = store.load().unwrap_err();
            assert!(
                error.0.contains("agent settings file is invalid"),
                "{error}"
            );
            assert_eq!(std::fs::read_to_string(store.file_path()).unwrap(), text);
        }
        let _ = std::fs::remove_dir_all(folder);
    }
}
