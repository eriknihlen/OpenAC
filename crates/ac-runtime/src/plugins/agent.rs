//! The agent bridge's requests, answered on the session thread through the
//! plugin API's own functions ([`PluginBinding`]): an agent reads what a
//! plugin reads and acts through the same checks, so a busy item is busy
//! and a refusal is the same refusal. Walks are held under
//! [`AGENT_OWNER`], beside the plugins' own.

use std::fmt::Debug;

use ac_plugin::abi::combat::{AttackRequest, CombatTarget};
use ac_plugin::abi::items::{
    EquipRequest, InventoryItem, ItemAmount, LootContainer, PickupRequest,
};
use ac_plugin::abi::magic::{CastRequest, SpellInfo};
use ac_plugin::abi::navigation::{GoToPlace, NavigationStatus};
use ac_plugin::abi::world::Position;
use ac_plugin::abi::{API_CURRENT, Event};

use super::{PluginBinding, Ran};
use crate::agent::{
    AGENT_OWNER, AgentError, AgentFeed, AgentReply, AgentRequest, GoToTarget, ObjectQuery,
    SpellRef, array, boolean, codes, integer, name, null, number32, object, optional,
    position_json, text, world_object_json,
};
use crate::session::SessionCommand;
use ac_host::json::Node;

/// The status names that mean a request was taken (started, sent, or
/// already so).
const TAKEN: &[&str] = &[
    "started",
    "completed",
    "sent",
    "accepted",
    "already_equipped",
    "already_ready",
    "already_accepted",
    "mode_change_sent",
];

/// How an action went: `ok`, the status as the plugin API names it, and
/// the owner's words when it said why.
fn outcome<S: Debug>(status: S, notice: Option<&str>) -> Node {
    verdict(&crate::agent::snake_name(status), notice)
}

/// [`outcome`] for a status named here (snake case).
fn verdict(status: &str, notice: Option<&str>) -> Node {
    object([
        ("ok", boolean(TAKEN.contains(&status))),
        ("status", text(status)),
        ("notice", optional(notice, text)),
    ])
}

/// How a command the binding ran went.
fn ran(ran: &Ran) -> Node {
    match ran {
        Ran::Done => verdict("sent", None),
        Ran::Refused(why) => verdict("refused", Some(why)),
        Ran::NoConnection => verdict("unavailable", None),
    }
}

/// A yes or no from an owner that answers only that.
fn yes(taken: bool) -> Node {
    verdict(if taken { "sent" } else { "refused" }, None)
}

/// Answers `request` through `binding`.
pub fn serve(binding: &mut PluginBinding<'_>, request: AgentRequest) -> AgentReply {
    Ok(match request {
        AgentRequest::State => state(binding),
        AgentRequest::Character => character(binding),
        AgentRequest::Objects(query) => objects(binding, &query),
        AgentRequest::Object(id) => {
            let distance = distance_to(binding, id);
            optional(binding.world_object(id), |o| {
                world_object_json(&o, distance)
            })
        }
        AgentRequest::Inventory => array(binding.items_owned().iter().map(item_json)),
        AgentRequest::Spells(list) => array(binding.spells_known(list).iter().map(spell_json)),
        AgentRequest::Hostiles(maximum) => array(
            binding
                .combat_hostile_targets(maximum)
                .iter()
                .map(hostile_json),
        ),
        AgentRequest::Corpses(maximum) => {
            array(binding.loot_corpses(maximum).iter().map(corpse_json))
        }
        AgentRequest::LootContents => array(binding.loot_contents().iter().map(item_json)),
        AgentRequest::Vendor => vendor(binding),
        AgentRequest::Trade => trade(binding),
        AgentRequest::Contracts => array(binding.world_contracts().iter().map(|c| {
            object([
                ("id", integer(c.contract_id)),
                ("name", text(&c.name)),
                ("stage", integer(c.stage)),
                ("progress", integer(c.progress)),
                ("status", text(&c.status)),
                ("description", text(&c.description)),
            ])
        })),
        AgentRequest::Select(id) => yes(binding.selection_select(id)),
        AgentRequest::Use { object, target } => use_object(binding, object, target),
        AgentRequest::PickUp { object, main_pack } => {
            let r = binding.loot_pickup(PickupRequest {
                object_id: object,
                main_pack,
            });
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::Give {
            item,
            target,
            amount,
        } => {
            let r = binding.items_give(ItemAmount {
                object_id: item,
                target_id: target,
                amount,
            });
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::Drop { item, amount } => {
            let r = binding.items_drop(ItemAmount {
                object_id: item,
                target_id: 0,
                amount,
            });
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::Equip { item, location } => {
            let r = binding.equipment_equip(EquipRequest {
                object_id: item,
                location,
            });
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::LootOpen(id) => {
            let r = binding.loot_open(id);
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::LootClose(id) => {
            let r = binding.loot_close(id);
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::CombatMode(mode) => {
            let r = binding.combat_enter_mode(mode);
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::Attack {
            target,
            height,
            power,
        } => {
            let r = binding.combat_begin_attack(AttackRequest {
                target_id: target,
                height,
                power,
            });
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::StopAttack => {
            let r = binding.combat_abort_attack();
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::Cast { spell, target } => return cast(binding, &spell, target),
        AgentRequest::GoTo { target, arrival } => {
            let status = match target {
                GoToTarget::Object(id) => binding.navigation_go_to(AGENT_OWNER, (id, arrival)),
                GoToTarget::Place {
                    cell_id,
                    east_west,
                    north_south,
                    elevation,
                } => binding.navigation_go_to_place(
                    AGENT_OWNER,
                    &GoToPlace {
                        position: Position {
                            cell_id,
                            east_west,
                            north_south,
                            elevation,
                            ..Position::default()
                        },
                        arrival_meters: arrival,
                    },
                ),
            };
            outcome(status, None)
        }
        AgentRequest::Follow { player, distance } => outcome(
            binding.navigation_follow(AGENT_OWNER, (player, distance)),
            None,
        ),
        AgentRequest::Stop => {
            // The walk ends, then every move as the stop key ends them; the
            // agent's hold on navigation is let go so the plugins' walks
            // are not held behind it.
            let walk = binding.navigation_stop_go_to(AGENT_OWNER);
            let moves = binding.navigation_stop_moving(AGENT_OWNER, API_CURRENT, None);
            binding.navigation_release(AGENT_OWNER);
            let taken = |s: NavigationStatus| s == NavigationStatus::Accepted;
            outcome(
                if taken(walk) || taken(moves) {
                    NavigationStatus::Accepted
                } else {
                    moves
                },
                None,
            )
        }
        AgentRequest::Face(heading) => outcome(binding.navigation_face(AGENT_OWNER, heading), None),
        AgentRequest::Recall(kind) => {
            let r = binding.recall_go(kind);
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::Answer { accept, context } => {
            let Some(open) = binding.dialog_open() else {
                return Ok(verdict("unavailable", Some("no question is open")));
            };
            if context.is_some_and(|c| c != open.context_id) {
                return Ok(verdict(
                    "refused",
                    Some("the open question is not the one named"),
                ));
            }
            yes(binding.dialog_answer((open.context_id, accept)))
        }
        AgentRequest::Buy(items) => return buy(binding, &items),
        AgentRequest::Sell(items) => return sell(binding, &items),
        AgentRequest::TradeOpen(id) => {
            let r = binding.trade_open(id);
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::TradeAdd(id) => {
            let r = binding.trade_add(id);
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::TradeAccept => {
            let r = binding.trade_accept();
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::TradeDecline => {
            let r = binding.trade_decline();
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::TradeEnd => {
            let r = binding.trade_end();
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::Say(words) => ran(&binding.run(SessionCommand::Say(words))),
        AgentRequest::Tell { target, text } => yes(binding.chat_tell_object(target, &text)),
        AgentRequest::Command(line) => ran(&binding.run(SessionCommand::Chat(line))),
    })
}

/// Straight-line distance from the character to an object placed in the
/// world, metres.
fn distance_to(binding: &PluginBinding<'_>, id: u32) -> Option<f32> {
    let world = &binding.state.world;
    let me = world
        .player_guid()
        .and_then(|p| world.object(p))?
        .position()?;
    let it = world.object(id)?.position()?;
    Some(crate::world::distance(it, me))
}

fn vitals_json((current, maximum, _): (u32, u32, u32)) -> Node {
    object([("current", integer(current)), ("max", integer(maximum))])
}

fn state(binding: &mut PluginBinding<'_>) -> Node {
    let in_world = binding.in_world();
    let character = binding.character_info().map(|c| {
        object([
            ("id", integer(c.id)),
            ("name", text(&c.name)),
            ("world", text(&c.world)),
            ("level", integer(c.level)),
            ("health", vitals_json(c.health)),
            ("stamina", vitals_json(c.stamina)),
            ("mana", vitals_json(c.mana)),
            ("main_pack_free_slots", integer(c.main_pack_free_slots)),
            ("vitae", number32(c.vitae_multiplier)),
        ])
    });
    let experience = super::character::experience(binding.state).map(|x| {
        object([
            ("total", integer(x.total)),
            ("unassigned", integer(x.unassigned)),
            ("to_next_level", optional(x.to_next_level, integer)),
        ])
    });
    let navigation = binding.navigation_snapshot();
    let place = navigation.is_available.then(|| {
        object([
            ("position", position_json(&navigation.position)),
            ("moving", boolean(navigation.is_moving)),
            ("airborne", boolean(navigation.is_airborne)),
            ("portal_space", boolean(navigation.is_portal_space)),
        ])
    });
    let combat = binding.combat_snapshot();
    let items = binding.items_state();
    let selection = binding.selection_state();
    let question = binding.dialog_open();
    let container = binding.world_open_container();
    let vendor = binding.vendor_state();
    let trade = binding.trade_state();
    let walk = binding.navigation_go_to_report();
    let time = binding.world_time();
    object([
        ("in_world", boolean(in_world)),
        ("character", optional(character, |c| c)),
        ("experience", optional(experience, |x| x)),
        ("place", optional(place, |p| p)),
        (
            "combat",
            object([
                ("mode", name(combat.mode)),
                ("server_mode", name(combat.server_mode)),
                ("selected", integer(combat.selected_id)),
                ("attack_height", name(combat.attack_height)),
                ("attacking", boolean(combat.repeat_attack_in_progress)),
                ("request_in_progress", boolean(combat.request_in_progress)),
            ]),
        ),
        ("casting", boolean(binding.magic_is_casting())),
        ("items_busy", boolean(items.is_busy)),
        (
            "selection",
            object([
                ("selected", optional(selection.selected, integer)),
                ("previous", optional(selection.previous, integer)),
            ]),
        ),
        (
            "question",
            optional(question, |q| {
                object([
                    ("context", integer(q.context_id)),
                    ("kind", integer(q.kind)),
                    ("text", text(&q.text)),
                ])
            }),
        ),
        (
            "open_container",
            optional((container != 0).then_some(container), integer),
        ),
        (
            "vendor",
            optional(vendor.is_open.then_some(&vendor), |v| {
                object([("id", integer(v.vendor_id)), ("name", text(&v.vendor_name))])
            }),
        ),
        (
            "trade",
            optional(trade.is_open.then_some(&trade), |t| {
                object([
                    ("partner", integer(t.partner_id)),
                    ("partner_name", text(&t.partner_name)),
                ])
            }),
        ),
        (
            "walk",
            object([
                ("state", name(walk.state)),
                ("id", integer(walk.object_id)),
                ("remaining", number32(walk.remaining_meters)),
                ("reason", optional(walk.reason.as_deref(), text)),
                ("owner", optional(walk.owner.as_deref(), text)),
            ]),
        ),
        (
            "time",
            optional(time.is_available.then_some(&time), |t| {
                object([
                    ("day", boolean(t.is_day)),
                    ("hour", text(&t.hour_name)),
                    ("month", text(&t.month_name)),
                    ("year", integer(t.year)),
                ])
            }),
        ),
    ])
}

fn character(binding: &mut PluginBinding<'_>) -> Node {
    let attributes = binding.character_attributes();
    let vitals = binding.character_vitals();
    let skills = binding.character_skills();
    object([
        (
            "attributes",
            array(attributes.iter().map(|a| {
                object([
                    ("id", integer(a.stat_id)),
                    ("name", text(&a.name)),
                    ("current", integer(a.current)),
                    ("base", integer(a.base)),
                    ("ranks", integer(a.ranks)),
                    ("xp_spent", integer(a.experience_spent)),
                ])
            })),
        ),
        (
            "vitals",
            array(vitals.iter().map(|v| {
                object([
                    ("id", integer(v.stat_id)),
                    ("name", text(&v.name)),
                    ("current", integer(v.current)),
                    ("max", integer(v.maximum)),
                    ("base", integer(v.base)),
                    ("ranks", integer(v.ranks)),
                    ("xp_spent", integer(v.experience_spent)),
                ])
            })),
        ),
        (
            "skills",
            array(skills.iter().map(|s| {
                object([
                    ("id", integer(s.skill_id)),
                    ("name", text(&s.name)),
                    ("training", name(s.training)),
                    ("current", integer(s.current)),
                    ("base", integer(s.base)),
                    ("ranks", integer(s.ranks)),
                    ("xp_spent", integer(s.experience_spent)),
                ])
            })),
        ),
    ])
}

fn objects(binding: &PluginBinding<'_>, query: &ObjectQuery) -> Node {
    let wanted = query.name.as_ref().map(|n| n.to_lowercase());
    let mut found: Vec<_> = binding
        .world_objects()
        .into_iter()
        .filter(|o| o.position.is_some() && o.container_id == 0 && o.wielder_id == 0)
        .filter(|o| {
            query
                .class
                .as_ref()
                .is_none_or(|c| crate::agent::snake_name(o.object_class) == *c)
        })
        .filter(|o| {
            wanted
                .as_ref()
                .is_none_or(|w| o.name.to_lowercase().contains(w))
        })
        .filter_map(|o| {
            let distance = distance_to(binding, o.object_id)?;
            (distance <= query.max_distance).then_some((distance, o))
        })
        .collect();
    found.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.object_id.cmp(&b.1.object_id)));
    array(
        found
            .iter()
            .take(query.limit)
            .map(|(distance, o)| world_object_json(o, Some(*distance))),
    )
}

fn item_json(i: &InventoryItem) -> Node {
    object([
        ("id", integer(i.object_id)),
        ("name", text(&i.name)),
        ("class", name(i.object_class)),
        ("wcid", integer(i.weenie_class_id)),
        ("container", integer(i.container_id)),
        ("slot", integer(i.container_slot)),
        ("equipped", integer(i.equipped_location)),
        ("stack", integer(i.stack_size)),
        ("value", integer(i.value)),
        ("burden", integer(i.burden)),
        ("spell", integer(i.spell_id)),
        ("workmanship", number32(i.workmanship)),
    ])
}

fn spell_json(s: &SpellInfo) -> Node {
    object([
        ("id", integer(s.spell_id)),
        ("name", text(&s.name)),
        ("school", integer(s.school)),
        ("tier", integer(s.tier)),
        ("mana_cost", integer(s.mana_cost)),
        ("self_targeted", boolean(s.is_self_targeted)),
        ("offensive", boolean(s.is_offensive)),
        ("untargeted", boolean(s.is_untargeted)),
    ])
}

fn hostile_json(t: &CombatTarget) -> Node {
    object([
        ("id", integer(t.object_id)),
        ("name", text(&t.name)),
        ("wcid", integer(t.weenie_class_id)),
        ("distance", number32(t.distance)),
        ("angle", number32(t.relative_angle_degrees)),
        (
            "health",
            if t.is_health_known {
                number32(t.health_fraction)
            } else {
                null()
            },
        ),
        ("species", text(&t.species_name)),
        ("dead", boolean(t.is_dead)),
    ])
}

fn corpse_json(c: &LootContainer) -> Node {
    object([
        ("id", integer(c.object_id)),
        ("name", text(&c.name)),
        ("distance", number32(c.distance)),
        ("opened", boolean(c.has_been_opened)),
        ("current", boolean(c.is_current)),
        ("position", optional(c.position.as_ref(), position_json)),
    ])
}

fn vendor(binding: &PluginBinding<'_>) -> Node {
    let v = binding.vendor_state();
    if !v.is_open {
        return null();
    }
    object([
        ("id", integer(v.vendor_id)),
        ("name", text(&v.vendor_name)),
        ("busy", boolean(v.is_busy)),
        (
            "items",
            array(v.items.iter().map(|i| {
                object([
                    ("template", integer(i.template_id)),
                    ("wcid", integer(i.weenie_class_id)),
                    ("name", text(&i.name)),
                    ("class", name(i.object_class)),
                    ("price", integer(i.unit_price)),
                    ("stack", integer(i.stack_size)),
                ])
            })),
        ),
        (
            "buy_list",
            array(v.buy_list.iter().map(|(template, count)| {
                object([("template", integer(*template)), ("count", integer(*count))])
            })),
        ),
        ("sell_list", array(v.sell_list.iter().copied().map(integer))),
    ])
}

fn trade(binding: &PluginBinding<'_>) -> Node {
    let t = binding.trade_state();
    if !t.is_open {
        return null();
    }
    object([
        ("partner", integer(t.partner_id)),
        ("partner_name", text(&t.partner_name)),
        ("mine", array(t.my_items.iter().copied().map(integer))),
        (
            "theirs",
            array(t.partner_items.iter().copied().map(integer)),
        ),
        ("i_accepted", boolean(t.my_accepted)),
        ("they_accepted", boolean(t.partner_accepted)),
    ])
}

/// An owned item is used (on its target, if any); anything else in the
/// world is activated (a door, a lever, a portal, an NPC, a corpse).
fn use_object(binding: &mut PluginBinding<'_>, id: u32, target: Option<u32>) -> Node {
    let owned = binding.world_object(id).is_some_and(|o| o.is_owned);
    let r = if owned || target.is_some() {
        binding.items_apply((id, target.unwrap_or(0)))
    } else {
        binding.world_activate(id)
    };
    outcome(r.status, r.notice.as_deref())
}

fn cast(binding: &mut PluginBinding<'_>, spell: &SpellRef, target: Option<u32>) -> AgentReply {
    let spell_id = match spell {
        SpellRef::Id(id) => *id,
        SpellRef::Name(name) => match binding.spells_find((name.clone(), true)) {
            Some(found) => found.spell_id,
            None => {
                return Err(AgentError::new(
                    codes::BAD_PARAMS,
                    format!("no spell named {name}"),
                ));
            }
        },
    };
    let result = binding.magic_cast(CastRequest {
        spell_id,
        target_id: target.unwrap_or(0),
    });
    Ok(object([
        (
            "ok",
            boolean(result == ac_plugin::abi::magic::CastResult::Sent),
        ),
        ("status", name(result)),
        ("spell", integer(spell_id)),
    ]))
}

/// The buy list is cleared, filled with `items`, then bought; the first
/// refusal ends it.
fn buy(binding: &mut PluginBinding<'_>, items: &[(u32, i32)]) -> AgentReply {
    let r = binding.vendor_clear_buy();
    if !TAKEN.contains(&crate::agent::snake_name(r.status).as_str()) {
        return Ok(outcome(r.status, r.notice.as_deref()));
    }
    for &entry in items {
        let r = binding.vendor_add_buy(entry);
        if !TAKEN.contains(&crate::agent::snake_name(r.status).as_str()) {
            return Ok(outcome(r.status, r.notice.as_deref()));
        }
    }
    let r = binding.vendor_buy_all();
    Ok(outcome(r.status, r.notice.as_deref()))
}

/// The sell list is cleared, filled with `items`, then sold; the first
/// refusal ends it.
fn sell(binding: &mut PluginBinding<'_>, items: &[u32]) -> AgentReply {
    let r = binding.vendor_clear_sell();
    if !TAKEN.contains(&crate::agent::snake_name(r.status).as_str()) {
        return Ok(outcome(r.status, r.notice.as_deref()));
    }
    for &item in items {
        let r = binding.vendor_add_sell(item);
        if !TAKEN.contains(&crate::agent::snake_name(r.status).as_str()) {
            return Ok(outcome(r.status, r.notice.as_deref()));
        }
    }
    let r = binding.vendor_sell_all();
    Ok(outcome(r.status, r.notice.as_deref()))
}

// Training and raising skills, attributes and vitals join the bridge once
// the client's train/raise API lands: it adds the requests an `advance`
// method here would call (planned as the next bridge change).

/// Where what happens in the session goes for the agent bridge: one
/// listener at a time, dropped when it stops listening. Kept by the
/// session state, so it outlives a reconnect.
#[derive(Debug, Default)]
pub struct AgentListener {
    to: Option<std::sync::mpsc::Sender<AgentFeed>>,
    watch: super::agent_watch::AgentWatch,
}

impl AgentListener {
    /// A listener arrives (replacing the last) or, with `None`, leaves.
    pub fn listen(&mut self, to: Option<std::sync::mpsc::Sender<AgentFeed>>) {
        self.to = to;
    }

    /// Compares the session with its last reading and tells the listener
    /// what changed (once a pass, only while someone listens).
    pub fn observe(&mut self, binding: &mut PluginBinding<'_>, now: std::time::Duration) {
        if !self.is_listening() {
            self.watch.forget();
            return;
        }
        for (kind, data) in self.watch.observe(binding, now) {
            self.hear(AgentFeed::Derived { kind, data });
        }
    }

    /// Whether anyone listens.
    #[must_use]
    pub fn is_listening(&self) -> bool {
        self.to.is_some()
    }

    /// Hands `feed` to the listener; one that has gone is forgotten.
    pub fn hear(&mut self, feed: AgentFeed) {
        if let Some(to) = &self.to
            && to.send(feed).is_err()
        {
            self.to = None;
        }
    }

    /// An event the plugins hear, for the listener too (the chat and the
    /// status line reach it from the host events instead, so a line a
    /// plugin heard early is not missed or doubled).
    pub fn hear_event(&mut self, event: &Event) {
        if self.is_listening()
            && !matches!(event, Event::ChatReceived(_) | Event::StatusTextReceived(_))
        {
            self.hear(AgentFeed::Plugin(Box::new(event.clone())));
        }
    }

    /// The chat lines and status notices among a pass's host events.
    pub fn hear_host_events(&mut self, events: &[crate::session::HostEvent]) {
        if !self.is_listening() {
            return;
        }
        for event in events {
            match event {
                crate::session::HostEvent::Chat(line) => {
                    self.hear(AgentFeed::Chat(Box::new(super::plugin_chat_line(line))));
                }
                crate::session::HostEvent::StatusNotice { text, .. } => {
                    self.hear(AgentFeed::Status(text.clone()));
                }
                _ => {}
            }
        }
    }
}
