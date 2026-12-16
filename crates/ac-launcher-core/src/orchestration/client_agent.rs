//! The agent bridge each client is given while the launcher allows an AI
//! agent: a port of the client's own, a token made for that one client, and
//! the access the launcher's settings allow. The client says in its status
//! file where it listens; the token stays with the launcher, which hands it
//! only to a program that already presented the launcher's own.

use std::sync::Arc;

use ac_agent_wire::Token;

use super::orchestrator::{LauncherOrchestrator, OrchestratorError};
use crate::launching::{
    AGENT_ACCESS_VARIABLE, AGENT_BRIDGE_VARIABLE, AGENT_TOKEN_VARIABLE, CLIENT_AGENT_ADDRESS,
};
use crate::profiles::ClientAgentAccess;

/// Makes a token from the operating system's random source.
pub type TokenFactory = Arc<dyn Fn() -> Result<String, String> + Send + Sync>;

/// How a session's client can be reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentConnection {
    /// It was started without an agent bridge (before agent access was
    /// turned on): it must be restarted to be reached.
    NotOffered,
    /// It could not be given one.
    Failed(String),
    /// It was given one and has not said yet where it listens.
    Starting,
    /// It listens.
    Ready {
        /// Where: a loopback address.
        address: String,
        /// What opens it.
        token: Token,
    },
}

/// What a client was given.
#[derive(Debug)]
pub(super) struct GivenBridge {
    token: Result<Token, String>,
    /// Where it listens, once it said so.
    pub(super) address: Option<String>,
}

impl GivenBridge {
    /// A bridge with a token of `make`'s.
    pub(super) fn new(make: Option<&TokenFactory>) -> Self {
        let token = make
            .ok_or_else(|| "this launcher cannot make tokens".to_owned())
            .and_then(|make| make())
            .and_then(|text| Token::new(&text).ok_or_else(|| "the token is too short".to_owned()));
        Self {
            token,
            address: None,
        }
    }

    /// The variables that turn the client's bridge on.
    pub(super) fn environment(&self, access: ClientAgentAccess) -> Vec<(String, String)> {
        let Ok(token) = &self.token else {
            return Vec::new();
        };
        [
            (AGENT_BRIDGE_VARIABLE, CLIENT_AGENT_ADDRESS),
            (AGENT_TOKEN_VARIABLE, token.reveal()),
            (AGENT_ACCESS_VARIABLE, access.name()),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    fn connection(&self) -> AgentConnection {
        match (&self.token, &self.address) {
            (Err(why), _) => AgentConnection::Failed(why.clone()),
            (Ok(_), None) => AgentConnection::Starting,
            (Ok(token), Some(address)) => AgentConnection::Ready {
                address: address.clone(),
                token: token.clone(),
            },
        }
    }
}

impl LauncherOrchestrator {
    /// Gives every client started from now on an agent bridge that allows
    /// `access`; `None` gives none.
    pub fn set_client_agents(
        &self,
        access: Option<ClientAgentAccess>,
    ) -> Result<(), OrchestratorError> {
        self.inner.state()?.client_agents = access;
        Ok(())
    }

    /// How the client of `session_id` is reached.
    pub fn agent_connection(&self, session_id: &str) -> Result<AgentConnection, OrchestratorError> {
        Ok(self
            .inner
            .state()?
            .activities
            .iter()
            .find(|activity| activity.session_id == session_id)
            .and_then(|activity| activity.agent.as_ref())
            .map_or(AgentConnection::NotOffered, GivenBridge::connection))
    }
}
