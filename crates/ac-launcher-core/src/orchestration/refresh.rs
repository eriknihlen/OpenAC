//! Refreshing an account's characters from start to end: log in, read the
//! roster, log out, and say how it went.

use std::time::{Duration, Instant};

use super::orchestrator::{LauncherOrchestrator, OrchestratorError};
use super::restart::{Look, STATUS_POLL};
use crate::cancel::CancelToken;

/// How long the login may take: the client only reads the list and leaves.
const REFRESH_PATIENCE: Duration = Duration::from_secs(60);

impl LauncherOrchestrator {
    /// Logs an account in without a character, saves the characters the
    /// server lists, and logs it out again. Blocks until the client has
    /// ended: call it from a worker. Answers how many characters there are.
    ///
    /// # Errors
    /// [`OrchestratorError::Cancelled`] when a Stop ended it; otherwise why
    /// the characters could not be read.
    pub fn refresh_characters(
        &self,
        server: &str,
        account: &str,
        stop_timeout: Duration,
    ) -> Result<usize, OrchestratorError> {
        let none = CancelToken::none();
        let session_id = self.probe(server, account, &none)?.session_id;
        let began = Instant::now();
        let ended = self.follow(&none, || {
            // Seen ended before the file is read: then the file is complete.
            let ended = !self.session_now(&session_id)?.is_process_or_start_active();
            self.poll_status()?;
            Ok(match REFRESH_PATIENCE.checked_sub(began.elapsed()) {
                _ if ended => Look::Done(true),
                Some(left) => Look::Wait(left.min(STATUS_POLL)),
                None => Look::Done(false),
            })
        })?;
        if !ended {
            self.stop_session(&session_id, stop_timeout, &none)?;
            return Err(OrchestratorError::Operation(format!(
                "The server did not list the characters within {} seconds.",
                REFRESH_PATIENCE.as_secs()
            )));
        }
        let session = self.session_now(&session_id)?;
        if session.stop.is_some() {
            return Err(OrchestratorError::Cancelled);
        }
        if let Some(why) = session.error {
            return Err(OrchestratorError::Operation(why));
        }
        if !session.exited_gracefully {
            return Err(OrchestratorError::Operation(session.status));
        }
        let saved = self
            .snapshot()?
            .servers
            .into_iter()
            .filter(|known| known.name == server)
            .flat_map(|known| known.accounts)
            .find(|known| crate::profiles::same_account(&known.account_name, account))
            .map_or(0, |known| known.characters.len());
        Ok(saved)
    }
}
