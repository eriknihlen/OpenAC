//! `openac agent-scenario <file>`: runs a scripted agent scenario against a
//! running client's agent bridge and checks what it answers and tells, for
//! repeatable tests of the bridge on a local test server.
//!
//! A scenario is JSON: the worlds it may run on (it refuses any other, so a
//! scenario written for a local test server never runs on a live one) and
//! its steps. Each step calls a method and checks the answer, waits for an
//! event, or sleeps:
//!
//! ```json
//! {"name": "buy at the grocer", "worlds": ["My Test World"],
//!  "steps": [
//!    {"call": "state", "expect": {"in_world": true}},
//!    {"call": "command", "params": {"line": "@home"}},
//!    {"call": "go_to", "params": {"place": "Grocer"}, "expect": {"ok": true}},
//!    {"wait_event": "route", "match": {"state": "arrived"}, "timeout": 120},
//!    {"sleep": 1}
//!  ]}
//! ```
//!
//! `expect` and `match` hold what must be in the answer or the event's
//! data: every member given must be there with that value (objects inside
//! are checked the same way; a list given must have, for each item, a
//! matching item). A transcript of every call, answer and event goes to
//! `--evidence <file>` (JSON Lines) when given. The exit code is 0 when
//! every step passed.

use std::io::Write as _;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use ac_host::json::{Node, Value};
use ac_runtime::agent::{boolean, integer, null, object, text, to_line};

use crate::agent_bridge::{BRIDGE_VARIABLE, TOKEN_VARIABLE};
use crate::agent_mcp::Link;
use crate::stdio::errln;

/// The command-line verb.
pub(crate) const VERB: &str = "agent-scenario";

/// The longest a `wait_event` step waits when it names no `timeout`.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// The longest any step may wait.
const MAX_TIMEOUT: Duration = Duration::from_secs(1800);

/// One step of a scenario.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Step {
    /// Call a method; check the answer holds `expect`, and (with `fails`)
    /// that it was an error.
    Call {
        method: String,
        params: Node,
        expect: Option<Node>,
        fails: bool,
    },
    /// Wait for an event of `kind` whose data holds `matching`.
    WaitEvent {
        kind: String,
        matching: Option<Node>,
        timeout: Duration,
    },
    /// Wait.
    Sleep(Duration),
}

/// A scenario, read.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Scenario {
    /// Its name.
    pub name: String,
    /// The worlds it may run on.
    pub worlds: Vec<String>,
    /// The session it runs in (none: the client's only one).
    pub session: Option<String>,
    /// Its steps.
    pub steps: Vec<Step>,
}

fn member<'a>(node: &'a Node, name: &str) -> Option<&'a Node> {
    match &node.value {
        Value::Object(members) => members.iter().find(|m| m.name == name).map(|m| &m.value),
        _ => None,
    }
}

fn string(node: Option<&Node>) -> Option<String> {
    match node.map(|n| &n.value) {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn seconds(node: Option<&Node>, name: &str, at: usize) -> Result<Option<Duration>, String> {
    match node.map(|n| &n.value) {
        None => Ok(None),
        Some(Value::Number(n)) => n
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| Some(Duration::from_secs_f64(v).min(MAX_TIMEOUT)))
            .ok_or_else(|| format!("steps[{at}].{name} must be seconds")),
        Some(_) => Err(format!("steps[{at}].{name} must be seconds")),
    }
}

impl Scenario {
    /// Reads a scenario.
    ///
    /// # Errors
    /// Not JSON, no worlds, or a step that is not one (its index named).
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let root = ac_host::json::parse(text.as_bytes()).map_err(|e| format!("not JSON: {e:?}"))?;
        let worlds: Vec<String> = match member(&root, "worlds").map(|n| &n.value) {
            Some(Value::Array(items)) => items.iter().filter_map(|i| string(Some(i))).collect(),
            _ => Vec::new(),
        };
        if worlds.is_empty() {
            return Err(
                "worlds is required: the worlds (test servers) this scenario may run on".into(),
            );
        }
        let Some(Value::Array(steps)) = member(&root, "steps").map(|n| &n.value) else {
            return Err("steps must be a list".into());
        };
        let steps = steps
            .iter()
            .enumerate()
            .map(|(at, step)| {
                if let Some(method) = string(member(step, "call")) {
                    let fails = matches!(
                        member(step, "fails").map(|n| &n.value),
                        Some(Value::Bool(true))
                    );
                    return Ok(Step::Call {
                        method,
                        params: member(step, "params")
                            .cloned()
                            .unwrap_or_else(|| object([])),
                        expect: member(step, "expect").cloned(),
                        fails,
                    });
                }
                if let Some(kind) = string(member(step, "wait_event")) {
                    return Ok(Step::WaitEvent {
                        kind,
                        matching: member(step, "match").cloned(),
                        timeout: seconds(member(step, "timeout"), "timeout", at)?
                            .unwrap_or(DEFAULT_TIMEOUT),
                    });
                }
                if let Some(wait) = seconds(member(step, "sleep"), "sleep", at)? {
                    return Ok(Step::Sleep(wait));
                }
                Err(format!("steps[{at}] is not a call, wait_event or sleep"))
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Self {
            name: string(member(&root, "name")).unwrap_or_else(|| "scenario".into()),
            worlds,
            session: string(member(&root, "session")),
            steps,
        })
    }
}

/// Whether `actual` holds everything `expected` names: equal scalars,
/// objects member by member, and lists where each expected item matches
/// some actual item. Numbers compare as numbers.
pub(crate) fn holds(actual: &Node, expected: &Node) -> bool {
    match (&actual.value, &expected.value) {
        (Value::Object(_), Value::Object(wanted)) => wanted
            .iter()
            .all(|w| member(actual, &w.name).is_some_and(|a| holds(a, &w.value))),
        (Value::Array(items), Value::Array(wanted)) => {
            wanted.iter().all(|w| items.iter().any(|a| holds(a, w)))
        }
        (Value::Number(a), Value::Number(b)) => match (a.parse::<f64>(), b.parse::<f64>()) {
            (Ok(a), Ok(b)) => (a - b).abs() <= f64::EPSILON * a.abs().max(1.0),
            _ => a == b,
        },
        (a, b) => a == b,
    }
}

/// Where the transcript goes.
pub(crate) struct Evidence(pub(crate) Option<std::fs::File>);

impl Evidence {
    fn write(&mut self, entry: &Node) {
        if let Some(file) = &mut self.0 {
            let _ = writeln!(file, "{}", to_line(entry));
        }
    }
}

/// Runs `scenario` over `link`; the failures (none: it passed).
pub(crate) fn run_scenario(
    link: &mut Link,
    scenario: &Scenario,
    evidence: &mut Evidence,
) -> Vec<String> {
    let with_session = |params: &Node| -> Node {
        match (&scenario.session, &params.value) {
            (Some(session), Value::Object(members)) if member(params, "session").is_none() => {
                let mut members = members.clone();
                members.push(ac_host::json::Member {
                    name: "session".into(),
                    value: text(session),
                    at: ac_host::json::Position { line: 0, column: 0 },
                });
                Node::made(Value::Object(members))
            }
            _ => params.clone(),
        }
    };
    // The world check comes first: a scenario never runs elsewhere.
    let state = link.call("state", with_session(&object([])));
    let world = state
        .as_ref()
        .ok()
        .and_then(|s| member(s, "character"))
        .and_then(|c| string(member(c, "world")));
    evidence.write(&object([
        ("step", text("world check")),
        ("world", world.as_deref().map_or_else(null, text)),
    ]));
    match &world {
        Some(w)
            if scenario
                .worlds
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(w)) => {}
        Some(w) => {
            return vec![format!(
                "the character is on {w}, not one of this scenario's worlds ({}): not run",
                scenario.worlds.join(", ")
            )];
        }
        None => return vec!["the character is not in the world: not run".into()],
    }
    let mut seen_events = 0u64;
    let mut failures = Vec::new();
    for (at, step) in scenario.steps.iter().enumerate() {
        let failure = match step {
            Step::Call {
                method,
                params,
                expect,
                fails,
            } => {
                let answer = link.call(method, with_session(params));
                evidence.write(&object([
                    ("step", integer(u64::try_from(at).unwrap_or(u64::MAX))),
                    ("call", text(method)),
                    ("params", params.clone()),
                    (
                        "answer",
                        match &answer {
                            Ok(result) => result.clone(),
                            Err(error) => object([("error", text(error))]),
                        },
                    ),
                ]));
                match (&answer, fails, expect) {
                    (Err(error), false, _) => Some(format!("{method} failed: {error}")),
                    (Ok(_), true, _) => Some(format!("{method} was expected to fail")),
                    (Ok(result), false, Some(expect)) if !holds(result, expect) => Some(format!(
                        "{method} answered {} (expected {})",
                        to_line(result),
                        to_line(expect)
                    )),
                    _ => None,
                }
            }
            Step::WaitEvent {
                kind,
                matching,
                timeout,
            } => {
                let deadline = Instant::now() + *timeout;
                let mut found = None;
                while found.is_none() && Instant::now() < deadline {
                    let batch = link.events(seen_events, 500);
                    if let Some(Value::Number(last)) = member(&batch, "last").map(|n| &n.value) {
                        seen_events = last.parse().unwrap_or(seen_events);
                    }
                    if let Some(Value::Array(events)) = member(&batch, "events").map(|n| &n.value) {
                        found = events
                            .iter()
                            .filter_map(|e| member(e, "event"))
                            .find(|e| {
                                string(member(e, "kind")).as_deref() == Some(kind.as_str())
                                    && matching.as_ref().is_none_or(|m| {
                                        member(e, "data").is_some_and(|d| holds(d, m))
                                    })
                            })
                            .cloned();
                    }
                    if found.is_none() {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
                evidence.write(&object([
                    ("step", integer(u64::try_from(at).unwrap_or(u64::MAX))),
                    ("wait_event", text(kind)),
                    ("event", found.clone().unwrap_or_else(null)),
                ]));
                found
                    .is_none()
                    .then(|| format!("no {kind} event in {} s", timeout.as_secs()))
            }
            Step::Sleep(wait) => {
                std::thread::sleep(*wait);
                None
            }
        };
        if let Some(failure) = failure {
            failures.push(format!("step {at}: {failure}"));
            // A failed step leaves the rest without their footing.
            break;
        }
    }
    failures
}

/// Runs `openac agent-scenario <file> [--evidence <file>]`.
pub(crate) fn run(arguments: &[String]) -> ExitCode {
    let (file, evidence) = match arguments {
        [file] => (file, None),
        [file, flag, out] if flag == "--evidence" => (file, Some(out)),
        _ => {
            errln!("usage: openac {VERB} <scenario.json> [--evidence <transcript.jsonl>]");
            return ExitCode::from(2);
        }
    };
    let scenario = match std::fs::read_to_string(file)
        .map_err(|e| format!("{file}: {e}"))
        .and_then(|t| Scenario::parse(&t).map_err(|e| format!("{file}: {e}")))
    {
        Ok(scenario) => scenario,
        Err(error) => {
            errln!("openac {VERB}: {error}");
            return ExitCode::from(2);
        }
    };
    let address = std::env::var(BRIDGE_VARIABLE).unwrap_or_default();
    let token = std::env::var(TOKEN_VARIABLE).unwrap_or_default();
    if address.trim().is_empty() || token.trim().is_empty() {
        errln!(
            "openac {VERB}: set {BRIDGE_VARIABLE} and {TOKEN_VARIABLE} to the running client's bridge"
        );
        return ExitCode::from(2);
    }
    let mut link = match Link::connect(address.trim(), token.trim()) {
        Ok((link, _, _)) => link,
        Err(error) => {
            errln!("openac {VERB}: {error}");
            return ExitCode::from(1);
        }
    };
    let mut evidence = Evidence(evidence.and_then(|path| {
        std::fs::File::create(path)
            .map_err(|e| errln!("openac {VERB}: the transcript {path} cannot be written: {e}"))
            .ok()
    }));
    evidence.write(&object([
        ("scenario", text(&scenario.name)),
        ("client_version", text(env!("CARGO_PKG_VERSION"))),
    ]));
    let failures = run_scenario(&mut link, &scenario, &mut evidence);
    evidence.write(&object([
        ("passed", boolean(failures.is_empty())),
        (
            "failures",
            ac_runtime::agent::array(failures.iter().map(|f| text(f))),
        ),
    ]));
    if failures.is_empty() {
        errln!("{}: passed ({} steps)", scenario.name, scenario.steps.len());
        ExitCode::SUCCESS
    } else {
        for failure in &failures {
            errln!("{}: {failure}", scenario.name);
        }
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(text: &str) -> Node {
        ac_host::json::parse(text.as_bytes()).unwrap()
    }

    #[test]
    fn a_scenario_names_its_worlds_and_steps() {
        let s = Scenario::parse(
            r#"{"name":"walk","worlds":["Test World"],"steps":[
                {"call":"state","expect":{"in_world":true}},
                {"call":"command","params":{"line":"@x"},"fails":true},
                {"wait_event":"route","match":{"state":"arrived"},"timeout":5},
                {"sleep":0.5}
            ]}"#,
        )
        .unwrap();
        assert_eq!(s.worlds, ["Test World"]);
        assert_eq!(s.steps.len(), 4);
        assert!(matches!(&s.steps[1], Step::Call { fails: true, .. }));
        assert!(
            matches!(&s.steps[2], Step::WaitEvent { timeout, .. } if *timeout == Duration::from_secs(5))
        );
        assert!(matches!(s.steps[3], Step::Sleep(d) if d == Duration::from_millis(500)));
    }

    #[test]
    fn a_scenario_without_worlds_or_with_a_strange_step_is_refused() {
        for (text, says) in [
            (r#"{"steps":[]}"#, "worlds is required"),
            (r#"{"worlds":["W"]}"#, "steps must be a list"),
            (r#"{"worlds":["W"],"steps":[{"dance":1}]}"#, "steps[0]"),
            (r#"{"worlds":["W"],"steps":[{"sleep":-1}]}"#, "seconds"),
        ] {
            let error = Scenario::parse(text).unwrap_err();
            assert!(error.contains(says), "{text}: {error}");
        }
    }

    #[test]
    fn an_answer_holds_what_is_expected_member_by_member() {
        let answer = json(
            r#"{"ok":true,"status":"started","route":{"seconds":12.0,"legs":[{"kind":"walk"},{"kind":"use","object":"Portal"}]}}"#,
        );
        assert!(holds(&answer, &json(r#"{"ok":true}"#)));
        assert!(holds(&answer, &json(r#"{"route":{"seconds":12}}"#)));
        assert!(holds(
            &answer,
            &json(r#"{"route":{"legs":[{"kind":"use"}]}}"#)
        ));
        assert!(!holds(&answer, &json(r#"{"ok":false}"#)));
        assert!(!holds(&answer, &json(r#"{"missing":1}"#)));
        assert!(!holds(
            &answer,
            &json(r#"{"route":{"legs":[{"kind":"recall"}]}}"#)
        ));
    }
}
