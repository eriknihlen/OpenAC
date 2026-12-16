//! Restarting a client: log it out, wait until the server lets go of the
//! account, start the same character again the way it ran.
//!
//! A restart has the account from its first step to its last: no other
//! start gets in between, and every row that asks is told why. It gives way
//! to any Stop, whoever asks for it: the player's, another program's, the
//! launcher closing. Its own stop is not one of those.
//!
//! What it waits for is told by the orchestrator's state changes, never
//! guessed with a pause:
//!
//! - The process's end is known in two halves. The stop returns once the
//!   process is gone, while how it ended (the process's exit, the client's
//!   own report in its status file) is published a moment later by other
//!   threads. Judged in between, a clean logout looks like an unclean one
//!   and the server's hold would refuse the start.
//! - A client that had to be killed, or that ended without a clean logout,
//!   may stay logged on at the server: the hold is waited out.
//! - A client the server then refuses because the account is still in use
//!   is started again after the next hold, for ten minutes at most: whoever
//!   asked for the restart waits for an answer.

use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use super::capabilities::LauncherCapability;
use super::orchestrator::{Activity, LauncherOrchestrator, OrchestratorError, State, find_active};
use super::snapshot::{
    LauncherActivityKind, LauncherActivityState, LauncherSessionSnapshot, LauncherSessionStop,
};
use crate::cancel::CancelToken;
use crate::profiles::{LaunchMode, same_account};

/// Why nothing else starts on an account that is restarting.
pub const RESTARTING: &str = "This client is restarting.";
const NOT_RUNNING: &str = "The client is not running.";
const DID_NOT_END: &str = "The client did not end; it is not started again.";

/// How often a started client's status file is read while the restart waits
/// for it to log in (a file tells nobody that it grew).
pub(super) const STATUS_POLL: Duration = Duration::from_millis(250);
/// How long the process's end may take to be published once the stop
/// returned: the watcher looks every few milliseconds.
const END_PATIENCE: Duration = Duration::from_secs(30);
/// How long a restart goes on trying while the server answers that the
/// account is in use.
const IN_USE_PATIENCE: Duration = Duration::from_secs(10 * 60);

/// Wakes whoever waits for the orchestrator's state to change.
#[derive(Debug, Default)]
pub(super) struct Changes {
    count: Mutex<u64>,
    signal: Condvar,
}

impl Changes {
    pub(super) fn raise(&self) {
        *self.count.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        self.signal.notify_all();
    }

    /// The changes so far; taken before the state is looked at, so that one
    /// made while looking is not missed.
    fn seen(&self) -> u64 {
        *self.count.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns at the first change after `seen`, or after `at_most`.
    fn wait(&self, seen: u64, at_most: Duration) {
        let count = self.count.lock().unwrap_or_else(PoisonError::into_inner);
        drop(
            self.signal
                .wait_timeout_while(count, at_most, |count| *count == seen),
        );
    }
}

/// An account being restarted.
#[derive(Debug)]
pub(super) struct Restart {
    id: u64,
    server: String,
    account: String,
    cancel: CancelToken,
}

impl Restart {
    pub(super) fn id(&self) -> u64 {
        self.id
    }
}

impl State {
    /// The restart that has `account` on `server`.
    pub(super) fn restart_of(&self, server: &str, account: &str) -> Option<&Restart> {
        self.restarts
            .iter()
            .find(|restart| restart.server == server && same_account(&restart.account, account))
    }

    /// Notes that `account`'s newest client is to stay down, as a Stop of
    /// its own would: automatic relaunch goes by it.
    fn note_stopped(&mut self, server: &str, account: &str) {
        let newest = self.activities.iter_mut().rev().find(|activity| {
            activity.kind == LauncherActivityKind::Play
                && activity.server_name == server
                && same_account(&activity.account_name, account)
        });
        if let Some(activity) = newest {
            activity.stop.get_or_insert(LauncherSessionStop::Requested);
        }
    }

    /// Ends every restart; true when there was one.
    pub(super) fn cancel_restarts(&self) -> bool {
        for restart in &self.restarts {
            restart.cancel.cancel();
        }
        !self.restarts.is_empty()
    }
}

/// What anyone but the restart is told about starting on its account:
/// `hold` is the server's, when there is one left to wait out.
pub(super) fn restarting_capability(hold: &LauncherCapability) -> LauncherCapability {
    match hold.held_for {
        Some(remaining) => LauncherCapability {
            reason: Some(format!(
                "Restarting. The server may still hold this account: starts in {} s.",
                remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0)
            )),
            ..hold.clone()
        },
        None => LauncherCapability::unavailable(RESTARTING),
    }
}

/// What one look found.
pub(super) enum Look<T> {
    Done(T),
    /// Look again at the next change, or after this long.
    Wait(Duration),
}

/// What is started again.
struct Target {
    server: String,
    account: String,
    character: Option<String>,
    mode: LaunchMode,
}

impl Target {
    /// The character `activity` plays, the way it runs now: a window opened
    /// or closed since it started is kept so.
    fn of(activity: &Activity) -> Self {
        let character = activity.character_name.clone();
        let mode = match (&character, activity.window.shows_window()) {
            (None, _) => LaunchMode::GuiSelect,
            (Some(_), true) => LaunchMode::Gui,
            (Some(_), false) => LaunchMode::Headless,
        };
        Self {
            server: activity.server_name.clone(),
            account: activity.account_name.clone(),
            character,
            mode,
        }
    }
}

/// How a started client settled.
enum Settled {
    /// It is in the world (or at the character screen, when that is where
    /// it was started).
    Running(Box<LauncherSessionSnapshot>),
    /// The server still holds the account; what the client said of it.
    InUse(String),
}

/// Holds the account while the restart runs.
struct Hold<'a> {
    launcher: &'a LauncherOrchestrator,
    id: u64,
    cancel: CancelToken,
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        self.launcher
            .inner
            .locked_state()
            .restarts
            .retain(|restart| restart.id != self.id);
        self.launcher.inner.raise_state_changed();
    }
}

impl LauncherOrchestrator {
    /// Stops a running play session (`timeout` to log out, then a kill) and
    /// starts its character again the way it ran. Blocks until the new
    /// session is in the world, which can take the server's hold and more:
    /// call it from a worker.
    ///
    /// # Errors
    /// [`OrchestratorError::Cancelled`] when a Stop or the launcher's
    /// closing ended the restart; otherwise why the client did not stop or
    /// did not come back.
    pub fn restart_session(
        &self,
        session_id: &str,
        timeout: Duration,
    ) -> Result<LauncherSessionSnapshot, OrchestratorError> {
        let (target, hold) = self.begin_restart(session_id)?;
        self.inner.raise_state_changed();
        let result = self.run_restart(session_id, &target, &hold, timeout);
        if matches!(result, Err(OrchestratorError::Cancelled)) {
            // Also for a client that came up only as the cancel did.
            self.inner
                .locked_state()
                .note_stopped(&target.server, &target.account);
        }
        result
    }

    fn run_restart(
        &self,
        session_id: &str,
        target: &Target,
        hold: &Hold<'_>,
        timeout: Duration,
    ) -> Result<LauncherSessionSnapshot, OrchestratorError> {
        self.stop_process_of(session_id, timeout, &CancelToken::none())?;
        self.wait_for_the_end(session_id, &hold.cancel)?;
        let mut refused_since: Option<SystemTime> = None;
        loop {
            self.wait_for_the_hold(target, &hold.cancel)?;
            let started = self.launch_for(
                &target.server,
                &target.account,
                target.character.as_deref(),
                target.mode,
                &hold.cancel,
                Some(hold.id),
            )?;
            let settled = self
                .wait_until_settled(&started.session_id, target.mode, &hold.cancel)
                .and_then(|settled| match settled {
                    // A cancel from here on finds no restart and the client
                    // running.
                    Settled::Running(_) if !self.finish_restart(hold) => {
                        Err(OrchestratorError::Cancelled)
                    }
                    settled => Ok(settled),
                });
            match settled {
                Ok(Settled::Running(session)) => return Ok(*session),
                Ok(Settled::InUse(why)) => {
                    let now = (self.inner.clock)();
                    let since = *refused_since.get_or_insert(now);
                    if now.duration_since(since).unwrap_or_default() >= IN_USE_PATIENCE {
                        return Err(OrchestratorError::Operation(format!(
                            "The server still refuses the login after {} minutes: {why}",
                            IN_USE_PATIENCE.as_secs() / 60
                        )));
                    }
                }
                Err(OrchestratorError::Cancelled) if hold.cancel.is_cancelled() => {
                    // Whoever cancelled may have seen no client to stop:
                    // this one had only just started.
                    let _ =
                        self.stop_process_of(&started.session_id, timeout, &CancelToken::none());
                    return Err(OrchestratorError::Cancelled);
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Lets go of the account; false when the restart was cancelled before.
    fn finish_restart(&self, hold: &Hold<'_>) -> bool {
        let mut state = self.inner.locked_state();
        if hold.cancel.is_cancelled() {
            return false;
        }
        state.restarts.retain(|restart| restart.id != hold.id);
        true
    }

    /// Ends the restart that has `account` on `server`, wherever it is:
    /// what it stopped stays down. False when there is none.
    pub fn cancel_restart(&self, server: &str, account: &str) -> bool {
        let cancelled = {
            let mut state = self.inner.locked_state();
            let restart = state.restart_of(server, account);
            if let Some(restart) = restart {
                restart.cancel.cancel();
            }
            let found = restart.is_some();
            if found {
                state.note_stopped(server, account);
            }
            found
        };
        if cancelled {
            self.inner.raise_state_changed();
        }
        cancelled
    }

    /// Ends every restart; false when there was none.
    pub fn cancel_restarts(&self) -> bool {
        let cancelled = self.inner.locked_state().cancel_restarts();
        if cancelled {
            self.inner.raise_state_changed();
        }
        cancelled
    }

    /// Some client is restarting (it may be down for a while meanwhile).
    pub fn is_restarting(&self) -> bool {
        !self.inner.locked_state().restarts.is_empty()
    }

    /// The accounts that are restarting: server, account.
    pub fn restarting_accounts(&self) -> Vec<(String, String)> {
        self.inner
            .locked_state()
            .restarts
            .iter()
            .map(|restart| (restart.server.clone(), restart.account.clone()))
            .collect()
    }

    fn begin_restart(&self, session_id: &str) -> Result<(Target, Hold<'_>), OrchestratorError> {
        let id = self.inner.next_serial();
        let cancel = CancelToken::new();
        let mut state = self.inner.state()?;
        let target = state
            .activities
            .iter()
            .find(|activity| activity.session_id == session_id)
            .filter(|activity| activity.kind == LauncherActivityKind::Play && activity.is_active())
            .map(Target::of)
            .ok_or_else(|| OrchestratorError::Operation(NOT_RUNNING.into()))?;
        if state.restart_of(&target.server, &target.account).is_some() {
            return Err(OrchestratorError::Operation(RESTARTING.into()));
        }
        state.restarts.push(Restart {
            id,
            server: target.server.clone(),
            account: target.account.clone(),
            cancel: cancel.clone(),
        });
        drop(state);
        Ok((
            target,
            Hold {
                launcher: self,
                id,
                cancel,
            },
        ))
    }

    /// Looks, and looks again at every state change, until `look` is done
    /// or the restart was cancelled.
    pub(super) fn follow<T>(
        &self,
        cancel: &CancelToken,
        mut look: impl FnMut() -> Result<Look<T>, OrchestratorError>,
    ) -> Result<T, OrchestratorError> {
        loop {
            let seen = self.inner.changes.seen();
            cancel.check()?;
            match look()? {
                Look::Done(found) => return Ok(found),
                Look::Wait(at_most) => self.inner.changes.wait(seen, at_most),
            }
        }
    }

    /// Waits until the stopped session's end is known whole, then reads what
    /// its client said last.
    fn wait_for_the_end(
        &self,
        session_id: &str,
        cancel: &CancelToken,
    ) -> Result<(), OrchestratorError> {
        let began = Instant::now();
        self.follow(cancel, || {
            let state = self.inner.state()?;
            let ended = state
                .activities
                .iter()
                .find(|activity| activity.session_id == session_id)
                .is_none_or(Activity::is_end_known);
            if ended {
                return Ok(Look::Done(()));
            }
            let Some(left) = END_PATIENCE.checked_sub(began.elapsed()) else {
                return Err(OrchestratorError::Operation(DID_NOT_END.into()));
            };
            Ok(Look::Wait(left))
        })?;
        // The process is gone, so its status file is complete: one read has
        // the exit report, and a client that wrote none was killed.
        self.poll_status()
    }

    /// Waits out the server's hold on the account.
    fn wait_for_the_hold(
        &self,
        target: &Target,
        cancel: &CancelToken,
    ) -> Result<(), OrchestratorError> {
        self.follow(cancel, || {
            let state = self.inner.state()?;
            if find_active(&state.activities, &target.server, &target.account).is_some() {
                return Err(OrchestratorError::Operation(DID_NOT_END.into()));
            }
            let hold = self.inner.reconnect_hold(
                &state.activities,
                &state.cleared_holds,
                &target.server,
                &target.account,
            );
            Ok(hold.held_for.map_or(Look::Done(()), Look::Wait))
        })
    }

    /// The session as it is now; an error when it was cleared away.
    pub(super) fn session_now(
        &self,
        session_id: &str,
    ) -> Result<LauncherSessionSnapshot, OrchestratorError> {
        self.snapshot()?
            .sessions
            .into_iter()
            .find(|session| session.session_id == session_id)
            .ok_or_else(|| OrchestratorError::Operation(NOT_RUNNING.into()))
    }

    /// Follows the started session until it is in, or ended before that.
    fn wait_until_settled(
        &self,
        session_id: &str,
        mode: LaunchMode,
        cancel: &CancelToken,
    ) -> Result<Settled, OrchestratorError> {
        self.follow(cancel, || {
            // Seen ended before the file is read: then the file is complete.
            let ended = !self.session_now(session_id)?.is_process_or_start_active();
            self.poll_status()?;
            let session = self.session_now(session_id)?;
            if session.stop.is_some() {
                return Err(OrchestratorError::Cancelled);
            }
            if ended {
                let why = session.error.unwrap_or(session.status);
                return if session.account_in_use {
                    Ok(Look::Done(Settled::InUse(why)))
                } else {
                    Err(OrchestratorError::Operation(why))
                };
            }
            let is_in = match session.state {
                LauncherActivityState::InWorld => true,
                LauncherActivityState::Connected => mode == LaunchMode::GuiSelect,
                _ => false,
            };
            Ok(if is_in {
                Look::Done(Settled::Running(Box::new(session)))
            } else {
                Look::Wait(STATUS_POLL)
            })
        })
    }
}
