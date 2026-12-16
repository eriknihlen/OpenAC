//! What an agent is told of a session: the changes found by comparing two
//! readings, each through the real watch, and what the server says of a
//! fight, from its own messages.

use std::sync::mpsc;
use std::time::Duration;

use ac_core::chat::{ChatEntry, ChatLog};
use ac_core::items::{ItemType, PublicWeenieFlags};
use ac_core::properties::{PropertyInt, PropertyInt64};
use ac_core::spells::{
    ActiveEnchantmentRecord, BUCKET_COOLDOWN, BUCKET_MULTIPLICATIVE, SpellMetadata,
};
use ac_proto::{GameEventType, Inbound, InventoryEntry};

use super::agent::{AgentListener, serve};
use super::agent_watch::AgentWatch;
use super::events_tests::described;
use super::magic_tests::with_spells;
use super::tests::{CLOCKS, PLAYER, in_world, with_binding};
use super::*;
use crate::agent::{
    AgentEar, AgentFeed, AgentRequest, EventFilter, GoToTarget, SpellRef, feed_event, to_line,
};
use crate::navigation::walk_tests::Session;
use crate::world::tests::{create, empty_description, game_event, stamps};

/// What a reading `seconds` into the session tells, one `kind {body}` line
/// each.
fn read(watch: &mut AgentWatch, state: &mut SessionState, seconds: f64) -> Vec<String> {
    read_at(watch, state, seconds, CLOCKS.wall_unix_ms)
}

fn read_at(
    watch: &mut AgentWatch,
    state: &mut SessionState,
    seconds: f64,
    wall_unix_ms: i64,
) -> Vec<String> {
    let changes: Vec<_> = state.world.drain_changes().collect();
    watch.note_moves(&changes);
    let mut outbox = Outbox::new();
    with_binding(state, &mut outbox, |b| {
        b.wall_unix_ms = wall_unix_ms;
        watch
            .observe(b, Duration::from_secs_f64(seconds))
            .iter()
            .map(|(kind, data)| format!("{} {}", kind.name(), to_line(data)))
            .collect()
    })
}

const NOTHING: [&str; 0] = [];

fn kinds(told: &[String]) -> Vec<&str> {
    told.iter()
        .map(|line| line.split(' ').next().unwrap_or_default())
        .collect()
}

fn apply(state: &mut SessionState, message: &Inbound<'_>) {
    let mut outbox = Outbox::new();
    state.apply(message, &mut outbox, true, CLOCKS);
}

/// Applies a game event whose payload is `words`.
fn apply_event(state: &mut SessionState, event: GameEventType, words: &[u32]) {
    let body = game_event(event, words);
    apply(state, &Inbound::parse(&body).expect("a game event"));
}

// -- Character ---------------------------------------------------------------

fn set_level(state: &mut SessionState, sequence: u8, level: i32) {
    apply(
        state,
        &Inbound::PrivateUpdatePropertyInt(ac_proto::PrivateUpdatePropertyInt {
            sequence,
            property: PropertyInt::LEVEL.0,
            value: level,
        }),
    );
}

fn set_experience(state: &mut SessionState, sequence: u8, total: i64) {
    apply(
        state,
        &Inbound::PrivateUpdatePropertyInt64(ac_proto::PrivateUpdatePropertyInt64 {
            sequence,
            property: PropertyInt64::TOTAL_EXPERIENCE.0,
            value: total,
        }),
    );
}

#[test]
fn the_first_reading_only_seeds_and_the_next_tells_what_changed() {
    let mut state = in_world();
    set_level(&mut state, 1, 5);
    set_experience(&mut state, 1, 1000);
    let mut watch = AgentWatch::default();
    assert_eq!(read(&mut watch, &mut state, 1.0), NOTHING);
    assert_eq!(read(&mut watch, &mut state, 2.0), NOTHING);
    set_level(&mut state, 2, 6);
    set_experience(&mut state, 2, 1250);
    assert_eq!(
        read(&mut watch, &mut state, 3.0),
        [
            r#"level_up {"from":5,"to":6}"#,
            r#"experience_gained {"amount":250,"total":1250,"unassigned":null}"#,
        ]
    );
    // Ten minutes without any, told once for each ten.
    assert_eq!(read(&mut watch, &mut state, 602.0), NOTHING);
    assert_eq!(
        read(&mut watch, &mut state, 603.0),
        [r#"no_experience {"minutes":10}"#]
    );
    assert_eq!(read(&mut watch, &mut state, 604.0), NOTHING);
}

#[test]
fn the_watch_forgets_a_stay_that_ended() {
    let mut state = in_world();
    set_level(&mut state, 1, 5);
    let mut watch = AgentWatch::default();
    read(&mut watch, &mut state, 1.0);
    let (events, _host) = mpsc::channel();
    let mut offline = PluginBinding::offline(&mut state, &events, 0);
    assert!(
        watch
            .observe(&mut offline, Duration::from_secs(2))
            .is_empty()
    );
    // The next stay may be another character's: nothing is compared with
    // the last one.
    set_level(&mut state, 2, 90);
    assert_eq!(read(&mut watch, &mut state, 3.0), NOTHING);
}

fn set_stamina(state: &mut SessionState, sequence: u8, current: u32) {
    apply(
        state,
        &Inbound::PrivateUpdateVitalCurrent(ac_proto::PrivateUpdateVitalCurrent {
            sequence,
            vital: 4,
            current,
        }),
    );
}

// The fixture's stamina is 70 at full.
#[test]
fn a_vital_that_hovers_about_half_is_told_low_once() {
    let mut state = in_world();
    set_stamina(&mut state, 1, 70);
    let mut watch = AgentWatch::default();
    read(&mut watch, &mut state, 1.0);
    let mut told = Vec::new();
    let mut second = 1.0;
    for (sequence, current) in (2u8..).zip([34, 36, 34, 41, 34, 17, 20, 17, 25, 17, 42, 34]) {
        second += 1.0;
        set_stamina(&mut state, sequence, current);
        for line in read(&mut watch, &mut state, second) {
            assert!(
                line.contains(&format!(
                    r#""vital":"stamina","current":{current},"max":70"#
                )),
                "{line}"
            );
            told.push((sequence, line));
        }
    }
    let told: Vec<(u8, &str)> = told
        .iter()
        .map(|(sequence, line)| (*sequence, line.split(' ').next().unwrap()))
        .collect();
    assert_eq!(
        told,
        [
            (2, "vital_low"),
            // Below a quarter; again only after it was well out of it.
            (7, "vital_low"),
            (11, "vital_low"),
            // Recovered at 60%, and low again after that.
            (12, "vital_recovered"),
            (13, "vital_low"),
        ]
    );
}

#[test]
fn a_raised_stat_and_a_trained_skill_are_told_with_their_names() {
    let mut state = in_world();
    let mut watch = AgentWatch::default();
    read(&mut watch, &mut state, 1.0);
    apply(
        &mut state,
        &Inbound::PrivateUpdateAttribute(ac_proto::PrivateUpdateAttribute {
            sequence: 1,
            attribute: 2,
            ranks: 13,
            start: 50,
            xp: 2000,
        }),
    );
    let told = read(&mut watch, &mut state, 2.0);
    // Stamina at full follows endurance.
    for line in [
        r#"stat_raised {"kind":"attribute","id":2,"name":"Endurance","from":61,"to":63}"#,
        r#"stat_raised {"kind":"vital","id":3,"name":"Stamina","from":70,"to":72}"#,
    ] {
        assert!(told.iter().any(|t| t == line), "{told:?}");
    }
    apply(
        &mut state,
        &Inbound::PrivateUpdateSkill(ac_proto::PrivateUpdateSkill {
            sequence: 1,
            skill: 6,
            ranks: 37,
            adjust_pp: 1,
            advancement_class: 3,
            xp: 4242,
            init: 0,
            resistance: 0,
            last_used: 0.0,
        }),
    );
    let told = read(&mut watch, &mut state, 3.0);
    assert_eq!(kinds(&told), ["skill_trained"], "{told:?}");
    assert!(
        told[0].contains(r#""id":6,"#)
            && told[0].ends_with(r#""from":"trained","to":"specialized"}"#),
        "{told:?}"
    );
}

// -- Enchantments ------------------------------------------------------------

const BUFF: u32 = 0x100;

/// Puts `spell` on the character at session second `start`.
fn enchant(state: &mut SessionState, spell: u32, bucket: u32, start: f64, duration: f64) {
    state.world.update_spellbook(|book| {
        book.on_enchantment_added(ActiveEnchantmentRecord {
            bucket,
            start_time: start,
            ..ActiveEnchantmentRecord::new(spell, 1, duration, PLAYER)
        });
    });
}

#[test]
fn a_refreshed_buff_is_told_and_warns_again() {
    let mut state = with_spells(vec![SpellMetadata::new(BUFF, "Strength Self VI", 5)], &[]);
    let mut watch = AgentWatch::default();
    read(&mut watch, &mut state, 1.0);
    enchant(&mut state, BUFF, BUCKET_MULTIPLICATIVE, 1.5, 300.0);
    let gained = read(&mut watch, &mut state, 2.0);
    assert_eq!(kinds(&gained), ["enchantment_gained"]);
    assert!(
        gained[0].contains(r#""spell":256,"name":"Strength Self VI","family":5"#)
            && gained[0].contains(r#""seconds_remaining":299.5"#),
        "{gained:?}"
    );
    assert_eq!(read(&mut watch, &mut state, 240.0), NOTHING);
    // One warning at a minute left.
    assert_eq!(
        kinds(&read(&mut watch, &mut state, 242.0)),
        ["enchantment_expiring"]
    );
    assert_eq!(read(&mut watch, &mut state, 243.0), NOTHING);
    // Cast again: told, and its own end is warned of in turn.
    enchant(&mut state, BUFF, BUCKET_MULTIPLICATIVE, 243.5, 300.0);
    let again = read(&mut watch, &mut state, 244.0);
    assert_eq!(kinds(&again), ["enchantment_refreshed"]);
    assert!(
        again[0].contains(r#""seconds_remaining":299.5"#),
        "{again:?}"
    );
    assert_eq!(read(&mut watch, &mut state, 400.0), NOTHING);
    assert_eq!(
        kinds(&read(&mut watch, &mut state, 490.0)),
        ["enchantment_expiring"]
    );
    state
        .world
        .update_spellbook(|book| book.replace_manifest([], [], &[], &[], 0));
    assert_eq!(
        read(&mut watch, &mut state, 544.0),
        [format!(
            r#"enchantment_lost {{"spell":256,"name":"Strength Self VI","caster":{PLAYER}}}"#
        )]
    );
}

#[test]
fn a_cooldown_is_no_enchantment_and_a_short_spell_is_not_warned_of() {
    let mut state = with_spells(vec![SpellMetadata::new(BUFF, "Quick", 5)], &[]);
    let mut watch = AgentWatch::default();
    read(&mut watch, &mut state, 1.0);
    enchant(&mut state, 0x80D5, BUCKET_COOLDOWN, 1.5, 300.0);
    assert_eq!(read(&mut watch, &mut state, 2.0), NOTHING);
    // Its whole duration is a minute: gained is all there is to say.
    enchant(&mut state, BUFF, BUCKET_MULTIPLICATIVE, 2.5, 60.0);
    assert_eq!(
        kinds(&read(&mut watch, &mut state, 3.0)),
        ["enchantment_gained"]
    );
    assert_eq!(read(&mut watch, &mut state, 30.0), NOTHING);
    // One that never runs out has no end to warn of.
    enchant(&mut state, 0x101, BUCKET_MULTIPLICATIVE, 30.5, -1.0);
    let endless = read(&mut watch, &mut state, 31.0);
    assert_eq!(kinds(&endless), ["enchantment_gained"]);
    assert!(
        endless[0].contains(r#""seconds_remaining":null"#),
        "{endless:?}"
    );
    assert_eq!(read(&mut watch, &mut state, 32.0), NOTHING);
}

// -- Contracts ---------------------------------------------------------------

/// The server's word on a contract.
fn set_contract(state: &mut SessionState, stage: u32, repeats: f64, delete: bool) {
    let repeats = repeats.to_le_bytes();
    let half = |at: usize| u32::from_le_bytes(repeats[at..at + 4].try_into().unwrap());
    apply_event(
        state,
        GameEventType::SEND_CLIENT_CONTRACT_TRACKER,
        &[1, 0x10, stage, 0, 0, half(0), half(4), u32::from(delete), 0],
    );
}

#[test]
fn a_contract_is_told_by_its_stage_and_as_it_opens_not_by_its_countdown() {
    let mut state = in_world();
    let mut watch = AgentWatch::default();
    let wall = |seconds: i64| CLOCKS.wall_unix_ms + seconds * 1000;
    let mut told = |state: &mut SessionState, second: u8| {
        read_at(&mut watch, state, f64::from(second), wall(second.into()))
    };
    told(&mut state, 0);
    set_contract(&mut state, 2, 0.0, false);
    assert_eq!(
        told(&mut state, 1),
        [
            r#"contract_changed {"id":16,"name":"","stage":2,"from_stage":null,"status":"In Progress"}"#
        ]
    );
    // Done, and to be repeated 20 seconds from now: told once, not every
    // second as the words count down.
    set_contract(&mut state, 3, 20.0, false);
    assert_eq!(kinds(&told(&mut state, 2)), ["contract_changed"]);
    for second in 3..=19 {
        assert_eq!(told(&mut state, second), NOTHING, "{second}");
    }
    assert_eq!(
        told(&mut state, 21),
        [r#"contract_changed {"id":16,"name":"","stage":3,"from_stage":3,"status":"Available"}"#]
    );
    assert_eq!(told(&mut state, 22), NOTHING);
    set_contract(&mut state, 3, 0.0, true);
    assert_eq!(
        told(&mut state, 23),
        [r#"contract_changed {"id":16,"name":"","stage":null,"from_stage":3,"status":"removed"}"#]
    );
}

// -- Inventory ---------------------------------------------------------------

const PACK: u32 = 0x7000_0001;
const CORPSE: u32 = 0x7000_0002;
const CHEST: u32 = 0x7000_0003;
/// Two classes of item.
const TAPER: u32 = 691;
const SWORD: u32 = 350;

/// An item of `class` in `container`, a stack of `count`.
fn item(id: u32, class: u32, container: u32, count: u16) -> Inbound<'static> {
    let mut message = create(id, stamps(1, 1), None);
    if let Inbound::CreateObject(create) = &mut message {
        create.weenie = Some(ac_proto::PublicWeenieDesc {
            name: if class == TAPER { "Taper" } else { "Sword" }.into(),
            weenie_class_id: class,
            item_type: ItemType::MISC.bits(),
            container_id: Some(container),
            stack_size: (class == TAPER).then_some(count),
            max_stack_size: (class == TAPER).then_some(100),
            ..ac_proto::PublicWeenieDesc::default()
        });
    }
    message
}

/// The character with a side pack of 24 and, in the main pack, `carried`
/// (id, class, count), all listed and described.
fn carrying(carried: &[(u32, u32, u16)]) -> SessionState {
    let mut state = in_world();
    let mut description = empty_description();
    description.inventory = std::iter::once(InventoryEntry {
        guid: PACK,
        container_type: 1,
    })
    .chain(carried.iter().map(|(guid, ..)| InventoryEntry {
        guid: *guid,
        container_type: 0,
    }))
    .collect();
    state.world.apply_player_description(&description);
    apply_event(&mut state, GameEventType::VIEW_CONTENTS, &[PACK, 0]);
    let mut pack = create(PACK, stamps(1, 1), None);
    if let Inbound::CreateObject(create) = &mut pack {
        create.weenie = Some(ac_proto::PublicWeenieDesc {
            name: "Pack".into(),
            weenie_class_id: 136,
            item_type: ItemType::CONTAINER.bits(),
            container_id: Some(PLAYER),
            items_capacity: Some(24),
            ..ac_proto::PublicWeenieDesc::default()
        });
    }
    apply(&mut state, &pack);
    for (id, class, count) in carried {
        apply(&mut state, &item(*id, *class, PLAYER, *count));
    }
    state
}

fn set_stack(state: &mut SessionState, sequence: u8, guid: u32, stack_size: i32) {
    apply(
        state,
        &Inbound::SetStackSize(ac_proto::SetStackSize {
            sequence,
            guid,
            stack_size,
            value: 0,
        }),
    );
}

fn remove(state: &mut SessionState, guid: u32) {
    apply(
        state,
        &Inbound::InventoryRemoveObject(ac_proto::InventoryRemoveObject { guid }),
    );
}

/// The server puts `id` into `container`.
fn put(state: &mut SessionState, id: u32, container: u32) {
    apply_event(
        state,
        GameEventType::INVENTORY_PUT_OBJ_IN_CONTAINER,
        &[id, container, 0, 0],
    );
}

const STACK: u32 = 0x8000_0001;
const OTHER: u32 = 0x8000_0002;
const BLADE: u32 = 0x8000_0003;

#[test]
fn splitting_and_joining_stacks_is_neither_gain_nor_loss() {
    let mut state = carrying(&[(STACK, TAPER, 10)]);
    let mut watch = AgentWatch::default();
    assert_eq!(read(&mut watch, &mut state, 1.0), NOTHING);
    // Four of the ten split off into the side pack: a new object.
    set_stack(&mut state, 1, STACK, 6);
    apply(&mut state, &item(OTHER, TAPER, PACK, 4));
    assert_eq!(read(&mut watch, &mut state, 2.0), NOTHING);
    // And joined again: one object fewer.
    set_stack(&mut state, 2, STACK, 10);
    remove(&mut state, OTHER);
    assert_eq!(read(&mut watch, &mut state, 3.0), NOTHING);
    // Moved from pack to pack: the character's all the same.
    put(&mut state, STACK, PACK);
    assert_eq!(read(&mut watch, &mut state, 4.0), NOTHING);
}

#[test]
fn a_stack_used_or_added_to_is_told_by_its_count() {
    let mut state = carrying(&[(STACK, TAPER, 10), (OTHER, TAPER, 5)]);
    let mut watch = AgentWatch::default();
    read(&mut watch, &mut state, 1.0);
    set_stack(&mut state, 1, STACK, 8);
    assert_eq!(
        read(&mut watch, &mut state, 2.0),
        [r#"item_count_changed {"name":"Taper","wcid":691,"from":15,"to":13}"#]
    );
    // Twenty picked up and joined to the stack here.
    set_stack(&mut state, 2, STACK, 28);
    assert_eq!(
        read(&mut watch, &mut state, 3.0),
        [r#"item_count_changed {"name":"Taper","wcid":691,"from":13,"to":33}"#]
    );
    // One stack given away, and two used of the other.
    remove(&mut state, OTHER);
    set_stack(&mut state, 3, STACK, 26);
    assert_eq!(
        read(&mut watch, &mut state, 4.0),
        [
            format!(r#"item_lost {{"id":{OTHER},"name":"Taper","wcid":691,"stack":5}}"#),
            r#"item_count_changed {"name":"Taper","wcid":691,"from":28,"to":26}"#.to_owned(),
        ]
    );
    // The last of them.
    remove(&mut state, STACK);
    assert_eq!(
        read(&mut watch, &mut state, 5.0),
        [format!(
            r#"item_lost {{"id":{STACK},"name":"Taper","wcid":691,"stack":26}}"#
        )]
    );
}

#[test]
fn an_item_gained_names_the_container_it_was_in_not_the_one_open() {
    const SPLIT: u32 = 0x8000_0004;
    const GIFT: u32 = 0x8000_0005;
    let mut state = carrying(&[(STACK, TAPER, 10)]);
    apply(&mut state, &item(BLADE, SWORD, CORPSE, 1));
    apply(&mut state, &item(OTHER, TAPER, CORPSE, 3));
    let mut watch = AgentWatch::default();
    read(&mut watch, &mut state, 1.0);
    // Looted from the corpse; a chest is open by the time it is read.
    put(&mut state, BLADE, PLAYER);
    apply_event(&mut state, GameEventType::VIEW_CONTENTS, &[CHEST, 0]);
    assert_eq!(
        read(&mut watch, &mut state, 2.0),
        [format!(
            r#"item_gained {{"id":{BLADE},"name":"Sword","wcid":350,"stack":1,"from_container":{CORPSE}}}"#
        )]
    );
    // Three looted while three others are split off a stack: the looted
    // ones are the gain.
    set_stack(&mut state, 1, STACK, 7);
    apply(&mut state, &item(SPLIT, TAPER, PLAYER, 3));
    put(&mut state, OTHER, PACK);
    assert_eq!(
        read(&mut watch, &mut state, 3.0),
        [format!(
            r#"item_gained {{"id":{OTHER},"name":"Taper","wcid":691,"stack":3,"from_container":{CORPSE}}}"#
        )]
    );
    // One a creature gave came from no container.
    apply(&mut state, &item(GIFT, SWORD, PLAYER, 1));
    assert_eq!(
        read(&mut watch, &mut state, 4.0),
        [format!(
            r#"item_gained {{"id":{GIFT},"name":"Sword","wcid":350,"stack":1,"from_container":null}}"#
        )]
    );
}

#[test]
fn unlike_items_of_one_class_are_told_one_by_one() {
    const SECOND: u32 = 0x8000_0006;
    const THIRD: u32 = 0x8000_0007;
    let mut state = carrying(&[(BLADE, SWORD, 1)]);
    let mut watch = AgentWatch::default();
    read(&mut watch, &mut state, 1.0);
    let line = |kind: &str, id: u32, more: &str| {
        format!(r#"{kind} {{"id":{id},"name":"Sword","wcid":350,"stack":1{more}}}"#)
    };
    let from_none = r#","from_container":null"#;
    // One sword for another: as many as before, but not the same.
    remove(&mut state, BLADE);
    apply(&mut state, &item(SECOND, SWORD, PLAYER, 1));
    assert_eq!(
        read(&mut watch, &mut state, 2.0),
        [
            line("item_lost", BLADE, ""),
            line("item_gained", SECOND, from_none)
        ]
    );
    // Two for one: both are told.
    remove(&mut state, SECOND);
    apply(&mut state, &item(THIRD, SWORD, PLAYER, 1));
    apply(&mut state, &item(THIRD + 1, SWORD, PACK, 1));
    assert_eq!(
        read(&mut watch, &mut state, 3.0),
        [
            line("item_lost", SECOND, ""),
            line("item_gained", THIRD, from_none),
            line("item_gained", THIRD + 1, from_none),
        ]
    );
}

#[test]
fn a_move_the_server_never_answers_delays_the_items_but_does_not_silence_them() {
    let mut state = carrying(&[(STACK, TAPER, 10), (BLADE, SWORD, 1)]);
    let mut watch = AgentWatch::default();
    read(&mut watch, &mut state, 1.0);
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let moved = b.items_move(ac_plugin::abi::items::MoveRequest {
            object_id: BLADE,
            container_id: PACK,
            amount: 0,
            placement: 0,
        });
        assert_eq!(moved.status, ac_plugin::abi::items::ItemStatus::Started);
        assert!(!b.items_inventory_complete(), "it waits for the server");
    });
    set_stack(&mut state, 1, STACK, 9);
    for second in [2.0, 6.0, 11.9] {
        assert_eq!(read(&mut watch, &mut state, second), NOTHING, "{second}");
    }
    assert_eq!(
        read(&mut watch, &mut state, 12.0),
        [r#"item_count_changed {"name":"Taper","wcid":691,"from":10,"to":9}"#]
    );
    // Still no answer: what follows does not wait as long again.
    set_stack(&mut state, 2, STACK, 8);
    assert_eq!(
        read(&mut watch, &mut state, 13.0),
        [r#"item_count_changed {"name":"Taper","wcid":691,"from":9,"to":8}"#]
    );
}

#[test]
fn what_a_login_lists_and_describes_late_was_not_gained() {
    let mut state = in_world();
    let mut description = empty_description();
    description.inventory = vec![
        InventoryEntry {
            guid: PACK,
            container_type: 1,
        },
        InventoryEntry {
            guid: STACK,
            container_type: 0,
        },
    ];
    state.world.apply_player_description(&description);
    let mut watch = AgentWatch::default();
    // The pack is not listed yet.
    assert_eq!(read(&mut watch, &mut state, 1.0), NOTHING);
    apply_event(
        &mut state,
        GameEventType::VIEW_CONTENTS,
        &[PACK, 1, BLADE, 0],
    );
    assert_eq!(read(&mut watch, &mut state, 2.0), NOTHING);
    // Listed is known, described is not new.
    apply(&mut state, &item(STACK, TAPER, PLAYER, 10));
    apply(&mut state, &item(BLADE, SWORD, PACK, 1));
    assert_eq!(read(&mut watch, &mut state, 3.0), NOTHING);
    remove(&mut state, BLADE);
    assert_eq!(
        read(&mut watch, &mut state, 4.0),
        [format!(
            r#"item_lost {{"id":{BLADE},"name":"Sword","wcid":350,"stack":1}}"#
        )]
    );
}

#[test]
fn packs_nearly_full_are_told_once_until_there_is_room_again() {
    let mut state = carrying(&[]);
    // A main pack of 4 beside the side pack of 24.
    let mut player = described(PLAYER, 1, "+Horan", 0x10, 0x8 | 0x10, None);
    if let Inbound::CreateObject(create) = &mut player
        && let Some(weenie) = &mut create.weenie
    {
        weenie.items_capacity = Some(4);
    }
    apply(&mut state, &player);
    let mut watch = AgentWatch::default();
    let full = |told: Vec<String>| -> Vec<String> {
        told.into_iter()
            .filter(|line| line.starts_with("pack_nearly_full"))
            .collect()
    };
    let swords = |from: u32, count: usize| (0x8000_0000 + from..).take(count);
    read(&mut watch, &mut state, 1.0);
    for id in swords(0x100, 22) {
        apply(&mut state, &item(id, SWORD, PACK, 1));
    }
    assert_eq!(full(read(&mut watch, &mut state, 2.0)), NOTHING, "6 free");
    apply(&mut state, &item(0x8000_0200, SWORD, PLAYER, 1));
    assert_eq!(
        full(read(&mut watch, &mut state, 3.0)),
        [r#"pack_nearly_full {"free":5,"capacity":28}"#]
    );
    // A few sold and as many picked up: told already.
    for id in swords(0x100, 3) {
        remove(&mut state, id);
    }
    assert_eq!(full(read(&mut watch, &mut state, 4.0)), NOTHING, "8 free");
    for id in swords(0x110 + 0x200, 3) {
        apply(&mut state, &item(id, SWORD, PACK, 1));
    }
    assert_eq!(full(read(&mut watch, &mut state, 5.0)), NOTHING, "5 free");
    // Room for eleven, and full again: told again.
    for id in swords(0x103, 6) {
        remove(&mut state, id);
    }
    assert_eq!(full(read(&mut watch, &mut state, 6.0)), NOTHING, "11 free");
    for id in swords(0x400, 6) {
        apply(&mut state, &item(id, SWORD, PACK, 1));
    }
    assert_eq!(
        full(read(&mut watch, &mut state, 7.0)),
        [r#"pack_nearly_full {"free":5,"capacity":28}"#]
    );
}

// -- Places and walks ----------------------------------------------------------

#[test]
#[ignore = "needs the retail dat files"]
fn a_teleport_is_told_as_the_character_comes_out_with_the_place_it_left() {
    let mut session = Session::at(60.0, 150.0);
    let mut watch = AgentWatch::default();
    assert_eq!(read(&mut watch, &mut session.state, 1.0), NOTHING);
    super::portal_hold_tests::teleport_nearby(&mut session, 96.0, 97.0);
    // Between places there is nothing to tell yet.
    assert_eq!(read(&mut watch, &mut session.state, 2.0), NOTHING);
    super::portal_hold_tests::come_out(&mut session);
    let told = read(&mut watch, &mut session.state, 3.0);
    assert_eq!(kinds(&told), ["teleported"]);
    let cells: Vec<&str> = told[0]
        .split(r#""cell":"#)
        .skip(1)
        .filter_map(|rest| rest.split(',').next())
        .collect();
    assert_eq!(cells.len(), 2, "{told:?}");
    assert_ne!(cells[0], cells[1], "{told:?}");
    assert_eq!(read(&mut watch, &mut session.state, 4.0), NOTHING);
}

#[test]
#[ignore = "needs the retail dat files"]
fn a_walk_that_finds_no_way_is_told_stuck_once() {
    let mut session = Session::at(60.0, 150.0);
    session.now = CLOCKS.session;
    let mut watch = AgentWatch::default();
    read(&mut watch, &mut session.state, 1.0);
    let Session { state, outbox, .. } = &mut session;
    with_binding(state, outbox, |b| {
        let here = b.navigation_snapshot().position;
        // A place in the air: nothing leads there.
        let request = AgentRequest::GoTo {
            target: GoToTarget::Place {
                cell_id: here.cell_id,
                east_west: here.east_west + 5.0 / 240.0,
                north_south: here.north_south,
                elevation: here.elevation + 60.0 / 240.0,
            },
            arrival: 1.0,
        };
        let answer = to_line(&serve(b, None, request).expect("answered"));
        assert!(answer.starts_with(r#"{"ok":true"#), "{answer}");
    });
    let ended = session.run_until_settled(30.0);
    assert_eq!(ended, crate::navigation::WalkState::NoRoute);
    let told = read(&mut watch, &mut session.state, 2.0);
    assert_eq!(kinds(&told), ["stuck"]);
    assert!(told[0].contains(r#""state":"no_route""#), "{told:?}");
    assert_eq!(read(&mut watch, &mut session.state, 3.0), NOTHING);
}

// A walk to a portal ends in portal space: it got where it was going.
#[test]
#[ignore = "needs the retail dat files"]
fn a_walk_that_a_portal_ended_is_not_stuck() {
    let mut session = Session::at(60.0, 150.0);
    session.now = CLOCKS.session;
    let mut watch = AgentWatch::default();
    read(&mut watch, &mut session.state, 1.0);
    let Session { state, outbox, .. } = &mut session;
    with_binding(state, outbox, |b| {
        let here = b.navigation_snapshot().position;
        let request = AgentRequest::GoTo {
            target: GoToTarget::Place {
                cell_id: here.cell_id,
                east_west: here.east_west + 30.0 / 240.0,
                north_south: here.north_south,
                elevation: f64::NAN,
            },
            arrival: 1.0,
        };
        let answer = to_line(&serve(b, None, request).expect("answered"));
        assert!(answer.starts_with(r#"{"ok":true"#), "{answer}");
    });
    session.frames(30);
    assert_eq!(
        session.state.navigation.report().state,
        crate::navigation::WalkState::Walking
    );
    super::portal_hold_tests::teleport_nearby(&mut session, 96.0, 97.0);
    let ended = session.run_until_settled(5.0);
    assert_eq!(ended, crate::navigation::WalkState::Lost);
    let mut told = read(&mut watch, &mut session.state, 2.0);
    super::portal_hold_tests::come_out(&mut session);
    told.extend(read(&mut watch, &mut session.state, 3.0));
    assert!(!kinds(&told).contains(&"stuck"), "{told:?}");
}

// -- What the server says of a fight ------------------------------------------

/// What a listener hears of `events`, one `kind {body}` line each.
fn heard_of(events: &[HostEvent]) -> Vec<String> {
    let (feed, heard) = mpsc::channel::<AgentFeed>();
    let mut listener = AgentListener::default();
    listener.listen(Some(AgentEar {
        feed,
        object_updates: false,
    }));
    listener.hear_host_events(events);
    heard
        .try_iter()
        .filter_map(|feed| feed_event(&feed, &EventFilter::default()))
        .map(|(kind, data)| format!("{kind} {}", to_line(&data)))
        .collect()
}

/// A game event that starts with a name or a message.
fn worded(event: GameEventType, words: &str, rest: impl FnOnce(&mut ac_bits::Writer)) -> Vec<u8> {
    let mut w = ac_bits::Writer::new();
    w.string16l(words).expect("short");
    rest(&mut w);
    let mut body = game_event(event, &[]);
    body.extend(w.into_vec());
    body
}

/// A chat line: its text, its kind, its tint and its text class.
type Shown = (String, ChatKind, Option<CombatLineKind>, LogTextType);

fn shown(text: &str, tint: CombatLineKind, class: LogTextType) -> Vec<Shown> {
    vec![(text.to_owned(), ChatKind::Combat, Some(tint), class)]
}

/// Applies `body`: what a listener hears of it, the chat apart, and the
/// chat lines it makes.
fn fought(state: &mut SessionState, body: &[u8]) -> (Vec<String>, Vec<Shown>) {
    state.drain_host_events();
    apply(state, &Inbound::parse(body).expect("a game event"));
    let events = state.drain_host_events();
    let chat = events
        .iter()
        .filter_map(|event| match event {
            HostEvent::Chat(line) => Some((
                line.text.clone(),
                line.kind,
                line.combat_kind,
                LogTextType::from_u32(line.log_text_type).expect("a text class"),
            )),
            _ => None,
        })
        .collect();
    let mut told = heard_of(&events);
    told.retain(|line| !line.starts_with("chat "));
    (told, chat)
}

#[test]
fn a_hit_is_told_in_numbers_beside_its_chat_line() {
    let mut state = in_world();
    let dealt = worded(GameEventType::ATTACKER_NOTIFICATION, "Drudge", |w| {
        w.u32(1);
        w.f64(0.25);
        w.u32(37);
        w.u32(1);
        w.u32(0);
    });
    let (told, chat) = fought(&mut state, &dealt);
    assert_eq!(
        told,
        [
            r#"combat.hit {"dealt":true,"name":"Drudge","damage":37,"damage_type":"slashing","damage_bits":1,"critical":true,"damage_fraction":0.25}"#
        ]
    );
    assert_eq!(
        chat,
        shown(
            "Critical hit!  You cut Drudge for 37 points of slashing damage!",
            CombatLineKind::Info,
            LogTextType::CombatSelf
        )
    );
    let taken = worded(GameEventType::DEFENDER_NOTIFICATION, "Banderling", |w| {
        w.u32(0x18);
        w.f64(0.125);
        w.u32(18);
        w.u32(1);
        w.u32(0);
        w.u32(0);
    });
    let (told, chat) = fought(&mut state, &taken);
    assert_eq!(
        told,
        [
            r#"combat.hit {"dealt":false,"name":"Banderling","damage":18,"damage_type":"cold/fire","damage_bits":24,"critical":false,"damage_fraction":0.125}"#
        ]
    );
    assert_eq!(
        chat,
        shown(
            "Banderling hits your chest for 18 points of cold/fire damage!",
            CombatLineKind::Warning,
            LogTextType::CombatEnemy
        )
    );
}

#[test]
fn an_evasion_says_whose_attack_it_was() {
    let mut state = in_world();
    for (event, dealt, line, class) in [
        (
            GameEventType::EVASION_ATTACKER_NOTIFICATION,
            true,
            "Drudge evaded your attack.",
            LogTextType::CombatSelf,
        ),
        (
            GameEventType::EVASION_DEFENDER_NOTIFICATION,
            false,
            "You evaded Drudge!",
            LogTextType::CombatEnemy,
        ),
    ] {
        let (told, chat) = fought(&mut state, &worded(event, "Drudge", |_| {}));
        assert_eq!(
            told,
            [format!(
                r#"combat.evade {{"dealt":{dealt},"name":"Drudge"}}"#
            )]
        );
        assert_eq!(chat, shown(line, CombatLineKind::Info, class));
    }
}

#[test]
fn a_kill_and_the_end_of_an_attack_are_told() {
    let mut state = in_world();
    let killed = worded(
        GameEventType::KILLER_NOTIFICATION,
        "You flatten Drudge!",
        |_| {},
    );
    let (told, chat) = fought(&mut state, &killed);
    assert_eq!(told, [r#"kill {"text":"You flatten Drudge!"}"#]);
    assert_eq!(
        chat,
        shown(
            "You flatten Drudge!",
            CombatLineKind::Info,
            LogTextType::Default
        )
    );
    // Between two swings of one attack, and at the end of it: the number
    // that ends it is sent for a good attack too, so it is no failure.
    for (code, ended) in [(0, false), (0x36, true)] {
        let done = game_event(GameEventType::ATTACK_DONE, &[code]);
        let (told, chat) = fought(&mut state, &done);
        assert_eq!(
            told,
            [format!(r#"attack_done {{"ended":{ended},"code":{code}}}"#)]
        );
        assert_eq!(chat, []);
    }
}

#[test]
fn a_death_seen_is_told_and_the_corpse_after_it_is_not() {
    const DRUDGE: u32 = 0x7000_0055;
    let mut state = in_world();
    let creature = ItemType::CREATURE.bits();
    let mut drudge = described(
        DRUDGE,
        1,
        "Drudge",
        creature,
        PublicWeenieFlags::ATTACKABLE.bits(),
        Some(0xA9B4_0031),
    );
    apply(&mut state, &drudge);
    state.drain_host_events();
    let death = crate::gameplay::tests::death_of(DRUDGE);
    apply(&mut state, &death);
    assert_eq!(
        heard_of(&state.drain_host_events()),
        [format!(r#"creature_died {{"id":{DRUDGE}}}"#)]
    );
    // The server makes the corpse a new object that lies dead from the
    // start; so is every corpse that comes into view later.
    let (Inbound::CreateObject(corpse), Inbound::UpdateMotion(death)) = (&mut drudge, death) else {
        unreachable!()
    };
    corpse.guid = CORPSE;
    corpse.physics.movement = Some(ac_proto::PhysicsMovement::Present {
        raw: vec![0],
        data: death.movement,
        is_autonomous: false,
    });
    apply(&mut state, &drudge);
    assert!(state.gameplay.deaths().is_dead(CORPSE));
    assert_eq!(heard_of(&state.drain_host_events()), NOTHING);
}

/// The cast a listener hears answered by `errors`, the server's error
/// messages, and then the use-done `done`.
fn cast_answered(state: &mut SessionState, errors: &[u32], done: u32) -> Vec<String> {
    state.drain_host_events();
    for error in errors {
        apply_event(state, GameEventType::WEENIE_ERROR, &[*error]);
    }
    apply_event(state, GameEventType::USE_DONE, &[done]);
    let mut told = heard_of(&state.drain_host_events());
    told.retain(|line| line.starts_with("cast_done"));
    told
}

#[test]
fn a_cast_that_fizzled_is_not_told_as_cast() {
    let mut state = super::magic_tests::caster();
    let cast = |state: &mut SessionState| {
        let mut outbox = Outbox::new();
        with_binding(state, &mut outbox, |b| {
            let cast = AgentRequest::Cast {
                spell: SpellRef::Id(42),
                target: Some(super::magic_tests::CREATURE),
            };
            let answer = to_line(&serve(b, None, cast).expect("answered"));
            assert!(answer.contains(r#""ok":true"#), "{answer}");
        });
    };
    let done = |fizzled: bool, error: u32| {
        format!(r#"cast_done {{"spell":42,"target":200,"fizzled":{fizzled},"error":{error}}}"#)
    };
    // The fizzle comes first, and then the use is done all the same.
    cast(&mut state);
    assert_eq!(cast_answered(&mut state, &[0x402], 0), [done(true, 0)]);
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let seen = to_line(&serve(b, None, AgentRequest::State).expect("answered"));
        assert!(
            seen.contains(r#""last_cast":{"finished":1,"spell":42,"target":200,"fizzled":true"#),
            "{seen}"
        );
    });
    // The next one is a cast of its own.
    cast(&mut state);
    assert_eq!(cast_answered(&mut state, &[], 0), [done(false, 0)]);
    // Another error is no fizzle.
    cast(&mut state);
    assert_eq!(cast_answered(&mut state, &[0x1D], 0), [done(false, 0)]);
    cast(&mut state);
    assert_eq!(
        cast_answered(&mut state, &[0x402], 0x402),
        [done(true, 0x402)]
    );
    // A second cast refused at once is not the one that fizzled.
    cast(&mut state);
    cast(&mut state);
    assert_eq!(
        cast_answered(&mut state, &[0x402], 0x1D),
        [done(false, 0x1D)]
    );
    assert_eq!(cast_answered(&mut state, &[], 0), [done(true, 0)]);
}

#[test]
fn a_tell_is_told_as_one_beside_the_chat() {
    let told = |entry: &ChatEntry| {
        let line = ChatLine::from_entry(entry, false, 0);
        heard_of(&[HostEvent::Chat(line)])
    };
    let mut log = ChatLog::new();
    let received = told(
        log.on_tell_received(0, "Alice", "hello", 0x5000_0099, 3, PLAYER)
            .unwrap(),
    );
    assert_eq!(kinds(&received), ["chat", "tell"]);
    assert!(
        received[1].ends_with(
            r#""sender":"Alice","sender_id":1342177433,"outgoing":false,"text":"hello"}"#
        ),
        "{received:?}"
    );
    // One the character sent names who it went to.
    let sent = told(
        log.on_self_sent(0, ChatKind::Tell, "hi", 4, "Alice", 0)
            .unwrap(),
    );
    assert_eq!(kinds(&sent), ["chat", "tell"]);
    assert!(
        sent[1].ends_with(r#""sender":"Alice","sender_id":0,"outgoing":true,"text":"hi"}"#),
        "{sent:?}"
    );
    assert_eq!(
        kinds(&told(log.on_system_message(0, "Welcome", 0).unwrap())),
        ["chat"]
    );
}
