//! Launching a client session: the session-config document, the supervised
//! process, its capped error log, and its console text.

mod console_text;
mod document;
mod output_capture;
mod process;
mod supervisor;
#[cfg(windows)]
mod windows_console;

pub use console_text::{
    SessionConsoleLine, SessionConsoleRun, TYPED_PREFIX, color_for_tag, parse_line, read_line,
    speaker,
};
pub use document::{
    ComposeError, ComposedSessionConfig, LauncherSessionConfigService, STANDARD_INPUT_REFERENCE,
    SessionConfigService, compose, compose_probe, serialize, write,
};
pub use output_capture::{
    BoundedProcessOutputCapture, CaptureError, DEFAULT_MAX_BYTES, DEFAULT_MAX_FILES,
};
pub use process::{
    ChildProcess, ChildProcessFactory, ExitCallback, LauncherProcessSpec, SystemChildProcess,
    SystemChildProcessFactory, request_console_stop, spawn_stoppable,
};
pub use supervisor::{
    LauncherProcessSupervisor, LauncherProcessSupervisorFactory, LauncherSessionState,
    ProcessSupervisor, ProcessSupervisorFactory, StateListener, StopOutcome, SupervisorError,
};

/// The launcher bridge's token (the launcher's own `OPENAC_LAUNCHER_TOKEN`).
pub const LAUNCHER_TOKEN_VARIABLE: &str = "OPENAC_LAUNCHER_TOKEN";
/// Turns a client's agent bridge on: where it listens.
pub const AGENT_BRIDGE_VARIABLE: &str = "OPENAC_AGENT_BRIDGE";
/// The token of a client's agent bridge.
pub const AGENT_TOKEN_VARIABLE: &str = "OPENAC_AGENT_TOKEN";
/// The most a connection to a client's agent bridge may do.
pub const AGENT_ACCESS_VARIABLE: &str = "OPENAC_AGENT_ACCESS";
/// Where a client the launcher gives a bridge listens: this computer only,
/// on a port the system chooses, so any number of clients run side by side.
pub const CLIENT_AGENT_ADDRESS: &str = "127.0.0.1:0";

/// Whether the launcher keeps an environment variable from the clients it
/// starts (it passes the rest of its environment on): its own settings,
/// whose token manages every client, and agent bridge settings, which would
/// give every client the same address and token.
pub fn is_kept_from_clients(name: &str) -> bool {
    name.to_ascii_uppercase()
        .strip_prefix("OPENAC_")
        .is_some_and(|rest| rest.starts_with("LAUNCHER_") || rest.starts_with("AGENT_"))
}

/// The variables every client and windowless host the launcher starts gets,
/// so a child resolves exactly the folders the launcher itself uses rather
/// than guessing from a pointer file or whatever the shell exported: the
/// root, and each member spelled out so none can drift. It also asks the client
/// for `heartbeat` status lines, which this launcher reads to tell a client
/// that stopped responding, and for console lines marked with their kind, so
/// a session's console can show only what a player would see.
pub fn child_environment(paths: &ac_host_core::PathSet) -> Vec<(String, String)> {
    use ac_host_core::paths::{CACHE_DIR_VAR, CONFIG_DIR_VAR, DATA_DIR_VAR, ROOT_DIR_VAR};
    let text = |path: &std::path::Path| path.to_string_lossy().into_owned();
    vec![
        (ROOT_DIR_VAR.to_owned(), text(paths.root_directory())),
        (CONFIG_DIR_VAR.to_owned(), text(&paths.config_directory)),
        (DATA_DIR_VAR.to_owned(), text(&paths.data_directory)),
        (CACHE_DIR_VAR.to_owned(), text(&paths.cache_directory)),
        (ac_host_core::HEARTBEAT_VARIABLE.to_owned(), "1".to_owned()),
        (
            ac_host_core::console_kind::CONSOLE_KINDS_VARIABLE.to_owned(),
            "1".to_owned(),
        ),
    ]
}
