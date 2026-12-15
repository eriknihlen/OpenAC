//! Goals for the agent bridge: what an agent can hand the client to do on
//! its own (fight, loot, shop, travel, recover after a death, a quest's
//! steps) instead of driving every action itself. This module reads a
//! goal from its JSON; the session runs it (`plugins::agent_goal_run`)
//! through the plugin API's own functions, and asks the agent only when it
//! is stuck.

use ac_host::json::{Node, Value};
use ac_plugin_abi::combat::{AttackHeight, CombatMode};

use crate::agent::{AgentError, TravelTarget, parse_name};

/// The kinds of goal, as `goal.start` names them.
pub const GOAL_KINDS: &[&str] = &["fight", "loot", "shop", "travel", "recover", "quest"];

/// Fight what is near.
#[derive(Debug, Clone, PartialEq)]
pub struct FightGoal {
    /// Only creatures this close, metres.
    pub max_distance: f32,
    /// Only creatures whose name holds one of these (any case); empty: any.
    pub names: Vec<String>,
    /// The combat mode to fight in.
    pub mode: CombatMode,
    /// Where to aim.
    pub height: AttackHeight,
    /// The power or accuracy bar, 0 to 1.
    pub power: f32,
    /// How close to walk before attacking, metres (0: attack from where
    /// the character stands, as a caster or archer does).
    pub approach: f32,
    /// Stop after this many kills.
    pub kills: Option<u32>,
    /// Stop after this many seconds.
    pub seconds: Option<u64>,
    /// Loot the corpses between fights, with these rules.
    pub loot: Option<LootGoal>,
}

/// Loot corpses near.
#[derive(Debug, Clone, PartialEq)]
pub struct LootGoal {
    /// Only corpses this close, metres.
    pub max_distance: f32,
    /// Take items whose name holds one of these (any case).
    pub names: Vec<String>,
    /// Take items of these object classes (snake case, as answers write
    /// them).
    pub classes: Vec<String>,
    /// Take everything.
    pub everything: bool,
    /// Only the character's own corpse (after a death).
    pub own_corpse: bool,
}

/// Go to a vendor, sell, buy.
#[derive(Debug, Clone, PartialEq)]
pub struct ShopGoal {
    /// The vendor: a place of the world file, or one in view, by name.
    pub vendor: String,
    /// What to sell: items carried (not worn) whose name holds one of
    /// these.
    pub sell: Vec<String>,
    /// What to buy: (name, count); the vendor's item whose name is it
    /// (any case), else the one whose name holds it.
    pub buy: Vec<(String, i32)>,
}

/// Get going again after a death.
#[derive(Debug, Clone, PartialEq)]
pub struct RecoverGoal {
    /// Walk back to the corpse and take everything from it.
    pub corpse: bool,
    /// Wait until health, stamina and mana are at least this share of
    /// their maximum (0 to 1).
    pub rest_to: f64,
    /// Give up resting after this many seconds.
    pub rest_seconds: u64,
}

/// One step of a quest.
#[derive(Debug, Clone, PartialEq)]
pub enum QuestStep {
    /// A whole goal.
    Goal(Box<Goal>),
    /// Use an object (an NPC, a lever, a door) by name, walking to it.
    Use(String),
    /// Give an item (by name) to someone or something (by name).
    Give {
        /// The item's name.
        item: String,
        /// Who.
        to: String,
    },
    /// Say something aloud (plain speech).
    Say(String),
    /// Answer the open question.
    Answer(bool),
    /// Wait this many seconds.
    Wait(u64),
}

/// A goal.
#[derive(Debug, Clone, PartialEq)]
pub enum Goal {
    /// Fight.
    Fight(FightGoal),
    /// Loot.
    Loot(LootGoal),
    /// Shop.
    Shop(ShopGoal),
    /// Go somewhere (the world file's routes).
    Travel {
        /// Where.
        to: TravelTarget,
        /// How close counts as there, metres.
        arrival: f32,
    },
    /// Recover after a death.
    Recover(RecoverGoal),
    /// Steps in order.
    Quest(Vec<QuestStep>),
}

impl Goal {
    /// Its kind's name.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Fight(_) => "fight",
            Self::Loot(_) => "loot",
            Self::Shop(_) => "shop",
            Self::Travel { .. } => "travel",
            Self::Recover(_) => "recover",
            Self::Quest(_) => "quest",
        }
    }

    /// Whether it fights (so it takes the combat hold).
    #[must_use]
    pub fn fights(&self) -> bool {
        match self {
            Self::Fight(_) => true,
            Self::Quest(steps) => steps
                .iter()
                .any(|s| matches!(s, QuestStep::Goal(g) if g.fights())),
            _ => false,
        }
    }

    /// The goal of `kind` that `spec` describes.
    ///
    /// # Errors
    /// An unknown kind, or a spec that does not describe one (named).
    pub fn parse(kind: &str, spec: Option<&Node>) -> Result<Self, AgentError> {
        let empty = Node::made(Value::Object(Vec::new()));
        let spec = spec.unwrap_or(&empty);
        if !matches!(spec.value, Value::Object(_)) {
            return Err(AgentError::bad_params("spec must be an object"));
        }
        Self::read(kind, spec, 0)
    }

    fn read(kind: &str, spec: &Node, depth: usize) -> Result<Self, AgentError> {
        let s = Spec(spec);
        Ok(match kind {
            "fight" => {
                s.only(&[
                    "max_distance",
                    "names",
                    "mode",
                    "height",
                    "power",
                    "approach",
                    "kills",
                    "seconds",
                    "loot",
                ])?;
                let mode = match s.text("mode")? {
                    None => CombatMode::Melee,
                    Some(m) => parse_name(CombatMode::ALL, &m)
                        .filter(|m| !matches!(m, CombatMode::Unknown | CombatMode::Peace))
                        .ok_or_else(|| {
                            AgentError::bad_params("fight.mode: melee, missile or magic")
                        })?,
                };
                let power = s.number("power")?.unwrap_or(1.0);
                if !(0.0..=1.0).contains(&power) {
                    return Err(AgentError::bad_params("fight.power must be 0 to 1"));
                }
                Self::Fight(FightGoal {
                    max_distance: s.metres("max_distance", 30.0)?,
                    names: s.texts("names")?,
                    height: match s.text("height")? {
                        None => AttackHeight::Medium,
                        Some(h) => parse_name(AttackHeight::ALL, &h).ok_or_else(|| {
                            AgentError::bad_params("fight.height: high, medium or low")
                        })?,
                    },
                    #[allow(clippy::cast_possible_truncation)]
                    power: power as f32,
                    approach: s.metres(
                        "approach",
                        if mode == CombatMode::Melee { 2.5 } else { 0.0 },
                    )?,
                    mode,
                    kills: s.count("kills")?,
                    seconds: s.count("seconds")?.map(u64::from),
                    loot: match s.get("loot") {
                        None => None,
                        Some(Node {
                            value: Value::Bool(false),
                            ..
                        }) => None,
                        Some(Node {
                            value: Value::Bool(true),
                            ..
                        }) => Some(loot(&Spec(&empty_object()))?),
                        Some(rules) => Some(loot(&Spec(rules))?),
                    },
                })
            }
            "loot" => Self::Loot(loot(&s)?),
            "shop" => {
                s.only(&["vendor", "sell", "buy"])?;
                let buy =
                    match s.get("buy") {
                        None => Vec::new(),
                        Some(node) => list(node, "shop.buy")?
                            .iter()
                            .map(|item| {
                                let i = Spec(item);
                                i.only(&["name", "count"])?;
                                let name = i
                                    .text("name")?
                                    .filter(|n| !n.trim().is_empty())
                                    .ok_or_else(|| {
                                        AgentError::bad_params("shop.buy: each names an item")
                                    })?;
                                let count = i.count("count")?.unwrap_or(1);
                                let count =
                                    i32::try_from(count).ok().filter(|c| *c > 0).ok_or_else(
                                        || AgentError::bad_params("shop.buy: count 1 or more"),
                                    )?;
                                Ok((name, count))
                            })
                            .collect::<Result<_, AgentError>>()?,
                    };
                let goal = ShopGoal {
                    vendor: s
                        .text("vendor")?
                        .filter(|v| !v.trim().is_empty())
                        .ok_or_else(|| AgentError::bad_params("shop.vendor is required"))?,
                    sell: s.texts("sell")?,
                    buy,
                };
                if goal.sell.is_empty() && goal.buy.is_empty() {
                    return Err(AgentError::bad_params("shop: give sell, buy or both"));
                }
                Self::Shop(goal)
            }
            "travel" => {
                s.only(&[
                    "place",
                    "cell",
                    "east_west",
                    "north_south",
                    "elevation",
                    "arrival",
                ])?;
                let to = match (s.text("place")?, s.number("cell")?) {
                    (Some(place), None) if !place.trim().is_empty() => {
                        TravelTarget::Named(place.trim().to_owned())
                    }
                    (None, Some(cell)) => TravelTarget::Point {
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        cell_id: cell as u32,
                        east_west: s.number("east_west")?.ok_or_else(|| {
                            AgentError::bad_params("travel.east_west is required")
                        })?,
                        north_south: s.number("north_south")?.ok_or_else(|| {
                            AgentError::bad_params("travel.north_south is required")
                        })?,
                        elevation: s.number("elevation")?.unwrap_or(0.0),
                    },
                    _ => return Err(AgentError::bad_params("travel: give place or cell")),
                };
                Self::Travel {
                    to,
                    arrival: s.metres("arrival", 2.0)?,
                }
            }
            "recover" => {
                s.only(&["corpse", "rest_to", "rest_seconds"])?;
                let rest_to = s.number("rest_to")?.unwrap_or(0.8);
                if !(0.0..=1.0).contains(&rest_to) {
                    return Err(AgentError::bad_params("recover.rest_to must be 0 to 1"));
                }
                Self::Recover(RecoverGoal {
                    corpse: s.boolean("corpse")?.unwrap_or(true),
                    rest_to,
                    rest_seconds: s.count("rest_seconds")?.map_or(300, u64::from),
                })
            }
            "quest" => {
                s.only(&["steps"])?;
                if depth > 2 {
                    return Err(AgentError::bad_params("quest: steps nest too deep"));
                }
                let steps = s
                    .get("steps")
                    .ok_or_else(|| AgentError::bad_params("quest.steps is required"))?;
                let steps = list(steps, "quest.steps")?
                    .iter()
                    .enumerate()
                    .map(|(n, step)| quest_step(step, n, depth))
                    .collect::<Result<Vec<_>, _>>()?;
                if steps.is_empty() {
                    return Err(AgentError::bad_params("quest.steps is empty"));
                }
                Self::Quest(steps)
            }
            other => {
                return Err(AgentError::bad_params(format!(
                    "no goal kind {other} ({})",
                    GOAL_KINDS.join(", ")
                )));
            }
        })
    }
}

fn empty_object() -> Node {
    Node::made(Value::Object(Vec::new()))
}

fn loot(s: &Spec<'_>) -> Result<LootGoal, AgentError> {
    s.only(&[
        "max_distance",
        "names",
        "classes",
        "everything",
        "own_corpse",
    ])?;
    let goal = LootGoal {
        max_distance: s.metres("max_distance", 20.0)?,
        names: s.texts("names")?,
        classes: s
            .texts("classes")?
            .into_iter()
            .map(|c| c.trim().to_ascii_lowercase())
            .collect(),
        everything: s.boolean("everything")?.unwrap_or(false),
        own_corpse: s.boolean("own_corpse")?.unwrap_or(false),
    };
    if !goal.everything && goal.names.is_empty() && goal.classes.is_empty() {
        return Err(AgentError::bad_params(
            "loot: give names, classes or everything: true",
        ));
    }
    Ok(goal)
}

/// A quest step: `{"use": "Lord X"}`, `{"give": "Key", "to": "Guard"}`,
/// `{"say": "hello"}`, `{"answer": true}`, `{"wait": 5}`, or a goal
/// `{"goal": "fight", "spec": {...}}`.
fn quest_step(step: &Node, n: usize, depth: usize) -> Result<QuestStep, AgentError> {
    let s = Spec(step);
    let at = |e: AgentError| AgentError::bad_params(format!("quest.steps[{n}]: {}", e.message));
    if let Some(kind) = s.text("goal").map_err(at)? {
        s.only(&["goal", "spec"]).map_err(at)?;
        let empty = empty_object();
        let spec = s.get("spec").unwrap_or(&empty);
        return Goal::read(&kind, spec, depth + 1)
            .map(|g| QuestStep::Goal(Box::new(g)))
            .map_err(at);
    }
    if let Some(object) = s.text("use").map_err(at)? {
        s.only(&["use"]).map_err(at)?;
        return Ok(QuestStep::Use(object));
    }
    if let Some(item) = s.text("give").map_err(at)? {
        s.only(&["give", "to"]).map_err(at)?;
        let to = s
            .text("to")
            .map_err(at)?
            .ok_or_else(|| at(AgentError::bad_params("give needs to")))?;
        return Ok(QuestStep::Give { item, to });
    }
    if let Some(words) = s.text("say").map_err(at)? {
        s.only(&["say"]).map_err(at)?;
        if words.trim().is_empty() || words.trim_start().starts_with(['/', '@', '!']) {
            return Err(at(AgentError::bad_params("say is plain speech")));
        }
        return Ok(QuestStep::Say(words));
    }
    if let Some(accept) = s.boolean("answer").map_err(at)? {
        s.only(&["answer"]).map_err(at)?;
        return Ok(QuestStep::Answer(accept));
    }
    if let Some(seconds) = s.count("wait").map_err(at)? {
        s.only(&["wait"]).map_err(at)?;
        return Ok(QuestStep::Wait(u64::from(seconds)));
    }
    Err(at(AgentError::bad_params(
        "a step is one of goal, use, give, say, answer, wait",
    )))
}

fn list<'a>(node: &'a Node, name: &str) -> Result<&'a [Node], AgentError> {
    match &node.value {
        Value::Array(items) => Ok(items),
        _ => Err(AgentError::bad_params(format!("{name} must be a list"))),
    }
}

/// A goal spec's members, read by name.
struct Spec<'a>(&'a Node);

impl<'a> Spec<'a> {
    fn members(&self) -> &'a [ac_host::json::Member] {
        match &self.0.value {
            Value::Object(members) => members,
            _ => &[],
        }
    }

    fn only(&self, known: &[&str]) -> Result<(), AgentError> {
        if !matches!(self.0.value, Value::Object(_)) {
            return Err(AgentError::bad_params("must be an object"));
        }
        match self
            .members()
            .iter()
            .find(|m| !known.contains(&m.name.as_str()))
        {
            Some(m) => Err(AgentError::bad_params(format!("unknown member {}", m.name))),
            None => Ok(()),
        }
    }

    fn get(&self, name: &str) -> Option<&'a Node> {
        self.members()
            .iter()
            .find(|m| m.name == name)
            .map(|m| &m.value)
            .filter(|n| !matches!(n.value, Value::Null))
    }

    fn text(&self, name: &str) -> Result<Option<String>, AgentError> {
        self.get(name)
            .map(|n| match &n.value {
                Value::String(t) => Ok(t.clone()),
                _ => Err(AgentError::bad_params(format!("{name} must be text"))),
            })
            .transpose()
    }

    fn texts(&self, name: &str) -> Result<Vec<String>, AgentError> {
        match self.get(name).map(|n| &n.value) {
            None => Ok(Vec::new()),
            Some(Value::String(one)) => Ok(vec![one.clone()]),
            Some(Value::Array(items)) => items
                .iter()
                .map(|i| match &i.value {
                    Value::String(t) if !t.trim().is_empty() => Ok(t.trim().to_owned()),
                    _ => Err(AgentError::bad_params(format!(
                        "{name} must be a list of text"
                    ))),
                })
                .collect(),
            Some(_) => Err(AgentError::bad_params(format!(
                "{name} must be a list of text"
            ))),
        }
    }

    fn number(&self, name: &str) -> Result<Option<f64>, AgentError> {
        self.get(name)
            .map(|n| match &n.value {
                Value::Number(t) => t
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| AgentError::bad_params(format!("{name} is not a number"))),
                _ => Err(AgentError::bad_params(format!("{name} must be a number"))),
            })
            .transpose()
    }

    fn metres(&self, name: &str, default: f32) -> Result<f32, AgentError> {
        #[allow(clippy::cast_possible_truncation)]
        let value = self.number(name)?.map_or(default, |v| v as f32);
        if value < 0.0 {
            return Err(AgentError::bad_params(format!(
                "{name} must not be negative"
            )));
        }
        Ok(value)
    }

    fn count(&self, name: &str) -> Result<Option<u32>, AgentError> {
        self.get(name)
            .map(|n| match &n.value {
                Value::Number(t) => t
                    .parse::<u32>()
                    .map_err(|_| AgentError::bad_params(format!("{name} must be a whole number"))),
                _ => Err(AgentError::bad_params(format!(
                    "{name} must be a whole number"
                ))),
            })
            .transpose()
    }

    fn boolean(&self, name: &str) -> Result<Option<bool>, AgentError> {
        self.get(name)
            .map(|n| match n.value {
                Value::Bool(b) => Ok(b),
                _ => Err(AgentError::bad_params(format!(
                    "{name} must be true or false"
                ))),
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn goal(kind: &str, spec: &str) -> Result<Goal, AgentError> {
        let node = ac_host::json::parse(spec.as_bytes()).unwrap();
        Goal::parse(kind, Some(&node))
    }

    #[test]
    fn a_fight_has_sensible_defaults() {
        let Goal::Fight(f) = goal("fight", "{}").unwrap() else {
            panic!()
        };
        assert_eq!(f.mode, CombatMode::Melee);
        assert!((f.approach - 2.5).abs() < 1e-6);
        assert!(f.loot.is_none() && f.kills.is_none());
        let Goal::Fight(f) = goal(
            "fight",
            r#"{"mode":"magic","kills":5,"loot":{"names":["Pyreal"]}}"#,
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(f.mode, CombatMode::Magic);
        assert!(
            f.approach.abs() < 1e-6,
            "casters fight from where they stand"
        );
        assert_eq!(f.kills, Some(5));
        assert_eq!(f.loot.unwrap().names, ["Pyreal"]);
    }

    #[test]
    fn bad_specs_say_what_is_wrong() {
        for (kind, spec, says) in [
            ("dance", "{}", "no goal kind"),
            ("fight", r#"{"mode":"peace"}"#, "fight.mode"),
            ("fight", r#"{"power":2}"#, "0 to 1"),
            ("fight", r#"{"color":"red"}"#, "unknown member color"),
            ("loot", "{}", "names, classes or everything"),
            ("shop", r#"{"vendor":"Grocer"}"#, "sell, buy or both"),
            ("shop", r#"{"buy":[{"name":"x"}]}"#, "vendor is required"),
            (
                "shop",
                r#"{"vendor":"G","buy":[{"name":"x","count":0}]}"#,
                "count 1 or more",
            ),
            ("travel", "{}", "place or cell"),
            ("recover", r#"{"rest_to":1.5}"#, "0 to 1"),
            ("quest", r#"{"steps":[]}"#, "empty"),
            ("quest", r#"{"steps":[{"dance":1}]}"#, "steps[0]"),
            ("quest", r#"{"steps":[{"say":"@teleto"}]}"#, "plain speech"),
            ("quest", r#"{"steps":[{"give":"Key"}]}"#, "give needs to"),
        ] {
            let error = goal(kind, spec).unwrap_err();
            assert!(error.message.contains(says), "{kind} {spec}: {error}");
        }
    }

    #[test]
    fn a_quest_reads_its_steps_and_goals_inside() {
        let g = goal(
            "quest",
            r#"{"steps":[
                {"goal":"travel","spec":{"place":"Town Square"}},
                {"use":"Old Man"},
                {"answer":true},
                {"goal":"fight","spec":{"names":["Drudge"],"kills":3}},
                {"give":"Drudge Charm","to":"Old Man"},
                {"wait":2},
                {"say":"thanks"}
            ]}"#,
        )
        .unwrap();
        let Goal::Quest(steps) = &g else { panic!() };
        assert_eq!(steps.len(), 7);
        assert!(g.fights());
        assert!(matches!(&steps[1], QuestStep::Use(o) if o == "Old Man"));
        assert!(matches!(
            &steps[4],
            QuestStep::Give { item, to } if item == "Drudge Charm" && to == "Old Man"
        ));
        assert_eq!(g.kind(), "quest");
    }
}
