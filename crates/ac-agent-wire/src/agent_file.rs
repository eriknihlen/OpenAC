//! `agent.json`: the launcher's bridge address and token, in the install's
//! settings folder while the launcher allows an AI agent. This user's own
//! programs (`openac agent-mcp`) read it, so nobody has to copy a token.

use std::net::SocketAddr;

use ac_host_core::json::{self, Value};
use ac_host_core::json_line::{member, object, text, text_member, to_line};

use crate::{Token, parse_address};

/// The file's name in the settings folder.
pub const AGENT_FILE_NAME: &str = "agent.json";

/// What the file says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentFile {
    /// Where the launcher's bridge listens.
    pub address: SocketAddr,
    /// What opens it.
    pub token: Token,
}

impl AgentFile {
    /// The file's text.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut out = to_line(&object([
            ("address", text(&self.address.to_string())),
            ("token", text(self.token.reveal())),
        ]));
        out.push('\n');
        out
    }

    /// Reads the file's text.
    ///
    /// # Errors
    /// What is wrong with it, without repeating any of it.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let root = json::parse(bytes).map_err(|error| format!("not valid: {error}"))?;
        if !matches!(root.value, Value::Object(_)) || member(&root, "address").is_none() {
            return Err("not valid: it names no address".into());
        }
        let address = text_member(Some(&root), "address").unwrap_or_default();
        let address = parse_address("address", "launcher bridge", address)
            .map_err(|_| "not valid: its address is not one of this computer's".to_owned())?;
        let token = text_member(Some(&root), "token")
            .and_then(Token::new)
            .ok_or("not valid: it holds no token")?;
        Ok(Self { address, token })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_reads_back_and_its_errors_repeat_nothing() {
        let file = AgentFile {
            address: "127.0.0.1:47900".parse().unwrap(),
            token: Token::new("a-test-token-long-enough-1234").unwrap(),
        };
        assert_eq!(AgentFile::parse(file.to_text().as_bytes()), Ok(file));
        for bad in [
            "",
            "[]",
            "{}",
            r#"{"address":"10.1.2.3:5","token":"a-test-token-long-enough-1234"}"#,
            r#"{"address":"127.0.0.1:5","token":"leaked"}"#,
        ] {
            let error = AgentFile::parse(bad.as_bytes()).unwrap_err();
            assert!(error.contains("not valid"), "{bad}: {error}");
            assert!(!error.contains("leaked") && !error.contains("10.1.2.3"));
        }
    }
}
