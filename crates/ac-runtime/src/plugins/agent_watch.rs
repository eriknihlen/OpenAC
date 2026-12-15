//! What an agent is told beyond the plugin event projection: changes read
//! by comparing the session between passes (level, experience, stats,
//! vitals, inventory, enchantments, contracts, teleports, stuck walks).
//!
//! Nothing here is new game logic. Every reading comes from the same
//! [`PluginBinding`] functions the `state`, `character`, `inventory` and
//! `contracts` requests answer with; the watch only remembers the last
//! reading and says what changed, so an agent hears it instead of polling.
//! The thresholds below (vital bands, how long before "expiring", how long
//! without experience) are the bridge's own reporting choices, not game
//! rules.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use ac_host::json::Node;
use ac_plugin::abi::navigation::GoToState;

use super::PluginBinding;
use crate::agent::{integer, name, number, number32, object, optional, position_json, text};

/// How often the slower readings (stats, inventory, enchantments,
/// contracts) are compared.
const SLOW_EVERY: Duration = Duration::from_secs(1);
/// A vital is reported low below these fractions of its maximum (half,
/// then a quarter), and recovered at or above the first.
const VITAL_BANDS: [f64; 2] = [0.5, 0.25];
/// An enchantment is reported expiring once when it has this little left.
const EXPIRING_SECONDS: f64 = 60.0;
/// A walk is reported stuck after replanning this many times.
const STUCK_REPLANS: i32 = 3;
/// In the world this long without the experience total changing is
/// reported (then again after as long again).
const NO_EXPERIENCE_FOR: Duration = Duration::from_secs(10 * 60);

/// A change found: its event kind and body.
pub type Observation = (&'static str, Node);

/// The last readings, per stay in the world.
#[derive(Debug, Default)]
pub struct AgentWatch {
    /// Readings were taken in this stay (the first reading only seeds).
    seeded: bool,
    last_slow: Option<Duration>,
    level: Option<i32>,
    experience: Option<i64>,
    experience_since: Option<Duration>,
    /// Vital id (health 1, stamina 2, mana 3 as the `character` request
    /// numbers them here) → its band (0 fine, 1 below half, 2 below a
    /// quarter).
    vital_bands: [usize; 3],
    stats: BTreeMap<(u8, u32), (String, u32, String)>,
    items: BTreeMap<u32, (String, i32)>,
    enchantments: BTreeMap<(u32, u32), bool>,
    contracts: BTreeMap<u32, (String, u32, String)>,
    portal_from: Option<Node>,
    was_in_portal_space: bool,
    stuck_walk: Option<i64>,
    /// The last walk an end was told for, and the walk seen when the stay
    /// began (whose end, if any, came before the agent watched).
    ended_walk: Option<i64>,
}

impl AgentWatch {
    /// The character left the world: the next stay starts afresh.
    pub fn forget(&mut self) {
        *self = Self::default();
    }

    /// The changes since the last pass, read through `binding` at session
    /// time `now`.
    pub fn observe(&mut self, binding: &mut PluginBinding<'_>, now: Duration) -> Vec<Observation> {
        let mut out = Vec::new();
        if !binding.in_world() {
            if self.seeded {
                self.forget();
            }
            return out;
        }
        self.fast(binding, now, &mut out);
        let slow_due = self
            .last_slow
            .is_none_or(|last| now.saturating_sub(last) >= SLOW_EVERY);
        if slow_due {
            self.last_slow = Some(now);
            self.slow(binding, &mut out);
            self.seeded = true;
        }
        out
    }

    /// Every pass: vitals, level, experience, portal space and the walk.
    fn fast(&mut self, binding: &mut PluginBinding<'_>, now: Duration, out: &mut Vec<Observation>) {
        let seeded = self.seeded;
        if let Some(info) = binding.character_info() {
            if let Some(before) = self.level
                && info.level > before
                && seeded
            {
                out.push((
                    "level_up",
                    object([("from", integer(before)), ("to", integer(info.level))]),
                ));
            }
            self.level = Some(info.level);
            for (index, (vital, (current, maximum, _))) in [
                ("health", info.health),
                ("stamina", info.stamina),
                ("mana", info.mana),
            ]
            .into_iter()
            .enumerate()
            {
                if maximum == 0 {
                    continue;
                }
                let fraction = f64::from(current) / f64::from(maximum);
                let band = VITAL_BANDS.iter().filter(|b| fraction < **b).count();
                let before = self.vital_bands[index];
                self.vital_bands[index] = band;
                if !seeded || band == before {
                    continue;
                }
                let body = object([
                    ("vital", text(vital)),
                    ("current", integer(current)),
                    ("max", integer(maximum)),
                    ("fraction", number(fraction)),
                ]);
                if band > before {
                    out.push(("vital_low", body));
                } else if band == 0 {
                    out.push(("vital_recovered", body));
                }
            }
        }
        if let Some(x) = super::character::experience(binding.state) {
            match self.experience {
                Some(before) if x.total > before => {
                    if seeded {
                        out.push((
                            "experience_gained",
                            object([
                                ("amount", integer(x.total - before)),
                                ("total", integer(x.total)),
                                ("unassigned", integer(x.unassigned)),
                            ]),
                        ));
                    }
                    self.experience_since = Some(now);
                }
                None => self.experience_since = Some(now),
                _ => {}
            }
            self.experience = Some(x.total);
            if let Some(since) = self.experience_since
                && now.saturating_sub(since) >= NO_EXPERIENCE_FOR
            {
                out.push((
                    "no_experience",
                    object([("minutes", integer(now.saturating_sub(since).as_secs() / 60))]),
                ));
                self.experience_since = Some(now);
            }
        }
        let snapshot = binding.navigation_snapshot();
        if snapshot.is_available {
            if snapshot.is_portal_space && !self.was_in_portal_space {
                // The place left is the last one read before portal space.
                self.was_in_portal_space = true;
            } else if !snapshot.is_portal_space {
                let here = position_json(&snapshot.position);
                if self.was_in_portal_space {
                    out.push((
                        "teleported",
                        object([
                            ("from", optional(self.portal_from.take(), |n| n)),
                            ("to", here.clone()),
                        ]),
                    ));
                    self.was_in_portal_space = false;
                }
                self.portal_from = Some(here);
            }
        }
        let walk = binding.navigation_go_to_report();
        let ended = matches!(
            walk.state,
            GoToState::Arrived
                | GoToState::ArrivedWithoutSight
                | GoToState::NoRoute
                | GoToState::Blocked
                | GoToState::Lost
                | GoToState::Stopped
                | GoToState::Interrupted
        );
        if !seeded {
            self.ended_walk = Some(walk.sequence);
        } else if ended && self.ended_walk != Some(walk.sequence) {
            self.ended_walk = Some(walk.sequence);
            out.push((
                "walk",
                object([
                    ("walk", integer(walk.sequence)),
                    ("state", name(walk.state)),
                    ("id", integer(walk.object_id)),
                    ("remaining", number32(walk.remaining_meters)),
                    ("reason", optional(walk.reason.as_deref(), text)),
                    ("owner", optional(walk.owner.as_deref(), text)),
                ]),
            ));
        }
        let failed = matches!(
            walk.state,
            GoToState::NoRoute | GoToState::Blocked | GoToState::Lost
        );
        let stuck = failed || (walk.state == GoToState::Walking && walk.replans >= STUCK_REPLANS);
        if stuck && self.stuck_walk != Some(walk.sequence) {
            self.stuck_walk = Some(walk.sequence);
            out.push((
                "stuck",
                object([
                    ("walk", integer(walk.sequence)),
                    ("state", name(walk.state)),
                    ("replans", integer(walk.replans)),
                    ("reason", optional(walk.reason.as_deref(), text)),
                    ("blocked_by", integer(walk.blocked_by_object_id)),
                    ("remaining", number32(walk.remaining_meters)),
                    ("owner", optional(walk.owner.as_deref(), text)),
                ]),
            ));
        }
    }

    /// Once a second: stats, inventory, enchantments and contracts.
    fn slow(&mut self, binding: &mut PluginBinding<'_>, out: &mut Vec<Observation>) {
        let seeded = self.seeded;
        let mut stats = BTreeMap::new();
        for a in binding.character_attributes() {
            stats.insert((0, a.stat_id), (a.name, a.base, String::new()));
        }
        for v in binding.character_vitals() {
            stats.insert((1, v.stat_id), (v.name, v.base, String::new()));
        }
        for s in binding.character_skills() {
            let training = crate::agent::snake_name(s.training);
            stats.insert((2, s.skill_id), (s.name, s.base, training));
        }
        if seeded && !stats.is_empty() && !self.stats.is_empty() {
            for (key, (stat, base, training)) in &stats {
                let Some((_, before, trained_before)) = self.stats.get(key) else {
                    continue;
                };
                let kind = ["attribute", "vital", "skill"][usize::from(key.0)];
                if training != trained_before {
                    out.push((
                        "skill_trained",
                        object([
                            ("id", integer(key.1)),
                            ("name", text(stat)),
                            ("from", text(trained_before)),
                            ("to", text(training)),
                        ]),
                    ));
                }
                if base > before {
                    out.push((
                        "stat_raised",
                        object([
                            ("kind", text(kind)),
                            ("id", integer(key.1)),
                            ("name", text(stat)),
                            ("from", integer(*before)),
                            ("to", integer(*base)),
                        ]),
                    ));
                }
            }
        }
        if !stats.is_empty() {
            self.stats = stats;
        }

        let container = binding.world_open_container();
        let items: BTreeMap<u32, (String, i32)> = binding
            .items_owned()
            .into_iter()
            .map(|i| (i.object_id, (i.name, i.stack_size)))
            .collect();
        if seeded {
            for (id, (item, stack)) in &items {
                if !self.items.contains_key(id) {
                    out.push((
                        "item_gained",
                        object([
                            ("id", integer(*id)),
                            ("name", text(item)),
                            ("stack", integer(*stack)),
                            (
                                "from_container",
                                optional((container != 0).then_some(container), integer),
                            ),
                        ]),
                    ));
                }
            }
            for (id, (item, stack)) in &self.items {
                if !items.contains_key(id) {
                    out.push((
                        "item_lost",
                        object([
                            ("id", integer(*id)),
                            ("name", text(item)),
                            ("stack", integer(*stack)),
                        ]),
                    ));
                }
            }
        }
        self.items = items;

        let mut enchantments = BTreeMap::new();
        for e in binding.character_all_enchantments() {
            let key = (e.spell_id, e.caster_id);
            let expiring =
                e.seconds_remaining.is_finite() && e.seconds_remaining <= EXPIRING_SECONDS;
            let told = self.enchantments.get(&key).copied();
            let spell = binding.spells_get(e.spell_id).map(|s| s.name);
            let body = || {
                object([
                    ("spell", integer(e.spell_id)),
                    ("name", optional(spell.as_deref(), text)),
                    ("family", integer(e.family)),
                    ("tier", integer(e.tier)),
                    ("seconds_remaining", number(e.seconds_remaining)),
                    ("caster", integer(e.caster_id)),
                ])
            };
            if seeded && told.is_none() {
                out.push(("enchantment_gained", body()));
            }
            if seeded && expiring && told != Some(true) {
                out.push(("enchantment_expiring", body()));
            }
            enchantments.insert(key, expiring || told == Some(true));
        }
        if seeded {
            for (spell, caster) in self.enchantments.keys() {
                if !enchantments.contains_key(&(*spell, *caster)) {
                    out.push((
                        "enchantment_lost",
                        object([("spell", integer(*spell)), ("caster", integer(*caster))]),
                    ));
                }
            }
        }
        self.enchantments = enchantments;

        let contracts: BTreeMap<u32, (String, u32, String)> = binding
            .world_contracts()
            .into_iter()
            .map(|c| (c.contract_id, (c.name, c.stage, c.status)))
            .collect();
        if seeded {
            let ids: BTreeSet<u32> = contracts
                .keys()
                .chain(self.contracts.keys())
                .copied()
                .collect();
            for id in ids {
                let before = self.contracts.get(&id);
                let after = contracts.get(&id);
                if before == after {
                    continue;
                }
                let (contract, _, status) = after.or(before).cloned().unwrap_or_default();
                out.push((
                    "contract_changed",
                    object([
                        ("id", integer(id)),
                        ("name", text(&contract)),
                        ("stage", optional(after.map(|a| a.1), integer)),
                        ("from_stage", optional(before.map(|b| b.1), integer)),
                        (
                            "status",
                            text(if after.is_some() { &status } else { "removed" }),
                        ),
                    ]),
                ));
            }
        }
        self.contracts = contracts;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vital_bands_are_half_then_a_quarter() {
        let band = |fraction: f64| VITAL_BANDS.iter().filter(|b| fraction < **b).count();
        assert_eq!(band(1.0), 0);
        assert_eq!(band(0.5), 0);
        assert_eq!(band(0.49), 1);
        assert_eq!(band(0.25), 1);
        assert_eq!(band(0.1), 2);
    }
}
