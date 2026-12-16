//! The character (API group D): who it is, its numbers, its enchantments,
//! spending experience, and its options.

use crate::{wire_enum, wire_record};

wire_record! {
    /// The character in the world ([`crate::Import::CharacterInfo`]).
    pub struct CharacterInfo {
        /// Its object id.
        pub id: u32,
        /// Its name.
        pub name: String,
        /// The world (server) it is on.
        pub world: String,
        /// The account, as the server spells it.
        pub account: String,
        /// Its slot on the character list, -1 when unknown.
        pub character_index: i32,
        /// The population the server reported at login, -1 before.
        pub server_population: i32,
        /// Its level.
        pub level: i32,
        /// Free item slots in the main pack (102 minus what it holds).
        pub main_pack_free_slots: i32,
        /// Summoning mastery.
        pub summoning_mastery: i32,
        /// Health now, at full (enchanted), and at full with no
        /// enchantments.
        pub health: (u32, u32, u32),
        /// Stamina: now, at full, at full unenchanted.
        pub stamina: (u32, u32, u32),
        /// Mana: now, at full, at full unenchanted.
        pub mana: (u32, u32, u32),
        /// The title shown, 0 for none.
        pub current_title_id: u32,
        /// Every title earned: id and name.
        pub titles: Vec<(u32, String)>,
        /// The vitae multiplier (1.0 with no death penalty).
        pub vitae_multiplier: f32,
    }
}

wire_record! {
    /// The character's experience and luminance as the server keeps them
    /// ([`crate::Import::CharacterExperience`],
    /// [`crate::types::Event::ExperienceChanged`]).
    pub struct CharacterExperience {
        /// Every point of experience ever earned; spending does not lower
        /// it.
        pub total: i64,
        /// Experience not yet spent on a stat.
        pub unassigned: i64,
        /// Experience still needed for the next level, measured on the
        /// dats' level curve; `None` at the top of the table (the sheet's
        /// "Infinity!") or with no table. 0 for a moment after a level's
        /// worth lands, until the server sends the new level.
        pub to_next_level: Option<i64>,
        /// Luminance held now.
        pub available_luminance: i64,
        /// The cap on luminance; 0 for a character that cannot earn it yet.
        pub maximum_luminance: i64,
    }
}

wire_enum! {
    /// How far a skill is trained.
    pub enum Training: "training" {
        /// The client has not been told.
        Unknown = 0,
        /// Untrained.
        Untrained = 1,
        /// Trained.
        Trained = 2,
        /// Specialized.
        Specialized = 3,
    }
}

wire_record! {
    /// One skill.
    pub struct Skill {
        /// The skill id.
        pub skill_id: u32,
        /// Its name.
        pub name: String,
        /// Its training.
        pub training: Training,
        /// The level with every bonus and enchantment.
        pub current: u32,
        /// The level before enchantments.
        pub base: u32,
        /// Its icon.
        pub icon_id: u32,
        /// Ranks raised.
        pub ranks: u32,
        /// Experience spent on it.
        pub experience_spent: u64,
    }
}

wire_record! {
    /// One attribute.
    pub struct Attribute {
        /// 0 strength .. 5 self.
        pub kind: i32,
        /// Its name.
        pub name: String,
        /// With enchantments.
        pub current: u32,
        /// Without.
        pub base: u32,
        /// The attribute id (kind + 1).
        pub stat_id: u32,
        /// Ranks raised.
        pub ranks: u32,
        /// Experience spent.
        pub experience_spent: u64,
    }
}

wire_record! {
    /// One vital.
    pub struct Vital {
        /// 0 health, 1 stamina, 2 mana.
        pub kind: i32,
        /// Its name.
        pub name: String,
        /// Now.
        pub current: u32,
        /// At full, with enchantments.
        pub maximum: u32,
        /// The id of its maximum (kind * 2 + 1).
        pub stat_id: u32,
        /// At full, without enchantments.
        pub base: u32,
        /// Ranks raised.
        pub ranks: u32,
        /// Experience spent.
        pub experience_spent: u64,
    }
}

wire_record! {
    /// An enchantment on the character.
    pub struct ActiveEnchantment {
        /// The spell.
        pub spell_id: u32,
        /// Its family (one of a family is in force at a time).
        pub family: u32,
        /// Its rank in the family.
        pub tier: i32,
        /// Seconds left: 0 for a timed one that has run out, infinite
        /// (`f64::INFINITY`) for one that does not run out (an item's spell).
        pub seconds_remaining: f64,
        /// How long the server said it lasts in all, seconds (the
        /// duration it granted, not the spell's base duration): infinite
        /// (`f64::INFINITY`) for one that does not run out (API 1.16).
        /// The time since it was cast is this less `seconds_remaining`.
        since (1, 16) pub duration_seconds: f64,
        /// Who cast it, 0 when the server named no one (API 1.16).
        since (1, 16) pub caster_id: u32,
    }
}

wire_enum! {
    /// What experience or credits are spent on.
    pub enum AdvancementKind: "advancement kind" {
        /// An attribute.
        Attribute = 0,
        /// A vital's maximum.
        Vital = 1,
        /// A trained skill.
        Skill = 2,
        /// Training a skill with credits.
        TrainSkill = 3,
    }
}

/// The largest experience cost one request may spend (32 bits on the
/// wire).
pub const MAX_EXPERIENCE_COST: u64 = u32::MAX as u64;
/// The most skill credits one training request may spend.
pub const MAX_SKILL_CREDITS: u64 = 1_000;

wire_enum! {
    /// The answer to an advancement request.
    pub enum AdvancementStatus: "advancement status" {
        /// Not in the world.
        Unavailable = 0,
        /// The id names no such stat.
        UnknownStat = 1,
        /// The cost is outside the allowed range.
        InvalidCost = 2,
        /// Sent to the server.
        Sent = 3,
        /// The client declined.
        Refused = 4,
    }
}

wire_record! {
    /// Spend on one stat ([`crate::Import::CharacterAdvance`]).
    pub struct AdvancementRequest {
        /// What kind of stat.
        pub kind: AdvancementKind,
        /// The stat id.
        pub stat_id: u32,
        /// Experience (or credits for training).
        pub cost: u64,
    }
}

wire_record! {
    /// The answer to an [`AdvancementRequest`].
    pub struct AdvancementResult {
        /// The verdict.
        pub status: AdvancementStatus,
        /// Why, in words.
        pub notice: Option<String>,
    }
}

wire_enum! {
    /// The verdict on a spend priced by ranks
    /// ([`crate::Import::CharacterAdvancePrice`],
    /// [`crate::Import::CharacterAdvanceRanks`]; API 1.18): the checks the
    /// character window makes before it lights a raise button.
    pub enum RankAdvancementStatus: "rank advancement status" {
        /// Not in the world, or the game files hold no experience table
        /// to price a raise with.
        Unavailable = 0,
        /// The id names no such stat the character has.
        UnknownStat = 1,
        /// Training a skill that is trained already, or that the skill
        /// table gives no training cost.
        NotTrainable = 2,
        /// Raising a skill that is not trained.
        NotTrained = 3,
        /// A raise of no ranks.
        NoRanks = 4,
        /// The stat is at the top of its curve.
        AtMaximum = 5,
        /// The server has not answered the last spend sent this way (by
        /// any plugin or the console): nothing is priced or sent until it
        /// has.
        AwaitingAnswer = 6,
        /// Not enough unassigned experience.
        NotEnoughExperience = 7,
        /// Not enough skill credits.
        NotEnoughCredits = 8,
        /// Priced only: the spend would go out.
        Affordable = 9,
        /// Sent to the server.
        Sent = 10,
        /// The client declined to send it.
        Refused = 11,
    }
}

wire_record! {
    /// Spend on one stat by ranks, priced by the client (API 1.18).
    pub struct RankAdvancement {
        /// What kind of stat: [`AdvancementKind::TrainSkill`] trains an
        /// untrained skill with credits (`ranks` is not read).
        pub kind: AdvancementKind,
        /// The stat id: an attribute 1..=6, a vital by its maximum's id
        /// (1 health, 3 stamina, 5 mana), a skill id.
        pub stat_id: u32,
        /// How many ranks to raise (a raise past the top of the curve
        /// stops there).
        pub ranks: u32,
    }
}

wire_record! {
    /// The answer to a [`RankAdvancement`] (API 1.18).
    pub struct RankAdvancementResult {
        /// The verdict.
        pub status: RankAdvancementStatus,
        /// What it spends (or would): experience, or credits for training;
        /// also given with `NotEnoughExperience` and `NotEnoughCredits`, 0
        /// otherwise.
        pub cost: u64,
        /// The ranks a raise buys (fewer than asked near the top of the
        /// curve); 0 for training and when nothing is bought.
        pub ranks: u32,
        /// The stat's name, when it was found.
        pub name: Option<String>,
        /// Why not, or what was sent, in words.
        pub notice: Option<String>,
    }
}

wire_enum! {
    /// The answer to a character option change.
    pub enum OptionStatus: "option status" {
        /// Not in the world.
        Unavailable = 0,
        /// No option by that name.
        UnknownOption = 1,
        /// Set.
        Accepted = 2,
    }
}

wire_record! {
    /// The answer to a character option change.
    pub struct OptionResult {
        /// The verdict.
        pub status: OptionStatus,
        /// Why, in words.
        pub notice: Option<String>,
    }
}
