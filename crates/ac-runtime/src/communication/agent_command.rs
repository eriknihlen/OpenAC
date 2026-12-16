//! `/agent`: the player's hold on the agent bridge's agent in this session.
//! `/agent pause` takes hold (the agent may look and stop, nothing else),
//! `/agent resume` lets go, `/agent` alone says how it stands.
//!
//! It is the client's own verb, read before any plugin sees the line, and
//! only a line the player typed may pause or resume: one a plugin or the
//! agent wrote is told so.

/// The verb, after `/` or `@`.
pub const VERB: &str = "agent";

/// What a `/agent` line of the wrong shape (or `/agent help`) answers.
pub const HELP: &str = "\
/agent pause  hold the agent: it can still look, stop, and end a trade, nothing else
/agent resume  let the agent act again
/agent  whether an agent can listen, and whether it is held";

/// A `/agent` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentCommand {
    /// Take hold of the agent.
    Pause,
    /// Let go of it.
    Resume,
    /// Say how it stands.
    Status,
}

/// `line` as a `/agent` request: `None` when it is not one, the help when
/// it names nothing to do.
#[must_use]
pub fn parse(line: &str) -> Option<Result<AgentCommand, &'static str>> {
    let line = line.trim();
    let after = line.strip_prefix('/').or_else(|| line.strip_prefix('@'))?;
    let mut words = after.split_whitespace();
    // The verb stands right after the sign.
    if after.starts_with(char::is_whitespace) || !words.next()?.eq_ignore_ascii_case(VERB) {
        return None;
    }
    let order = words.next().unwrap_or("status").to_ascii_lowercase();
    Some(match (order.as_str(), words.next()) {
        ("pause", None) => Ok(AgentCommand::Pause),
        ("resume", None) => Ok(AgentCommand::Resume),
        ("status", None) => Ok(AgentCommand::Status),
        _ => Err(HELP),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_verb_is_read_whole_and_in_any_case() {
        for (line, read) in [
            ("/agent pause", Some(Ok(AgentCommand::Pause))),
            (" @AGENT Resume ", Some(Ok(AgentCommand::Resume))),
            ("/agent", Some(Ok(AgentCommand::Status))),
            ("/agent status", Some(Ok(AgentCommand::Status))),
            ("/agent resume now", Some(Err(HELP))),
            ("/agent help", Some(Err(HELP))),
            ("/agents", None),
            ("/ agent pause", None),
            ("agent pause", None),
            ("/say /agent resume", None),
            ("/", None),
        ] {
            assert_eq!(parse(line), read, "{line}");
        }
    }
}
