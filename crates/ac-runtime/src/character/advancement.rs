//! Spending experience and skill credits on a named stat, checked as the
//! character window checks its raise buttons before it sends anything.
//!
//! The window prices a raise on the experience table's rank curves (what
//! the next rank, or the next ten, cost beyond what the stat already
//! spent) and lights a button only when the character can pay: a trained
//! or specialized skill, enough unassigned experience, a stat not at the
//! top of its curve. Training takes the skill table's training cost in
//! credits, for an untrained skill, with enough credits. [`plan`] makes
//! the same checks for a request by id and any number of ranks, and
//! answers the [`CharacterCommand`] to send, or why none goes; the console
//! and the plugins reach it through the session, by name or by id.
//!
//! One spend goes at a time, as in the window: the session keeps the
//! [`UnansweredSpend`] it sent and plans no other until the server answered
//! it, so none is priced on numbers the last one is about to change.

use std::collections::HashMap;
use std::fmt;

use ac_core::player::{
    AttributeKind, LocalPlayerState, SkillBase, VitalKind, attribute_id_to_kind, skill_names,
};

use super::CharacterCommand;

/// The experience table's rank curves: the experience spent at each rank.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExperienceCurves {
    /// At each attribute rank.
    pub attributes: Vec<u32>,
    /// At each vital rank.
    pub vitals: Vec<u32>,
    /// At each trained skill rank.
    pub trained_skills: Vec<u32>,
    /// At each specialized skill rank.
    pub specialized_skills: Vec<u32>,
}

impl From<&ac_dat::objects::ExperienceTable> for ExperienceCurves {
    fn from(table: &ac_dat::objects::ExperienceTable) -> Self {
        Self {
            attributes: table.attributes.clone(),
            vitals: table.vitals.clone(),
            trained_skills: table.trained_skills.clone(),
            specialized_skills: table.specialized_skills.clone(),
        }
    }
}

/// Experience to raise `amount` ranks from `ranks` with `spent` already
/// spent: the curve at the target rank (at most the last) less what was
/// spent; 0 at the top or past the curve.
#[must_use]
pub fn raise_cost_from_curve(curve: &[u32], ranks: u32, spent: u32, amount: u32) -> u64 {
    if curve.is_empty() || amount == 0 {
        return 0;
    }
    let max_index = curve.len() as u64 - 1;
    if max_index <= u64::from(ranks) {
        return 0;
    }
    let target = (u64::from(ranks) + u64::from(amount)).min(max_index);
    u64::from(curve[target as usize]).saturating_sub(u64::from(spent))
}

/// What a raise spends experience on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatKind {
    /// An attribute (1 strength .. 6 self).
    Attribute,
    /// A vital's maximum (1 health, 3 stamina, 5 mana).
    Vital,
    /// A trained or specialized skill.
    Skill,
}

impl StatKind {
    fn word(self) -> &'static str {
        match self {
            Self::Attribute => "attribute",
            Self::Vital => "vital",
            Self::Skill => "skill",
        }
    }
}

/// A checked request by id: what [`plan`] prices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Advance {
    /// Train an untrained skill with skill credits.
    Train {
        /// The skill id.
        skill: u32,
    },
    /// Raise a stat by some ranks with unassigned experience.
    Raise {
        /// What kind of stat.
        kind: StatKind,
        /// Its id (a vital by its maximum's id: 1, 3 or 5).
        id: u32,
        /// How many ranks (raising past the top of the curve stops there).
        ranks: u32,
    },
}

/// A checked request by name (or id, as digits), as the console types it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdvanceCommand {
    /// Train an untrained skill with skill credits.
    Train {
        /// The skill's name or id.
        skill: String,
    },
    /// Raise an attribute.
    RaiseAttribute {
        /// Its name ("strength", "str", ...) or id.
        name: String,
        /// How many ranks.
        ranks: u32,
    },
    /// Raise a vital's maximum.
    RaiseVital {
        /// "health", "stamina" or "mana", or the maximum's id.
        name: String,
        /// How many ranks.
        ranks: u32,
    },
    /// Raise a trained or specialized skill.
    RaiseSkill {
        /// The skill's name or id.
        name: String,
        /// How many ranks.
        ranks: u32,
    },
}

/// What [`plan`] reads: the character's numbers and the dats' tables.
#[derive(Debug, Clone, Copy)]
pub struct AdvanceFacts<'a> {
    /// The player's attributes, vitals and skills.
    pub player: &'a LocalPlayerState,
    /// Unspent skill credits.
    pub skill_credits: i64,
    /// Unassigned experience.
    pub unassigned_xp: u64,
    /// The skill table (names and training costs).
    pub skills: &'a HashMap<u32, SkillBase>,
    /// The experience table's rank curves.
    pub curves: Option<&'a ExperienceCurves>,
}

/// A request that passed the checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    /// What goes to the server.
    pub command: CharacterCommand,
    /// The stat's name.
    pub name: String,
    /// What it spends: experience, or credits for training.
    pub cost: u64,
    /// The ranks a raise buys (fewer than asked near the top); 0 for
    /// training.
    pub ranks: u32,
}

impl Planned {
    /// The line the console prints for it.
    #[must_use]
    pub fn describe(&self) -> String {
        match self.command {
            CharacterCommand::TrainSkill { .. } => format!(
                "Training {} for {} skill credit{}.",
                self.name,
                self.cost,
                if self.cost == 1 { "" } else { "s" }
            ),
            _ => format!(
                "Raising {} by {} rank{} for {} experience.",
                self.name,
                self.ranks,
                if self.ranks == 1 { "" } else { "s" },
                self.cost
            ),
        }
    }
}

/// Why nothing was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The character is not in the world.
    NotInWorld,
    /// The name or id is no stat of that kind the character has.
    UnknownStat {
        /// What kind was asked for.
        kind: StatKind,
        /// The name or id as given.
        given: String,
    },
    /// The name starts more than one of the character's skills' names.
    AmbiguousSkill {
        /// The name as given.
        given: String,
        /// The skills it could be, by name.
        matches: Vec<String>,
    },
    /// Training: the skill is trained or specialized already.
    AlreadyTrained(String),
    /// Training: the skill table gives it no training cost, or the
    /// character cannot have it.
    NotTrainable(String),
    /// Raising a skill that is not trained.
    NotTrained(String),
    /// A raise of no ranks.
    NoRanks,
    /// The dats hold no experience table to price a raise with.
    NoExperienceTable,
    /// The stat is at the top of its curve.
    AtMaximum(String),
    /// The server has not answered the last spend yet.
    AwaitingAnswer {
        /// The stat the last spend was for.
        last: String,
    },
    /// Not enough unassigned experience.
    NotEnoughExperience {
        /// The stat.
        name: String,
        /// The cost.
        cost: u64,
        /// What the character has.
        have: u64,
    },
    /// Not enough skill credits.
    NotEnoughCredits {
        /// The skill.
        name: String,
        /// The cost.
        cost: u64,
        /// What the character has.
        have: i64,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInWorld => f.write_str("Not in the world."),
            Self::UnknownStat { kind, given } => {
                write!(
                    f,
                    "\"{given}\" names no {} this character has.",
                    kind.word()
                )
            }
            Self::AmbiguousSkill { given, matches } => write!(
                f,
                "\"{given}\" could be any of these skills: {}.",
                matches.join(", ")
            ),
            Self::AlreadyTrained(name) => write!(f, "{name} is trained already."),
            Self::NotTrainable(name) => write!(f, "{name} cannot be trained."),
            Self::NotTrained(name) => write!(f, "{name} is not trained."),
            Self::NoRanks => f.write_str("Raise by at least one rank."),
            Self::NoExperienceTable => {
                f.write_str("The game files hold no experience table to price the raise.")
            }
            Self::AtMaximum(name) => write!(f, "{name} cannot be raised any further."),
            Self::AwaitingAnswer { last } => write!(
                f,
                "Still waiting for the server's answer to the last spend ({last})."
            ),
            Self::NotEnoughExperience { name, cost, have } => write!(
                f,
                "Raising {name} costs {cost} experience; {have} is unassigned."
            ),
            Self::NotEnoughCredits { name, cost, have } => write!(
                f,
                "Training {name} costs {cost} skill credits; {have} are unspent."
            ),
        }
    }
}

/// The attributes' names, as the character window and character creation
/// spell them.
const ATTRIBUTE_NAMES: [(AttributeKind, &str, &str); 6] = [
    (AttributeKind::Strength, "strength", "str"),
    (AttributeKind::Endurance, "endurance", "end"),
    (AttributeKind::Coordination, "coordination", "coord"),
    (AttributeKind::Quickness, "quickness", "quick"),
    (AttributeKind::Focus, "focus", "focus"),
    (AttributeKind::Self_, "self", "self"),
];

/// The vitals' names and the ids a raise names their maximums by.
const VITAL_NAMES: [(VitalKind, &str, u32); 3] = [
    (VitalKind::Health, "health", 1),
    (VitalKind::Stamina, "stamina", 3),
    (VitalKind::Mana, "mana", 5),
];

fn attribute_name(kind: AttributeKind) -> String {
    let name = ATTRIBUTE_NAMES
        .iter()
        .find(|(k, _, _)| *k == kind)
        .map_or("attribute", |(_, name, _)| name);
    capitalized(name)
}

fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// A skill's name: the skill table's, else the client's own list's.
fn skill_name(skills: &HashMap<u32, SkillBase>, id: u32) -> String {
    skills
        .get(&id)
        .map(|s| s.name.trim())
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .or_else(|| skill_names::try_get_name(id.cast_signed()).map(str::to_owned))
        .unwrap_or_else(|| format!("skill {id}"))
}

/// Letters and digits only, lower case: "Melee Defense" and "meleedefense"
/// are the same name.
fn folded(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn number(text: &str) -> Option<u32> {
    let text = text.trim();
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// The id a name (or id) stands for among the stats of `kind` the
/// character has. A skill matches by its whole name, or by the start of
/// one name only ("melee d" for Melee Defense); the start of several is
/// refused with their names.
pub fn resolve(facts: &AdvanceFacts<'_>, kind: StatKind, given: &str) -> Result<u32, Refusal> {
    let unknown = || Refusal::UnknownStat {
        kind,
        given: given.trim().to_owned(),
    };
    let key = folded(given);
    if key.is_empty() {
        return Err(unknown());
    }
    match kind {
        StatKind::Attribute => number(given)
            .filter(|id| attribute_id_to_kind(*id).is_some())
            .or_else(|| {
                ATTRIBUTE_NAMES
                    .iter()
                    .find(|(_, name, short)| key == *name || key == *short)
                    .map(|(kind, _, _)| kind.id())
            })
            .ok_or_else(unknown),
        StatKind::Vital => VITAL_NAMES
            .iter()
            .find(|(_, name, id)| key == *name || number(given) == Some(*id))
            .map(|(_, _, id)| *id)
            .ok_or_else(unknown),
        StatKind::Skill => {
            let have = facts.player.skills();
            if let Some(id) = number(given) {
                return have.contains_key(&id).then_some(id).ok_or_else(unknown);
            }
            let mut ids: Vec<u32> = have.keys().copied().collect();
            ids.sort_unstable();
            let names: Vec<(u32, String)> = ids
                .into_iter()
                .map(|id| (id, folded(&skill_name(facts.skills, id))))
                .collect();
            if let Some((id, _)) = names.iter().find(|(_, name)| *name == key) {
                return Ok(*id);
            }
            let starts: Vec<u32> = names
                .iter()
                .filter(|(_, name)| name.starts_with(&key))
                .map(|(id, _)| *id)
                .collect();
            match starts[..] {
                [] => Err(unknown()),
                [id] => Ok(id),
                _ => {
                    let mut matches: Vec<String> = starts
                        .iter()
                        .map(|id| skill_name(facts.skills, *id))
                        .collect();
                    matches.sort_unstable();
                    Err(Refusal::AmbiguousSkill {
                        given: given.trim().to_owned(),
                        matches,
                    })
                }
            }
        }
    }
}

/// The checks the character window makes before a raise or a training, and
/// the request it then sends.
pub fn plan(facts: &AdvanceFacts<'_>, advance: Advance) -> Result<Planned, Refusal> {
    match advance {
        Advance::Train { skill } => plan_train(facts, skill),
        Advance::Raise { kind, id, ranks } => plan_raise(facts, kind, id, ranks),
    }
}

fn plan_train(facts: &AdvanceFacts<'_>, skill: u32) -> Result<Planned, Refusal> {
    let unknown = || Refusal::UnknownStat {
        kind: StatKind::Skill,
        given: skill.to_string(),
    };
    let snapshot = facts.player.get_skill(skill).ok_or_else(unknown)?;
    let name = skill_name(facts.skills, skill);
    match snapshot.status {
        1 => {}
        2 | 3 => return Err(Refusal::AlreadyTrained(name)),
        _ => return Err(Refusal::NotTrainable(name)),
    }
    let credits = facts
        .skills
        .get(&skill)
        .map_or(0, |base| base.trained_cost)
        .max(0)
        .cast_unsigned();
    if credits == 0 {
        return Err(Refusal::NotTrainable(name));
    }
    if facts.skill_credits < i64::from(credits) {
        return Err(Refusal::NotEnoughCredits {
            name,
            cost: u64::from(credits),
            have: facts.skill_credits,
        });
    }
    Ok(Planned {
        command: CharacterCommand::TrainSkill { skill, credits },
        name,
        cost: u64::from(credits),
        ranks: 0,
    })
}

fn plan_raise(
    facts: &AdvanceFacts<'_>,
    kind: StatKind,
    id: u32,
    ranks: u32,
) -> Result<Planned, Refusal> {
    let unknown = || Refusal::UnknownStat {
        kind,
        given: id.to_string(),
    };
    /// Which of the table's curves prices the stat.
    enum Curve {
        Attributes,
        Vitals,
        TrainedSkills,
        SpecializedSkills,
    }
    // The stat's name, curve, ranks bought and experience spent.
    let (name, curve, now, spent) = match kind {
        StatKind::Attribute => {
            let attribute = attribute_id_to_kind(id).ok_or_else(unknown)?;
            let s = facts.player.get_attribute(attribute).ok_or_else(unknown)?;
            (attribute_name(attribute), Curve::Attributes, s.ranks, s.xp)
        }
        StatKind::Vital => {
            let (vital, word, _) = VITAL_NAMES
                .iter()
                .find(|(_, _, vital_id)| *vital_id == id)
                .ok_or_else(unknown)?;
            let s = facts.player.get(*vital).ok_or_else(unknown)?;
            (capitalized(word), Curve::Vitals, s.ranks, s.xp)
        }
        StatKind::Skill => {
            let s = facts.player.get_skill(id).ok_or_else(unknown)?;
            let name = skill_name(facts.skills, id);
            let curve = match s.status {
                2 => Curve::TrainedSkills,
                3 => Curve::SpecializedSkills,
                _ => return Err(Refusal::NotTrained(name)),
            };
            (name, curve, s.ranks, s.xp)
        }
    };
    if ranks == 0 {
        return Err(Refusal::NoRanks);
    }
    let curves = facts.curves.ok_or(Refusal::NoExperienceTable)?;
    let curve: &[u32] = match curve {
        Curve::Attributes => &curves.attributes,
        Curve::Vitals => &curves.vitals,
        Curve::TrainedSkills => &curves.trained_skills,
        Curve::SpecializedSkills => &curves.specialized_skills,
    };
    let cost = raise_cost_from_curve(curve, now, spent, ranks);
    if cost == 0 {
        return Err(Refusal::AtMaximum(name));
    }
    if facts.unassigned_xp < cost {
        return Err(Refusal::NotEnoughExperience {
            name,
            cost,
            have: facts.unassigned_xp,
        });
    }
    // A raise past the top of the curve buys up to the top.
    let top = u32::try_from(curve.len().saturating_sub(1)).unwrap_or(u32::MAX);
    let bought = ranks.min(top.saturating_sub(now));
    let command = match kind {
        StatKind::Attribute => CharacterCommand::RaiseAttribute {
            attribute: id,
            xp: cost,
        },
        StatKind::Vital => CharacterCommand::RaiseVital {
            vital: id,
            xp: cost,
        },
        StatKind::Skill => CharacterCommand::RaiseSkill {
            skill: id,
            xp: cost,
        },
    };
    Ok(Planned {
        command,
        name,
        cost,
        ranks: bought,
    })
}

/// What an answered spend changes on its stat: the ranks bought, the
/// experience spent and, for a skill, its training.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StatRecord {
    ranks: u32,
    xp: u32,
    training: u32,
}

/// A spend that went to the server and was not answered yet.
///
/// The server answers a raise with the lower balance and then the stat's
/// new record, a training with the skill's new record and then the lower
/// credits; a spend it refuses it may not answer at all. So the spend is
/// answered when the last of its two updates is in, or, refused, when the
/// balance it draws on next goes up (new experience or credits: the numbers
/// are the server's again).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnansweredSpend {
    command: CharacterCommand,
    name: String,
    /// The stat's record when the spend went out.
    before: Option<StatRecord>,
    /// The balance it draws on, as last seen.
    balance: i128,
    /// The balance fell since the spend went out.
    paid: bool,
}

impl UnansweredSpend {
    /// `planned` goes out with the character's numbers as `facts` has them.
    #[must_use]
    pub fn new(planned: &Planned, facts: &AdvanceFacts<'_>) -> Self {
        Self {
            command: planned.command,
            name: planned.name.clone(),
            before: stat_record(facts, planned.command),
            balance: balance(facts, planned.command),
            paid: false,
        }
    }

    /// The name of the stat it is for.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Follow the character's numbers after a message from the server: true
    /// once the spend is answered. Every message counts, since a balance
    /// that fell and rose again did rise.
    pub fn follow(&mut self, facts: &AdvanceFacts<'_>) -> bool {
        let balance = balance(facts, self.command);
        if balance > self.balance {
            return true;
        }
        self.paid |= balance < self.balance;
        self.balance = balance;
        let changed = stat_record(facts, self.command) != self.before;
        match self.command {
            // The credits follow the skill: until they fall, another
            // training would be priced on the credits this one spent.
            CharacterCommand::TrainSkill { .. } => changed && self.paid,
            _ => changed,
        }
    }
}

/// The balance `command` draws on: credits for training, else unassigned
/// experience.
fn balance(facts: &AdvanceFacts<'_>, command: CharacterCommand) -> i128 {
    match command {
        CharacterCommand::TrainSkill { .. } => facts.skill_credits.into(),
        _ => facts.unassigned_xp.into(),
    }
}

fn stat_record(facts: &AdvanceFacts<'_>, command: CharacterCommand) -> Option<StatRecord> {
    match command {
        CharacterCommand::RaiseAttribute { attribute, .. } => attribute_id_to_kind(attribute)
            .and_then(|kind| facts.player.get_attribute(kind))
            .map(|s| StatRecord {
                ranks: s.ranks,
                xp: s.xp,
                training: 0,
            }),
        CharacterCommand::RaiseVital { vital, .. } => VITAL_NAMES
            .iter()
            .find(|(_, _, id)| *id == vital)
            .and_then(|(kind, _, _)| facts.player.get(*kind))
            .map(|s| StatRecord {
                ranks: s.ranks,
                xp: s.xp,
                training: 0,
            }),
        CharacterCommand::RaiseSkill { skill, .. } | CharacterCommand::TrainSkill { skill, .. } => {
            facts.player.get_skill(skill).map(|s| StatRecord {
                ranks: s.ranks,
                xp: s.xp,
                training: s.status,
            })
        }
    }
}

/// [`resolve`], then [`plan`], for a request by name.
pub fn plan_command(
    facts: &AdvanceFacts<'_>,
    command: &AdvanceCommand,
) -> Result<Planned, Refusal> {
    let advance = match command {
        AdvanceCommand::Train { skill } => Advance::Train {
            skill: resolve(facts, StatKind::Skill, skill)?,
        },
        AdvanceCommand::RaiseAttribute { name, ranks } => Advance::Raise {
            kind: StatKind::Attribute,
            id: resolve(facts, StatKind::Attribute, name)?,
            ranks: *ranks,
        },
        AdvanceCommand::RaiseVital { name, ranks } => Advance::Raise {
            kind: StatKind::Vital,
            id: resolve(facts, StatKind::Vital, name)?,
            ranks: *ranks,
        },
        AdvanceCommand::RaiseSkill { name, ranks } => Advance::Raise {
            kind: StatKind::Skill,
            id: resolve(facts, StatKind::Skill, name)?,
            ranks: *ranks,
        },
    };
    plan(facts, advance)
}
