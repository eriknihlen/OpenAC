//! The agent bridge's requests, answered on the session thread through the
//! plugin API's own functions ([`PluginBinding`]): an agent reads what a
//! plugin reads and acts through the same checks, so a busy item is busy
//! and a refusal is the same refusal. Walks are held under
//! [`AGENT_OWNER`], beside the plugins' own.

use std::fmt::Debug;

use ac_plugin::abi::combat::{AttackRequest, CombatStatus, CombatTarget};
use ac_plugin::abi::items::{
    EquipRequest, InventoryItem, ItemAmount, LootContainer, PickupRequest,
};
use ac_plugin::abi::magic::{CastRequest, SpellInfo};
use ac_plugin::abi::navigation::{GoToPlace, GoToState, NavigationStatus};
use ac_plugin::abi::world::Position;
use ac_plugin::abi::{API_CURRENT, Event};

use super::{PluginBinding, Ran};
use crate::agent::{
    AGENT_OWNER, AgentEar, AgentError, AgentFeed, AgentReply, AgentRequest, EventKind, GoToTarget,
    ObjectQuery, SpellRef, array, boolean, codes, integer, name, null, number, number32, object,
    optional, position_json, text, world_object_json,
};
use crate::communication::ClientConfirmation;
use crate::gameplay::GameplayEvent;
use crate::session::SessionCommand;
use ac_core::chat::combat_text::damage_type_text;
use ac_core::chat::{ChatKind, CombatNotice};
use ac_core::items::PublicWeenieFlags;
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
    "released",
    "stopped",
];

/// The farthest an arrival distance may be, as a refusal tells it.
const MAXIMUM_ARRIVAL: f32 = ac_nav::automation::MAXIMUM_GO_TO_ARRIVAL_METERS;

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

/// How a walk or a turn was taken; the plugin API gives a bare status, so
/// what a refusal means is said here.
fn navigated(binding: &mut PluginBinding<'_>, status: NavigationStatus) -> Node {
    let why = match status {
        NavigationStatus::Held => Some(match binding.navigation_go_to_report().owner.as_deref() {
            Some(owner) => format!("{owner} is walking the character"),
            None => "another walk holds the character".to_owned(),
        }),
        NavigationStatus::Rejected => Some(format!(
            "the client refused it: the target must be there, and the distance above 0 and at \
             most {MAXIMUM_ARRIVAL} m"
        )),
        NavigationStatus::Unavailable | NavigationStatus::Accepted => None,
    };
    outcome(status, why.as_deref())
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
        AgentRequest::Spells { list, name, limit } => {
            let wanted = name.map(|n| n.to_lowercase());
            array(
                binding
                    .spells_known(list)
                    .iter()
                    .filter(|s| {
                        wanted
                            .as_ref()
                            .is_none_or(|w| s.name.to_lowercase().contains(w))
                    })
                    .take(limit)
                    .map(spell_json),
            )
        }
        AgentRequest::Hostiles(maximum) => {
            let mut near = binding.combat_hostile_targets(maximum);
            near.sort_by(|a, b| {
                a.distance
                    .total_cmp(&b.distance)
                    .then(a.object_id.cmp(&b.object_id))
            });
            array(near.iter().map(hostile_json))
        }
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
        AgentRequest::Select(id) => select(binding, id),
        AgentRequest::Use { object, target } => use_object(binding, object, target),
        AgentRequest::PickUp { object, main_pack } => pick_up(binding, object, main_pack),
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
        } => attack(
            binding,
            AttackRequest {
                target_id: target,
                height,
                power,
            },
        ),
        AgentRequest::StopAttack => {
            binding.state.plugin_services.agent.attacking = false;
            let r = binding.combat_abort_attack();
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::LetGo => {
            // Only what the agent began: a plugin's swing or walk goes on.
            if std::mem::take(&mut binding.state.plugin_services.agent.attacking) {
                binding.combat_abort_attack();
            }
            binding.navigation_release(AGENT_OWNER);
            verdict("stopped", None)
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
            navigated(binding, status)
        }
        AgentRequest::Follow { player, distance } => {
            let status = binding.navigation_follow(AGENT_OWNER, (player, distance));
            navigated(binding, status)
        }
        AgentRequest::Stop => {
            // The walk ends, then every move as the stop key ends them; the
            // agent's hold on navigation is let go so the plugins' walks
            // are not held behind it.
            let walk = binding.navigation_stop_go_to(AGENT_OWNER);
            let moves = binding.navigation_stop_moving(AGENT_OWNER, API_CURRENT, None);
            binding.navigation_release(AGENT_OWNER);
            let report = binding.navigation_go_to_report();
            let goes_on = matches!(
                report.state,
                GoToState::Planning | GoToState::Walking | GoToState::Waiting
            );
            let taken = |s: NavigationStatus| s == NavigationStatus::Accepted;
            let status = if walk == NavigationStatus::Held && goes_on {
                // Another's walk, which the agent's stop does not end.
                NavigationStatus::Held
            } else if taken(walk) || taken(moves) {
                NavigationStatus::Accepted
            } else {
                moves
            };
            navigated(binding, status)
        }
        AgentRequest::Face(heading) => {
            let status = binding.navigation_face(AGENT_OWNER, heading);
            navigated(binding, status)
        }
        AgentRequest::Recall(kind) => {
            let r = binding.recall_go(kind);
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::Answer { accept, context } => answer(binding, accept, context),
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

/// Selects an object the client knows. Selecting what is selected already
/// is no refusal, and an id of nothing known is no selection.
fn select(binding: &mut PluginBinding<'_>, id: u32) -> Node {
    if !binding.in_world() {
        return verdict("unavailable", None);
    }
    if binding.world_object(id).is_none() {
        return verdict("invalid_target", Some("no object with that id is known"));
    }
    binding.selection_select(id);
    yes(binding.selection_state().selected == Some(id))
}

/// Swings at a creature: the attack key goes down and comes up again. The
/// power bar then fills to the power asked for and the swing goes out by
/// itself. (Held down, the key would only ever fill the bar.)
fn attack(binding: &mut PluginBinding<'_>, request: AttackRequest) -> Node {
    let pressed = binding.combat_begin_attack(request);
    match pressed.status {
        CombatStatus::Started => {}
        CombatStatus::Busy => {
            return outcome(
                pressed.status,
                Some("a swing at that creature is already under way"),
            );
        }
        CombatStatus::WrongMode => {
            return outcome(
                pressed.status,
                Some(
                    "not in melee or missile mode: enter it first (combat.mode), with a weapon for \
                     it in hand (with a wand in hand the server puts the character back in peace)",
                ),
            );
        }
        _ => return outcome(pressed.status, pressed.notice.as_deref()),
    }
    if !binding.combat_snapshot().build_in_progress {
        // Let go now, the key would do nothing: the bar fills only once the
        // character stands ready.
        binding.combat_abort_attack();
        return verdict(
            "busy",
            Some(
                "the character is not ready to attack yet (still taking its stance or finishing \
                 a swing); try again in a moment",
            ),
        );
    }
    let released = binding.combat_release_attack();
    if released.status == CombatStatus::Released {
        binding.state.plugin_services.agent.attacking = true;
        return outcome(pressed.status, None);
    }
    outcome(released.status, released.notice.as_deref())
}

/// Takes an item out of the open container, or off the ground.
fn pick_up(binding: &mut PluginBinding<'_>, id: u32, main_pack: bool) -> Node {
    let loose = binding
        .world_object(id)
        .is_some_and(|o| !o.is_owned && o.container_id == 0 && o.wielder_id == 0);
    let request = PickupRequest {
        object_id: id,
        main_pack,
    };
    if !loose {
        let r = binding.loot_pickup(request);
        return outcome(r.status, r.notice.as_deref());
    }
    let fixed = binding
        .state
        .world
        .item(id)
        .and_then(|i| i.public_weenie_bitfield)
        .is_some_and(|f| f.contains(PublicWeenieFlags::STUCK));
    if fixed {
        return verdict("invalid_item", Some("it cannot be picked up"));
    }
    let r = binding.take_item(request);
    outcome(r.status, r.notice.as_deref())
}

/// The question the player would be answering: the server's (with its
/// context id) or the client's own, such as a use it asks about first.
fn question_json(question: &ClientConfirmation) -> Node {
    let server = super::events::server_question(question);
    object([
        (
            "context",
            optional(server.as_ref(), |q| integer(q.context_id)),
        ),
        ("kind", optional(server.as_ref(), |q| integer(q.kind))),
        ("text", text(question.text())),
    ])
}

/// Answers the question named by `context`, or with none the one on top.
fn answer(binding: &mut PluginBinding<'_>, accept: bool, context: Option<u32>) -> Node {
    if let Some(context) = context {
        return match binding.dialog_open() {
            Some(open) if open.context_id == context => {
                yes(binding.dialog_answer((context, accept)))
            }
            Some(_) => verdict("refused", Some("the open question is not the one named")),
            None => verdict("unavailable", Some("no question is open")),
        };
    }
    let Some(confirmation) = binding.state.communication.open_confirmation() else {
        return verdict("unavailable", Some("no question is open"));
    };
    ran(&binding.run(SessionCommand::AnswerConfirmation {
        confirmation,
        accepted: accept,
    }))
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
    let question = in_world
        .then(|| binding.state.communication.open_confirmation())
        .flatten();
    let cast = binding.magic_last_completion();
    let fizzled = binding
        .state
        .gameplay
        .spell_cast()
        .last_completion()
        .fizzled;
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
                ("swings_finished", integer(combat.completion_revision)),
                ("last_swing_error", integer(combat.completion_weenie_error)),
            ]),
        ),
        (
            "last_cast",
            object([
                ("finished", integer(cast.revision)),
                ("spell", integer(cast.spell_id)),
                ("target", integer(cast.target_id)),
                ("fizzled", boolean(fizzled)),
                ("error", integer(cast.weenie_error)),
            ]),
        ),
        ("items_busy", boolean(items.is_busy)),
        (
            "selection",
            object([
                ("selected", optional(selection.selected, integer)),
                ("previous", optional(selection.previous, integer)),
            ]),
        ),
        ("question", optional(question.as_ref(), question_json)),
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
    let me = binding.state.world.player_guid();
    let mut found: Vec<_> = binding
        .world_objects()
        .into_iter()
        .filter(|o| o.position.is_some() && o.container_id == 0 && o.wielder_id == 0)
        .filter(|o| Some(o.object_id) != me)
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
        // What the prices are in: null for pyreals.
        (
            "currency",
            optional(
                Some(&v.profile).filter(|p| p.alternate_currency_weenie_class_id != 0),
                |p| {
                    object([
                        ("wcid", integer(p.alternate_currency_weenie_class_id)),
                        ("name", optional(p.alternate_currency_name.as_deref(), text)),
                        ("amount", integer(p.alternate_currency_amount)),
                    ])
                },
            ),
        ),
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
        SpellRef::Name(name) => match find_spell(binding, name) {
            Some(found) => found,
            None => {
                return Err(AgentError::new(
                    codes::BAD_PARAMS,
                    format!("no spell named {name}"),
                ));
            }
        },
    };
    let spell_name = binding.spells_get(spell_id).map(|s| s.name);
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
        ("name", optional(spell_name.as_deref(), text)),
    ]))
}

/// The spell a name means: one the character knows (exact, else the first
/// containing it), else any spell, so that casting it says it is not known.
fn find_spell(binding: &PluginBinding<'_>, name: &str) -> Option<u32> {
    let wanted = name.trim().to_lowercase();
    if wanted.is_empty() {
        return None;
    }
    let known: Vec<(u32, String)> = binding
        .spells_all()
        .iter()
        .filter(|s| binding.spells_is_known(s.spell_id))
        .map(|s| (s.spell_id, s.name.to_lowercase()))
        .collect();
    known
        .iter()
        .find(|(_, name)| *name == wanted)
        .or_else(|| known.iter().find(|(_, name)| name.contains(&wanted)))
        .map(|(id, _)| *id)
        .or_else(|| {
            binding
                .spells_find((name.trim().to_owned(), true))
                .map(|s| s.spell_id)
        })
}

/// Whether a status is one of [`TAKEN`].
fn taken<S: Debug>(status: S) -> bool {
    TAKEN.contains(&crate::agent::snake_name(status).as_str())
}

/// The buy list is cleared, filled with `items`, then bought; the first
/// refusal ends it.
fn buy(binding: &mut PluginBinding<'_>, items: &[(u32, i32)]) -> AgentReply {
    let r = binding.vendor_clear_buy();
    if !taken(r.status) {
        return Ok(outcome(r.status, r.notice.as_deref()));
    }
    for &entry in items {
        let r = binding.vendor_add_buy(entry);
        if !taken(r.status) {
            // Nothing stays listed for a later purchase to take along.
            binding.vendor_clear_buy();
            let why = format!("the vendor does not offer template {}", entry.0);
            return Ok(outcome(r.status, Some(r.notice.as_deref().unwrap_or(&why))));
        }
    }
    let r = binding.vendor_buy_all();
    if !taken(r.status) {
        binding.vendor_clear_buy();
    }
    Ok(outcome(r.status, r.notice.as_deref()))
}

/// The sell list is cleared, filled with `items`, then sold; the first
/// refusal ends it.
fn sell(binding: &mut PluginBinding<'_>, items: &[u32]) -> AgentReply {
    let r = binding.vendor_clear_sell();
    if !taken(r.status) {
        return Ok(outcome(r.status, r.notice.as_deref()));
    }
    for &item in items {
        let r = binding.vendor_add_sell(item);
        if !taken(r.status) {
            binding.vendor_clear_sell();
            let why = format!("item {item} cannot go on the sell list");
            return Ok(outcome(r.status, Some(r.notice.as_deref().unwrap_or(&why))));
        }
    }
    let r = binding.vendor_sell_all();
    if !taken(r.status) {
        binding.vendor_clear_sell();
    }
    Ok(outcome(r.status, r.notice.as_deref()))
}

/// Where what happens in the session goes for the agent bridge: one
/// listener at a time, dropped when it stops listening. Kept by the
/// session state, so it outlives a reconnect.
#[derive(Debug, Default)]
pub struct AgentListener {
    watch: super::agent_watch::AgentWatch,
    to: Option<AgentEar>,
    /// The attack under way (or the last one) is the agent's.
    pub(crate) attacking: bool,
}

impl AgentListener {
    /// A listener arrives (replacing the last) or, with `None`, leaves.
    pub fn listen(&mut self, to: Option<AgentEar>) {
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
            && to.feed.send(feed).is_err()
        {
            self.to = None;
        }
    }

    /// An event the plugins hear, for the listener too when agents are told
    /// of it. The chat and the status line are not: they reach it from the
    /// host events instead, so a line a plugin heard early is not missed or
    /// doubled.
    pub fn hear_event(&mut self, event: &Event) {
        if self
            .to
            .as_ref()
            .is_some_and(|to| crate::agent::tells(event, to.object_updates))
        {
            self.hear(AgentFeed::Plugin(Box::new(event.clone())));
        }
    }

    /// The world's changes: where an item was before the character had it.
    pub fn hear_changes(&mut self, changes: &[crate::world::WorldChange]) {
        if self.is_listening() {
            self.watch.note_moves(changes);
        }
    }

    /// The chat lines, the status notices and what the server said of a
    /// fight, among a pass's host events.
    pub fn hear_host_events(&mut self, events: &[crate::session::HostEvent]) {
        if !self.is_listening() {
            return;
        }
        for event in events {
            match event {
                crate::session::HostEvent::Chat(line) => {
                    let told = Box::new(super::plugin_chat_line(line));
                    if line.kind == ChatKind::Tell {
                        self.hear(AgentFeed::Chat(told.clone()));
                        self.hear(AgentFeed::Tell(told));
                    } else {
                        self.hear(AgentFeed::Chat(told));
                    }
                }
                crate::session::HostEvent::Gameplay(event) => {
                    if let Some((kind, data)) = gameplay_event(event) {
                        self.hear(AgentFeed::Derived { kind, data });
                    }
                }
                crate::session::HostEvent::StatusNotice { text, .. } => {
                    self.hear(AgentFeed::Status(text.clone()));
                }
                _ => {}
            }
        }
    }
}

/// What the server said of a fight or a cast, as an event.
fn gameplay_event(event: &GameplayEvent) -> Option<(EventKind, Node)> {
    Some(match event {
        GameplayEvent::CombatNotice(CombatNotice::DamageDealt {
            defender_name,
            damage_type,
            damage,
            damage_percent,
            critical,
            ..
        }) => (
            EventKind::CombatHit,
            hit_json(
                true,
                defender_name,
                *damage,
                *damage_type,
                *critical,
                *damage_percent,
            ),
        ),
        GameplayEvent::CombatNotice(CombatNotice::DamageTaken {
            attacker_name,
            damage_type,
            damage,
            damage_percent,
            critical,
            ..
        }) => (
            EventKind::CombatHit,
            hit_json(
                false,
                attacker_name,
                *damage,
                *damage_type,
                *critical,
                *damage_percent,
            ),
        ),
        GameplayEvent::CombatNotice(CombatNotice::MissedOutgoing { defender_name }) => (
            EventKind::CombatEvade,
            object([("dealt", boolean(true)), ("name", text(defender_name))]),
        ),
        GameplayEvent::CombatNotice(CombatNotice::EvadedIncoming { attacker_name }) => (
            EventKind::CombatEvade,
            object([("dealt", boolean(false)), ("name", text(attacker_name))]),
        ),
        GameplayEvent::AttackDone(code) => (
            EventKind::AttackDone,
            // 0 comes between the swings of an attack that goes on by
            // itself; the end of it is always sent as an error, a good one
            // too.
            object([("ended", boolean(*code != 0)), ("code", integer(*code))]),
        ),
        GameplayEvent::CastCompleted(c) => (
            EventKind::CastDone,
            object([
                ("spell", integer(c.spell_id)),
                (
                    "target",
                    optional((c.target_id != 0).then_some(c.target_id), integer),
                ),
                ("fizzled", boolean(c.fizzled)),
                ("error", integer(c.weenie_error)),
            ]),
        ),
        GameplayEvent::Killed(words) => (EventKind::Kill, object([("text", text(words))])),
        GameplayEvent::DeathSeen(id) => (EventKind::CreatureDied, object([("id", integer(*id))])),
        _ => return None,
    })
}

/// A hit: the other one's name, the points, the damage type by name (null
/// for one with none) and as its bits, and the part of the full health of
/// the one hit that it took.
fn hit_json(
    dealt: bool,
    other: &str,
    damage: u32,
    damage_type: u32,
    critical: bool,
    fraction: f64,
) -> Node {
    let named = damage_type_text(damage_type).to_lowercase();
    object([
        ("dealt", boolean(dealt)),
        ("name", text(other)),
        ("damage", integer(damage)),
        (
            "damage_type",
            optional((!named.is_empty()).then_some(named.as_str()), text),
        ),
        ("damage_bits", integer(damage_type)),
        ("critical", boolean(critical)),
        ("damage_fraction", number(fraction)),
    ])
}
