//! Allowing an AI agent: starts and ends the launcher bridge as the settings
//! say, tells this user's own programs where it is (`agent.json` in the
//! settings folder) and has every client started meanwhile given a bridge of
//! its own.
//!
//! The environment wins: with `OPENAC_LAUNCHER_BRIDGE` set the bridge is
//! what the environment says, and no file is written, as whoever set it
//! knows the address and the token.

use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use ac_agent_wire::{AGENT_FILE_NAME, AgentFile, Token};
use ac_host_core::{PathSet, RootSource};
use ac_launcher_core::fsutil;
use ac_launcher_core::launcher_log::LauncherLog;
use ac_launcher_core::profiles::{LauncherAgentAccess, LauncherAgentSettings};
use ac_launcher_core::window::Orchestration;
use ac_launcher_core::window::agent::WindowCaller;
use ac_launcher_core::window::agent_access::{AgentAccessHost, AgentServer};

use crate::agent_bridge::{
    self, Allowed, Bridge, BridgeOptions, DEFAULT_AUDIT_FILE, DEFAULT_BUDGET, Launcher,
};

/// Finds the installed client's program.
pub(crate) type ClientProgram = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;

/// What the environment says of the bridge: nothing, how it runs, or what is
/// wrong with it.
pub(crate) type FromEnvironment = Result<Option<(BridgeOptions, LauncherAgentAccess)>, String>;

/// The bridge and the file that tells of it.
pub(crate) struct AgentAccess {
    orchestrator: Arc<dyn Orchestration>,
    /// Set once the window is there; nothing starts before.
    window: OnceLock<WindowCaller>,
    paths: PathSet,
    log: LauncherLog,
    client: ClientProgram,
    environment: FromEnvironment,
    running: Mutex<Option<Bridge>>,
}

impl AgentAccess {
    pub(crate) fn new(
        orchestrator: Arc<dyn Orchestration>,
        paths: PathSet,
        log: LauncherLog,
        client: ClientProgram,
        environment: FromEnvironment,
    ) -> Self {
        Self {
            orchestrator,
            window: OnceLock::new(),
            paths,
            log,
            client,
            environment,
            running: Mutex::new(None),
        }
    }

    /// The window the bridge works on.
    pub(crate) fn attach(&self, window: WindowCaller) {
        let _ = self.window.set(window);
    }

    /// The variable that decides instead of the settings, when one does.
    pub(crate) fn set_by(&self) -> Option<&'static str> {
        (!matches!(self.environment, Ok(None))).then_some(agent_bridge::BRIDGE_VARIABLE)
    }

    fn file(&self) -> PathBuf {
        self.paths.config_directory.join(AGENT_FILE_NAME)
    }

    fn running(&self) -> MutexGuard<'_, Option<Bridge>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends the bridge with its connections, and the file.
    fn end(&self, running: &mut Option<Bridge>) {
        let ended = running.take().map(|bridge| bridge.address);
        if ended.is_some() {
            self.log.line("launcher bridge: ended");
        }
        let _ = self.orchestrator.set_client_agents(None);
        // Also one a launcher that crashed left behind, but not that of
        // another launcher running on this install.
        let file = self.file();
        if let Ok(bytes) = std::fs::read(&file)
            && !AgentFile::parse(&bytes)
                .is_ok_and(|told| Some(told.address) != ended && is_listening(told.address))
        {
            fsutil::try_delete_file(&file);
        }
    }

    fn start(&self, allowed: Allowed) -> Result<Bridge, String> {
        let window = self
            .window
            .get()
            .cloned()
            .ok_or("the launcher is still starting")?;
        let from_environment = self.environment.clone()?;
        let writes_file = from_environment.is_none();
        let options = match from_environment {
            Some((options, _)) => options,
            None => BridgeOptions {
                address: ([127, 0, 0, 1], 0).into(),
                token: new_token()?,
                audit: Some(self.paths.launcher_log_directory().join(DEFAULT_AUDIT_FILE)),
                actions_per_minute: DEFAULT_BUDGET,
            },
        };
        let token = options.token.clone();
        let log = self.log.clone();
        let bridge = agent_bridge::start(
            options,
            allowed,
            Launcher {
                orchestrator: Arc::clone(&self.orchestrator),
                window,
                log_file: self.paths.launcher_log_file(),
            },
            &(Arc::new(move |line: &str| log.say(line)) as ac_agent_wire::Report),
        )?;
        if writes_file {
            let file = AgentFile {
                address: bridge.address,
                token,
            };
            // Owner-only on Unix; on Windows the settings folder is this
            // user's, where the saved passwords are too.
            fsutil::write_via_tmp(&self.file(), file.to_text().as_bytes(), true)
                .map_err(|error| format!("{} cannot be written: {error}", AGENT_FILE_NAME))?;
        }
        Ok(bridge)
    }

    fn server(&self, bridge: &Bridge) -> AgentServer {
        AgentServer {
            address: bridge.address.to_string(),
            add_line: self
                .set_by()
                .is_none()
                .then(|| (self.client)())
                .flatten()
                .map(|client| add_line(&client, &self.paths)),
            audit: bridge.audit(),
        }
    }
}

impl AgentAccessHost for AgentAccess {
    fn apply(&self, settings: LauncherAgentSettings) -> Result<Option<AgentServer>, String> {
        let mut running = self.running();
        if !settings.enabled && self.set_by().is_none() {
            self.end(&mut running);
            return Ok(None);
        }
        let allowed = Allowed {
            access: match &self.environment {
                Ok(Some((_, access))) => *access,
                _ => settings.access,
            },
            clients: settings.client_access,
        };
        match running.as_ref() {
            Some(bridge) => bridge.allow(allowed),
            None => match self.start(allowed) {
                Ok(bridge) => *running = Some(bridge),
                Err(error) => {
                    self.end(&mut running);
                    let error = format!("The agent bridge could not start: {error}");
                    self.log.say(&error);
                    return Err(error);
                }
            },
        }
        let _ = self
            .orchestrator
            .set_client_agents(Some(settings.client_access));
        Ok(running.as_ref().map(|bridge| self.server(bridge)))
    }
}

impl Drop for AgentAccess {
    fn drop(&mut self) {
        let mut running = self
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if running.is_some() {
            self.end(&mut running);
        }
    }
}

/// Whether something listens at `address`, on this computer.
fn is_listening(address: SocketAddr) -> bool {
    TcpStream::connect_timeout(&address, Duration::from_millis(250)).is_ok()
}

/// A token of 64 characters from the system's random source.
pub(crate) fn new_token_text() -> Result<String, String> {
    ac_launcher_net::random_text(64)
}

fn new_token() -> Result<Token, String> {
    Token::new(&new_token_text()?).ok_or_else(|| "no token could be made".into())
}

/// The line that adds the launcher to Claude Code: the installed client's
/// program (its folder stays the same across updates), and the settings
/// folder when it is not where the program looks by itself.
fn add_line(client: &Path, paths: &PathSet) -> String {
    let mut line = format!(
        "claude mcp add openac -- \"{}\" agent-mcp",
        client.display()
    );
    if !matches!(paths.root_source, RootSource::Default | RootSource::Pointer) {
        line.push_str(&format!(
            " --config-dir \"{}\"",
            paths.config_directory.display()
        ));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_token_is_new_and_long() {
        let (a, b) = (new_token_text().unwrap(), new_token_text().unwrap());
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(a, b);
    }

    #[test]
    fn the_line_names_the_settings_folder_only_when_it_is_elsewhere() {
        let client = Path::new("folder with spaces").join("openac");
        let root = std::env::temp_dir().join("openac-add-line");
        let usual = PathSet::for_root(&root, RootSource::Default);
        assert_eq!(
            add_line(&client, &usual),
            format!(
                "claude mcp add openac -- \"{}\" agent-mcp",
                client.display()
            )
        );
        let elsewhere = PathSet::for_root(&root, RootSource::Explicit);
        assert!(add_line(&client, &elsewhere).ends_with(&format!(
            "agent-mcp --config-dir \"{}\"",
            elsewhere.config_directory.display()
        )));
    }
}
