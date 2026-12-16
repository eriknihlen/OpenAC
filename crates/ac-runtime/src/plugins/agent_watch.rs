//! What an agent is told beyond the plugin event projection: changes read
//! by comparing the session between passes (level, experience, stats,
//! vitals, inventory, enchantments, contracts, teleports, stuck walks).
//!
//! Nothing here is new game logic. Every reading comes from the owners the
//! `state`, `character`, `inventory` and `contracts` requests read; the
//! watch only remembers the last reading and says what changed, so an agent
//! hears it instead of polling. The thresholds below (when a vital is low,
//! how long before "expiring", how full is nearly full, how long without
//! experience) are the bridge's own reporting choices, not game rules.
//!
//! It runs for as long as the bridge is on, whoever listens, so it reads
//! only the numbers it compares; names and whole records are read when
//! there is something to tell.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use ac_core::items::ClientObjectTable;
use ac_core::items::placement::{empty_item_slots, is_pack};
use ac_core::player::VitalKind;
use ac_core::properties::{PropertyInt, PropertyInt64};
use ac_core::spells::{BUCKET_COOLDOWN, Spellbook};
use ac_host::json::Node;
use ac_plugin::abi::items::InventoryCommandKind;
use ac_plugin::abi::navigation::GoToState;
use ac_plugin::abi::world::Position;

use super::PluginBinding;
use super::character::{ATTRIBUTES, VITALS, training};
use super::navigation::{go_to_state, standing_at};
use crate::agent::{
    EventKind, boolean, integer, name, object, optional, position_json, rounded, snake_name, text,
    walk_members, world_object_json,
};
use crate::world::{ItemChange, WorldChange};

/// How often the quick readings (vitals, level, experience, place, walk)
/// are compared.
const FAST_EVERY: Duration = Duration::from_millis(100);
/// How often the slower readings (stats, inventory, enchantments,
/// contracts) are compared.
const SLOW_EVERY: Duration = Duration::from_secs(1);
/// A vital is told low as it falls below the first fraction of its maximum,
/// and again below the second.
const VITAL_LOW: [f64; 2] = [0.5, 0.25];
/// It counts as out of each again only from this fraction up, so one that
/// hovers about the mark is told once.
const VITAL_OUT: [f64; 2] = [0.6, 0.35];
/// An enchantment is told expiring once it has this many seconds left.
const EXPIRING_SECONDS: f64 = 60.0;
/// An enchantment whose end moved this many seconds further away was cast
/// again.
const REFRESHED_SECONDS: f64 = 1.0;
/// The packs are nearly full at this many free item slots.
const PACK_NEARLY_FULL: i32 = 5;
/// They are told so again only after this many were free.
const PACK_ROOM_AGAIN: i32 = 10;
/// How long the inventory's reading waits for a move the server has not
/// answered. One it never answers must not silence the items for good; what
/// the client shows counts after that.
const UNANSWERED_FOR: Duration = Duration::from_secs(10);
/// How many moves are remembered for the source of an item gained.
const MOVES_KEPT: usize = 256;
/// A walk is reported stuck after replanning this many times.
const STUCK_REPLANS: i32 = 3;
/// In the world this long without the experience total changing is
/// reported (then again after as long again).
const NO_EXPERIENCE_FOR: Duration = Duration::from_secs(10 * 60);

/// A change found: its event kind and body.
pub type Observation = (EventKind, Node);

/// An attribute (0), vital (1) or skill (2) by its id.
type StatKey = (u8, u32);

/// One carried item, as far as a comparison needs it.
#[derive(Debug, Clone, Default)]
struct Held {
    /// Its class; 0 while the server has listed it but not described it.
    class: u32,
    /// How many it is (1 for what does not stack).
    count: i32,
    /// It is of a kind that stacks: one stack is as good as another.
    stacks: bool,
    name: String,
}

/// One casting of a spell on the character.
#[derive(Debug, Clone, Copy)]
struct Cast {
    /// When it ends, session seconds.
    ends: f64,
    /// It was told expiring.
    warned: bool,
}

/// The last readings, per stay in the world. What is `None` has not been
/// read in this stay: its first reading only seeds.
#[derive(Debug, Default)]
pub struct AgentWatch {
    last_fast: Option<Duration>,
    last_slow: Option<Duration>,
    level: Option<i32>,
    /// The total, and when it last rose.
    experience: Option<(i64, Duration)>,
    /// How many of [`VITAL_LOW`] each vital is under.
    vitals: [Option<usize>; 3],
    stats: Option<BTreeMap<StatKey, (u32, u32)>>,
    items: Option<BTreeMap<u32, Held>>,
    /// The item table's revision the items were read at, and when.
    items_read: Option<(u64, Duration)>,
    /// Since when a reading that is due waits for the server.
    items_waiting: Option<Duration>,
    /// Where items were before each move since the items were read: item
    /// and container (0: none), oldest first.
    moved_from: VecDeque<(u32, u32)>,
    /// The packs were told nearly full.
    pack_full: Option<bool>,
    enchantments: Option<BTreeMap<(u32, u32), Cast>>,
    /// Stage, and whether it can be taken.
    contracts: Option<BTreeMap<u32, (u32, bool)>>,
    /// The last place read outside portal space.
    stood_at: Option<Position>,
    between_places: bool,
    /// The walk last told stuck.
    stuck_walk: Option<i64>,
    /// The state of the appraisal question last read.
    appraisal: Option<u64>,
    /// The inventory request last told ended.
    item_request: Option<i64>,
}

impl AgentWatch {
    /// The character left the world: the next stay starts afresh.
    pub fn forget(&mut self) {
        *self = Self::default();
    }

    /// Remembers where moved items were, for the source of an item gained.
    pub fn note_moves(&mut self, changes: &[WorldChange]) {
        for change in changes {
            if let WorldChange::Item(ItemChange::Moved { guid, previous, .. }) = change {
                if self.moved_from.len() >= MOVES_KEPT {
                    self.moved_from.pop_front();
                }
                self.moved_from.push_back((*guid, previous.container_id));
            }
        }
    }

    /// The changes since the last pass, read through `binding` at session
    /// time `now`.
    pub fn observe(&mut self, binding: &mut PluginBinding<'_>, now: Duration) -> Vec<Observation> {
        let mut out = Vec::new();
        if !binding.in_world() {
            self.forget();
            return out;
        }
        let due = |last: Option<Duration>, every| {
            last.is_none_or(|last| now.saturating_sub(last) >= every)
        };
        self.item_request(binding, &mut out);
        if due(self.last_fast, FAST_EVERY) {
            self.last_fast = Some(now);
            self.vitals(binding, &mut out);
            self.progress(binding, now, &mut out);
            self.travel(binding, &mut out);
            self.appraisal(binding, &mut out);
        }
        self.inventory(binding, now, &mut out);
        if due(self.last_slow, SLOW_EVERY) {
            self.last_slow = Some(now);
            self.stats(binding, &mut out);
            self.enchantments(binding, now.as_secs_f64(), &mut out);
            self.contracts(binding, &mut out);
        }
        out
    }

    fn vitals(&mut self, binding: &PluginBinding<'_>, out: &mut Vec<Observation>) {
        let Some(player) = binding.state.world.player() else {
            return;
        };
        let numbers = player.numbers();
        for (known, (kind, vital)) in self.vitals.iter_mut().zip([
            (VitalKind::Health, "health"),
            (VitalKind::Stamina, "stamina"),
            (VitalKind::Mana, "mana"),
        ]) {
            let (Some(now), Some(maximum @ 1..)) =
                (numbers.get(kind), numbers.get_max_approx(kind))
            else {
                continue;
            };
            let fraction = f64::from(now.current) / f64::from(maximum);
            let before = known.unwrap_or(0);
            let under = low_marks(before, fraction);
            if known.replace(under).is_none() || under == before {
                continue;
            }
            let body = object([
                ("vital", text(vital)),
                ("current", integer(now.current)),
                ("max", integer(maximum)),
                ("fraction", rounded(fraction, 3)),
            ]);
            if under > before {
                out.push((EventKind::VitalLow, body));
            } else if under == 0 {
                out.push((EventKind::VitalRecovered, body));
            }
        }
    }

    /// Level and experience.
    fn progress(&mut self, binding: &PluginBinding<'_>, now: Duration, out: &mut Vec<Observation>) {
        let world = &binding.state.world;
        let Some(record) = world.player_guid().and_then(|player| world.item(player)) else {
            return;
        };
        let properties = &record.properties;
        if let Some(level) = properties.ints.get(&PropertyInt::LEVEL.0).copied()
            && let Some(before) = self.level.replace(level)
            && level > before
        {
            out.push((
                EventKind::LevelUp,
                object([("from", integer(before)), ("to", integer(level))]),
            ));
        }
        let int64 = |key: PropertyInt64| properties.int64s.get(&key.0).copied();
        let Some(total) = int64(PropertyInt64::TOTAL_EXPERIENCE) else {
            return;
        };
        let Some((before, since)) = self.experience else {
            self.experience = Some((total, now));
            return;
        };
        if total > before {
            out.push((
                EventKind::ExperienceGained,
                object([
                    ("amount", integer(total - before)),
                    ("total", integer(total)),
                    (
                        "unassigned",
                        optional(int64(PropertyInt64::AVAILABLE_EXPERIENCE), integer),
                    ),
                ]),
            ));
            self.experience = Some((total, now));
            return;
        }
        let without = now.saturating_sub(since);
        self.experience = if without >= NO_EXPERIENCE_FOR {
            out.push((
                EventKind::NoExperience,
                object([("minutes", integer(without.as_secs() / 60))]),
            ));
            Some((total, now))
        } else {
            Some((total, since))
        };
    }

    /// The answer to an inventory request, looked for on every pass: only
    /// the last one is kept, and the next may follow at once.
    fn item_request(&mut self, binding: &PluginBinding<'_>, out: &mut Vec<Observation>) {
        let last = binding.last_inventory_completion();
        if self
            .item_request
            .replace(last.revision)
            .is_none_or(|told| told == last.revision)
            // A purchase or sale: the vendor event tells of it.
            || last.kind == InventoryCommandKind::Unknown
        {
            return;
        }
        out.push((
            EventKind::ItemRequest,
            object([
                ("kind", name(last.kind)),
                ("item", integer(last.source_id)),
                ("refused", boolean(last.refused)),
                ("error", integer(last.weenie_error)),
            ]),
        ));
    }

    /// An appraisal the server answered with a failure: the object stays as
    /// it was, so nothing else would tell the agent that the answer is in.
    fn appraisal(&mut self, binding: &PluginBinding<'_>, out: &mut Vec<Observation>) {
        let question = binding.state.inventory.interaction();
        let revision = question.appraisal_revision();
        if self
            .appraisal
            .replace(revision)
            .is_none_or(|r| r == revision)
        {
            return;
        }
        let answered = question.last_completed_appraisal();
        let failed = binding
            .state
            .world
            .item(answered)
            .is_some_and(|item| item.last_appraisal_unsuccessful);
        if answered != 0 && failed {
            out.push((
                EventKind::ObjectAppraised,
                object([
                    ("id", integer(answered)),
                    (
                        "object",
                        optional(binding.world_object(answered), |o| {
                            world_object_json(&o, None)
                        }),
                    ),
                    ("failed", boolean(true)),
                ]),
            ));
        }
    }

    /// Portal space and the walk.
    fn travel(&mut self, binding: &mut PluginBinding<'_>, out: &mut Vec<Observation>) {
        match standing_at(binding.state) {
            None => self.between_places = true,
            Some(here) => {
                // Arriving in the world is no teleport: nowhere was left.
                if std::mem::take(&mut self.between_places)
                    && let Some(left) = &self.stood_at
                {
                    out.push((
                        EventKind::Teleported,
                        object([("from", position_json(left)), ("to", position_json(&here))]),
                    ));
                }
                self.stood_at = Some(here);
            }
        }
        let walk = binding.state.navigation.report();
        // Not one that portal space ended (its state is then lost): the
        // character is somewhere else, often where the walk was to lead.
        let failed = matches!(
            go_to_state(walk.state),
            GoToState::NoRoute | GoToState::Blocked
        );
        let circling =
            go_to_state(walk.state) == GoToState::Walking && walk.replans >= STUCK_REPLANS;
        if !(failed || circling) || self.stuck_walk == Some(walk.sequence) {
            return;
        }
        let walk = binding.navigation_go_to_report();
        self.stuck_walk = Some(walk.sequence);
        out.push((
            EventKind::Stuck,
            object(std::iter::once(("walk", integer(walk.sequence))).chain(walk_members(&walk))),
        ));
    }

    fn stats(&mut self, binding: &PluginBinding<'_>, out: &mut Vec<Observation>) {
        let Some(player) = binding.state.world.player() else {
            return;
        };
        let numbers = player.numbers();
        let attributes = ATTRIBUTES.iter().filter_map(|(kind, _)| {
            Some(((0, kind.id()), (numbers.get_attribute(*kind)?.current(), 0)))
        });
        let vitals = (1u32..).step_by(2).zip(&VITALS);
        let vitals = vitals.filter_map(|(id, (kind, _))| {
            Some(((1, id), (numbers.get_base_max_approx(*kind)?, 0)))
        });
        let skills = numbers
            .skills()
            .iter()
            .map(|(id, skill)| ((2, *id), (skill.current_level(), skill.status)));
        let stats: BTreeMap<StatKey, (u32, u32)> = attributes.chain(vitals).chain(skills).collect();
        let Some(before) = self.stats.replace(stats) else {
            return;
        };
        for (key, (base, status)) in self.stats.iter().flatten() {
            let Some((base_before, status_before)) = before.get(key) else {
                continue;
            };
            if base <= base_before && status == status_before {
                continue;
            }
            let (kind, id) = *key;
            let stat = match kind {
                0 => ATTRIBUTES
                    .iter()
                    .find(|(k, _)| k.id() == id)
                    .map_or_else(String::new, |(_, name)| (*name).to_owned()),
                1 => VITALS[id as usize / 2].1.to_owned(),
                _ => binding.skill_name(id),
            };
            if status != status_before {
                let told = |status: &u32| text(&snake_name(training(*status)));
                out.push((
                    EventKind::SkillTrained,
                    object([
                        ("id", integer(id)),
                        ("name", text(&stat)),
                        ("from", told(status_before)),
                        ("to", told(status)),
                    ]),
                ));
            }
            if base > base_before {
                let kind = ["attribute", "vital", "skill"][usize::from(kind)];
                out.push((
                    EventKind::StatRaised,
                    object([
                        ("kind", text(kind)),
                        ("id", integer(id)),
                        ("name", text(&stat)),
                        ("from", integer(*base_before)),
                        ("to", integer(*base)),
                    ]),
                ));
            }
        }
    }

    /// What the character carries and wears, and the room left. Read only
    /// after something changed, once the server has listed every pack and
    /// no move waits for its answer: until then an item missing here may
    /// well be the character's. It waits [`UNANSWERED_FOR`] at most, but the
    /// first reading always waits for the lists: what they bring later would
    /// look gained.
    fn inventory(
        &mut self,
        binding: &PluginBinding<'_>,
        now: Duration,
        out: &mut Vec<Observation>,
    ) {
        let items = binding.state.world.items();
        let revision = items.mutation_revision();
        if self
            .items_read
            .is_some_and(|(read, when)| read == revision || now.saturating_sub(when) < SLOW_EVERY)
        {
            return;
        }
        if binding.items_inventory_complete() {
            self.items_waiting = None;
        } else {
            let since = *self.items_waiting.get_or_insert(now);
            let listed = self.items.is_some()
                || binding
                    .state
                    .world
                    .player_guid()
                    .is_some_and(|player| items.has_listed_inventory(player));
            if !listed || now.saturating_sub(since) < UNANSWERED_FOR {
                return;
            }
        }
        self.items_read = Some((revision, now));
        let mut before = self.items.take();
        let mut held = BTreeMap::new();
        binding.for_each_carried(|item, _| {
            let id = item.object_id();
            let known = before.as_mut().and_then(|b| b.get_mut(&id));
            let class = item.weenie_class_id;
            if class == 0 {
                // Not described yet. One that is new is told when it is.
                if let Some(known) = known {
                    held.insert(id, known.clone());
                } else if before.is_none() {
                    held.insert(id, Held::default());
                }
                return;
            }
            let count = item.stack_size.max(1);
            let stacks = item.stack_size_max > 1;
            let mut name = String::new();
            if let Some(known) = known {
                if known.class == 0 {
                    // Known by its id alone until now: no change.
                    *known = Held {
                        class,
                        count,
                        stacks,
                        name: item.name.clone(),
                    };
                }
                name.clone_from(&known.name);
            }
            if name.is_empty() {
                name.clone_from(&item.name);
            }
            let now = Held {
                class,
                count,
                stacks,
                name,
            };
            held.insert(id, now);
        });
        let moved_from = std::mem::take(&mut self.moved_from);
        if let Some(before) = &before {
            let source = |id: u32| {
                // The last place it was that is not the character's own.
                let own =
                    |c: u32| Some(c) == binding.state.world.player_guid() || held.contains_key(&c);
                let last = moved_from.iter().rev().find(|(i, c)| *i == id && !own(*c));
                last.map(|(_, container)| *container).filter(|c| *c != 0)
            };
            count_changes(before, &held, source, out);
        }
        self.items = Some(held);

        let Some((free, capacity)) = binding
            .state
            .world
            .player_guid()
            .and_then(|player| room(items, player))
        else {
            return;
        };
        let full_before = self.pack_full;
        let full = if full_before == Some(true) {
            free <= PACK_ROOM_AGAIN
        } else {
            free <= PACK_NEARLY_FULL
        };
        self.pack_full = Some(full);
        if full && full_before == Some(false) {
            out.push((
                EventKind::PackNearlyFull,
                object([("free", integer(free)), ("capacity", integer(capacity))]),
            ));
        }
    }

    fn enchantments(&mut self, binding: &PluginBinding<'_>, now: f64, out: &mut Vec<Observation>) {
        let Some(book) = binding.state.world.spellbook() else {
            return;
        };
        let active = castings(book);
        let named = |spell: u32| book.try_get_metadata(spell);
        let body = |spell: u32, caster: u32, ends: f64| {
            let meta = named(spell);
            object([
                ("spell", integer(spell)),
                ("name", optional(meta.map(|m| m.name.as_str()), text)),
                ("family", integer(meta.map_or(0, |m| m.family))),
                ("tier", integer(meta.map_or(0, |m| m.generation))),
                ("seconds_remaining", rounded((ends - now).max(0.0), 1)),
                ("caster", integer(caster)),
            ])
        };
        let before = self.enchantments.take();
        let mut casts = BTreeMap::new();
        for (&(spell, caster), &(ends, lasts)) in &active {
            let mut warned = false;
            if let Some(before) = &before {
                match before.get(&(spell, caster)) {
                    None => out.push((EventKind::EnchantmentGained, body(spell, caster, ends))),
                    Some(cast) if ends > cast.ends + REFRESHED_SECONDS => {
                        out.push((EventKind::EnchantmentRefreshed, body(spell, caster, ends)));
                    }
                    Some(cast) => warned = cast.warned,
                }
                if !warned && lasts > EXPIRING_SECONDS && ends - now <= EXPIRING_SECONDS {
                    warned = true;
                    out.push((EventKind::EnchantmentExpiring, body(spell, caster, ends)));
                }
            }
            casts.insert((spell, caster), Cast { ends, warned });
        }
        for &(spell, caster) in before.iter().flat_map(BTreeMap::keys) {
            if !casts.contains_key(&(spell, caster)) {
                out.push((
                    EventKind::EnchantmentLost,
                    object([
                        ("spell", integer(spell)),
                        (
                            "name",
                            optional(named(spell).map(|m| m.name.as_str()), text),
                        ),
                        ("caster", integer(caster)),
                    ]),
                ));
            }
        }
        self.enchantments = Some(casts);
    }

    /// Contracts by their stage, and by whether they can be taken again:
    /// the status text counts down every second and says nothing new.
    fn contracts(&mut self, binding: &PluginBinding<'_>, out: &mut Vec<Observation>) {
        let communication = &binding.state.communication;
        let contracts: BTreeMap<u32, (u32, bool)> = communication
            .contract_standings(binding.wall_unix_ms)
            .into_iter()
            .map(|(id, stage, available)| (id, (stage, available)))
            .collect();
        let Some(before) = self.contracts.replace(contracts.clone()) else {
            return;
        };
        let ids: BTreeSet<u32> = contracts.keys().chain(before.keys()).copied().collect();
        for id in ids {
            let (was, is) = (before.get(&id), contracts.get(&id));
            let moved_on = was.map(|w| w.0) != is.map(|i| i.0);
            let opened = is.is_some_and(|i| i.1) && was.is_some_and(|w| !w.1);
            if !moved_on && !opened {
                continue;
            }
            let summary = communication
                .contract_summaries(binding.wall_unix_ms)
                .into_iter()
                .find(|c| c.contract_id == id);
            out.push((
                EventKind::ContractChanged,
                object([
                    ("id", integer(id)),
                    ("name", text(&communication.contract_name(id))),
                    ("stage", optional(is.map(|i| i.0), integer)),
                    ("from_stage", optional(was.map(|w| w.0), integer)),
                    (
                        "status",
                        text(summary.as_ref().map_or("removed", |c| &c.progress)),
                    ),
                ]),
            ));
        }
    }
}

/// The castings on the character by spell and caster: when each ends, in
/// session seconds, and how long it lasts in all (both infinite for one
/// that does not run out). Cooldowns are kept in the same list but are no
/// enchantments. Of several layers of one casting the one that lasts
/// longest counts.
pub(super) fn castings(book: &Spellbook) -> BTreeMap<(u32, u32), (f64, f64)> {
    let mut active = BTreeMap::new();
    for record in book.active_enchantments() {
        if record.bucket == BUCKET_COOLDOWN {
            continue;
        }
        let (ends, lasts) = if record.duration < 0.0 {
            (f64::INFINITY, f64::INFINITY)
        } else {
            (record.start_time + record.duration, record.duration)
        };
        let longest = active
            .entry((record.spell_id, record.caster_guid))
            .or_insert((ends, lasts));
        if ends > longest.0 {
            *longest = (ends, lasts);
        }
    }
    active
}

/// How many of [`VITAL_LOW`] a vital at `fraction` is under, when it was
/// under `before` of them.
fn low_marks(before: usize, fraction: f64) -> usize {
    VITAL_LOW
        .iter()
        .zip(VITAL_OUT)
        .enumerate()
        .filter(|(mark, (low, out))| fraction < if before > *mark { *out } else { **low })
        .count()
}

/// Tells what the character has more or fewer of. An item that does not
/// stack is itself and no other, so those are told by their ids. Stacks are
/// counted by item class, as splitting one and joining two make and end
/// objects while the character has as many as before.
fn count_changes(
    before: &BTreeMap<u32, Held>,
    held: &BTreeMap<u32, Held>,
    source: impl Fn(u32) -> Option<u32>,
    out: &mut Vec<Observation>,
) {
    let members = |id: u32, item: &Held| {
        vec![
            ("id", integer(id)),
            ("name", text(&item.name)),
            ("wcid", integer(item.class)),
            ("stack", integer(item.count)),
        ]
    };
    let lost = |id, item: &Held| (EventKind::ItemLost, object(members(id, item)));
    let gained = |id, item: &Held| {
        let from = ("from_container", optional(source(id), integer));
        let members = members(id, item).into_iter().chain([from]);
        (EventKind::ItemGained, object(members))
    };
    let single = |(_, item): &(&u32, &Held)| !item.stacks;
    for (id, item) in before.iter().filter(single) {
        if !held.contains_key(id) {
            out.push(lost(*id, item));
        }
    }
    for (id, item) in held.iter().filter(single) {
        if !before.contains_key(id) {
            out.push(gained(*id, item));
        }
    }

    let mut totals: BTreeMap<u32, (i64, i64)> = BTreeMap::new();
    for item in before.values().filter(|item| item.stacks) {
        totals.entry(item.class).or_default().0 += i64::from(item.count);
    }
    for item in held.values().filter(|item| item.stacks) {
        totals.entry(item.class).or_default().1 += i64::from(item.count);
    }
    for (class, (from, to)) in totals {
        if from == to {
            continue;
        }
        let more = to > from;
        let (here, gone) = if more { (held, before) } else { (before, held) };
        // The stacks that came (or went), as far as they account for the
        // difference: one split off another came too, but made nothing
        // more. One known to come from elsewhere is surely none of those.
        let mut stacks: Vec<(u32, &Held)> = here
            .iter()
            .filter(|(id, item)| item.stacks && item.class == class && !gone.contains_key(*id))
            .map(|(id, item)| (*id, item))
            .collect();
        stacks.sort_by_key(|(id, item)| {
            (Reverse(more && source(*id).is_some()), Reverse(item.count))
        });
        let mut left = (to - from).abs();
        for (id, item) in stacks {
            let count = i64::from(item.count);
            if count <= left {
                left -= count;
                out.push(if more {
                    gained(id, item)
                } else {
                    lost(id, item)
                });
            }
        }
        if left > 0 {
            // The rest came to stacks the character had, or left them.
            let from = if more { to - left } else { to + left };
            let name = here
                .values()
                .find(|item| item.class == class)
                .map_or("", |item| &item.name);
            out.push((
                EventKind::ItemCountChanged,
                object([
                    ("name", text(name)),
                    ("wcid", integer(class)),
                    ("from", integer(from)),
                    ("to", integer(to)),
                ]),
            ));
        }
    }
}

/// The free item slots and all item slots of the main pack and the packs in
/// it; none when the main pack's size is not known, or one takes any number.
fn room(items: &ClientObjectTable, player: u32) -> Option<(i32, i32)> {
    let mut packs = vec![player];
    packs.extend(items.get_contents(player).iter().copied().filter(|id| {
        items
            .get(*id)
            .is_some_and(|item| is_pack(item) && item.items_capacity != 0)
    }));
    let mut sum = (0, 0);
    for pack in packs {
        let capacity = items.get(pack)?.items_capacity;
        if capacity <= 0 {
            return None;
        }
        sum.0 += empty_item_slots(items, pack).max(0);
        sum.1 += capacity;
    }
    Some(sum)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_moves_remembered_are_the_last_few() {
        let mut watch = AgentWatch::default();
        let moves: Vec<WorldChange> = (1..=10_000)
            .map(|guid| {
                let placed = ac_core::items::ClientObjectPlacement::in_container;
                WorldChange::Item(ItemChange::Moved {
                    guid,
                    previous: placed(7, 0),
                    current: placed(8, 0),
                    origin: ac_core::items::MoveOrigin::AuthoritativeResponse,
                })
            })
            .collect();
        watch.note_moves(&moves);
        assert_eq!(watch.moved_from.len(), MOVES_KEPT);
        assert_eq!(watch.moved_from.back(), Some(&(10_000, 7)));
    }
}
