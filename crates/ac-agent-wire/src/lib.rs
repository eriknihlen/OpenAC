//! What the client's agent bridge and the launcher's share. Both are
//! small JSON-RPC 2.0 endpoints on this computer's loopback address, one
//! JSON object per line both ways, opened with a token. Each says for itself
//! which methods it has and what they do; this crate holds the parts that
//! must be right in both:
//!
//! - [`parse_address`]: loopback only.
//! - [`Token`]: compared in constant time, never shown.
//! - [`serve`]: a connection's life. It has a few seconds to present the
//!   token, a line that is no request ends it before then, and a request
//!   without an id gets no answer.
//! - [`Outlet`]: its writing half. Nobody who sends a line ever waits for
//!   the program at the other end to read.
//! - [`Budget`] and [`Audit`]: how many actions a minute, and what was done.
//! - [`AgentFile`]: where a launcher writes its address and token for this
//!   user's own programs to find.

mod agent_file;

use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, SyncSender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ac_host_core::json::{self, Node};
use ac_host_core::json_line::{integer, member, null, object, text, to_line};

pub use agent_file::{AGENT_FILE_NAME, AgentFile};

/// The shortest token accepted: long enough that it cannot be guessed by
/// trying.
pub const MINIMUM_TOKEN_LENGTH: usize = 24;
/// Connections at once.
pub const MAX_CONNECTIONS: usize = 4;
/// The longest request line read, bytes.
pub const MAX_LINE: usize = 64 * 1024;
/// How long a connection has to present the token.
pub const AUTH_PATIENCE: Duration = Duration::from_secs(5);
/// Lines waiting to be read by a connection before it is closed: one that
/// has stopped reading must not hold up the session or the others.
pub const MAX_UNREAD: usize = 4096;
/// How long one write may wait for a connection that does not read.
pub const WRITE_PATIENCE: Duration = Duration::from_secs(10);
/// Wrong tokens before a connection is closed.
pub const MAX_AUTH_FAILURES: u32 = 3;

/// JSON-RPC error codes: the protocol's, then those both bridges answer
/// with themselves.
pub mod codes {
    /// The text was not JSON.
    pub const PARSE_ERROR: i32 = -32700;
    /// The request was not JSON-RPC.
    pub const INVALID_REQUEST: i32 = -32600;
    /// The method does not exist.
    pub const NO_SUCH_METHOD: i32 = -32601;
    /// The parameters are not what the method takes.
    pub const BAD_PARAMS: i32 = -32602;
    /// The connection has not presented the token yet, or a wrong one.
    pub const NOT_AUTHENTICATED: i32 = -32001;
    /// The bridge's access level does not allow the method.
    pub const NOT_PERMITTED: i32 = -32002;
    /// The action budget is spent; try again later.
    pub const BUDGET_SPENT: i32 = -32003;
}

/// A request that could not be answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    /// The JSON-RPC error code.
    pub code: i32,
    /// What went wrong, for the agent to read.
    pub message: String,
}

impl RpcError {
    /// An error with `code` and `message`.
    #[must_use]
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// The parameters are wrong.
    #[must_use]
    pub fn bad_params(message: impl Into<String>) -> Self {
        Self::new(codes::BAD_PARAMS, message)
    }
}

/// `127.0.0.1:47800`, `[::1]:47800`, `localhost:47800` or `47800`; only a
/// loopback address is accepted, so nothing off this computer can reach
/// the bridge. `setting` and `bridge` name it in the error.
///
/// # Errors
/// What `text` is instead.
pub fn parse_address(setting: &str, bridge: &str, text: &str) -> Result<SocketAddr, String> {
    let address = if let Ok(port) = text.parse::<u16>() {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    } else if let Some(port) = text.strip_prefix("localhost:") {
        let port = port
            .parse::<u16>()
            .map_err(|_| format!("{setting}: {text} is not an address"))?;
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    } else {
        text.parse::<SocketAddr>()
            .map_err(|_| format!("{setting}: {text} is not an address"))?
    };
    if !address.ip().is_loopback() {
        return Err(format!(
            "{setting}: the {bridge} listens on this computer only (127.0.0.1 or ::1)"
        ));
    }
    Ok(address)
}

/// Two texts compared in time that depends only on their lengths.
#[must_use]
pub fn same_token(given: &str, expected: &str) -> bool {
    let (a, b) = (given.as_bytes(), expected.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A bridge's token. Its `Debug` form does not show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    /// `text` as a token; none when it is shorter than
    /// [`MINIMUM_TOKEN_LENGTH`].
    #[must_use]
    pub fn new(text: &str) -> Option<Self> {
        let text = text.trim();
        (text.chars().count() >= MINIMUM_TOKEN_LENGTH).then(|| Self(text.to_owned()))
    }

    /// Whether `given` is this token.
    #[must_use]
    pub fn is(&self, given: &str) -> bool {
        same_token(given, &self.0)
    }

    /// The token itself, for whoever must present it.
    #[must_use]
    pub fn reveal(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("(hidden)")
    }
}

/// Actions taken in the last minute.
#[derive(Debug)]
pub struct Budget {
    per_minute: u32,
    taken: VecDeque<Instant>,
}

impl Budget {
    /// `per_minute` actions a minute, none taken yet.
    #[must_use]
    pub fn new(per_minute: u32) -> Self {
        Self {
            per_minute,
            taken: VecDeque::new(),
        }
    }

    /// Whether one more action fits at `now`; it is counted when it does.
    pub fn take(&mut self, now: Instant) -> bool {
        while self
            .taken
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
        {
            self.taken.pop_front();
        }
        if self.taken.len() >= usize::try_from(self.per_minute).unwrap_or(usize::MAX) {
            return false;
        }
        self.taken.push_back(now);
        true
    }
}

/// Where a bridge says what went wrong (the program's log).
pub type Report = Arc<dyn Fn(&str) + Send + Sync>;

/// The audit file: one JSON line per action and per connection's coming,
/// authentication and going.
pub struct Audit {
    path: Option<PathBuf>,
    reported: bool,
    /// The bridge's name in a report.
    bridge: &'static str,
    report: Report,
}

impl std::fmt::Debug for Audit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Audit")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Audit {
    /// The audit file at `path` (none: not kept) of `bridge`.
    #[must_use]
    pub fn new(path: Option<PathBuf>, bridge: &'static str, report: Report) -> Self {
        Self {
            path,
            reported: false,
            bridge,
            report,
        }
    }

    /// Appends `entry`; a file that cannot be written is reported once, and
    /// again after it could be.
    pub fn write(&mut self, entry: &Node) {
        let Some(path) = &self.path else {
            return;
        };
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| OpenOptions::new().create(true).append(true).open(path))
            .and_then(|mut file| file.write_all(line_of(entry).as_bytes()));
        match written {
            Ok(()) => self.reported = false,
            Err(error) if !self.reported => {
                self.reported = true;
                (self.report)(&format!(
                    "{}: the audit file {} cannot be written: {error}",
                    self.bridge,
                    path.display()
                ));
            }
            Err(_) => {}
        }
    }

    /// Appends a connection's coming, authentication or going, or another
    /// thing that happened to it.
    pub fn event(&mut self, connection: u64, what: &str, detail: Option<Node>) {
        self.write(&object([
            ("t", integer(unix_ms())),
            ("connection", integer(connection)),
            ("event", text(what)),
            ("detail", detail.unwrap_or_else(null)),
        ]));
    }
}

/// The time now, milliseconds since 1970.
#[must_use]
pub fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// `node` as a line of the wire, its end included.
#[must_use]
pub fn line_of(node: &Node) -> String {
    let mut line = to_line(node);
    line.push('\n');
    line
}

/// A connection's writing half, shared by its answers and its events. Lines
/// wait in a queue its own thread writes out, so nobody who sends one ever
/// waits for the program at the other end to read.
#[derive(Debug)]
pub struct Outlet {
    lines: SyncSender<String>,
    stream: TcpStream,
}

impl Outlet {
    /// The writing half of `stream`.
    ///
    /// # Errors
    /// The stream cannot be shared, or a thread cannot start.
    pub fn new(stream: TcpStream, connection: u64) -> std::io::Result<Arc<Self>> {
        stream.set_write_timeout(Some(WRITE_PATIENCE))?;
        let mut writer = stream.try_clone()?;
        let (lines, queued) = mpsc::sync_channel::<String>(MAX_UNREAD);
        std::thread::Builder::new()
            .name(format!("agent-writer-{connection}"))
            .spawn(move || {
                for line in queued {
                    if writer.write_all(line.as_bytes()).is_err() {
                        break;
                    }
                }
                // All said, or nobody reads: the other end sees it close.
                let _ = writer.shutdown(Shutdown::Both);
            })?;
        Ok(Arc::new(Self { lines, stream }))
    }

    /// Queues `node`. False when the connection has gone, or has left so
    /// much unread that it is closed.
    pub fn send(&self, node: &Node) -> bool {
        let queued = self.lines.try_send(line_of(node)).is_ok();
        if !queued {
            self.close();
        }
        queued
    }

    /// Ends the connection now, whatever is still queued.
    pub fn close(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

/// Tells a connection there is no place for that it is refused.
pub fn refuse(stream: &TcpStream) {
    let refusal = error_answer(
        &null(),
        &RpcError::new(codes::INVALID_REQUEST, "too many connections"),
    );
    // A new connection's empty buffer takes one line at once.
    let _ = stream.set_write_timeout(Some(WRITE_PATIENCE));
    let mut writer = stream;
    let _ = writer.write_all(line_of(&refusal).as_bytes());
}

/// Reads one line of at most [`MAX_LINE`] bytes; `None` at the end, past
/// the limit, or when it is not there whole by `deadline`.
pub fn read_line(reader: &mut BufReader<TcpStream>, deadline: Option<Instant>) -> Option<String> {
    let mut bytes = Vec::new();
    loop {
        if let Some(deadline) = deadline {
            let left = deadline
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())?;
            reader.get_ref().set_read_timeout(Some(left)).ok()?;
        }
        let ready = match reader.fill_buf() {
            Ok(ready) => ready,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        let end = ready.iter().position(|b| *b == b'\n');
        let taken = end.map_or(ready.len(), |end| end + 1);
        let last = end.is_some() || ready.is_empty();
        bytes.extend_from_slice(&ready[..taken]);
        reader.consume(taken);
        if bytes.len() > MAX_LINE {
            return None;
        }
        if last {
            break;
        }
    }
    if bytes.is_empty() {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Reads a connection's requests and answers them through `handle` (which
/// sets its flag once the token was presented) until it ends. A request
/// `handle` has no result for is one it has answered itself, or will once
/// there is something to say.
pub fn serve(
    stream: TcpStream,
    outlet: &Outlet,
    mut handle: impl FnMut(&Node, &mut bool) -> Result<Option<Node>, RpcError>,
) {
    let mut reader = BufReader::new(stream);
    let mut authenticated = false;
    let mut failures = 0;
    // Until the token is there a connection holds one of the few places for
    // a short while only, and a line that is no request ends it: whoever
    // sends one does not speak this protocol (a web page, say).
    let mut deadline = Some(Instant::now() + AUTH_PATIENCE);
    while let Some(line) = read_line(&mut reader, deadline) {
        if line.trim().is_empty() {
            continue;
        }
        let (id, answer) = match json::parse(line.as_bytes()) {
            Err(_) => (
                Some(null()),
                Err(RpcError::new(codes::PARSE_ERROR, "not JSON")),
            ),
            Ok(request) => {
                let answer = handle(&request, &mut authenticated);
                let id = match &answer {
                    // Not a request: it has no id to go by.
                    Err(e) if e.code == codes::INVALID_REQUEST => {
                        Some(member(&request, "id").cloned().unwrap_or_else(null))
                    }
                    Ok(None) => None,
                    _ => member(&request, "id").cloned(),
                };
                (id, answer.map(|result| result.unwrap_or_else(null)))
            }
        };
        if authenticated {
            if deadline.take().is_some() && reader.get_ref().set_read_timeout(None).is_err() {
                break;
            }
        } else {
            failures += match &answer {
                Err(e) if e.code == codes::NOT_AUTHENTICATED => 1,
                _ => MAX_AUTH_FAILURES,
            };
        }
        // A request without an id asks for no answer.
        let sent = id.is_none_or(|id| {
            outlet.send(&match answer {
                Ok(result) => result_answer(&id, result),
                Err(error) => error_answer(&id, &error),
            })
        });
        if !sent || failures >= MAX_AUTH_FAILURES {
            break;
        }
    }
}

/// The answer to request `id` with its `result`.
#[must_use]
pub fn result_answer(id: &Node, result: Node) -> Node {
    object([
        ("jsonrpc", text("2.0")),
        ("id", id.clone()),
        ("result", result),
    ])
}

/// The answer to request `id` that failed.
#[must_use]
pub fn error_answer(id: &Node, error: &RpcError) -> Node {
    object([
        ("jsonrpc", text("2.0")),
        ("id", id.clone()),
        (
            "error",
            object([
                ("code", integer(error.code)),
                ("message", text(&error.message)),
            ]),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_is_compared_whole_and_never_shown() {
        const TEXT: &str = "a-test-token-long-enough-1234";
        let token = Token::new(&format!(" {TEXT} ")).unwrap();
        assert!(token.is(TEXT));
        assert!(!token.is("a-test-token-long-enough-1235"));
        assert!(!token.is(""));
        assert!(!token.is(&format!("{TEXT}x")));
        assert!(!format!("{token:?}").contains(TEXT));
        assert!(Token::new("short").is_none());
    }

    #[test]
    fn only_this_computers_addresses_are_taken() {
        for (given, expected) in [
            ("47900", "127.0.0.1:47900"),
            ("localhost:47901", "127.0.0.1:47901"),
            ("[::1]:47902", "[::1]:47902"),
        ] {
            let address = parse_address("SETTING", "bridge", given).unwrap();
            assert_eq!(address.to_string(), expected);
        }
        for given in ["0.0.0.0:1", "192.168.1.5:1", "example.org:1", "70000"] {
            let error = parse_address("SETTING", "bridge", given).unwrap_err();
            assert!(error.contains("SETTING"), "{given}: {error}");
        }
    }
}
