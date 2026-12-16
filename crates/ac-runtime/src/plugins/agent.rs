//! The agent bridge's requests, answered on the session thread through the
//! plugin API's own functions ([`PluginBinding`]): an agent reads what a
//! plugin reads and acts through the same checks, so a busy item is busy
//! and a refusal is the same refusal. Walks are held under
//! [`AGENT_OWNER`], beside the plugins' own.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::time::Duration;

use ac_plugin::PluginSession;
use ac_plugin::abi::character::{AdvancementKind, RankAdvancement, RankAdvancementStatus};
use ac_plugin::abi::combat::{AttackRequest, CombatStatus, CombatTarget};
use ac_plugin::abi::items::{
    EquipRequest, InventoryItem, ItemAmount, ItemStatus, LootContainer, MergeRequest, MoveRequest,
    PickupRequest,
};
use ac_plugin::abi::magic::{CastRequest, SpellInfo};
use ac_plugin::abi::navigation::{GoToPlace, GoToState, NavigationStatus};
use ac_plugin::abi::services::{MAX_PAYLOAD, ServiceError};
use ac_plugin::abi::social::AllegianceMember;
use ac_plugin::abi::world::{ItemProperties, Position};
use ac_plugin::abi::{API_CURRENT, Event};
use ac_plugin::status::StatusBoard;

use super::{PluginBinding, Ran};
use crate::agent::{
    AGENT_OWNER, Access, AgentEar, AgentError, AgentFeed, AgentReply, AgentRequest, EventKind,
    FellowshipAct, GoToTarget, ItemQuery, ObjectQuery, SpellRef, StatRef, TellTo, array, boolean,
    codes, integer, lean, metres, name, null, number32, object, optional, position_json, rounded,
    text, walk_members, world_object_json,
};
use crate::communication::ClientConfirmation;
use crate::communication::agent_command::{self, AgentCommand};
use crate::gameplay::GameplayEvent;
use crate::inventory::ObjectRef;
use crate::session::SessionCommand;
use ac_core::chat::combat_text::damage_type_text;
use ac_core::chat::{ChatKind, CombatNotice};
use ac_core::items::PublicWeenieFlags;
use ac_core::properties::{
    PropertyBool, PropertyDataId, PropertyFloat, PropertyInstanceId, PropertyInt, PropertyInt64,
    PropertyString,
};
use ac_host::json::{Node, Value};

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

/// Answers `request` through `binding`, and through the session's
/// `plugins` what is asked of them. While the agent is held it may read and
/// stop, nothing else.
pub fn serve(
    binding: &mut PluginBinding<'_>,
    plugins: Option<&mut PluginSession>,
    request: AgentRequest,
) -> AgentReply {
    if request.access() > Access::Read
        && !request.only_stops()
        && let Some(by) = binding.state.plugin_services.agent.holder()
    {
        return Err(AgentError::new(codes::PAUSED, by.why()));
    }
    Ok(match request {
        AgentRequest::Plugins => array(plugins.iter().flat_map(|p| p.services()).map(|s| {
            object([
                ("id", text(&s.id)),
                ("owner", text(&s.owner)),
                ("description", text(&s.description)),
            ])
        })),
        AgentRequest::PluginStatus(owner) => plugin_status(plugins.as_deref(), &owner),
        AgentRequest::PluginCall { service, request } => {
            return plugin_call(binding, plugins, &service, request);
        }
        AgentRequest::Pause(paused) => pause(binding, paused),
        AgentRequest::State => state(binding),
        AgentRequest::Character => character(binding),
        AgentRequest::Objects(query) => objects(binding, &query),
        AgentRequest::Object(id) => one_object(binding, id),
        AgentRequest::Item(id) => item(binding, id),
        AgentRequest::Inventory(query) => inventory(binding, &query),
        AgentRequest::Spells { list, name, limit } => array(
            binding
                .spells_known(list)
                .iter()
                .filter(|s| contains(&s.name, name.as_deref()))
                .take(limit)
                .map(spell_json),
        ),
        AgentRequest::Enchantments => enchantments(binding),
        AgentRequest::Spell(spell) => return one_spell(binding, &spell),
        AgentRequest::Fellowship => fellowship(binding),
        AgentRequest::Recalls => recalls(binding),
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
        AgentRequest::Unequip(item) => {
            let r = binding.equipment_unequip(item);
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::MoveItem {
            item,
            container,
            slot,
            amount,
        } => {
            let request = MoveRequest {
                object_id: item,
                container_id: container
                    .or(binding.state.world.player_guid())
                    .unwrap_or_default(),
                amount,
                placement: slot,
            };
            let open = binding.world_open_container();
            let r = if open != 0 && request.container_id == open {
                binding.loot_put(request)
            } else {
                binding.items_move(request)
            };
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::Merge { item, into, amount } => {
            let r = binding.items_merge(MergeRequest {
                source_id: item,
                target_id: into,
                amount,
            });
            outcome(r.status, r.notice.as_deref())
        }
        AgentRequest::Appraise(id) => {
            let r = binding.world_identify(id);
            let why = match r.status {
                ItemStatus::Busy => Some("another appraisal is under way; try again in a moment"),
                ItemStatus::InvalidItem => Some("no object with that id is known"),
                _ => r.notice.as_deref(),
            };
            outcome(r.status, why)
        }
        AgentRequest::LootOpen(id) => {
            let r = binding.loot_open(id);
            note_use(binding, id, r.status);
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
            let_go(binding);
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
        AgentRequest::StandOn { object, arrival } => {
            let status = binding.navigation_stand_on(AGENT_OWNER, (object, arrival));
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
        AgentRequest::Advance {
            kind,
            stat,
            ranks,
            preview,
        } => return advance(binding, kind, &stat, ranks, preview),
        AgentRequest::FellowshipDo(act) => {
            use crate::gameplay::FellowshipCommand as C;
            let (status, why) = binding.fellowship_said(match act {
                FellowshipAct::Create(name) => C::Create {
                    name,
                    share_xp: true,
                },
                FellowshipAct::Recruit(id) => C::Recruit(ObjectRef::Guid(id)),
                FellowshipAct::Dismiss(id) => C::Dismiss(ObjectRef::Guid(id)),
                FellowshipAct::Leave => C::Quit { disband: false },
                FellowshipAct::Disband => C::Quit { disband: true },
                FellowshipAct::Leader(id) => C::AssignLeader(ObjectRef::Guid(id)),
                FellowshipAct::SetOpen(open) => C::SetOpen(open),
            });
            outcome(status, why.as_deref())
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
        AgentRequest::Tell { target, text } => tell(binding, &target, &text),
        AgentRequest::Command(line) => {
            if agent_command::parse(&line).is_some() {
                // The player's own switch; the agent has its own.
                verdict(
                    "refused",
                    Some("only the player types /agent; hold yourself with agent.pause"),
                )
            } else {
                ran(&binding.run(SessionCommand::Chat(line)))
            }
        }
    })
}

/// What the agent began ends.
fn let_go(binding: &mut PluginBinding<'_>) {
    if let Some(link) = binding.link.as_mut() {
        binding
            .state
            .end_the_agents_doings(link.outbox, link.active, link.clocks);
    }
}

/// The agent holds itself, or lets go of its own hold; the player's stays.
fn pause(binding: &mut PluginBinding<'_>, paused: bool) -> Node {
    let agent = &mut binding.state.plugin_services.agent;
    agent.hold(Holder::Agent, paused);
    let holder = agent.holder();
    if agent.take_let_go() {
        let_go(binding);
    }
    object([
        ("ok", boolean(holder.is_some() == paused)),
        (
            "status",
            text(if holder.is_some() { "held" } else { "released" }),
        ),
        ("notice", optional(holder.map(Holder::why), text)),
    ])
}

// --- Plugins -------------------------------------------------------------------

/// Calls a plugin's service as [`AGENT_OWNER`]: its answer as the JSON it
/// is.
fn plugin_call(
    binding: &mut PluginBinding<'_>,
    plugins: Option<&mut PluginSession>,
    service: &str,
    request: String,
) -> AgentReply {
    if request.len() > MAX_PAYLOAD {
        return Err(AgentError::bad_params(format!(
            "request is larger than the {MAX_PAYLOAD}-byte limit"
        )));
    }
    let Some(plugins) = plugins else {
        return Err(AgentError::new(
            codes::NO_SERVICE,
            "this session runs no plugins",
        ));
    };
    let reply = plugins
        .call_service(AGENT_OWNER, service, request.into_bytes(), binding)
        .map_err(|error| service_error(service, &error))?;
    Ok(ac_host::json::parse(&reply).unwrap_or_else(|_| {
        object([
            ("text", text(&String::from_utf8_lossy(&reply))),
            ("notice", text("the service's answer is not JSON")),
        ])
    }))
}

/// Why a service gave no answer, in words an agent can act on.
fn service_error(service: &str, error: &ServiceError) -> AgentError {
    let stopped = "the client stopped the plugin, and it may have done part of what was asked";
    match error {
        ServiceError::NotFound => AgentError::new(
            codes::NO_SERVICE,
            format!("no plugin offers {service}; plugins lists what is on offer"),
        ),
        ServiceError::Refused(why) => AgentError::new(
            codes::SERVICE_REFUSED,
            format!("{service} refused the request: {why}"),
        ),
        ServiceError::TimedOut => AgentError::new(
            codes::SERVICE_FAILED,
            format!("{service} did not answer in time; {stopped}"),
        ),
        ServiceError::Faulted => AgentError::new(
            codes::SERVICE_FAILED,
            format!("{service} failed while answering; {stopped}"),
        ),
        ServiceError::TooLarge(limit) => AgentError::new(
            codes::SERVICE_FAILED,
            format!(
                "{service} answered with more than {limit} bytes, which are not carried; what was \
                 asked is done"
            ),
        ),
        other => AgentError::new(codes::SERVICE_REFUSED, format!("{service}: {other}")),
    }
}

/// What a plugin publishes about itself.
fn plugin_status(plugins: Option<&PluginSession>, owner: &str) -> Node {
    let owner = owner.trim();
    let values = plugins.map(|p| p.status().capture(owner));
    object([
        ("owner", text(owner)),
        (
            "running",
            boolean(plugins.is_some_and(|p| {
                p.loaded_ids()
                    .iter()
                    .any(|id| id.eq_ignore_ascii_case(owner))
            })),
        ),
        (
            "status",
            object(
                values
                    .iter()
                    .flatten()
                    .map(|(key, value)| (key.as_str(), published(value))),
            ),
        ),
    ])
}

/// A published value: the JSON where a plugin wrote an object or a list,
/// so it is not read as text inside text, else the text.
fn published(value: &str) -> Node {
    value
        .starts_with(['{', '['])
        .then(|| ac_host::json::parse(value.as_bytes()).ok())
        .flatten()
        .unwrap_or_else(|| text(value))
}

// --- The agent's hold ------------------------------------------------------------

/// Who holds the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holder {
    /// The player (`/agent pause`); only the player lets go.
    Player,
    /// The agent itself (`agent.pause`).
    Agent,
}

impl Holder {
    const fn name(self) -> &'static str {
        match self {
            Self::Player => "player",
            Self::Agent => "agent",
        }
    }

    /// Why the agent may not act, and how that ends.
    #[must_use]
    pub const fn why(self) -> &'static str {
        match self {
            Self::Player => "the player paused the agent; only the player lifts it (/agent resume)",
            Self::Agent => "the agent paused itself; agent.pause with paused false lifts it",
        }
    }
}

/// Whether the agent is held, by whom and why.
fn hold_members(holder: Option<Holder>) -> [(&'static str, Node); 3] {
    [
        ("held", boolean(holder.is_some())),
        ("by", optional(holder.map(Holder::name), text)),
        ("why", optional(holder.map(Holder::why), text)),
    ]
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

/// Tells someone something. An id the client does not know is refused: the
/// server would drop it without a word.
fn tell(binding: &mut PluginBinding<'_>, target: &TellTo, text: &str) -> Node {
    if !binding.in_world() {
        return verdict("unavailable", None);
    }
    match target {
        TellTo::Id(id) if binding.world_object(*id).is_none() => {
            verdict("invalid_target", Some("no object with that id is known"))
        }
        TellTo::Id(id) => yes(binding.chat_tell_object(*id, text)),
        TellTo::Name(name) => yes(binding.chat_tell_player(name, text)),
    }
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
        note_use(binding, id, r.status);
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
    note_use(binding, id, r.status);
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
        ("walk", object(walk_members(&walk))),
        (
            "agent",
            object(hold_members(binding.state.plugin_services.agent.holder())),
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
    let me = binding.state.world.player_guid();
    let mut found: Vec<_> = binding
        .world_objects()
        .into_iter()
        .filter(|o| o.position.is_some() && o.container_id == 0 && o.wielder_id == 0)
        .filter(|o| Some(o.object_id) != me)
        .filter(|o| is_class(o.object_class, query.class.as_deref()))
        .filter(|o| contains(&o.name, query.name.as_deref()))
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

/// Whether `name` contains what is asked for, ignoring case.
fn contains(name: &str, wanted: Option<&str>) -> bool {
    wanted.is_none_or(|w| {
        w.is_empty()
            || name
                .as_bytes()
                .windows(w.len())
                .any(|part| part.eq_ignore_ascii_case(w.as_bytes()))
    })
}

/// Whether `class` is the one asked for.
fn is_class<C: Debug>(class: C, wanted: Option<&str>) -> bool {
    wanted.is_none_or(|w| crate::agent::snake_name(class) == w)
}

/// `node`, an object, with `more` members after its own.
fn joined<'a>(node: Node, more: impl IntoIterator<Item = (&'a str, Node)>) -> Node {
    let (mut node, more) = (node, object(more));
    if let (Value::Object(members), Value::Object(more)) = (&mut node.value, more.value) {
        members.extend(more);
    }
    node
}

/// One object, with what the client knows of it beyond a list's entry.
fn one_object(binding: &PluginBinding<'_>, id: u32) -> Node {
    let Some(o) = binding.world_object(id) else {
        return null();
    };
    let door = binding.navigation_object(id).filter(|n| n.is_door);
    let door = door.map(|d| {
        (
            "door",
            object([
                ("open", boolean(d.is_open)),
                // Told by an appraisal only.
                (
                    "locked",
                    optional(d.has_lock_state.then_some(d.is_locked), boolean),
                ),
                (
                    "lock_difficulty",
                    optional(
                        Some(d.lock_difficulty).filter(|difficulty| *difficulty != 0),
                        integer,
                    ),
                ),
            ]),
        )
    });
    joined(
        world_object_json(&o, distance_to(binding, id)),
        std::iter::once(("appraised", boolean(o.has_appraisal_data))).chain(door),
    )
}

/// Everything the client holds about an object: what its description said
/// and, once it is appraised, the rest.
fn item(binding: &PluginBinding<'_>, id: u32) -> Node {
    let (Some(o), Some(p)) = (binding.world_object(id), binding.world_properties(id)) else {
        return null();
    };
    lean(
        [
            ("id", integer(id)),
            ("name", text(&o.name)),
            ("class", name(o.object_class)),
            ("appraised", boolean(o.has_appraisal_data)),
            ("appraisal_failed", boolean(o.last_appraisal_unsuccessful)),
            (
                "spells",
                array(o.spell_ids.iter().map(|spell| {
                    let known = binding.spells_get(*spell);
                    object([
                        ("id", integer(*spell)),
                        ("name", optional(known.as_ref(), |s| text(&s.name))),
                    ])
                })),
            ),
            (
                "weapon",
                optional(p.weapon.as_ref(), |w| {
                    lean(
                        [
                            ("damage", integer(w.damage)),
                            ("damage_variance", rounded(w.damage_variance, 3)),
                            ("damage_mod", rounded(w.damage_mod, 3)),
                            (
                                "damage_type",
                                text(
                                    &damage_type_text(w.damage_type.cast_unsigned()).to_lowercase(),
                                ),
                            ),
                            ("damage_bits", integer(w.damage_type)),
                            ("skill", text(&binding.skill_name(w.weapon_skill))),
                            ("speed", integer(w.weapon_time)),
                            ("offense", rounded(w.weapon_offense, 3)),
                            ("max_velocity", rounded(w.max_velocity, 2)),
                        ],
                        &[],
                    )
                }),
            ),
            (
                "armor",
                optional(p.armor.as_ref(), |a| {
                    let part = |value: f32| rounded(f64::from(value), 3);
                    object([
                        ("level", integer(a.armor_level)),
                        ("slash", part(a.slash_mod)),
                        ("pierce", part(a.pierce_mod)),
                        ("bludgeon", part(a.bludgeon_mod)),
                        ("cold", part(a.cold_mod)),
                        ("fire", part(a.fire_mod)),
                        ("acid", part(a.acid_mod)),
                        ("electric", part(a.electric_mod)),
                        ("nether", part(a.nether_mod)),
                    ])
                }),
            ),
            (
                "creature",
                optional(p.creature.as_ref(), |c| {
                    let health = object([
                        ("health", integer(c.health)),
                        ("max_health", integer(c.max_health)),
                    ]);
                    let more = c.attributes.as_ref().map(|a| {
                        [
                            ("stamina", integer(a.stamina)),
                            ("max_stamina", integer(a.max_stamina)),
                            ("mana", integer(a.mana)),
                            ("max_mana", integer(a.max_mana)),
                            ("strength", integer(a.strength)),
                            ("endurance", integer(a.endurance)),
                            ("quickness", integer(a.quickness)),
                            ("coordination", integer(a.coordination)),
                            ("focus", integer(a.focus)),
                            ("self", integer(a.self_)),
                        ]
                    });
                    joined(health, more.into_iter().flatten())
                }),
            ),
            ("properties", properties_json(&p)),
        ],
        &["appraised"],
    )
}

/// `PKDamageRating` as `pk_damage_rating`: a property's name as answers
/// write it.
fn property_name(name: &str) -> String {
    let letters: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len() + 4);
    for (i, c) in letters.iter().enumerate() {
        let before = i.checked_sub(1).map(|b| letters[b]);
        let starts_a_word = c.is_ascii_uppercase()
            && before.is_some_and(|b| {
                !b.is_ascii_uppercase() || letters.get(i + 1).is_some_and(char::is_ascii_lowercase)
            });
        if starts_a_word {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// An object's properties by name, those that say nothing left out. A few
/// names stand for a property of two types: the second is told with its
/// type in front, as one the client has no name for is, with its number.
fn properties_json(p: &ItemProperties) -> Node {
    let mut told: BTreeMap<String, Node> = BTreeMap::new();
    let mut tell = |of: &str, id: u32, name: Option<&str>, value: Node| {
        let name = name.map_or_else(|| format!("{of}_{id}"), property_name);
        let name = if told.contains_key(&name) {
            format!("{of}_{name}")
        } else {
            name
        };
        told.insert(name, value);
    };
    for (id, value) in &p.ints {
        tell("int", *id, PropertyInt(*id).name(), integer(*value));
    }
    for (id, value) in &p.int64s {
        tell("int64", *id, PropertyInt64(*id).name(), integer(*value));
    }
    for (id, value) in &p.floats {
        tell("float", *id, PropertyFloat(*id).name(), rounded(*value, 4));
    }
    for (id, value) in &p.bools {
        tell("bool", *id, PropertyBool(*id).name(), boolean(*value));
    }
    for (id, value) in &p.strings {
        tell("string", *id, PropertyString(*id).name(), text(value));
    }
    for (id, value) in &p.data_ids {
        tell("data_id", *id, PropertyDataId(*id).name(), integer(*value));
    }
    for (id, value) in &p.instance_ids {
        let name = PropertyInstanceId(*id).name();
        tell("object_id", *id, name, integer(*value));
    }
    lean(
        told.iter()
            .map(|(name, value)| (name.as_str(), value.clone())),
        &[],
    )
}

fn inventory(binding: &PluginBinding<'_>, query: &ItemQuery) -> Node {
    array(
        binding
            .items_owned()
            .iter()
            .filter(|i| is_class(i.object_class, query.class.as_deref()))
            .filter(|i| contains(&i.name, query.name.as_deref()))
            .take(query.limit.unwrap_or(usize::MAX))
            .map(item_json),
    )
}

fn item_json(i: &InventoryItem) -> Node {
    lean(
        [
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
            ("workmanship", rounded(f64::from(i.workmanship), 2)),
        ],
        &["slot"],
    )
}

fn spell_json(s: &SpellInfo) -> Node {
    lean(
        [
            ("id", integer(s.spell_id)),
            ("name", text(&s.name)),
            ("school", integer(s.school)),
            ("tier", integer(s.tier)),
            ("mana_cost", integer(s.mana_cost)),
            ("self_targeted", boolean(s.is_self_targeted)),
            ("offensive", boolean(s.is_offensive)),
            ("untargeted", boolean(s.is_untargeted)),
        ],
        &[],
    )
}

/// How many other spells a name that fits several lists.
const OTHER_SPELLS: usize = 20;

/// One spell of the table, with whether the character could cast it.
fn one_spell(binding: &PluginBinding<'_>, spell: &SpellRef) -> AgentReply {
    let named = match spell {
        SpellRef::Id(id) => vec![Named {
            fit: Fit::Exact,
            id: *id,
            name: "",
        }],
        SpellRef::Name(name) => spells_named(binding, name),
    };
    let found = named.first().and_then(|first| binding.spells_get(first.id));
    let (Some(first), Some(s)) = (named.first(), found) else {
        return Err(AgentError::bad_params(match spell {
            SpellRef::Id(id) => format!("no spell {id}"),
            SpellRef::Name(name) => format!("no spell named {name}"),
        }));
    };
    // A part of a name may have meant another one.
    let others = named[1..]
        .iter()
        .filter(|_| first.fit != Fit::Exact)
        .take(OTHER_SPELLS)
        .map(|other| object([("id", integer(other.id)), ("name", text(other.name))]));
    Ok(lean(
        [
            ("id", integer(s.spell_id)),
            ("name", text(&s.name)),
            ("description", text(&s.description)),
            ("known", boolean(binding.spells_is_known(s.spell_id))),
            (
                "components_carried",
                boolean(binding.magic_has_components(s.spell_id)),
            ),
            ("school", integer(s.school)),
            ("school_name", text(&binding.skill_name(s.school))),
            ("difficulty", integer(s.difficulty)),
            ("mana_cost", integer(s.mana_cost)),
            ("seconds", rounded(f64::from(s.duration_seconds), 1)),
            ("family", integer(s.family)),
            ("tier", integer(s.tier)),
            ("self_targeted", boolean(s.is_self_targeted)),
            ("untargeted", boolean(s.is_untargeted)),
            ("beneficial", boolean(s.is_beneficial)),
            ("offensive", boolean(s.is_offensive)),
            ("debuff", boolean(s.is_debuff)),
            ("fellowship", boolean(s.is_fellowship)),
            ("projectile", boolean(s.is_projectile)),
            ("damage_over_time", boolean(s.is_damage_over_time)),
            ("others", array(others)),
        ],
        &["known", "components_carried"],
    ))
}

/// The enchantments on the character; those a stronger one of their family
/// surpasses are there too, without `in_effect`.
fn enchantments(binding: &PluginBinding<'_>) -> Node {
    let Some(book) = binding.state.world.spellbook() else {
        return array([]);
    };
    let now = binding.session_seconds();
    let in_effect: Vec<(u32, u32)> = book
        .enchantments_in_effect_snapshot()
        .iter()
        .map(|r| (r.spell_id, r.caster_guid))
        .collect();
    array(
        super::agent_watch::castings(book)
            .into_iter()
            .map(|((spell, caster), (ends, _))| {
                let meta = book.try_get_metadata(spell);
                lean(
                    [
                        ("spell", integer(spell)),
                        ("name", optional(meta.map(|m| m.name.as_str()), text)),
                        ("family", integer(meta.map_or(0, |m| m.family))),
                        ("tier", integer(meta.map_or(0, |m| m.generation))),
                        ("seconds_remaining", rounded((ends - now).max(0.0), 1)),
                        ("caster", integer(caster)),
                        ("in_effect", boolean(in_effect.contains(&(spell, caster)))),
                    ],
                    &["seconds_remaining"],
                )
            }),
    )
}

fn fellowship(binding: &PluginBinding<'_>) -> Node {
    let f = binding.fellowship_state();
    let members = binding.fellowship_members(true);
    let vital = |current: u32, maximum: u32| vitals_json((current, maximum, 0));
    let person = |m: &AllegianceMember| {
        lean(
            [
                ("id", integer(m.object_id)),
                ("name", text(&m.name)),
                ("level", integer(m.level)),
                ("rank", integer(m.rank)),
                ("online", boolean(m.is_online)),
            ],
            &[],
        )
    };
    let allegiance = binding.allegiance_state();
    object([
        (
            "fellowship",
            optional(f.is_in_fellowship.then_some(&f), |f| {
                object([
                    ("name", text(&f.name)),
                    ("leader", integer(f.leader_id)),
                    ("open", boolean(f.is_open)),
                    ("locked", boolean(f.is_locked)),
                    ("shares_experience", boolean(f.shares_experience)),
                    ("splits_evenly", boolean(f.splits_experience_evenly)),
                    (
                        "members",
                        array(members.iter().map(|m| {
                            lean(
                                [
                                    ("id", integer(m.object_id)),
                                    ("name", text(&m.name)),
                                    ("level", integer(m.level)),
                                    // Missing: out of sight.
                                    ("distance", metres(m.distance)),
                                    ("health", vital(m.current_health, m.max_health)),
                                    ("stamina", vital(m.current_stamina, m.max_stamina)),
                                    ("mana", vital(m.current_mana, m.max_mana)),
                                    (
                                        "vitals_age",
                                        optional(m.vitals_age_seconds, |age| rounded(age, 0)),
                                    ),
                                ],
                                &["distance", "vitals_age"],
                            )
                        })),
                    ),
                ])
            }),
        ),
        (
            "allegiance",
            optional(
                (allegiance.is_known && allegiance.monarch_id != 0).then_some(&allegiance),
                |a| {
                    object([
                        ("name", text(&a.name)),
                        ("rank", integer(a.rank)),
                        ("members", integer(a.member_count)),
                        ("monarch", optional(a.monarch.as_ref(), person)),
                        ("patron", optional(a.patron.as_ref(), person)),
                        ("vassals", array(a.vassals.iter().map(person))),
                    ])
                },
            ),
        ),
    ])
}

fn recalls(binding: &PluginBinding<'_>) -> Node {
    let r = binding.recall_state();
    object([
        (
            "places",
            array(r.locations.iter().map(|l| {
                object([
                    ("to", name(l.kind)),
                    ("name", text(&l.name)),
                    ("position", position_json(&l.position)),
                ])
            })),
        ),
        (
            "last",
            optional(
                (r.last_request.revision != 0).then_some(&r.last_request),
                |last| object([("to", name(last.kind)), ("status", name(last.status))]),
            ),
        ),
    ])
}

/// Raises a stat or trains a skill, or only says what that would cost.
fn advance(
    binding: &mut PluginBinding<'_>,
    kind: AdvancementKind,
    stat: &StatRef,
    ranks: u32,
    preview: bool,
) -> AgentReply {
    let stat_id = match stat {
        StatRef::Id(id) => *id,
        StatRef::Name(name) => find_stat(binding, kind, name, preview)?,
    };
    let request = RankAdvancement {
        kind,
        stat_id,
        ranks,
    };
    let r = binding.character_advance_ranks(request, !preview);
    let taken = if preview {
        RankAdvancementStatus::Affordable
    } else {
        RankAdvancementStatus::Sent
    };
    Ok(object([
        ("ok", boolean(r.status == taken)),
        ("status", name(r.status)),
        ("notice", optional(r.notice.as_deref(), text)),
        ("id", integer(stat_id)),
        ("name", optional(r.name.as_deref(), text)),
        // Experience, or credits for training.
        ("cost", integer(r.cost)),
        ("ranks", integer(r.ranks)),
    ]))
}

/// The stat of `kind` a name means: the one of that name or, when a
/// `part` of it will do (nothing is spent), the only one that contains it.
fn find_stat(
    binding: &PluginBinding<'_>,
    kind: AdvancementKind,
    name: &str,
    part: bool,
) -> Result<u32, AgentError> {
    let (what, stats): (&str, Vec<(u32, String)>) = match kind {
        AdvancementKind::Attribute => (
            "attribute",
            binding
                .character_attributes()
                .into_iter()
                .map(|a| (a.stat_id, a.name))
                .collect(),
        ),
        AdvancementKind::Vital => (
            "vital",
            binding
                .character_vitals()
                .into_iter()
                .map(|v| (v.stat_id, v.name))
                .collect(),
        ),
        AdvancementKind::Skill | AdvancementKind::TrainSkill => (
            "skill",
            binding
                .character_skills()
                .into_iter()
                .map(|s| (s.skill_id, s.name))
                .collect(),
        ),
    };
    let wanted = name.trim();
    if let Some((id, _)) = stats.iter().find(|(_, n)| n.eq_ignore_ascii_case(wanted)) {
        return Ok(*id);
    }
    let like: Vec<&(u32, String)> = stats
        .iter()
        .filter(|(_, n)| contains(n, Some(wanted)))
        .collect();
    let refuse = |why: String| Err(AgentError::bad_params(why));
    match like.as_slice() {
        [] => refuse(format!("the character has no {what} named {wanted}")),
        [(id, _)] if part => Ok(*id),
        like => {
            let names: Vec<String> = like
                .iter()
                .map(|(id, name)| format!("{name} (id {id})"))
                .collect();
            refuse(format!(
                "no {what} is named {wanted}; give the whole name or the id: {}",
                names.join(", ")
            ))
        }
    }
}

fn hostile_json(t: &CombatTarget) -> Node {
    lean(
        [
            ("id", integer(t.object_id)),
            ("name", text(&t.name)),
            ("wcid", integer(t.weenie_class_id)),
            ("distance", metres(t.distance)),
            ("angle", rounded(f64::from(t.relative_angle_degrees), 1)),
            // Missing: not known yet.
            (
                "health",
                optional(t.is_health_known.then_some(t.health_fraction), |h| {
                    rounded(f64::from(h), 3)
                }),
            ),
            ("species", text(&t.species_name)),
            ("dead", boolean(t.is_dead)),
        ],
        &["distance", "health"],
    )
}

fn corpse_json(c: &LootContainer) -> Node {
    object([
        ("id", integer(c.object_id)),
        ("name", text(&c.name)),
        ("distance", metres(c.distance)),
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
    note_use(binding, id, r.status);
    outcome(r.status, r.notice.as_deref())
}

/// Remembers a use or pickup of the agent's that went out: the server may
/// walk the character a long way for it, which a hold ends.
fn note_use(binding: &mut PluginBinding<'_>, id: u32, status: ItemStatus) {
    if status == ItemStatus::Started {
        binding.state.plugin_services.agent.using = Some(id);
    }
}

fn cast(binding: &mut PluginBinding<'_>, spell: &SpellRef, target: Option<u32>) -> AgentReply {
    let spell_id = match spell {
        SpellRef::Id(id) => *id,
        SpellRef::Name(name) => match spells_named(binding, name).first() {
            Some(found) => found.id,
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

/// How well a spell's name fits the one asked for, the best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fit {
    Exact,
    /// It contains it.
    Part,
}

/// A spell that a name fits.
struct Named<'a> {
    fit: Fit,
    id: u32,
    name: &'a str,
}

/// The spells a name fits, the likeliest meant first: the one of that name,
/// then those containing it, in each case the ones the character knows
/// before the others, so that casting one it does not know says so.
fn spells_named<'a>(binding: &'a PluginBinding<'_>, name: &str) -> Vec<Named<'a>> {
    let wanted = name.trim();
    let Some(book) = binding
        .state
        .world
        .spellbook()
        .filter(|_| !wanted.is_empty())
    else {
        return Vec::new();
    };
    let table = book.metadata();
    let mut found: Vec<Named<'_>> = table
        .spell_ids()
        .filter_map(|id| {
            let name = table.get(id)?.name.as_str();
            let fit = if name.eq_ignore_ascii_case(wanted) {
                Fit::Exact
            } else if contains(name, Some(wanted)) {
                Fit::Part
            } else {
                return None;
            };
            Some(Named { fit, id, name })
        })
        .collect();
    found.sort_by_key(|n| (n.fit, !book.knows(n.id), n.id));
    found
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
    /// What the agent used or picked up last, until someone else uses
    /// something or moves the character. Whether the server still works on
    /// it is the inventory's to say.
    pub(crate) using: Option<u32>,
    held_by_player: bool,
    held_by_agent: bool,
    /// A hold began, and what the agent has under way has not been ended.
    let_go_due: bool,
    statuses: StatusWatch,
}

/// How often what the plugins publish is compared: a plugin may publish on
/// every tick.
const STATUS_EVERY: Duration = Duration::from_secs(1);

/// What the plugins published when the agents were last told.
#[derive(Debug, Default)]
struct StatusWatch {
    read: Option<Duration>,
    revision: u64,
    told: BTreeMap<(String, String), String>,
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

    /// Tells the listener what changed on the plugins' status board since
    /// the last look, at most once every [`STATUS_EVERY`].
    pub fn observe_plugins(&mut self, board: &StatusBoard, now: Duration) {
        let watch = &mut self.statuses;
        if self.to.is_none()
            || board.revision() == watch.revision
            || watch
                .read
                .is_some_and(|read| now.saturating_sub(read) < STATUS_EVERY && now >= read)
        {
            return;
        }
        watch.read = Some(now);
        watch.revision = board.revision();
        let before = std::mem::replace(&mut watch.told, board.values().clone());
        let gone = before
            .keys()
            .filter(|slot| !watch.told.contains_key(*slot))
            .map(|slot| (slot, null()));
        let changed = watch
            .told
            .iter()
            .filter(|(slot, value)| before.get(*slot) != Some(*value))
            .map(|(slot, value)| (slot, published(value)));
        let told: Vec<Node> = gone
            .chain(changed)
            .map(|((owner, key), value)| {
                object([("owner", text(owner)), ("key", text(key)), ("value", value)])
            })
            .collect();
        for data in told {
            self.hear(AgentFeed::Derived {
                kind: EventKind::PluginStatus,
                data,
            });
        }
    }

    /// Who holds the agent, if anyone: the player before itself.
    #[must_use]
    pub fn holder(&self) -> Option<Holder> {
        if self.held_by_player {
            Some(Holder::Player)
        } else {
            self.held_by_agent.then_some(Holder::Agent)
        }
    }

    /// `by` takes hold of the agent or lets go. The player letting go ends
    /// the agent's own hold too; the agent never lifts the player's. A hold
    /// that begins leaves the agent's attack and walk to be ended
    /// ([`Self::take_let_go`]).
    pub fn hold(&mut self, by: Holder, held: bool) {
        let before = self.holder();
        match by {
            Holder::Agent => self.held_by_agent = held,
            Holder::Player => {
                self.held_by_player = held;
                self.held_by_agent &= held;
            }
        }
        let holder = self.holder();
        if holder == before {
            return;
        }
        // One let go again before it took effect has nothing left to end.
        self.let_go_due = holder.is_some() && (self.let_go_due || before.is_none());
        let changed_by = ("changed_by", text(by.name()));
        self.hear(AgentFeed::Derived {
            kind: EventKind::Agent,
            data: object(hold_members(holder).into_iter().chain([changed_by])),
        });
    }

    /// Whether a hold began since the last call: the agent's attack and
    /// walk are to end now.
    pub fn take_let_go(&mut self) -> bool {
        std::mem::take(&mut self.let_go_due)
    }

    /// Carries out a `/agent` line; what to tell the player. One that was
    /// not `typed` by the player (a plugin wrote it, or another client sent
    /// it) may only ask how the agent stands.
    pub fn command(
        &mut self,
        command: Result<AgentCommand, &'static str>,
        typed: bool,
    ) -> &'static str {
        match command {
            Err(help) => help,
            Ok(AgentCommand::Pause | AgentCommand::Resume) if !typed => {
                "Only the player pauses or resumes the agent, by typing it in this client."
            }
            Ok(AgentCommand::Pause) => {
                self.hold(Holder::Player, true);
                "The agent is paused: it can look and stop, nothing else. What a plugin does (a \
                 bot it started) goes on. /agent resume lets it act again."
            }
            Ok(AgentCommand::Resume) if self.holder().is_none() => "The agent is not paused.",
            Ok(AgentCommand::Resume) => {
                self.hold(Holder::Player, false);
                "The agent may act again."
            }
            Ok(AgentCommand::Status) => match self.holder() {
                Some(Holder::Player) => "The agent is paused. /agent resume lets it act again.",
                Some(Holder::Agent) => {
                    "The agent paused itself. /agent resume lets it act again; /agent pause \
                     keeps it paused."
                }
                None if self.is_listening() => {
                    "The agent bridge is on and an agent may act. /agent pause holds it."
                }
                None => "The agent bridge is off: no agent can reach this session.",
            },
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
        ("damage_fraction", rounded(fraction, 3)),
    ])
}
