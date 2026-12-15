//! Who may do what over the agent bridge, finer than one token and one
//! access level: several tokens, each with its own name, access level,
//! action budget, method allow and deny lists, per-method budgets and
//! content rules (never give to a player, never sell above a value).
//!
//! The scopes come from a file only the user can read
//! (`OPENAC_AGENT_TOKENS`); without one, the single `OPENAC_AGENT_TOKEN`
//! with `OPENAC_AGENT_ACCESS` is the only scope, as before.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

use ac_host::json::{Node, Value};
use ac_runtime::agent::Access;

/// The scopes file's variable.
pub(crate) const TOKENS_VARIABLE: &str = "OPENAC_AGENT_TOKENS";

/// The shortest token accepted.
const MINIMUM_TOKEN_LENGTH: usize = 24;

/// What one token may do.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Scope {
    /// Its name, for the audit file (never the token).
    pub name: String,
    token: String,
    /// The most it may do.
    pub access: Access,
    /// Its own actions a minute (beside the bridge's, all together).
    pub actions_per_minute: Option<u32>,
    /// Only these methods (empty: any its access allows).
    pub allow: Vec<String>,
    /// Never these methods.
    pub deny: Vec<String>,
    /// Per-method actions a minute.
    pub budgets: BTreeMap<String, u32>,
    /// Never give an item to a player (creatures and NPCs still).
    pub never_give_to_players: bool,
    /// Never sell an item whose value is above this.
    pub max_sell_value: Option<u64>,
}

impl std::fmt::Debug for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scope")
            .field("name", &self.name)
            .field("token", &"(hidden)")
            .field("access", &self.access)
            .field("actions_per_minute", &self.actions_per_minute)
            .field("allow", &self.allow)
            .field("deny", &self.deny)
            .field("budgets", &self.budgets)
            .field("never_give_to_players", &self.never_give_to_players)
            .field("max_sell_value", &self.max_sell_value)
            .finish()
    }
}

impl Scope {
    /// The one scope of a bridge with a single token.
    pub(crate) fn single(token: String, access: Access) -> Self {
        Self {
            name: "default".into(),
            token,
            access,
            actions_per_minute: None,
            allow: Vec::new(),
            deny: Vec::new(),
            budgets: BTreeMap::new(),
            never_give_to_players: false,
            max_sell_value: None,
        }
    }

    /// Its token, to compare with the one a connection presents.
    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// Why this scope may not call `method` at all, if it may not.
    pub(crate) fn refuses(&self, method: &str) -> Option<String> {
        if self.deny.iter().any(|d| d == method) {
            return Some(format!("{method} is denied to {}", self.name));
        }
        if !self.allow.is_empty() && !self.allow.iter().any(|a| a == method) {
            return Some(format!(
                "{method} is not among the methods {} may call",
                self.name
            ));
        }
        None
    }
}

fn member<'a>(node: &'a Node, name: &str) -> Option<&'a Node> {
    match &node.value {
        Value::Object(members) => members.iter().find(|m| m.name == name).map(|m| &m.value),
        _ => None,
    }
}

fn texts(node: Option<&Node>, what: &str) -> Result<Vec<String>, String> {
    match node.map(|n| &n.value) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|i| match &i.value {
                Value::String(s) => Ok(s.trim().to_owned()),
                _ => Err(format!("{what} must be a list of method names")),
            })
            .collect(),
        Some(_) => Err(format!("{what} must be a list of method names")),
    }
}

fn count(node: Option<&Node>, what: &str) -> Result<Option<u64>, String> {
    match node.map(|n| &n.value) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("{what} must be a whole number")),
        Some(_) => Err(format!("{what} must be a whole number")),
    }
}

/// Reads the scopes file's text. `known` says whether a method name is
/// one the bridge offers (so a typo in a list is an error, not a hole).
///
/// # Errors
/// Not JSON, no scopes, a short or repeated token, a repeated name, an
/// unknown access level or method.
pub(crate) fn parse_scopes(text: &str, known: impl Fn(&str) -> bool) -> Result<Vec<Scope>, String> {
    let root = ac_host::json::parse(text.as_bytes()).map_err(|e| format!("not JSON: {e:?}"))?;
    let Some(Value::Array(items)) = member(&root, "tokens").map(|n| &n.value) else {
        return Err("tokens must be a list".into());
    };
    let mut scopes: Vec<Scope> = Vec::new();
    for (n, item) in items.iter().enumerate() {
        let at = |what: &str| format!("tokens[{n}]: {what}");
        let name = match member(item, "name").map(|n| &n.value) {
            Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_owned(),
            _ => return Err(at("no name")),
        };
        let token = match member(item, "token").map(|n| &n.value) {
            Some(Value::String(s)) if s.trim().chars().count() >= MINIMUM_TOKEN_LENGTH => {
                s.trim().to_owned()
            }
            _ => {
                return Err(at(&format!(
                    "the token must be at least {MINIMUM_TOKEN_LENGTH} characters"
                )));
            }
        };
        let access = match member(item, "access").map(|n| &n.value) {
            None => Access::Read,
            Some(Value::String(s)) => {
                Access::parse(s).ok_or_else(|| at("access must be read, act or command"))?
            }
            Some(_) => return Err(at("access must be read, act or command")),
        };
        let allow = texts(member(item, "allow"), &at("allow"))?;
        let deny = texts(member(item, "deny"), &at("deny"))?;
        if let Some(unknown) = allow.iter().chain(&deny).find(|m| !known(m)) {
            return Err(at(&format!("no method {unknown}")));
        }
        let mut budgets = BTreeMap::new();
        match member(item, "budgets").map(|n| &n.value) {
            None | Some(Value::Null) => {}
            Some(Value::Object(members)) => {
                for m in members {
                    if !known(&m.name) {
                        return Err(at(&format!("budgets: no method {}", m.name)));
                    }
                    let per_minute = count(Some(&m.value), &at("budgets"))?
                        .and_then(|v| u32::try_from(v).ok())
                        .ok_or_else(|| at("budgets: a whole number a minute"))?;
                    budgets.insert(m.name.clone(), per_minute);
                }
            }
            Some(_) => return Err(at("budgets must be an object of method: actions a minute")),
        }
        let scope = Scope {
            actions_per_minute: count(
                member(item, "actions_per_minute"),
                &at("actions_per_minute"),
            )?
            .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
            .filter(|v| *v > 0),
            never_give_to_players: matches!(
                member(item, "never_give_to_players").map(|n| &n.value),
                Some(Value::Bool(true))
            ),
            max_sell_value: count(member(item, "max_sell_value"), &at("max_sell_value"))?,
            name,
            token,
            access,
            allow,
            deny,
            budgets,
        };
        if scopes.iter().any(|s| s.name == scope.name) {
            return Err(at(&format!("the name {} is used twice", scope.name)));
        }
        if scopes.iter().any(|s| s.token == scope.token) {
            return Err(at("the same token is given twice"));
        }
        scopes.push(scope);
    }
    if scopes.is_empty() {
        return Err("tokens is empty".into());
    }
    Ok(scopes)
}

/// Reads the scopes file at `path`, refusing one that others on this
/// computer could read (on Unix: any group or other permission bit).
///
/// # Errors
/// It cannot be read, it is readable by others, or it is not well formed.
pub(crate) fn read_scopes(path: &Path, known: impl Fn(&str) -> bool) -> Result<Vec<Scope>, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(path)
            .map_err(|e| format!("{}: {e}", path.display()))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(format!(
                "{} can be read by others (mode {:o}); allow only its owner (chmod 600)",
                path.display(),
                mode & 0o777
            ));
        }
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse_scopes(&text, known).map_err(|e| format!("{}: {e}", path.display()))
}

/// Actions counted over the last minute, per key.
#[derive(Debug, Default)]
pub(crate) struct Budgets {
    taken: BTreeMap<String, VecDeque<Instant>>,
}

impl Budgets {
    /// Whether one more action under `key` fits in `per_minute` at `now`;
    /// counted when it does.
    pub(crate) fn take(&mut self, key: &str, per_minute: u32, now: Instant) -> bool {
        let taken = self.taken.entry(key.to_owned()).or_default();
        while taken
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
        {
            taken.pop_front();
        }
        if taken.len() >= usize::try_from(per_minute).unwrap_or(usize::MAX) {
            return false;
        }
        taken.push_back(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TOKEN_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn known(method: &str) -> bool {
        ["state", "give", "drop", "vendor.sell", "command", "go_to"].contains(&method)
    }

    #[test]
    fn scopes_read_with_their_lists_budgets_and_rules() {
        let text = format!(
            r#"{{"tokens":[
                {{"name":"planner","token":"{TOKEN_A}","access":"act","actions_per_minute":30,
                  "deny":["drop"],"budgets":{{"give":2}},"never_give_to_players":true,"max_sell_value":500}},
                {{"name":"watcher","token":"{TOKEN_B}","allow":["state"]}}
            ]}}"#
        );
        let scopes = parse_scopes(&text, known).unwrap();
        assert_eq!(scopes.len(), 2);
        let planner = &scopes[0];
        assert_eq!(planner.access, Access::Act);
        assert_eq!(planner.actions_per_minute, Some(30));
        assert_eq!(planner.budgets.get("give"), Some(&2));
        assert!(planner.never_give_to_players);
        assert_eq!(planner.max_sell_value, Some(500));
        assert!(planner.refuses("drop").is_some());
        assert!(planner.refuses("give").is_none());
        let watcher = &scopes[1];
        assert_eq!(watcher.access, Access::Read);
        assert!(watcher.refuses("go_to").is_some());
        assert!(watcher.refuses("state").is_none());
        assert!(
            !format!("{scopes:?}").contains(TOKEN_A),
            "tokens never shown"
        );
    }

    #[test]
    fn a_bad_scopes_file_says_what_is_wrong() {
        for (text, says) in [
            ("{", "not JSON"),
            (r#"{"tokens":[]}"#, "empty"),
            (r#"{"tokens":[{"token":"x"}]}"#, "no name"),
            (
                r#"{"tokens":[{"name":"a","token":"short"}]}"#,
                "at least 24",
            ),
            (
                &format!(r#"{{"tokens":[{{"name":"a","token":"{TOKEN_A}","access":"god"}}]}}"#),
                "access must be",
            ),
            (
                &format!(r#"{{"tokens":[{{"name":"a","token":"{TOKEN_A}","deny":["dorp"]}}]}}"#),
                "no method dorp",
            ),
            (
                &format!(
                    r#"{{"tokens":[{{"name":"a","token":"{TOKEN_A}"}},{{"name":"a","token":"{TOKEN_B}"}}]}}"#
                ),
                "used twice",
            ),
            (
                &format!(
                    r#"{{"tokens":[{{"name":"a","token":"{TOKEN_A}"}},{{"name":"b","token":"{TOKEN_A}"}}]}}"#
                ),
                "same token",
            ),
        ] {
            let error = parse_scopes(text, known).unwrap_err();
            assert!(error.contains(says), "{text}: {error}");
            assert!(!error.contains(TOKEN_A), "tokens never shown: {error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_scopes_file_others_can_read_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let path = std::env::temp_dir().join(format!(
            "openac-agent-scopes-{}-{:?}.json",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(
            &path,
            format!(r#"{{"tokens":[{{"name":"a","token":"{TOKEN_A}"}}]}}"#),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let error = read_scopes(&path, known).unwrap_err();
        assert!(error.contains("chmod 600"), "{error}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_scopes(&path, known).unwrap().len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn budgets_count_per_key_over_a_minute() {
        let mut budgets = Budgets::default();
        let start = Instant::now();
        assert!(budgets.take("give", 2, start));
        assert!(budgets.take("give", 2, start));
        assert!(!budgets.take("give", 2, start));
        assert!(budgets.take("drop", 2, start), "another key counts apart");
        assert!(budgets.take("give", 2, start + Duration::from_secs(61)));
    }
}
