//! World knowledge for the agent bridge: a pack of facts about the game
//! world (NPCs, creatures, items, quests, vendors, places) that an agent
//! looks things up in, and a planner that turns an objective ("finish
//! quest X", "buy Y", "hunt near my level") into goals the session can run.
//!
//! The pack is data the user keeps, read at run time from
//! `OPENAC_AGENT_KNOWLEDGE` (JSON Lines: one fact per line). The client
//! ships none: game-world facts come from the world, not from this code.
//! The planner offers what the pack says, matched against the character;
//! the choosing is the agent's.

use ac_host::json::{Node, Value};
use ac_runtime::agent::{array, integer, null, object, text};

/// The kinds of fact a pack holds.
pub(crate) const KINDS: &[&str] = &[
    "npc", "creature", "item", "quest", "vendor", "place", "spell",
];

/// One fact.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Fact {
    /// Its kind.
    pub kind: String,
    /// Its name.
    pub name: String,
    /// The whole line, as written.
    pub data: Node,
}

/// A knowledge pack, read.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Knowledge {
    /// The facts, in the pack's order.
    pub facts: Vec<Fact>,
}

fn member<'a>(node: &'a Node, name: &str) -> Option<&'a Node> {
    match &node.value {
        Value::Object(members) => members.iter().find(|m| m.name == name).map(|m| &m.value),
        _ => None,
    }
}

fn string(node: Option<&Node>) -> Option<&str> {
    match node.map(|n| &n.value) {
        Some(Value::String(s)) => Some(s),
        _ => None,
    }
}

fn int(node: Option<&Node>) -> Option<i64> {
    match node.map(|n| &n.value) {
        Some(Value::Number(n)) => n.parse::<f64>().ok().map(|v| {
            #[allow(clippy::cast_possible_truncation)]
            let v = v.round() as i64;
            v
        }),
        _ => None,
    }
}

fn strings(node: Option<&Node>) -> Vec<&str> {
    match node.map(|n| &n.value) {
        Some(Value::String(one)) => vec![one.as_str()],
        Some(Value::Array(items)) => items.iter().filter_map(|i| string(Some(i))).collect(),
        _ => Vec::new(),
    }
}

impl Knowledge {
    /// Reads a pack: one JSON object per line with at least `kind` (one of
    /// [`KINDS`]) and `name`; blank lines and lines starting with `#` are
    /// skipped.
    ///
    /// # Errors
    /// A line that is not such an object (its number named).
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let mut facts = Vec::new();
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let at = n + 1;
            let data = ac_host::json::parse(line.as_bytes())
                .map_err(|e| format!("line {at}: not JSON ({e:?})"))?;
            let kind = string(member(&data, "kind"))
                .ok_or_else(|| format!("line {at}: no kind"))?
                .to_ascii_lowercase();
            if !KINDS.contains(&kind.as_str()) {
                return Err(format!(
                    "line {at}: kind {kind} is not one of {}",
                    KINDS.join(", ")
                ));
            }
            let name = string(member(&data, "name"))
                .filter(|n| !n.trim().is_empty())
                .ok_or_else(|| format!("line {at}: no name"))?
                .trim()
                .to_owned();
            facts.push(Fact { kind, name, data });
        }
        Ok(Self { facts })
    }

    /// The facts named `name` (exact, any case, first; then those whose
    /// name holds it), of `kind` if given, at most `limit`.
    pub(crate) fn lookup(&self, kind: Option<&str>, name: &str, limit: usize) -> Vec<&Fact> {
        let wanted = name.trim().to_lowercase();
        let of_kind = |f: &&Fact| kind.is_none_or(|k| f.kind.eq_ignore_ascii_case(k));
        let mut found: Vec<&Fact> = self
            .facts
            .iter()
            .filter(of_kind)
            .filter(|f| f.name.to_lowercase() == wanted)
            .collect();
        found.extend(self.facts.iter().filter(of_kind).filter(|f| {
            f.name.to_lowercase() != wanted && f.name.to_lowercase().contains(&wanted)
        }));
        found.truncate(limit);
        found
    }

    /// How many facts of each kind.
    pub(crate) fn summary(&self) -> Node {
        object(KINDS.iter().map(|k| {
            (
                *k,
                integer(
                    u64::try_from(self.facts.iter().filter(|f| f.kind == *k).count())
                        .unwrap_or(u64::MAX),
                ),
            )
        }))
    }
}

/// What an agent wants planned.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Objective {
    /// Finish a quest the pack describes.
    Quest(String),
    /// Buy an item: the vendors the pack says sell it.
    Buy(String),
    /// Hunt: creatures the pack places within `spread` levels of the
    /// character's.
    Hunt {
        /// Levels either side.
        spread: i64,
    },
}

/// A plan: what the pack offers for an objective, as goals the agent can
/// pass to `goal.start` (`{kind, spec}`), with what the pack says about
/// each. Empty `options` with a `reason` when the pack has nothing.
pub(crate) fn plan(knowledge: &Knowledge, objective: &Objective, level: Option<i64>) -> Node {
    match objective {
        Objective::Quest(name) => {
            let Some(quest) = knowledge.lookup(Some("quest"), name, 1).into_iter().next() else {
                return nothing(&format!("the pack has no quest named {name}"));
            };
            let min = int(member(&quest.data, "min_level"));
            let too_low = matches!((min, level), (Some(m), Some(l)) if l < m);
            let steps = member(&quest.data, "steps").cloned();
            object([
                ("objective", text("quest")),
                ("name", text(&quest.name)),
                (
                    "warning",
                    if too_low {
                        text(&format!(
                            "the pack says it needs level {}",
                            min.unwrap_or_default()
                        ))
                    } else {
                        null()
                    },
                ),
                (
                    "options",
                    match steps {
                        Some(steps) if matches!(steps.value, Value::Array(_)) => array([object([
                            ("kind", text("quest")),
                            ("spec", object([("steps", steps)])),
                            ("about", quest.data.clone()),
                        ])]),
                        _ => array([]),
                    },
                ),
                (
                    "reason",
                    if member(&quest.data, "steps").is_none() {
                        text("the pack describes the quest but gives no steps")
                    } else {
                        null()
                    },
                ),
            ])
        }
        Objective::Buy(item) => {
            let wanted = item.to_lowercase();
            let vendors: Vec<&Fact> = knowledge
                .facts
                .iter()
                .filter(|f| f.kind == "vendor")
                .filter(|f| {
                    strings(member(&f.data, "sells"))
                        .iter()
                        .any(|s| s.to_lowercase().contains(&wanted))
                })
                .collect();
            if vendors.is_empty() {
                return nothing(&format!("the pack names no vendor selling {item}"));
            }
            object([
                ("objective", text("buy")),
                ("name", text(item)),
                ("warning", null()),
                (
                    "options",
                    array(vendors.iter().map(|v| {
                        object([
                            ("kind", text("shop")),
                            (
                                "spec",
                                object([
                                    (
                                        "vendor",
                                        text(string(member(&v.data, "place")).unwrap_or(&v.name)),
                                    ),
                                    (
                                        "buy",
                                        array([object([
                                            ("name", text(item)),
                                            ("count", integer(1)),
                                        ])]),
                                    ),
                                ]),
                            ),
                            ("about", v.data.clone()),
                        ])
                    })),
                ),
                ("reason", null()),
            ])
        }
        Objective::Hunt { spread } => {
            let Some(level) = level else {
                return nothing("the character's level is not known yet");
            };
            let mut creatures: Vec<(i64, &Fact)> = knowledge
                .facts
                .iter()
                .filter(|f| f.kind == "creature")
                .filter_map(|f| int(member(&f.data, "level")).map(|l| (l, f)))
                .filter(|(l, _)| (l - level).abs() <= *spread)
                .collect();
            creatures.sort_by_key(|(l, f)| ((l - level).abs(), f.name.clone()));
            if creatures.is_empty() {
                return nothing(&format!(
                    "the pack places no creature within {spread} levels of {level}"
                ));
            }
            object([
                ("objective", text("hunt")),
                ("name", null()),
                ("warning", null()),
                (
                    "options",
                    array(creatures.iter().take(20).map(|(_, c)| {
                        let places = strings(member(&c.data, "places"));
                        let fight = object([
                            ("kind", text("fight")),
                            ("spec", object([("names", array([text(&c.name)]))])),
                        ]);
                        let spec = match places.first() {
                            // Go there, then fight there.
                            Some(place) => object([
                                ("kind", text("quest")),
                                (
                                    "spec",
                                    object([(
                                        "steps",
                                        array([
                                            object([
                                                ("goal", text("travel")),
                                                ("spec", object([("place", text(place))])),
                                            ]),
                                            object([
                                                ("goal", text("fight")),
                                                (
                                                    "spec",
                                                    object([("names", array([text(&c.name)]))]),
                                                ),
                                            ]),
                                        ]),
                                    )]),
                                ),
                            ]),
                            None => fight,
                        };
                        object([("goal", spec), ("about", c.data.clone())])
                    })),
                ),
                ("reason", null()),
            ])
        }
    }
}

fn nothing(reason: &str) -> Node {
    object([
        ("objective", null()),
        ("name", null()),
        ("warning", null()),
        ("options", array([])),
        ("reason", text(reason)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use ac_runtime::agent::to_line;

    const PACK: &str = r#"
# A made-up pack: only the shapes matter.
{"kind":"creature","name":"Cave Rat","level":5,"places":["meadow"]}
{"kind":"creature","name":"Stone Golem","level":60}
{"kind":"creature","name":"Rat King","level":12}
{"kind":"vendor","name":"Old Grocer","place":"grocer","sells":["Mana Stone","Bread"]}
{"kind":"quest","name":"The Lost Key","min_level":10,"steps":[{"use":"Old Man"},{"give":"Key","to":"Old Man"}]}
{"kind":"npc","name":"Old Man","place":"square"}
"#;

    fn pack() -> Knowledge {
        Knowledge::parse(PACK).unwrap()
    }

    #[test]
    fn a_pack_reads_and_looks_up_exact_names_first() {
        let k = pack();
        assert_eq!(k.facts.len(), 6);
        let rats: Vec<&str> = k
            .lookup(None, "rat", 10)
            .iter()
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(rats, ["Cave Rat", "Rat King"]);
        let king = k.lookup(Some("creature"), "RAT KING", 10);
        assert_eq!(king[0].name, "Rat King");
        assert!(k.lookup(Some("npc"), "rat", 10).is_empty());
        assert!(to_line(&k.summary()).contains(r#""creature":3"#));
    }

    #[test]
    fn bad_lines_are_named() {
        for (text, says) in [
            ("{", "line 1: not JSON"),
            ("\n{\"name\":\"x\"}", "line 2: no kind"),
            (r#"{"kind":"dragon","name":"x"}"#, "not one of"),
            (r#"{"kind":"npc"}"#, "no name"),
        ] {
            let error = Knowledge::parse(text).unwrap_err();
            assert!(error.contains(says), "{text}: {error}");
        }
    }

    #[test]
    fn a_quest_plan_is_a_quest_goal_with_a_level_warning() {
        let line = to_line(&plan(
            &pack(),
            &Objective::Quest("lost key".into()),
            Some(8),
        ));
        assert!(
            line.contains(r#""kind":"quest","spec":{"steps":[{"use":"Old Man"}"#),
            "{line}"
        );
        assert!(line.contains("needs level 10"), "{line}");
        let missing = to_line(&plan(&pack(), &Objective::Quest("dragons".into()), Some(8)));
        assert!(
            missing.contains(r#""options":[]"#) && missing.contains("no quest"),
            "{missing}"
        );
    }

    #[test]
    fn a_buy_plan_names_the_vendors_that_sell_it() {
        let line = to_line(&plan(&pack(), &Objective::Buy("mana stone".into()), None));
        assert!(
            line.contains(r#""kind":"shop","spec":{"vendor":"grocer""#),
            "{line}"
        );
    }

    #[test]
    fn a_hunt_plan_offers_creatures_near_the_level_nearest_first() {
        let line = to_line(&plan(&pack(), &Objective::Hunt { spread: 10 }, Some(8)));
        let rat = line.find("Cave Rat").unwrap();
        let king = line.find("Rat King").unwrap();
        assert!(rat < king, "{line}");
        assert!(!line.contains("Stone Golem"), "{line}");
        assert!(
            line.contains(r#""goal":"travel","spec":{"place":"meadow"}"#),
            "{line}"
        );
        let unknown = to_line(&plan(&pack(), &Objective::Hunt { spread: 10 }, None));
        assert!(unknown.contains("not known"), "{unknown}");
    }
}
