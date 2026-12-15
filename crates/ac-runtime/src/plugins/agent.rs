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

use super::agent_route_run::{RouteOutcome, RouteRun};
use super::{PluginBinding, Ran};
use crate::agent::{
    AGENT_OWNER, AgentError, AgentFeed, AgentReply, AgentRequest, GoToTarget, ObjectQuery,
    SpellRef, TravelTarget, array, boolean, codes, integer, name, null, number32, object, optional,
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

/// Answers `request` through `binding`; `agent` is what the session keeps
/// for the agent (its listener, world file and route).
pub fn serve(
    binding: &mut PluginBinding<'_>,
    agent: &mut AgentListener,
    request: AgentRequest,
) -> AgentReply {
    Ok(match request {
        AgentRequest::Places { name, limit } => places(binding, agent, name.as_deref(), limit),
        AgentRequest::RoutePlan(to) => {
            let (route, _) = plan(binding, agent, &to)?;
            match route {
                Planned::Route(route) => crate::agent_route::route_json(&route),
                Planned::Object(id) => object([
                    ("seconds", null()),
                    ("object", integer(id)),
                    ("legs", array([])),
                ]),
            }
        }
        AgentRequest::RouteStatus => optional(agent.route.as_ref(), RouteRun::status),
        AgentRequest::GoalStart(goal) => return goal_start(binding, agent, goal),
        AgentRequest::GoalStatus => {
            let now = std::time::Duration::from_secs_f64(binding.session_seconds().max(0.0));
            optional(agent.goal.as_ref(), |g| g.status(now))
        }
        AgentRequest::GoalStop => {
            let stopped = agent.stop_goal(binding);
            verdict(
                if stopped { "stopped" } else { "unavailable" },
                (!stopped).then_some("no goal is running"),
            )
        }
        AgentRequest::GoalAnswer(choice) => match agent.goal.as_mut() {
            None => verdict("unavailable", Some("no goal is running")),
            Some(goal) => match goal.answer(&choice) {
                Ok(()) => verdict("accepted", None),
                Err(why) => verdict("refused", Some(&why)),
            },
        },
        AgentRequest::Travel { to, arrival } => return travel(binding, agent, &to, arrival),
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
            agent.stop_goal(binding);
            if let Some(route) = agent.route.take() {
                let (kind, data) = route.stopped();
                agent.hear(AgentFeed::Derived { kind, data });
            }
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

/// What a travel target comes to: a route through the world file, or an
/// object in view to walk to.
enum Planned {
    Route(crate::agent_route::Route),
    Object(u32),
}

/// What the planner knows of the character: where it stands, its level,
/// its recalls, what it carries and which of the world file's spells it
/// knows.
fn route_context(
    binding: &mut PluginBinding<'_>,
    world: &crate::agent_route::WorldGraph,
) -> crate::agent_route::RouteContext {
    let spells = world
        .links
        .iter()
        .filter_map(|l| match &l.kind {
            crate::agent_route::LinkKind::Spell(name) => Some(name.clone()),
            _ => None,
        })
        .filter(|name| {
            binding
                .spells_find((name.clone(), false))
                .is_some_and(|s| binding.spells_is_known(s.spell_id))
        })
        .collect();
    crate::agent_route::RouteContext {
        from: binding.navigation_snapshot().position,
        level: binding.character_info().map(|c| c.level),
        recalls: binding
            .recall_state()
            .locations
            .into_iter()
            .filter(|l| l.is_known)
            .map(|l| (l.kind, l.position))
            .collect(),
        items: binding.items_owned().into_iter().map(|i| i.name).collect(),
        spells,
    }
}

fn plan(
    binding: &mut PluginBinding<'_>,
    agent: &AgentListener,
    to: &TravelTarget,
) -> Result<(Planned, String), AgentError> {
    let unreachable = |why: String| AgentError::new(codes::BAD_PARAMS, why);
    if !binding.in_world() {
        return Err(AgentError::new(
            codes::NO_SESSION,
            "the character is not in the world",
        ));
    }
    let empty = crate::agent_route::WorldGraph::default();
    let world = agent.world.as_deref().unwrap_or(&empty);
    let (goal, label) = match to {
        TravelTarget::Named(name) => match world.find(name) {
            Ok(index) => (
                crate::agent_route::RouteGoal::Place(index),
                world.places[index].name.clone(),
            ),
            Err(why) => {
                let here = binding.navigation_snapshot().position;
                let seen = binding.navigation_find(&ac_plugin::abi::navigation::FindObject {
                    name: name.clone(),
                    near: here,
                    maximum_distance_meters: OBJECT_IN_VIEW,
                });
                return match seen {
                    Some(found) => Ok((Planned::Object(found.object_id), found.name)),
                    None if agent.world.is_none() => Err(unreachable(format!(
                        "no object named {name} in view, and no world file is loaded \
                         (OPENAC_AGENT_WORLD)"
                    ))),
                    None => Err(unreachable(format!("{why}, and none in view"))),
                };
            }
        },
        TravelTarget::Point {
            cell_id,
            east_west,
            north_south,
            elevation,
        } => (
            crate::agent_route::RouteGoal::Point(crate::agent_route::position(
                *cell_id,
                *east_west,
                *north_south,
                *elevation,
            )),
            format!("{} {east_west} {north_south}", crate::agent::hex(*cell_id)),
        ),
    };
    let context = route_context(binding, world);
    let route = world.plan(&context, &goal).map_err(unreachable)?;
    Ok((Planned::Route(route), label))
}

/// How far an object named as a travel target is looked for, metres.
const OBJECT_IN_VIEW: f64 = 300.0;

fn travel(
    binding: &mut PluginBinding<'_>,
    agent: &mut AgentListener,
    to: &TravelTarget,
    arrival: f32,
) -> AgentReply {
    let (planned, label) = plan(binding, agent, to)?;
    if let Some(old) = agent.route.take() {
        let (kind, data) = old.stopped();
        agent.hear(AgentFeed::Derived { kind, data });
    }
    match planned {
        Planned::Object(id) => {
            let status = binding.navigation_go_to(AGENT_OWNER, (id, arrival));
            let mut answer = outcome(status, None);
            if let ac_host::json::Value::Object(members) = &mut answer.value {
                members.push(ac_host::json::Member {
                    name: "object".into(),
                    value: integer(id),
                    at: ac_host::json::Position { line: 0, column: 0 },
                });
            }
            Ok(answer)
        }
        Planned::Route(route) => {
            let step = agent.world.as_ref().map_or_else(
                || crate::agent_route::Weights::default().walk_step_meters,
                |w| w.weights.walk_step_meters,
            );
            let json = crate::agent_route::route_json(&route);
            let run = RouteRun::new(route, label, arrival, step);
            let (kind, data) = run.started();
            agent.hear(AgentFeed::Derived { kind, data });
            agent.route = Some(run);
            Ok(object([
                ("ok", boolean(true)),
                ("status", text("started")),
                ("notice", null()),
                ("route", json),
            ]))
        }
    }
}

/// A route to `to` (through the world file, or a walk to an object of
/// that name in view), not yet started: for goals.
pub(super) fn route_to(
    binding: &mut PluginBinding<'_>,
    agent: &AgentListener,
    to: &TravelTarget,
    arrival: f32,
) -> Result<RouteRun, AgentError> {
    let (planned, label) = plan(binding, agent, to)?;
    let route = match planned {
        Planned::Route(route) => route,
        Planned::Object(id) => {
            let to = binding
                .world_object(id)
                .and_then(|o| o.position)
                .ok_or_else(|| AgentError::bad_params(format!("{label} has no place")))?;
            crate::agent_route::Route {
                legs: vec![crate::agent_route::Leg::Walk {
                    to,
                    place: Some(label.clone()),
                }],
                seconds: 0.0,
            }
        }
    };
    let step = agent.world.as_ref().map_or_else(
        || crate::agent_route::Weights::default().walk_step_meters,
        |w| w.weights.walk_step_meters,
    );
    Ok(RouteRun::new(route, label, arrival, step))
}

/// Starts a goal (a running one is stopped first). A goal that fights
/// takes the combat hold; when a plugin (a bot) holds it, the goal is
/// refused, so the two never fight over one character.
fn goal_start(
    binding: &mut PluginBinding<'_>,
    agent: &mut AgentListener,
    goal: crate::agent_goal::Goal,
) -> AgentReply {
    if !binding.in_world() {
        return Ok(verdict(
            "unavailable",
            Some("the character is not in the world"),
        ));
    }
    agent.stop_goal(binding);
    if goal.fights() && !binding.combat_control(AGENT_OWNER, true) {
        return Ok(verdict(
            "refused",
            Some("a plugin holds combat control (stop the bot first)"),
        ));
    }
    let run = super::agent_goal_run::GoalRun::new(
        goal,
        std::time::Duration::from_secs_f64(binding.session_seconds().max(0.0)),
        agent.died_at.clone(),
    );
    let (kind, data) = run.event("started", None);
    agent.hear(AgentFeed::Derived { kind, data });
    agent.goal = Some(run);
    Ok(verdict("started", None))
}

fn places(
    binding: &mut PluginBinding<'_>,
    agent: &AgentListener,
    name: Option<&str>,
    limit: usize,
) -> Node {
    let Some(world) = agent.world.as_deref() else {
        return array([]);
    };
    let here = binding
        .in_world()
        .then(|| binding.navigation_snapshot().position);
    let mut found: Vec<(Option<f64>, &crate::agent_route::Place)> = world
        .places_matching(name)
        .into_iter()
        .map(|p| {
            (
                here.as_ref()
                    .map(|h| h.horizontal_distance_metres(&p.position)),
                p,
            )
        })
        .collect();
    found.sort_by(|a, b| {
        a.0.unwrap_or(f64::INFINITY)
            .total_cmp(&b.0.unwrap_or(f64::INFINITY))
    });
    array(
        found
            .into_iter()
            .take(limit)
            .map(|(distance, p)| crate::agent_route::place_json(p, distance)),
    )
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
pub(super) fn buy(binding: &mut PluginBinding<'_>, items: &[(u32, i32)]) -> AgentReply {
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
pub(super) fn sell(binding: &mut PluginBinding<'_>, items: &[u32]) -> AgentReply {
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
    /// The world file routes are planned through.
    world: Option<std::sync::Arc<crate::agent_route::WorldGraph>>,
    /// The route being taken.
    route: Option<RouteRun>,
    /// The goal being run.
    goal: Option<super::agent_goal_run::GoalRun>,
    /// Where the character last died (for a `recover` goal).
    died_at: Option<ac_plugin::abi::world::Position>,
    /// A death was heard; its place is read in the next pass.
    died_pending: bool,
    /// Paused by the player (only the player lifts it).
    paused_by_player: bool,
    /// Paused by the agent itself.
    paused_by_agent: bool,
    /// The agent may act while a window is attached.
    act_with_window: bool,
    /// The holds are to be let go in the next pass (a pause began).
    halt_pending: bool,
    /// The agent was held (paused, or a player at the window) at the last
    /// pass: its goal and route resume when the hold ends.
    held: bool,
    /// A window was attached at the last pass.
    window_was_attached: bool,
}

impl AgentListener {
    /// A listener arrives (replacing the last) or, with `None`, leaves.
    pub fn listen(&mut self, to: Option<std::sync::mpsc::Sender<AgentFeed>>) {
        self.to = to;
    }

    /// The player's or the agent's pause, or whether the agent may act
    /// with a window attached.
    pub fn pause(&mut self, pause: crate::agent::AgentPause) {
        use crate::agent::AgentPause;
        let was = self.paused_by_player || self.paused_by_agent;
        let by = match pause {
            AgentPause::Player(paused) => {
                self.paused_by_player = paused;
                if !paused {
                    self.paused_by_agent = false;
                }
                "player"
            }
            AgentPause::Agent(paused) => {
                self.paused_by_agent = paused;
                "agent"
            }
            AgentPause::ActWithWindow(allowed) => {
                self.act_with_window = allowed;
                return;
            }
        };
        let paused = self.paused_by_player || self.paused_by_agent;
        self.halt_pending |= paused && !was;
        self.hear(AgentFeed::Derived {
            kind: "agent",
            data: object([
                ("state", text(if paused { "paused" } else { "resumed" })),
                ("by", text(by)),
                ("paused_by_player", boolean(self.paused_by_player)),
            ]),
        });
    }

    /// Why the agent may not act now, if it may not: paused, or a player
    /// has the window open (unless the agent may act with one).
    #[must_use]
    pub fn blocked(&self, window_attached: bool) -> Option<&'static str> {
        if self.paused_by_player {
            Some("the player paused the agent; only the player resumes it (/agent resume)")
        } else if self.paused_by_agent {
            Some("the agent paused itself (agent.pause with paused false resumes it)")
        } else if window_attached && !self.act_with_window {
            Some("a player has the window open; the agent waits until it is closed")
        } else {
            None
        }
    }

    /// The world file routes are planned through (`None`: none).
    pub fn set_world(&mut self, world: Option<std::sync::Arc<crate::agent_route::WorldGraph>>) {
        self.world = world;
    }

    /// Whether a route is being taken (the session gives the agent a turn
    /// every pass then, listened to or not).
    #[must_use]
    pub fn is_driving(&self) -> bool {
        self.route.is_some() || self.goal.is_some() || self.died_pending || self.halt_pending
    }

    /// Where the character last died, if this session saw it.
    #[must_use]
    pub fn died_at(&self) -> Option<ac_plugin::abi::world::Position> {
        self.died_at.clone()
    }

    /// Stops the goal, letting its holds go; whether one was running.
    pub fn stop_goal(&mut self, binding: &mut PluginBinding<'_>) -> bool {
        let Some(goal) = self.goal.take() else {
            return false;
        };
        let (kind, data) = goal.event("stopped", None);
        self.hear(AgentFeed::Derived { kind, data });
        Self::release(binding);
        true
    }

    /// The agent's holds on combat and navigation go back.
    fn release(binding: &mut PluginBinding<'_>) {
        let _ = binding.combat_abort_attack();
        binding.combat_control(AGENT_OWNER, false);
        let _ = binding.navigation_stop_go_to(AGENT_OWNER);
        binding.navigation_release(AGENT_OWNER);
    }

    /// The agent's turn in a pass: the route moves on, then the session is
    /// compared with its last reading and the listener told what changed
    /// (the comparing only while someone listens).
    pub fn pass(&mut self, binding: &mut PluginBinding<'_>, now: std::time::Duration) {
        if self.halt_pending {
            self.halt_pending = false;
            Self::release(binding);
        }
        let window = binding.window_attached;
        if window != self.window_was_attached {
            self.window_was_attached = window;
            if !self.act_with_window && (self.goal.is_some() || self.route.is_some()) {
                if window {
                    // The player takes over: what the agent had going stops
                    // where it is and waits.
                    Self::release(binding);
                }
                self.hear(AgentFeed::Derived {
                    kind: "agent",
                    data: object([(
                        "state",
                        text(if window {
                            "window_attached"
                        } else {
                            "window_closed"
                        }),
                    )]),
                });
            }
        }
        let blocked = self.blocked(window).is_some();
        if self.held && !blocked {
            // The hold stopped the walk under way: the goal and the route
            // take up their step again, and the held time does not count
            // against their patience.
            if let Some(goal) = &mut self.goal {
                goal.resume(now);
            }
            if let Some(route) = &mut self.route {
                route.resume(now);
            }
        }
        self.held = blocked;
        if self.died_pending {
            self.died_pending = false;
            let snapshot = binding.navigation_snapshot();
            if snapshot.is_available && !snapshot.is_portal_space {
                self.died_at = Some(snapshot.position);
            }
        }
        if !blocked && let Some(mut goal) = self.goal.take() {
            let mut out = Vec::new();
            let outcome = {
                let cx = super::agent_goal_run::Context { agent: self, now };
                goal.tick(binding, &cx, &mut out)
            };
            for (kind, data) in out {
                self.hear(AgentFeed::Derived { kind, data });
            }
            if outcome == super::agent_goal_run::GoalOutcome::Going {
                self.goal = Some(goal);
            } else {
                Self::release(binding);
            }
        }
        if !blocked && let Some(mut route) = self.route.take() {
            let mut out = Vec::new();
            let outcome = route.tick(binding, now, &mut out);
            if outcome == RouteOutcome::Going {
                self.route = Some(route);
            }
            for (kind, data) in out {
                self.hear(AgentFeed::Derived { kind, data });
            }
        }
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
        if matches!(event, Event::LocalPlayerDied(_)) {
            self.died_pending = true;
        }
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
