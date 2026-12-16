//! The agent bridge's requests against the runtime owners, through the
//! same binding the plugin tests use.

use std::sync::mpsc;

use ac_plugin::abi::Event;
use ac_plugin::abi::world::{ObjectChange, ObjectChangeKind};

use super::agent::{AgentListener, serve};
use super::events_tests::described;
use super::tests::{PLAYER, in_world, with_binding};
use super::*;
use crate::agent::{
    AgentEar, AgentFeed, AgentRequest, GoToTarget, ItemQuery, SpellRef, TellTo, to_line,
};
use crate::communication::{ClientConfirmation, CommunicationPaths};
use crate::navigation::walk_tests::{self, Session};
use crate::session::{HostEvent, Outbox};
use ac_core::items::{ItemType, PublicWeenieFlags};
use ac_plugin::abi::combat::AttackHeight;
use ac_proto::GameActionType;

const MONSTER: u32 = 0x5000_0010;
const CELL: u32 = 0xA9B4_0031;

fn ear(feed: mpsc::Sender<AgentFeed>, object_updates: bool) -> AgentEar {
    AgentEar {
        feed,
        object_updates,
    }
}

/// Whether one of `bodies` is the game action `action`.
fn acted(bodies: &[Vec<u8>], action: GameActionType) -> bool {
    bodies
        .iter()
        .any(|b| b.get(8..12) == Some(&action.0.to_le_bytes()[..]))
}

fn line(binding: &mut PluginBinding<'_>, request: AgentRequest) -> String {
    to_line(&serve(binding, None, request).expect("answered"))
}

#[test]
fn state_names_the_character_in_the_world() {
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let answer = line(b, AgentRequest::State);
        assert!(
            answer.starts_with(r#"{"in_world":true,"character":{"id":"#),
            "{answer}"
        );
        assert!(answer.contains(&format!(r#""id":{PLAYER}"#)), "{answer}");
        // Nothing is open and nothing is selected.
        assert!(answer.contains(r#""question":null"#), "{answer}");
        assert!(answer.contains(r#""vendor":null"#), "{answer}");
        assert!(
            answer.contains(r#""selection":{"selected":null"#),
            "{answer}"
        );
    });
}

#[test]
fn character_reads_the_ranks_and_experience_the_plugins_read() {
    // The fixture character of the plugin tests: melee defence (6) at 37
    // ranks and 4242 spent, endurance (2) at 11 ranks and 1234 spent.
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let answer = line(b, AgentRequest::Character);
        assert!(
            answer.contains(r#""id":6,"name":"#)
                && answer.contains(r#""ranks":37,"xp_spent":4242"#),
            "{answer}"
        );
        assert!(answer.contains(r#""ranks":11,"xp_spent":1234"#), "{answer}");
    });
}

#[test]
fn before_the_world_actions_are_unavailable_and_reads_are_empty() {
    let mut state = SessionState::new(CommunicationPaths::default());
    let (events, _host) = mpsc::channel();
    let mut binding = PluginBinding::offline(&mut state, &events, 0);
    let answer = line(&mut binding, AgentRequest::State);
    assert!(
        answer.starts_with(r#"{"in_world":false,"character":null"#),
        "{answer}"
    );
    assert_eq!(
        line(&mut binding, AgentRequest::Inventory(ItemQuery::default())),
        "[]"
    );
    let give = line(
        &mut binding,
        AgentRequest::Give {
            item: 1,
            target: 2,
            amount: 0,
        },
    );
    assert!(
        give.starts_with(r#"{"ok":false,"status":"unavailable""#),
        "{give}"
    );
    let walk = line(
        &mut binding,
        AgentRequest::GoTo {
            target: GoToTarget::Object(5),
            arrival: 1.0,
        },
    );
    assert!(walk.starts_with(r#"{"ok":false"#), "{walk}");
    assert!(binding.deferred.is_empty());
}

#[test]
fn an_answer_needs_an_open_question() {
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let answer = line(
            b,
            AgentRequest::Answer {
                accept: true,
                context: None,
            },
        );
        assert_eq!(
            answer,
            r#"{"ok":false,"status":"unavailable","notice":"no question is open"}"#
        );
    });
}

#[test]
fn a_tell_reaches_a_name_anywhere_and_an_id_only_when_it_is_known() {
    let mut state = in_world();
    let tell = |state: &mut _, target, text: &str| {
        let mut outbox = Outbox::new();
        let mut answer = String::new();
        with_binding(state, &mut outbox, |b| {
            answer = line(
                b,
                AgentRequest::Tell {
                    target,
                    text: text.into(),
                },
            );
        });
        let sent: Vec<Vec<u8>> = outbox.drain().map(|o| o.body).collect();
        (answer, sent)
    };
    // Nobody here has the name. It and the words go as they are: a comma,
    // which ends a typed tell's name, ends nothing here.
    for (name, text) in [("Far Friend", "/quit, please"), ("Far, /quit", "now")] {
        let (answer, sent) = tell(&mut state, TellTo::Name(name.into()), text);
        assert!(
            answer.starts_with(r#"{"ok":true,"status":"sent""#),
            "{answer}"
        );
        let [body] = sent.as_slice() else {
            panic!("one message: {sent:?}");
        };
        let sequence = u32::from_le_bytes(body[4..8].try_into().unwrap());
        assert_eq!(
            *body,
            ac_proto::chat::build_tell(sequence, name, text).unwrap()
        );
    }

    let (answer, sent) = tell(&mut state, TellTo::Id(0x5000_7777), "hello");
    assert!(answer.contains(r#""status":"invalid_target""#), "{answer}");
    assert!(sent.is_empty(), "{sent:?}");
    let (answer, sent) = tell(&mut state, TellTo::Id(PLAYER), "hello");
    assert!(answer.contains(r#""status":"sent""#), "{answer}");
    assert!(acted(&sent, GameActionType::TALK_DIRECT));
}

#[test]
fn speech_goes_to_the_server() {
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let answer = line(b, AgentRequest::Say("hello".into()));
        assert!(
            answer.starts_with(r#"{"ok":true,"status":"sent""#),
            "{answer}"
        );
    });
    assert!(!outbox.is_empty(), "the speech went out");
}

#[test]
fn a_spell_named_that_does_not_exist_is_a_bad_request() {
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let error = serve(
            b,
            None,
            AgentRequest::Cast {
                spell: crate::agent::SpellRef::Name("No Such Spell".into()),
                target: None,
            },
        )
        .unwrap_err();
        assert_eq!(error.code, crate::agent::codes::BAD_PARAMS);
    });
}

#[test]
fn the_listener_hears_events_but_not_the_plugins_chat_copy() {
    let mut listener = AgentListener::default();
    // Nobody listens: nothing is kept.
    listener.hear_event(&Event::LoginComplete);
    let (to, heard) = mpsc::channel();
    listener.listen(Some(ear(to.clone(), false)));
    listener.hear_event(&Event::ObjectChanged(ObjectChange {
        object_id: 9,
        kind: ObjectChangeKind::Created,
        ..ObjectChange::default()
    }));
    listener.hear_event(&Event::StatusTextReceived("twice".into()));
    listener.hear_host_events(&[crate::session::HostEvent::StatusNotice {
        sequence: 1,
        text: "once".into(),
    }]);
    let got: Vec<AgentFeed> = heard.try_iter().collect();
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(matches!(&got[0], AgentFeed::Plugin(e) if matches!(**e, Event::ObjectChanged(_))));
    assert!(matches!(&got[1], AgentFeed::Status(t) if t == "once"));
    // What agents are never told is not handed on, and moves only when
    // asked for.
    let moved = Event::ObjectChanged(ObjectChange {
        object_id: 9,
        kind: ObjectChangeKind::Moved,
        ..ObjectChange::default()
    });
    listener.hear_event(&Event::WindowAttached(true));
    listener.hear_event(&moved);
    assert_eq!(heard.try_iter().count(), 0);
    listener.listen(Some(ear(to, true)));
    listener.hear_event(&moved);
    assert_eq!(heard.try_iter().count(), 1);
    // A listener that has gone is forgotten.
    drop(heard);
    listener.hear_event(&Event::LoginComplete);
    assert!(!listener.is_listening());
}

fn swing_at(target: u32) -> AgentRequest {
    AgentRequest::Attack {
        target,
        height: AttackHeight::Medium,
        power: 0.5,
    }
}

/// A character in the field, in melee combat and standing ready, with a
/// drudge beside it.
fn facing_a_drudge() -> Session {
    let mut session = Session::at(60.0, 150.0);
    let cell = session.state.world.object(walk_tests::PLAYER);
    let here = *cell.unwrap().position().unwrap();
    let mut drudge = described(
        MONSTER,
        1,
        "Drudge",
        ItemType::CREATURE.bits(),
        PublicWeenieFlags::ATTACKABLE.bits(),
        Some(here.cell_id),
    );
    if let ac_proto::Inbound::CreateObject(create) = &mut drudge {
        create.physics.position = Some(here);
    }
    // The bindings' clock reads 30 s.
    session.now = super::tests::CLOCKS.session;
    let clocks = session.clocks();
    session
        .state
        .apply(&drudge, &mut session.outbox, true, clocks);
    let Session { state, outbox, .. } = &mut session;
    with_binding(state, outbox, |b| {
        let mode = line(
            b,
            AgentRequest::CombatMode(ac_plugin::abi::combat::CombatMode::Melee),
        );
        assert!(mode.starts_with(r#"{"ok":true"#), "{mode}");
    });
    session
}

/// Runs `frames` of the session and returns what went to the server.
fn sent_over(session: &mut Session, frames: u32) -> Vec<Vec<u8>> {
    let mut sent = Vec::new();
    for _ in 0..frames {
        session.now += std::time::Duration::from_micros(16_667);
        let clocks = session.clocks();
        session
            .state
            .advance_movement(&mut session.outbox, true, clocks);
        session.state.tick(&mut session.outbox, true, clocks);
        sent.extend(session.outbox.drain().map(|o| o.body));
    }
    sent
}

// The bar only ever fills while the key is held: an attack that presses and
// never lets go says "started" and sends nothing.
#[test]
#[ignore = "needs the retail dat files"]
fn an_attack_sends_its_swing_and_stopping_it_is_a_success() {
    let mut session = facing_a_drudge();
    let Session { state, outbox, .. } = &mut session;
    with_binding(state, outbox, |b| {
        let answer = line(b, swing_at(MONSTER));
        assert_eq!(answer, r#"{"ok":true,"status":"started","notice":null}"#);
    });
    let sent = sent_over(&mut session, 90);
    assert!(
        acted(&sent, GameActionType::TARGETED_MELEE_ATTACK),
        "no swing reached the server"
    );
    let Session { state, outbox, .. } = &mut session;
    with_binding(state, outbox, |b| {
        let answer = line(b, AgentRequest::StopAttack);
        assert!(
            answer.starts_with(r#"{"ok":true,"status":"stopped""#),
            "{answer}"
        );
    });
}

#[test]
#[ignore = "needs the retail dat files"]
fn an_agent_that_leaves_ends_its_own_attack_and_no_one_elses() {
    let cancelled = |session: &mut Session| {
        session.outbox.drain().for_each(drop);
        let Session { state, outbox, .. } = session;
        with_binding(state, outbox, |b| {
            line(b, AgentRequest::LetGo);
        });
        let sent: Vec<Vec<u8>> = session.outbox.drain().map(|o| o.body).collect();
        acted(&sent, GameActionType::CANCEL_ATTACK)
    };
    let mut session = facing_a_drudge();
    let Session { state, outbox, .. } = &mut session;
    with_binding(state, outbox, |b| {
        assert!(line(b, swing_at(MONSTER)).starts_with(r#"{"ok":true"#));
    });
    sent_over(&mut session, 90);
    assert!(cancelled(&mut session), "its attack ends with it");

    // A plugin's swing is the plugin's.
    let mut session = facing_a_drudge();
    let Session { state, outbox, .. } = &mut session;
    with_binding(state, outbox, |b| {
        b.combat_begin_attack(ac_plugin::abi::combat::AttackRequest {
            target_id: MONSTER,
            height: AttackHeight::Medium,
            power: 0.5,
        });
    });
    assert!(!cancelled(&mut session), "a plugin's attack goes on");
}

// A hold ends what the agent has under way, whoever takes it: the player by
// typing, or the agent itself.
#[test]
#[ignore = "needs the retail dat files"]
fn a_hold_ends_the_agents_attack_and_walk() {
    for by_player in [true, false] {
        let mut session = facing_a_drudge();
        let Session { state, outbox, .. } = &mut session;
        with_binding(state, outbox, |b| {
            assert!(line(b, swing_at(MONSTER)).starts_with(r#"{"ok":true"#));
        });
        sent_over(&mut session, 90);
        let Session { state, outbox, .. } = &mut session;
        with_binding(state, outbox, |b| {
            let here = b.navigation_snapshot().position;
            let walk = AgentRequest::GoTo {
                target: GoToTarget::Place {
                    cell_id: here.cell_id,
                    east_west: here.east_west + 20.0 / 240.0,
                    north_south: here.north_south,
                    elevation: f64::NAN,
                },
                arrival: 1.0,
            };
            assert!(line(b, walk).starts_with(r#"{"ok":true"#));
        });
        outbox.drain().for_each(drop);
        if by_player {
            let pause = crate::session::SessionCommand::Chat("/agent pause".into());
            state.command(pause, outbox, true, super::tests::CLOCKS);
        } else {
            with_binding(state, outbox, |b| {
                line(b, AgentRequest::Pause(true));
            });
        }
        let sent: Vec<Vec<u8>> = outbox.drain().map(|o| o.body).collect();
        assert!(
            acted(&sent, GameActionType::CANCEL_ATTACK),
            "the attack goes on, held by the player: {by_player}"
        );
        // Within a moment: far too soon to have arrived.
        assert_eq!(
            session.run_until_settled(0.5),
            crate::navigation::WalkState::Stopped,
            "held by the player: {by_player}"
        );
    }
}

// The server walks the character to what it uses, however far off: a hold
// that let that go on would see it step into a portal. A plugin's use is
// the plugin's.
#[test]
#[ignore = "needs the retail dat files"]
fn a_hold_stops_the_character_on_its_way_to_what_the_agent_uses() {
    const PORTAL: u32 = 0x7000_0033;
    for by_agent in [true, false] {
        let mut session = Session::at(60.0, 150.0);
        let here = session.state.world.object(walk_tests::PLAYER);
        let mut there = *here.unwrap().position().unwrap();
        there.origin.x += 20.0;
        let fixed = PublicWeenieFlags::STUCK.bits();
        let mut portal = described(PORTAL, 1, "Gateway", 0x1_0000, fixed, Some(there.cell_id));
        if let ac_proto::Inbound::CreateObject(create) = &mut portal {
            create.physics.position = Some(there);
            if let Some(weenie) = &mut create.weenie {
                weenie.useability = Some(ac_core::items::ItemUseable::REMOTE.bits());
            }
        }
        session.now = super::tests::CLOCKS.session;
        let clocks = session.clocks();
        session
            .state
            .apply(&portal, &mut session.outbox, true, clocks);
        session.outbox.drain().for_each(drop);
        let Session { state, outbox, .. } = &mut session;
        with_binding(state, outbox, |b| {
            if by_agent {
                let used = line(
                    b,
                    AgentRequest::Use {
                        object: PORTAL,
                        target: None,
                    },
                );
                assert!(used.starts_with(r#"{"ok":true"#), "{used}");
            } else {
                let used = b.world_activate(PORTAL);
                assert_eq!(used.status, ac_plugin::abi::items::ItemStatus::Started);
            }
        });
        let used: Vec<Vec<u8>> = outbox.drain().map(|o| o.body).collect();
        assert!(acted(&used, GameActionType::USE), "the use went out");
        with_binding(state, outbox, |b| {
            line(b, AgentRequest::LetGo);
        });
        // The stop goes out with the next movement step.
        let mut sent: Vec<Vec<u8>> = outbox.drain().map(|o| o.body).collect();
        sent.extend(sent_over(&mut session, 5));
        assert_eq!(
            acted(&sent, GameActionType::MOVE_TO_STATE),
            by_agent,
            "used by the agent: {by_agent}"
        );
    }
}

// With no body to swing with, the key is not left held down.
#[test]
fn an_attack_the_character_is_not_ready_for_says_so_and_holds_no_key() {
    let mut state = in_world();
    state.world.apply(&described(
        MONSTER,
        1,
        "Drudge",
        ItemType::CREATURE.bits(),
        PublicWeenieFlags::ATTACKABLE.bits(),
        Some(CELL),
    ));
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let peace = line(b, swing_at(MONSTER));
        assert!(
            peace.contains("wrong_mode") && peace.contains("combat.mode"),
            "{peace}"
        );
        b.state
            .gameplay
            .set_combat_mode_for_tests(ac_core::combat::CombatMode::MELEE);
        let answer = line(b, swing_at(MONSTER));
        assert!(
            answer.starts_with(r#"{"ok":false,"status":"busy""#) && answer.contains("not ready"),
            "{answer}"
        );
        assert!(!b.combat_snapshot().request_in_progress);
    });
}

#[test]
fn selecting_says_whether_the_object_is_selected() {
    let mut state = in_world();
    state
        .world
        .apply(&described(MONSTER, 1, "Drudge", 0x10, 0x10, Some(CELL)));
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let unknown = line(b, AgentRequest::Select(0x7000_0001));
        assert!(unknown.starts_with(r#"{"ok":false"#), "{unknown}");
        for _ in 0..2 {
            // The second time it is selected already, which is no refusal.
            let answer = line(b, AgentRequest::Select(MONSTER));
            assert!(answer.starts_with(r#"{"ok":true"#), "{answer}");
        }
    });
}

/// The character with a main pack of `slots`.
fn give_pack(state: &mut SessionState, slots: i8) {
    let mut player = described(PLAYER, 1, "+Horan", 0x10, 0x8 | 0x10, Some(CELL));
    if let ac_proto::Inbound::CreateObject(create) = &mut player
        && let Some(weenie) = &mut create.weenie
    {
        weenie.items_capacity = Some(slots);
    }
    state.world.apply(&player);
}

#[test]
fn an_item_on_the_ground_is_picked_up_without_an_open_container() {
    const GEM: u32 = 0x7000_0010;
    const STATUE: u32 = 0x7000_0011;
    let mut state = in_world();
    give_pack(&mut state, 24);
    for (id, name, flags) in [
        (GEM, "Gem", 0),
        (STATUE, "Statue", PublicWeenieFlags::STUCK.bits()),
    ] {
        state.world.apply(&described(
            id,
            1,
            name,
            ItemType::GEM.bits(),
            flags,
            Some(CELL),
        ));
    }
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let pick = |object| AgentRequest::PickUp {
            object,
            main_pack: false,
        };
        let fixed = line(b, pick(STATUE));
        assert!(fixed.contains("cannot be picked up"), "{fixed}");
        let gem = line(b, pick(GEM));
        assert!(gem.starts_with(r#"{"ok":true,"status":"started""#), "{gem}");
    });
    assert!(
        acted(
            &outbox.drain().map(|o| o.body).collect::<Vec<_>>(),
            GameActionType::PUT_ITEM_IN_CONTAINER
        ),
        "the pickup went out"
    );
}

#[test]
fn an_item_that_fits_no_pack_is_not_said_to_be_picked_up() {
    const GEM: u32 = 0x7000_0010;
    let mut state = in_world();
    // A main pack of one slot, taken.
    give_pack(&mut state, 1);
    state.world.ingest_item(&ac_core::items::WeenieData {
        guid: 0x7000_0020,
        name: Some("Stone".into()),
        container_id: Some(PLAYER),
        ..ac_core::items::WeenieData::default()
    });
    state.world.apply(&described(
        GEM,
        1,
        "Gem",
        ItemType::GEM.bits(),
        0,
        Some(CELL),
    ));
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let gem = line(
            b,
            AgentRequest::PickUp {
                object: GEM,
                main_pack: false,
            },
        );
        assert!(
            gem.starts_with(r#"{"ok":false"#) && gem.contains("full"),
            "{gem}"
        );
    });
    assert!(outbox.is_empty());
}

#[test]
fn a_spell_is_found_among_the_known_ones_first() {
    let mut state = super::magic_tests::with_spells(
        vec![
            ac_core::spells::SpellMetadata::new(10, "Strength Self I", 1),
            ac_core::spells::SpellMetadata::new(11, "Strength Self VI", 1),
        ],
        &[11],
    );
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let cast = |b: &mut PluginBinding<'_>, name: &str| {
            line(
                b,
                AgentRequest::Cast {
                    spell: SpellRef::Name(name.into()),
                    target: None,
                },
            )
        };
        let known = cast(b, "strength self");
        assert!(known.contains(r#""spell":11"#), "{known}");
        // One that is not known is named, and refused as that.
        let unknown = cast(b, "Strength Self I");
        assert!(
            unknown.contains("unknown_spell") && unknown.contains(r#""spell":10"#),
            "{unknown}"
        );
    });
}

#[test]
fn a_spell_list_is_narrowed_by_name_and_length() {
    let mut spells: Vec<_> = (10..14)
        .map(|id| ac_core::spells::SpellMetadata::new(id, format!("Bolt {id}"), id))
        .collect();
    for spell in &mut spells {
        spell.duration = 60.0;
        spell.is_debuff = true;
        spell.is_offensive = true;
        spell.target_mask = 0x10;
    }
    let mut state = super::magic_tests::with_spells(spells, &[10, 11, 12, 13]);
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let mut count = |name: Option<&str>, limit| {
            line(
                b,
                AgentRequest::Spells {
                    list: ac_plugin::abi::magic::SpellList::Combat,
                    name: name.map(str::to_owned),
                    limit,
                },
            )
            .matches(r#""id":"#)
            .count()
        };
        assert_eq!(count(None, 100), 4);
        assert_eq!(count(None, 3), 3);
        assert_eq!(count(Some("bolt 12"), 100), 1);
    });
}

// The client asks some questions itself (a use it wants confirmed); an
// agent that cannot see them waits for a use that never goes out.
#[test]
fn the_clients_own_question_is_seen_and_answered() {
    let mut state = in_world();
    state.communication.ask(ClientConfirmation::Suicide);
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let seen = line(b, AgentRequest::State);
        assert!(
            seen.contains(r#""question":{"context":null,"kind":null,"text":"Do you"#),
            "{seen}"
        );
        let answer = line(
            b,
            AgentRequest::Answer {
                accept: false,
                context: None,
            },
        );
        assert!(answer.starts_with(r#"{"ok":true"#), "{answer}");
        assert!(line(b, AgentRequest::State).contains(r#""question":null"#));
    });
}

#[test]
#[ignore = "needs the retail dat files"]
fn a_walk_refused_says_why() {
    let mut session = Session::at(60.0, 150.0);
    let Session { state, outbox, .. } = &mut session;
    with_binding(state, outbox, |b| {
        let answer = line(
            b,
            AgentRequest::GoTo {
                target: GoToTarget::Object(5),
                arrival: 80.0,
            },
        );
        assert!(
            answer.contains(r#""status":"rejected""#) && answer.contains("at most 50 m"),
            "{answer}"
        );
    });
}

#[test]
#[ignore = "needs the retail dat files"]
fn a_place_with_no_height_is_walked_to_on_the_ground_there() {
    let mut session = Session::at(60.0, 150.0);
    session.now = super::tests::CLOCKS.session;
    let Session { state, outbox, .. } = &mut session;
    with_binding(state, outbox, |b| {
        let here = b.navigation_snapshot().position;
        let answer = line(
            b,
            AgentRequest::GoTo {
                target: GoToTarget::Place {
                    cell_id: here.cell_id,
                    east_west: here.east_west + 5.0 / 240.0,
                    north_south: here.north_south + 5.0 / 240.0,
                    elevation: f64::NAN,
                },
                arrival: 1.0,
            },
        );
        assert!(answer.starts_with(r#"{"ok":true"#), "{answer}");
    });
    let state = session.run_until_settled(20.0);
    assert_eq!(state, crate::navigation::WalkState::Arrived);
    assert!(
        session
            .events
            .iter()
            .any(|e| matches!(e, HostEvent::Navigation(_)))
    );
}
