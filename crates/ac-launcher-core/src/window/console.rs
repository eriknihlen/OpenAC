//! One windowless session's console: the end of what the session has
//! written (its log file, read again whenever it grew) and a line to send.
//! The line is typed as in the game's chat box: the menu's channel, the
//! lines sent before, a tell started from a name in the text.

use std::io::{Read, Seek, SeekFrom};
use std::time::SystemTime;

use super::Orchestration;
use crate::launching::{SessionConsoleRun, read_line};
use ac_host_core::console_kind::{MARK, read_mark};

/// How much of the end of the log is shown.
pub const TAIL_BYTES: u64 = 256 * 1024;

/// How many of the newest lines are drawn; the file keeps more.
pub const MOST_LINES_SHOWN: usize = 1500;

/// How many sent lines a console remembers, as the game's chat box does.
pub const HISTORY_LIMIT: usize = 100;

/// Where a line with no command in front goes: the channels the game's
/// chat menu offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConsoleChannel {
    /// Spoken aloud nearby.
    #[default]
    Say,
    /// The General room.
    General,
    /// The looking-for-group room.
    Lfg,
    /// The Trade room.
    Trade,
}

impl ConsoleChannel {
    /// Every channel, in the menu's order.
    pub const ALL: [Self; 4] = [Self::Say, Self::General, Self::Lfg, Self::Trade];

    /// The menu entry.
    pub fn menu_text(self) -> &'static str {
        match self {
            Self::Say => "Chat to All",
            Self::General => "Tell to General Chat",
            Self::Lfg => "Tell to LFG Chat",
            Self::Trade => "Tell to Trade Chat",
        }
    }

    /// The menu button's caption.
    pub fn caption(self) -> &'static str {
        match self {
            Self::Say => "Chat",
            Self::General => "Gen",
            Self::Lfg => "LFG",
            Self::Trade => "Trade",
        }
    }

    /// `line` as it is sent. A command (`/`, `@`) and an emote (`:`, `;`)
    /// go as typed. A plain line always names its channel: the client has
    /// a channel of its own, which a game window opened on the session may
    /// have changed, and the line must go where this menu says.
    pub fn addressed(self, line: &str) -> String {
        if line.starts_with(['/', '@', ':', ';']) {
            return line.to_owned();
        }
        let verb = match self {
            Self::Say => "/say",
            Self::General => "/general",
            Self::Lfg => "/lfg",
            Self::Trade => "/trade",
        };
        format!("{verb} {line}")
    }
}

/// A console window's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConsole {
    /// The session.
    pub session_id: String,
    /// The window's title: whose console this is.
    pub title: String,
    /// The end of the log.
    pub output: String,
    /// The line being typed.
    pub input: String,
    /// Why the last line was not sent, or empty.
    pub notice: String,
    /// Open (closing the window clears it).
    pub is_open: bool,
    /// Where a plain line goes.
    pub channel: ConsoleChannel,
    /// The lines sent, oldest first.
    history: Vec<String>,
    /// Which of them is in the input.
    recalled: Option<usize>,
    shown_length: Option<u64>,
    shown_written_at: Option<SystemTime>,
}

impl SessionConsole {
    /// A console for `session_id`.
    pub fn new(session_id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            title: title.into(),
            output: String::new(),
            input: String::new(),
            notice: String::new(),
            is_open: true,
            channel: ConsoleChannel::default(),
            history: Vec::new(),
            recalled: None,
            shown_length: None,
            shown_written_at: None,
        }
    }

    /// Reads the log again if it changed; cheap when it has not. True when
    /// the output changed.
    pub fn refresh(&mut self, orchestrator: &dyn Orchestration) -> bool {
        let Some(path) = orchestrator.session_log_path(&self.session_id) else {
            return false;
        };
        let Ok(metadata) = std::fs::metadata(&path) else {
            return false;
        };
        let written = metadata.modified().ok();
        if self.shown_length == Some(metadata.len()) && self.shown_written_at == written {
            return false;
        }
        // The session is writing or rotating the file when this fails; the next poll reads it.
        let Ok(mut file) = std::fs::File::open(&path) else {
            return false;
        };
        let length = file.metadata().map_or(metadata.len(), |m| m.len());
        let start = length.saturating_sub(TAIL_BYTES);
        let mut bytes = Vec::new();
        if file.seek(SeekFrom::Start(start)).is_err() || file.read_to_end(&mut bytes).is_err() {
            return false;
        }
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if start > 0 {
            // The cut fell inside a line; show whole lines only.
            if let Some(first_break) = text.find('\n') {
                text = text[first_break + 1..].to_owned();
            }
        }
        self.shown_length = Some(metadata.len());
        self.shown_written_at = written;
        self.output = text;
        true
    }

    /// The newest lines, split into coloured runs: with `verbose` every
    /// line the session wrote, otherwise only what a player would see (the
    /// lines the session marked: chat, the status box, what was typed and
    /// the console's answers). A client that marks nothing (one from before
    /// the marks) has every line shown. Only the lines shown are coloured.
    pub fn lines(&self, verbose: bool) -> Vec<Vec<SessionConsoleRun>> {
        let everything = verbose || !self.output.contains(MARK);
        let mut lines: Vec<&str> = self.output.split('\n').collect();
        // Nothing follows the line break that ends the log.
        if lines.last().is_some_and(|line| line.is_empty()) {
            lines.pop();
        }
        let mut shown: Vec<&str> = lines
            .iter()
            .rev()
            .map(|line| line.trim_end_matches('\r'))
            .filter(|line| everything || read_mark(line).0.is_some())
            .take(MOST_LINES_SHOWN)
            .collect();
        shown.reverse();
        shown.into_iter().map(|line| read_line(line).runs).collect()
    }

    /// Whether Send may run.
    pub fn can_send(&self) -> bool {
        !self.input.trim().is_empty()
    }

    /// Puts the line sent before the one shown (the newest at first) in the
    /// input. False with nothing sent yet.
    pub fn recall_previous(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        let index = self
            .recalled
            .map_or(self.history.len() - 1, |index| index.saturating_sub(1));
        self.recalled = Some(index);
        self.input.clone_from(&self.history[index]);
        true
    }

    /// Puts the line sent after the one shown in the input; past the newest
    /// the input is emptied. False when no sent line is shown.
    pub fn recall_next(&mut self) -> bool {
        let Some(index) = self.recalled else {
            return false;
        };
        if let Some(line) = self.history.get(index + 1) {
            self.recalled = Some(index + 1);
            self.input.clone_from(line);
        } else {
            self.recalled = None;
            self.input.clear();
        }
        true
    }

    /// The player changed the input: the next recall starts at the newest.
    pub fn input_edited(&mut self) {
        self.recalled = None;
    }

    /// Starts a tell to `name` in the input.
    pub fn start_tell(&mut self, name: &str) {
        self.input = format!("@tell {name}, ");
        self.recalled = None;
    }

    fn remember(&mut self, line: String) {
        self.recalled = None;
        // `/remoteac secret` carries a relay token; none of its lines is kept.
        let verb = line.split_whitespace().next().unwrap_or_default();
        if verb.eq_ignore_ascii_case("/remoteac") || verb.eq_ignore_ascii_case("@remoteac") {
            return;
        }
        self.history.push(line);
        if self.history.len() > HISTORY_LIMIT {
            self.history.remove(0);
        }
    }

    /// Sends the typed line to the menu's channel and remembers it.
    pub fn send(&mut self, orchestrator: &dyn Orchestration) {
        let session = self.session_id.clone();
        self.send_through(|line| orchestrator.try_send_console_line(&session, line));
    }

    /// [`Self::send`] with the way to the session: `deliver` answers
    /// whether the session took the line.
    pub fn send_through(&mut self, deliver: impl FnOnce(&str) -> bool) {
        let line = self.input.trim().to_owned();
        if line.is_empty() {
            return;
        }
        if deliver(&self.channel.addressed(&line)) {
            self.remember(line);
            self.input.clear();
            self.notice.clear();
        } else {
            self.notice = "Not sent: the session is not running.".into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a client asked for marks writes: its log unmarked, the lines a
    /// player would see behind their kind's mark.
    const OUTPUT: &str = "-- lifecycle: generation 1 InWorld\n\
        \u{1e}c[say] Bob says, \"hi\"\n\
        \u{1e}c[system] Welcome to the server\n\
        \u{1e}c  powered by ACEmulator\n\
        [s1] SessionEvent(EnteredWorld)\n\
        \u{1e}s[client] You are too fatigued to attack!\n\
        -- plugin acdream.mosstank: loaded\n\
        \u{1e}t/objects\n\
        \u{1e}r[s1] 12 objects known\n\
        \u{1e}r-- quitting (graceful logout)\n\
        window: opened\r\n";

    fn texts(console: &SessionConsole, verbose: bool) -> Vec<String> {
        console
            .lines(verbose)
            .iter()
            .map(|runs| runs.iter().map(|run| run.text.as_str()).collect())
            .collect()
    }

    fn console() -> SessionConsole {
        let mut console = SessionConsole::new("s1", "Console");
        console.output = OUTPUT.into();
        console
    }

    #[test]
    fn a_plain_line_names_the_menus_channel_and_a_command_goes_as_typed() {
        for (channel, sent) in [
            (ConsoleChannel::Say, "/say hi all"),
            (ConsoleChannel::General, "/general hi all"),
            (ConsoleChannel::Lfg, "/lfg hi all"),
            (ConsoleChannel::Trade, "/trade hi all"),
        ] {
            assert_eq!(channel.addressed("hi all"), sent);
            for typed in ["/objects", "@tell Bob, hi", ":waves", ";waves"] {
                assert_eq!(channel.addressed(typed), typed);
            }
        }
    }

    #[test]
    fn sent_lines_are_recalled_newest_first_and_the_input_empties_past_the_newest() {
        let mut console = console();
        assert!(!console.recall_previous());
        for line in ["one", "two", "three"] {
            console.remember(line.into());
        }
        let mut seen = Vec::new();
        for _ in 0..4 {
            assert!(console.recall_previous());
            seen.push(console.input.clone());
        }
        assert_eq!(seen, ["three", "two", "one", "one"]);
        assert!(console.recall_next());
        assert_eq!(console.input, "two");
        // Typing ends the walk.
        console.input.push('!');
        console.input_edited();
        assert!(!console.recall_next());
        assert_eq!(console.input, "two!");
        assert!(console.recall_previous());
        assert_eq!(console.input, "three");
        assert!(console.recall_next());
        assert_eq!(console.input, "");
        assert!(!console.recall_next());
    }

    #[test]
    fn the_history_is_bounded_and_never_holds_a_relay_secret() {
        let mut console = console();
        for index in 0..HISTORY_LIMIT + 5 {
            console.remember(format!("line {index}"));
        }
        assert_eq!(console.history.len(), HISTORY_LIMIT);
        assert_eq!(console.history[0], "line 5");
        console.remember("/remoteac secret token".into());
        console.remember("@REMOTEAC secert token".into());
        assert!(!console.history.iter().any(|line| line.contains("token")));
    }

    #[test]
    fn a_tell_starts_with_the_name_in_the_input() {
        let mut console = console();
        console.start_tell("Aunt Agatha");
        assert_eq!(console.input, "@tell Aunt Agatha, ");
    }

    #[test]
    fn by_default_the_console_shows_chat_the_status_box_and_what_was_typed_and_answered() {
        assert_eq!(
            texts(&console(), false),
            [
                "[say] Bob says, \"hi\"",
                "[system] Welcome to the server",
                "  powered by ACEmulator",
                "[client] You are too fatigued to attack!",
                "> /objects",
                "[s1] 12 objects known",
                "-- quitting (graceful logout)",
            ]
        );
    }

    #[test]
    fn verbose_shows_every_line_without_its_mark() {
        let shown = texts(&console(), true);
        assert_eq!(shown.len(), 11);
        assert_eq!(shown[0], "-- lifecycle: generation 1 InWorld");
        assert_eq!(shown[1], "[say] Bob says, \"hi\"");
        assert_eq!(shown[10], "window: opened");
        assert!(shown.iter().all(|text| !text.contains('\u{1e}')));
    }

    #[test]
    fn the_newest_shown_lines_are_kept_when_there_are_too_many() {
        let mut console = SessionConsole::new("s1", "Console");
        console.output = (0..MOST_LINES_SHOWN + 10)
            .map(|n| format!("\u{1e}c[say] line {n}\nlog line {n}\n"))
            .collect();
        let shown = texts(&console, false);
        assert_eq!(shown.len(), MOST_LINES_SHOWN);
        assert_eq!(shown[0], "[say] line 10");
        assert_eq!(
            shown.last().map(String::as_str),
            Some(format!("[say] line {}", MOST_LINES_SHOWN + 9).as_str())
        );
    }

    #[test]
    fn a_client_that_marks_nothing_has_every_line_shown() {
        // A client from before the marks: hiding its unmarked lines would
        // leave the console empty.
        let mut console = SessionConsole::new("s1", "Console");
        console.output = "-- lifecycle: generation 1 InWorld\n[say] Bob says, \"hi\"\n".into();
        assert_eq!(
            texts(&console, false),
            [
                "-- lifecycle: generation 1 InWorld",
                "[say] Bob says, \"hi\""
            ]
        );
    }
}
