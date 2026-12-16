//! The agent's tools: what an appraisal told, spells and enchantments,
//! spending experience, moving items about, the fellowship, what plugins
//! publish, and the hold the player has over the agent.

use std::sync::mpsc;
use std::time::Duration;

use ac_core::items::{ItemType, PublicWeenieFlags};
use ac_core::properties::{PropertyBool, PropertyInt, PropertyString};
use ac_core::spells::{
    ActiveEnchantmentRecord, BUCKET_COOLDOWN, BUCKET_MULTIPLICATIVE, SpellMetadata,
};
use ac_plugin::abi::character::AdvancementKind;
use ac_plugin::status::StatusBoard;
use ac_proto::appraise::{CreatureProfile, IdentifyObjectResponse};
use ac_proto::{GameActionType, GameEventType, Inbound};

use super::agent::{AgentListener, Holder, serve};
use super::agent_watch::AgentWatch;
use super::events_tests::described;
use super::magic_tests::with_spells;
use super::tests::{CLOCKS, PLAYER, in_world, with_binding};
use super::*;
use crate::agent::{
    AgentEar, AgentFeed, AgentReply, AgentRequest, EventFilter, FellowshipAct, ItemQuery, SpellRef,
    StatRef, codes, feed_event, to_line,
};
use crate::communication::agent_command::{self, HELP};
use crate::session::Outbox;

const THING: u32 = 0x7000_0010;
const SWORD: u32 = 0x8000_0003;
const GEM: u32 = 0x8000_0004;
const GEMS: u32 = 0x8000_0005;
const PACK: u32 = 0x8000_0006;
const CELL: u32 = 0xA9B4_0031;

fn ask(state: &mut SessionState, outbox: &mut Outbox, request: AgentRequest) -> AgentReply {
    with_binding(state, outbox, |b| serve(b, None, request))
}

fn line(state: &mut SessionState, request: AgentRequest) -> String {
    to_line(&ask(state, &mut Outbox::new(), request).expect("answered"))
}

/// The game actions `request` sends, with its answer.
fn sent(state: &mut SessionState, request: AgentRequest) -> (String, Vec<u32>) {
    let mut outbox = Outbox::new();
    let answer = to_line(&ask(state, &mut outbox, request).expect("answered"));
    let actions = outbox
        .drain()
        .filter_map(|o| Some(u32::from_le_bytes(o.body.get(8..12)?.try_into().ok()?)))
        .collect();
    (answer, actions)
}

/// An item of the character's, described as `configure` leaves it.
fn owned(
    state: &mut SessionState,
    guid: u32,
    name: &str,
    item_type: ItemType,
    configure: impl FnOnce(&mut ac_proto::PublicWeenieDesc),
) {
    let mut message = described(guid, 1, name, item_type.bits(), 0, None);
    if let Inbound::CreateObject(create) = &mut message
        && let Some(weenie) = &mut create.weenie
    {
        weenie.container_id = Some(PLAYER);
        configure(weenie);
    }
    state.world.apply(&message);
}

/// The character with a main pack and a side pack, a sword in hand and two
/// stacks of gems.
fn equipped() -> SessionState {
    let mut state = in_world();
    let mut player = described(PLAYER, 1, "+Horan", 0x10, 0x8 | 0x10, Some(CELL));
    if let Inbound::CreateObject(create) = &mut player
        && let Some(weenie) = &mut create.weenie
    {
        weenie.items_capacity = Some(102);
        weenie.containers_capacity = Some(7);
    }
    state.world.apply(&player);
    owned(&mut state, PACK, "Pack", ItemType::CONTAINER, |w| {
        w.items_capacity = Some(24);
    });
    owned(&mut state, SWORD, "Sword", ItemType::MELEE_WEAPON, |w| {
        w.valid_locations = Some(1 << 20);
        w.currently_wielded_location = Some(1 << 20);
        w.container_id = None;
        w.wielder_id = Some(PLAYER);
    });
    for (guid, count) in [(GEM, 5), (GEMS, 7)] {
        owned(&mut state, guid, "Red Gem", ItemType::GEM, |w| {
            w.weenie_class_id = 77;
            w.stack_size = Some(count);
            w.max_stack_size = Some(100);
        });
    }
    state
}

#[test]
fn an_inventory_is_narrowed_and_leaves_out_what_says_nothing() {
    let mut state = equipped();
    let mut list = |class: Option<&str>, name: Option<&str>, limit| {
        line(
            &mut state,
            AgentRequest::Inventory(ItemQuery {
                class: class.map(str::to_owned),
                name: name.map(str::to_owned),
                limit,
            }),
        )
    };
    let all = list(None, None, None);
    assert_eq!(all.matches(r#""id":"#).count(), 4, "{all}");
    assert!(
        !all.contains("null") && !all.contains(r#""spell""#) && !all.contains(r#""value""#),
        "{all}"
    );
    assert_eq!(
        list(None, Some("red"), Some(1)).matches(r#""id":"#).count(),
        1
    );
    let gems = list(Some("gem"), None, None);
    assert_eq!(gems.matches("Red Gem").count(), 2, "{gems}");
    assert_eq!(list(Some("gem"), Some("sword"), None), "[]");
}

#[test]
fn an_item_tells_its_properties_by_name_once_appraised() {
    let mut state = with_spells(vec![SpellMetadata::new(10, "Blood Drinker I", 1)], &[]);
    owned(&mut state, SWORD, "Sword", ItemType::MELEE_WEAPON, |_| {});
    let before = line(&mut state, AgentRequest::Item(SWORD));
    assert!(before.contains(r#""appraised":false"#), "{before}");
    let mut response = IdentifyObjectResponse {
        guid: SWORD,
        success: true,
        spell_book: vec![10],
        ..IdentifyObjectResponse::default()
    };
    let p = &mut response.properties;
    p.ints.insert(PropertyInt::WIELD_DIFFICULTY.0, 250);
    p.ints.insert(PropertyInt::PK_DAMAGE_RATING.0, 3);
    p.ints.insert(PropertyInt::NUM_TIMES_TINKERED.0, 0);
    p.ints.insert(60_000, 4);
    p.bools.insert(PropertyBool::RETAINED.0, true);
    p.strings
        .insert(PropertyString::LONG_DESC.0, "A fine sword.".into());
    state.world.apply_appraisal(&response, 1.0);
    let after = line(&mut state, AgentRequest::Item(SWORD));
    for told in [
        r#""appraised":true"#,
        r#""wield_difficulty":250"#,
        r#""pk_damage_rating":3"#,
        r#""int_60000":4"#,
        r#""retained":true"#,
        r#""long_desc":"A fine sword.""#,
        r#""spells":[{"id":10,"name":"Blood Drinker I"}]"#,
    ] {
        assert!(after.contains(told), "{told}: {after}");
    }
    assert!(!after.contains("num_times_tinkered"), "{after}");
    assert_eq!(line(&mut state, AgentRequest::Item(0x7ABC_0000)), "null");
}

#[test]
fn a_creatures_health_is_told_even_when_it_could_not_be_assessed() {
    let mut state = in_world();
    state
        .world
        .apply(&described(THING, 1, "Drudge", 0x10, 0x10, Some(CELL)));
    state.world.apply_appraisal(
        &IdentifyObjectResponse {
            guid: THING,
            success: false,
            creature_profile: Some(CreatureProfile {
                flags: 0,
                health: 0,
                health_max: 40,
                attributes: None,
                attribute_highlights: None,
            }),
            ..IdentifyObjectResponse::default()
        },
        1.0,
    );
    let told = line(&mut state, AgentRequest::Item(THING));
    assert!(
        told.contains(r#""creature":{"health":0,"max_health":40}"#)
            && told.contains(r#""appraisal_failed":true"#),
        "{told}"
    );
}

#[test]
fn a_door_and_a_portal_tell_what_an_appraisal_told() {
    let mut state = in_world();
    let door = PublicWeenieFlags::DOOR.bits();
    state
        .world
        .apply(&described(THING, 1, "Door", 0x80, door, Some(CELL)));
    let before = line(&mut state, AgentRequest::Object(THING));
    assert!(
        before.contains(r#""door":{"open":false,"locked":null,"lock_difficulty":null}"#),
        "{before}"
    );
    let mut response = IdentifyObjectResponse {
        guid: THING,
        success: true,
        ..IdentifyObjectResponse::default()
    };
    response
        .properties
        .bools
        .insert(PropertyBool::LOCKED.0, true);
    response
        .properties
        .ints
        .insert(PropertyInt::RESIST_LOCKPICK.0, 120);
    state.world.apply_appraisal(&response, 1.0);
    let after = line(&mut state, AgentRequest::Object(THING));
    assert!(
        after.contains(
            r#""appraised":true,"door":{"open":false,"locked":true,"lock_difficulty":120}"#
        ),
        "{after}"
    );

    let portal = THING + 1;
    state
        .world
        .apply(&described(portal, 1, "Gateway", 0x1_0000, 0, Some(CELL)));
    let mut response = IdentifyObjectResponse {
        guid: portal,
        success: true,
        ..IdentifyObjectResponse::default()
    };
    for (property, level) in [(PropertyInt::MIN_LEVEL, 20), (PropertyInt::MAX_LEVEL, 80)] {
        response.properties.ints.insert(property.0, level);
    }
    state.world.apply_appraisal(&response, 1.0);
    let told = line(&mut state, AgentRequest::Object(portal));
    assert!(
        told.contains(r#""portal_minimum_level":20,"portal_maximum_level":80"#),
        "{told}"
    );
    assert!(!told.contains(r#""door""#), "{told}");
}

/// The answer to an appraisal is heard either way, so an agent that waits
/// for it never waits for nothing.
#[test]
fn an_appraisal_is_asked_for_once_and_a_failed_one_is_heard() {
    let mut state = in_world();
    state
        .world
        .apply(&described(THING, 1, "Statue", 0x80, 0, Some(CELL)));
    let mut watch = AgentWatch::default();
    let mut read = |state: &mut SessionState, seconds| {
        with_binding(state, &mut Outbox::new(), |b| {
            watch
                .observe(b, Duration::from_secs(seconds))
                .iter()
                .map(|(kind, data)| format!("{} {}", kind.name(), to_line(data)))
                .collect::<Vec<_>>()
        })
    };
    read(&mut state, 1);
    let (answer, actions) = sent(&mut state, AgentRequest::Appraise(THING));
    assert!(answer.starts_with(r#"{"ok":true,"status":"started""#));
    assert_eq!(actions, [GameActionType::IDENTIFY_OBJECT.0]);
    assert!(read(&mut state, 2).is_empty());
    let again = line(&mut state, AgentRequest::Appraise(THING));
    assert!(
        again.contains(r#""status":"busy""#) && again.contains("try again"),
        "{again}"
    );
    let unknown = line(&mut state, AgentRequest::Appraise(5));
    assert!(unknown.contains("no object with that id"), "{unknown}");
    let body =
        crate::world::tests::game_event(GameEventType::IDENTIFY_OBJECT_RESPONSE, &[THING, 0, 0]);
    let refused = Inbound::parse(&body).expect("a game event");
    state.apply(&refused, &mut Outbox::new(), true, CLOCKS);
    let told = read(&mut state, 3);
    assert!(
        told.len() == 1
            && told[0].starts_with(&format!(r#"object.appraised {{"id":{THING}"#))
            && told[0].ends_with(r#""failed":true}"#),
        "{told:?}"
    );
    assert!(read(&mut state, 4).is_empty(), "told once");
}

#[test]
fn a_spell_is_looked_up_in_the_whole_table() {
    let mut state = with_spells(
        vec![
            SpellMetadata::new(10, "Strength Self I", 1),
            SpellMetadata::new(11, "Strength Self VI", 1),
            SpellMetadata::new(12, "Flame Bolt I", 2),
            SpellMetadata::new(13, "Flame Bolt II", 2),
        ],
        &[11, 13],
    );
    let mut look = |spell| line(&mut state, AgentRequest::Spell(spell));
    let part = look(SpellRef::Name("strength self".into()));
    assert!(
        part.starts_with(r#"{"id":11,"name":"Strength Self VI""#)
            && part.contains(r#""known":true"#)
            && part.contains(r#""others":[{"id":10,"name":"Strength Self I"}]"#),
        "{part}"
    );
    let unknown = look(SpellRef::Id(12));
    assert!(
        unknown.contains(r#""known":false"#) && unknown.contains(r#""components_carried":"#),
        "{unknown}"
    );
    // Also where one it knows only contains that name.
    let exact = look(SpellRef::Name("flame bolt i".into()));
    assert!(exact.starts_with(r#"{"id":12"#), "{exact}");
    // The exact name is what was meant: nothing else is listed.
    let exact = look(SpellRef::Name("Strength Self I".into()));
    assert!(
        exact.starts_with(r#"{"id":10"#) && !exact.contains("others"),
        "{exact}"
    );
    for spell in [SpellRef::Id(99), SpellRef::Name("Nope".into())] {
        let error = ask(&mut state, &mut Outbox::new(), AgentRequest::Spell(spell)).unwrap_err();
        assert_eq!(error.code, codes::BAD_PARAMS);
    }
}

#[test]
fn enchantments_are_listed_without_cooldowns() {
    let mut state = with_spells(vec![SpellMetadata::new(10, "Strength Self I", 1)], &[]);
    assert_eq!(line(&mut state, AgentRequest::Enchantments), "[]");
    state.world.update_spellbook(|book| {
        for (spell, bucket, duration) in [
            (10, BUCKET_MULTIPLICATIVE, 1800.0),
            (11, BUCKET_MULTIPLICATIVE, -1.0),
            (12, BUCKET_COOLDOWN, 60.0),
        ] {
            book.on_enchantment_added(ActiveEnchantmentRecord {
                bucket,
                start_time: 10.0,
                ..ActiveEnchantmentRecord::new(spell, 1, duration, PLAYER)
            });
        }
    });
    let told = line(&mut state, AgentRequest::Enchantments);
    // The binding's clock reads 30 s.
    assert!(
        told.contains(r#""spell":10,"name":"Strength Self I""#)
            && told.contains(r#""seconds_remaining":1780"#),
        "{told}"
    );
    // One that does not run out has no seconds left to tell.
    assert_eq!(told.matches("seconds_remaining").count(), 1, "{told}");
    assert!(told.contains(r#""spell":11"#) && !told.contains(r#""spell":12"#));
}

#[test]
fn an_advance_is_priced_without_spending_and_then_spends() {
    let mut state = super::advancement_tests::world();
    let raise = |name: &str, preview| AgentRequest::Advance {
        kind: AdvancementKind::Skill,
        stat: StatRef::Name(name.into()),
        ranks: 1,
        preview,
    };
    let (priced, actions) = sent(&mut state, raise("melee defense", true));
    assert!(
        priced.starts_with(r#"{"ok":true,"status":"affordable""#)
            && priced.contains(r#""id":6,"name":"Melee Defense","cost":"#)
            && !priced.contains(r#""cost":0"#),
        "{priced}"
    );
    assert!(actions.is_empty(), "a preview sends nothing");
    // A part of the name prices it, but spends nothing.
    let part = line(&mut state, raise("Melee Def", true));
    assert!(part.contains(r#""status":"affordable""#), "{part}");
    let mut outbox = Outbox::new();
    for (part, listed) in [
        ("Melee Def", &["Melee Defense (id 6)"][..]),
        (
            "defense",
            &["Melee Defense (id 6)", "Missile Defense (id 7)"],
        ),
    ] {
        let error = ask(&mut state, &mut outbox, raise(part, false)).unwrap_err();
        assert_eq!(error.code, codes::BAD_PARAMS);
        for name in listed {
            assert!(error.message.contains(name), "{error}");
        }
    }
    assert!(outbox.is_empty());
    let (spent, actions) = sent(&mut state, raise("melee defense", false));
    assert!(
        spent.starts_with(r#"{"ok":true,"status":"sent""#),
        "{spent}"
    );
    assert_eq!(actions.len(), 1);
    // The server has not answered it yet.
    let (next, actions) = sent(&mut state, raise("Melee Defense", false));
    assert!(
        next.starts_with(r#"{"ok":false,"status":"awaiting_answer""#),
        "{next}"
    );
    assert!(actions.is_empty());
    for (name, why) in [("Defense", "whole name"), ("Juggling", "no skill named")] {
        let error = ask(&mut state, &mut Outbox::new(), raise(name, true)).unwrap_err();
        assert!(error.message.contains(why), "{error}");
    }
    let train = AgentRequest::Advance {
        kind: AdvancementKind::TrainSkill,
        stat: StatRef::Id(7),
        ranks: 1,
        preview: true,
    };
    let mut fresh = super::advancement_tests::world();
    let trained = line(&mut fresh, train);
    assert!(
        trained.starts_with(r#"{"ok":true"#) && trained.contains(r#""cost":6"#),
        "{trained}"
    );
}

#[test]
fn items_are_taken_off_moved_and_merged() {
    let mut state = equipped();
    let (off, actions) = sent(&mut state, AgentRequest::Unequip(SWORD));
    assert!(off.starts_with(r#"{"ok":true,"status":"started""#), "{off}");
    assert_eq!(actions, [GameActionType::PUT_ITEM_IN_CONTAINER.0]);
    let worn = line(&mut equipped(), AgentRequest::Unequip(GEM));
    assert!(
        worn.starts_with(r#"{"ok":false"#) && worn.contains("does not wear"),
        "{worn}"
    );

    let into = |item, container| AgentRequest::MoveItem {
        item,
        container,
        slot: 0,
        amount: 0,
    };
    let (moved, actions) = sent(&mut equipped(), into(GEM, Some(PACK)));
    assert!(moved.starts_with(r#"{"ok":true"#), "{moved}");
    assert_eq!(actions, [GameActionType::PUT_ITEM_IN_CONTAINER.0]);
    let astray = line(&mut equipped(), into(GEM, Some(0x7ABC_0000)));
    assert!(astray.contains("invalid_target"), "{astray}");

    let merge = AgentRequest::Merge {
        item: GEM,
        into: GEMS,
        amount: 0,
    };
    let (merged, actions) = sent(&mut equipped(), merge);
    assert!(merged.starts_with(r#"{"ok":true"#), "{merged}");
    assert_eq!(actions, [GameActionType::STACKABLE_MERGE.0]);
}

#[test]
fn with_no_fellowship_there_is_none_and_founding_one_is_sent() {
    let mut state = in_world();
    assert_eq!(
        line(&mut state, AgentRequest::Fellowship),
        r#"{"fellowship":null,"allegiance":null}"#
    );
    let (created, actions) = sent(
        &mut state,
        AgentRequest::FellowshipDo(FellowshipAct::Create("Friends".into())),
    );
    assert!(
        created.starts_with(r#"{"ok":true,"status":"accepted""#),
        "{created}"
    );
    assert_eq!(actions.len(), 1);
    let refused = line(
        &mut state,
        AgentRequest::FellowshipDo(FellowshipAct::Create(" ".into())),
    );
    assert!(
        refused.starts_with(r#"{"ok":false,"status":"rejected""#)
            && refused.contains("needs a name"),
        "{refused}"
    );
    assert_eq!(
        line(&mut state, AgentRequest::Recalls),
        r#"{"places":[],"last":null}"#
    );
}

#[test]
fn without_plugins_there_is_no_service() {
    let mut state = in_world();
    assert_eq!(line(&mut state, AgentRequest::Plugins), "[]");
    let call = AgentRequest::PluginCall {
        service: "a.b/c".into(),
        request: "{}".into(),
    };
    let error = ask(&mut state, &mut Outbox::new(), call).unwrap_err();
    assert_eq!(error.code, codes::NO_SERVICE);
    assert_eq!(
        line(&mut state, AgentRequest::PluginStatus("a.b".into())),
        r#"{"owner":"a.b","running":false,"status":{}}"#
    );
}

/// A listener with the events it hears.
fn listening() -> (AgentListener, mpsc::Receiver<AgentFeed>) {
    let (feed, heard) = mpsc::channel();
    let mut listener = AgentListener::default();
    listener.listen(Some(AgentEar {
        feed,
        object_updates: false,
    }));
    (listener, heard)
}

fn told(heard: &mpsc::Receiver<AgentFeed>) -> Vec<String> {
    heard
        .try_iter()
        .filter_map(|feed| feed_event(&feed, &EventFilter::default()))
        .map(|(kind, data)| format!("{kind} {}", to_line(&data)))
        .collect()
}

#[test]
fn a_plugins_status_is_told_when_it_changes_at_most_once_a_second() {
    let (mut listener, heard) = listening();
    let mut board = StatusBoard::default();
    let mut look = |board: &StatusBoard, ms| {
        listener.observe_plugins(board, Duration::from_millis(ms));
        told(&heard)
    };
    assert!(look(&board, 0).is_empty());
    board.publish("A.Bot", "agentState", Some(r#"{"running":true}"#.into()));
    board.publish("A.Bot", "mood", Some("12".into()));
    assert_eq!(
        look(&board, 100),
        [
            r#"plugin.status {"owner":"a.bot","key":"agentState","value":{"running":true}}"#,
            r#"plugin.status {"owner":"a.bot","key":"mood","value":"12"}"#,
        ]
    );
    // Published on every tick: told once a second, with the last value.
    for ms in (120..1000).step_by(20) {
        board.publish("A.Bot", "mood", Some(ms.to_string()));
        assert!(look(&board, ms).is_empty(), "{ms}");
    }
    assert_eq!(
        look(&board, 1100),
        [r#"plugin.status {"owner":"a.bot","key":"mood","value":"980"}"#]
    );
    board.release("a.bot");
    assert_eq!(look(&board, 2100).len(), 2);
    assert!(look(&board, 9000).is_empty());
}

#[test]
fn a_held_agent_may_look_and_stop_and_is_told_how_that_ends() {
    let mut state = in_world();
    state.plugin_services.agent.hold(Holder::Player, true);
    let mut refused = |request| {
        ask(&mut state, &mut Outbox::new(), request)
            .map_err(|e| (e.code, e.message))
            .err()
    };
    for act in [
        AgentRequest::Say("hi".into()),
        AgentRequest::Use {
            object: 1,
            target: None,
        },
        AgentRequest::Command("/agent resume".into()),
        AgentRequest::PluginCall {
            service: "a.b/c".into(),
            request: "{}".into(),
        },
    ] {
        let (code, why) = refused(act.clone()).unwrap_or_else(|| panic!("{act:?}"));
        assert_eq!(code, codes::PAUSED);
        assert!(why.contains("/agent resume"), "{why}");
    }
    for allowed in [
        AgentRequest::State,
        AgentRequest::Stop,
        AgentRequest::StopAttack,
        AgentRequest::TradeDecline,
        AgentRequest::TradeEnd,
    ] {
        assert_eq!(refused(allowed.clone()), None, "{allowed:?}");
    }
    assert!(
        line(&mut state, AgentRequest::State).contains(r#""agent":{"held":true,"by":"player""#)
    );
    // What it set a plugin to do it may end: refused here only for want of
    // the plugin.
    let call = |request: &str| AgentRequest::PluginCall {
        service: "a.b/c".into(),
        request: request.into(),
    };
    let mut code = |request| {
        ask(&mut state, &mut Outbox::new(), request)
            .unwrap_err()
            .code
    };
    assert_eq!(code(call(r#"{"op":"stop"}"#)), codes::NO_SERVICE);
    assert_eq!(code(call(r#"{"op":"go"}"#)), codes::PAUSED);
    // Its own hold goes and comes; the player's stays.
    let free = line(&mut state, AgentRequest::Pause(false));
    assert!(
        free.starts_with(r#"{"ok":false,"status":"held""#) && free.contains("only the player"),
        "{free}"
    );
}

#[test]
fn the_agent_holds_itself_and_lets_go_again() {
    let mut state = in_world();
    let held = line(&mut state, AgentRequest::Pause(true));
    assert!(held.starts_with(r#"{"ok":true,"status":"held""#), "{held}");
    let error = ask(
        &mut state,
        &mut Outbox::new(),
        AgentRequest::Say("hi".into()),
    )
    .unwrap_err();
    assert!(
        error.code == codes::PAUSED && error.message.contains("agent.pause"),
        "{error}"
    );
    assert_eq!(
        line(&mut state, AgentRequest::Pause(false)),
        r#"{"ok":true,"status":"released","notice":null}"#
    );
    assert!(
        ask(
            &mut state,
            &mut Outbox::new(),
            AgentRequest::Say("hi".into())
        )
        .is_ok()
    );
}

#[test]
fn a_hold_is_told_once_with_who_changed_it() {
    let (mut listener, heard) = listening();
    listener.hold(Holder::Agent, true);
    listener.hold(Holder::Agent, true);
    listener.hold(Holder::Player, true);
    // The agent's own goes, which changes nothing while the player holds.
    listener.hold(Holder::Agent, false);
    assert_eq!(listener.holder(), Some(Holder::Player));
    // One hold after the other: what is under way is ended once.
    assert!(listener.take_let_go() && !listener.take_let_go());
    listener.hold(Holder::Player, false);
    let lines: Vec<String> = told(&heard)
        .iter()
        .map(|l| {
            let by = l.split(r#""by":"#).nth(1).unwrap();
            let changed = l.split(r#""changed_by":"#).nth(1).unwrap();
            format!(
                "{} {}",
                by.split(',').next().unwrap(),
                changed.trim_end_matches('}')
            )
        })
        .collect();
    assert_eq!(
        lines,
        [
            r#""agent" "agent""#,
            r#""player" "player""#,
            r#"null "player""#
        ]
    );
    // A hold let go before it took effect ends nothing later on.
    listener.hold(Holder::Player, true);
    listener.hold(Holder::Player, false);
    assert!(!listener.take_let_go());
}

/// A line a plugin, the agent or another client wrote is never the
/// player's word.
#[test]
fn only_a_typed_line_holds_the_agent_or_lets_it_go() {
    let mut state = in_world();
    let typed = |state: &mut SessionState, text: &str| {
        state.command(
            SessionCommand::ChatInput {
                text: text.to_owned(),
                channel: crate::communication::ChatChannelKind::default(),
                tell_target: None,
                tell_target_guid: 0,
            },
            &mut Outbox::new(),
            true,
            CLOCKS,
        );
        state.plugin_services.agent.holder()
    };
    assert_eq!(typed(&mut state, "/agent pause"), Some(Holder::Player));
    // As a plugin's submit runs.
    with_binding(&mut state, &mut Outbox::new(), |b| {
        b.run_now(SessionCommand::Chat("/agent resume".into()));
    });
    assert_eq!(state.plugin_services.agent.holder(), Some(Holder::Player));
    assert_eq!(typed(&mut state, "/agent"), Some(Holder::Player));
    assert_eq!(typed(&mut state, "@agent resume"), None);
    with_binding(&mut state, &mut Outbox::new(), |b| {
        b.run_now(SessionCommand::Chat("/agent pause".into()));
    });
    assert_eq!(state.plugin_services.agent.holder(), None);
    // The agent's own command says where its switch is.
    let own = line(&mut state, AgentRequest::Command("/agent pause".into()));
    assert!(
        own.starts_with(r#"{"ok":false"#) && own.contains("agent.pause"),
        "{own}"
    );
    // Nothing of it goes to the server, whatever follows the verb.
    let mut outbox = Outbox::new();
    state.command(
        SessionCommand::Chat("/agent dance".into()),
        &mut outbox,
        true,
        CLOCKS,
    );
    assert!(outbox.is_empty());
    assert_eq!(agent_command::parse("/agent dance"), Some(Err(HELP)));
    // The hold outlives the connection.
    typed(&mut state, "/agent pause");
    state.end_generation(CLOCKS.wall_unix_ms);
    assert_eq!(state.plugin_services.agent.holder(), Some(Holder::Player));
}

/// A statue that can be used, in view.
fn statue(state: &mut SessionState) {
    let fixed = PublicWeenieFlags::STUCK.bits();
    let mut message = described(THING, 1, "Statue", 0x80, fixed, Some(CELL));
    if let Inbound::CreateObject(create) = &mut message
        && let Some(weenie) = &mut create.weenie
    {
        weenie.useability = Some(ac_core::items::ItemUseable::REMOTE.bits());
    }
    state.world.apply(&message);
}

/// What the agent has under way is known as its own until someone else uses
/// something or moves the character, and a hold then forgets it. (That the
/// character then stands still needs a body, and so the game files.)
#[test]
fn a_hold_takes_up_the_agents_attack_and_use_and_no_one_elses() {
    let using = |state: &SessionState| state.plugin_services.agent.using;
    let agent_uses = |state: &mut SessionState| {
        let used = line(
            state,
            AgentRequest::Use {
                object: THING,
                target: None,
            },
        );
        assert!(used.starts_with(r#"{"ok":true"#), "{used}");
        assert_eq!(using(state), Some(THING));
    };
    let fresh = || {
        let mut state = equipped();
        statue(&mut state);
        agent_uses(&mut state);
        state
    };
    let run = |state: &mut SessionState, command| {
        state.command(command, &mut Outbox::new(), true, CLOCKS);
    };
    let keys = |forward| {
        SessionCommand::Movement(crate::movement::MovementCommand::Keys(
            crate::movement::MovementKeys {
                forward,
                ..crate::movement::MovementKeys::default()
            },
        ))
    };

    for take_hold in [
        SessionCommand::Chat("/agent pause".into()),
        SessionCommand::Chat("@agent pause".into()),
    ] {
        let mut state = fresh();
        state.plugin_services.agent.attacking = true;
        // A window that holds no key says so; moving nothing changes nothing.
        run(&mut state, keys(false));
        assert_eq!(using(&state), Some(THING));
        run(&mut state, take_hold);
        assert_eq!(using(&state), None);
        assert!(!state.plugin_services.agent.attacking);
    }
    // The player walks off.
    let mut state = fresh();
    run(&mut state, keys(true));
    assert_eq!(using(&state), None);
    // Someone else uses something, if it is the same thing.
    let mut state = fresh();
    run(
        &mut state,
        SessionCommand::Item(crate::inventory::ItemCommand::Use(
            crate::inventory::ObjectRef::Guid(THING),
        )),
    );
    assert_eq!(using(&state), None);
    // A plugin does, through its own calls.
    let mut state = fresh();
    with_binding(&mut state, &mut Outbox::new(), |b| {
        b.run_item(crate::inventory::ItemCommand::UseWorldObject(
            crate::inventory::ObjectRef::Guid(THING),
        ));
    });
    assert_eq!(using(&state), None);
    // Putting a gem away is neither.
    let mut state = fresh();
    with_binding(&mut state, &mut Outbox::new(), |b| {
        b.items_move(ac_plugin::abi::items::MoveRequest {
            object_id: GEM,
            container_id: PACK,
            amount: 0,
            placement: 0,
        });
    });
    assert_eq!(using(&state), Some(THING));
}

/// An inventory request is taken when it is sent; how it ended comes later,
/// and a refusal often carries no number.
#[test]
fn an_inventory_request_is_told_with_how_it_ended() {
    let mut state = equipped();
    let mut watch = AgentWatch::default();
    let mut read = |state: &mut SessionState, ms| {
        with_binding(state, &mut Outbox::new(), |b| {
            watch
                .observe(b, Duration::from_millis(ms))
                .iter()
                .map(|(kind, data)| format!("{} {}", kind.name(), to_line(data)))
                .filter(|told| told.starts_with("item_request"))
                .collect::<Vec<_>>()
        })
    };
    let answered = |state: &mut SessionState, event, words: &[u32]| {
        let body = crate::world::tests::game_event(event, words);
        let message = Inbound::parse(&body).expect("a game event");
        state.apply(&message, &mut Outbox::new(), true, CLOCKS);
    };
    let moved = AgentRequest::MoveItem {
        item: GEM,
        container: Some(PACK),
        slot: 0,
        amount: 0,
    };
    assert!(read(&mut state, 1000).is_empty());
    assert!(line(&mut state, moved.clone()).starts_with(r#"{"ok":true"#));
    assert!(read(&mut state, 1010).is_empty(), "not answered yet");
    answered(
        &mut state,
        GameEventType::INVENTORY_SERVER_SAVE_FAILED,
        &[GEM, 0],
    );
    assert_eq!(
        read(&mut state, 1020),
        [format!(
            r#"item_request {{"kind":"put_in_container","item":{GEM},"refused":true,"error":0}}"#
        )]
    );
    assert!(line(&mut state, moved).starts_with(r#"{"ok":true"#));
    answered(
        &mut state,
        GameEventType::INVENTORY_PUT_OBJ_IN_CONTAINER,
        &[GEM, PACK, 0, 0],
    );
    assert_eq!(
        read(&mut state, 1030),
        [format!(
            r#"item_request {{"kind":"put_in_container","item":{GEM},"refused":false,"error":0}}"#
        )]
    );
    assert!(read(&mut state, 1040).is_empty(), "told once");
}
