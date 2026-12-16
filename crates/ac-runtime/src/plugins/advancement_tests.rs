//! Spends priced by ranks (API 1.18) and the console's `/train` and
//! `/raise` (`SessionCommand::Advance`): priced on the experience table's
//! curves and checked as the character window checks its raise buttons,
//! then sent as the window's raise or training is, one at a time.

use std::collections::HashMap;
use std::sync::Arc;

use ac_core::player::SkillBase;
use ac_plugin::abi::calls;
use ac_plugin::abi::character::{
    AdvancementKind, RankAdvancement, RankAdvancementResult, RankAdvancementStatus as S,
};
use ac_proto::character::{
    build_raise_attribute, build_raise_skill, build_raise_vital, build_train_skill,
};
use ac_proto::{
    AttributeEntry, Inbound, PrivateUpdateAttribute, PrivateUpdatePropertyInt,
    PrivateUpdatePropertyInt64, PrivateUpdateSkill, PrivateUpdateVital, SkillEntry,
};

use super::tests::{CLOCKS, PLAYER, call, with_binding};
use crate::character::advancement::{AdvanceCommand, ExperienceCurves};
use crate::communication::CommunicationPaths;
use crate::gameplay::GameTables;
use crate::session::{HostEvent, Outbox, SessionCommand, SessionState};

/// Melee Defense: trained, 37 ranks, 4242 experience spent.
const MELEE_DEFENSE: u32 = 6;
/// Missile Defense: untrained; training costs 6 credits.
const MISSILE_DEFENSE: u32 = 7;
/// An untrained skill the skill table gives no training cost.
const NO_COST: u32 = 8;
/// A specialized skill at the top of its curve.
const TOPPED: u32 = 15;
/// Endurance: 11 ranks, 1234 experience spent.
const ENDURANCE: u32 = 2;
/// Stamina at full, as a raise names it: 9 ranks, 777 spent.
const MAX_STAMINA: u32 = 3;

/// A made-up, short set of curves (not the game's): an attribute's rank
/// `i` is reached at `200 i` experience, a vital's at `100 i`, a trained
/// skill's at `150 i`, each to rank 20 (a specialized skill's to rank 2).
fn curves() -> ExperienceCurves {
    let curve = |step: u32, top: u32| (0..=top).map(|i| i * step).collect();
    ExperienceCurves {
        attributes: curve(200, 20),
        vitals: curve(100, 20),
        trained_skills: curve(150, 50),
        specialized_skills: curve(300, 2),
    }
}

fn skill_table() -> HashMap<u32, SkillBase> {
    let skill = |name: &str, trained_cost| SkillBase {
        name: name.to_owned(),
        trained_cost,
        ..SkillBase::default()
    };
    HashMap::from([
        (MELEE_DEFENSE, skill("Melee Defense", 0)),
        (MISSILE_DEFENSE, skill("Missile Defense", 6)),
        (NO_COST, skill("Magic Defense", 0)),
        (TOPPED, skill("Mana Conversion", 6)),
    ])
}

/// In the world with the tables and a character holding 2000 unassigned
/// experience and 9 skill credits (`credits`).
fn world_with(credits: i32, tables: GameTables) -> SessionState {
    let mut state = SessionState::new(CommunicationPaths::default());
    state.install_tables(Arc::new(tables), "account");
    enter(&mut state, credits);
    state
}

/// The character enters the world: its description arrives.
fn enter(state: &mut SessionState, credits: i32) {
    state.world.set_player(PLAYER);
    let mut d = crate::world::tests::empty_description();
    d.properties.int64s.insert(2, 2000);
    d.properties.ints.insert(24, credits);
    d.attributes = vec![
        AttributeEntry {
            id: ENDURANCE,
            ranks: 11,
            start: 50,
            xp: 1234,
            current: None,
        },
        AttributeEntry {
            id: 8,
            ranks: 9,
            start: 0,
            xp: 777,
            current: Some(42),
        },
    ];
    let skill = |skill, advancement_class, ranks, xp| SkillEntry {
        skill,
        ranks,
        adjust_pp: 1,
        advancement_class,
        xp,
        init: 0,
        resistance: 0,
        last_used: 0.0,
    };
    d.skills = vec![
        skill(MELEE_DEFENSE, 2, 37, 4242),
        skill(MISSILE_DEFENSE, 1, 0, 0),
        skill(NO_COST, 1, 0, 0),
        skill(TOPPED, 3, 2, 600),
    ];
    state.world.apply_player_description(&d);
    state.world.drain_changes().for_each(drop);
}

pub(super) fn world() -> SessionState {
    world_with(
        9,
        GameTables::empty()
            .with_skills(skill_table())
            .with_experience_curves(curves()),
    )
}

fn ranks(kind: AdvancementKind, stat_id: u32, ranks: u32) -> RankAdvancement {
    RankAdvancement {
        kind,
        stat_id,
        ranks,
    }
}

fn price(state: &mut SessionState, request: RankAdvancement) -> RankAdvancementResult {
    let mut outbox = Outbox::new();
    let answer = with_binding(state, &mut outbox, |b| {
        call::<calls::CharacterAdvancePrice>(b, &request)
    });
    assert!(outbox.is_empty(), "a price sends nothing");
    answer
}

/// Ask to send a spend as a plugin does.
fn spend(
    state: &mut SessionState,
    outbox: &mut Outbox,
    request: &RankAdvancement,
) -> RankAdvancementResult {
    with_binding(state, outbox, |b| {
        call::<calls::CharacterAdvanceRanks>(b, request)
    })
}

/// The server's message arrives.
fn hear(state: &mut SessionState, message: &Inbound<'_>) {
    let mut outbox = Outbox::new();
    state.apply(message, &mut outbox, true, CLOCKS);
    assert!(outbox.is_empty(), "a server message sends no spend");
}

/// The unassigned experience is now `value` (`sequence` counts the updates).
fn experience(sequence: u8, value: i64) -> Inbound<'static> {
    Inbound::PrivateUpdatePropertyInt64(PrivateUpdatePropertyInt64 {
        sequence,
        property: 2,
        value,
    })
}

/// The unspent skill credits are now `value`.
fn credits(sequence: u8, value: i32) -> Inbound<'static> {
    Inbound::PrivateUpdatePropertyInt(PrivateUpdatePropertyInt {
        sequence,
        property: 24,
        value,
    })
}

/// A skill's new record, trained.
fn trained(sequence: u8, skill: u32, ranks: u16, xp: u32) -> Inbound<'static> {
    Inbound::PrivateUpdateSkill(PrivateUpdateSkill {
        sequence,
        skill,
        ranks,
        adjust_pp: 1,
        advancement_class: 2,
        xp,
        init: 0,
        resistance: 0,
        last_used: 0.0,
    })
}

/// Endurance's new record.
fn endurance(sequence: u8, ranks: u32, xp: u32) -> Inbound<'static> {
    Inbound::PrivateUpdateAttribute(PrivateUpdateAttribute {
        sequence,
        attribute: ENDURANCE,
        ranks,
        start: 50,
        xp,
    })
}

/// Stamina's new record.
fn stamina(sequence: u8, ranks: u32, xp: u32, current: u32) -> Inbound<'static> {
    Inbound::PrivateUpdateVital(PrivateUpdateVital {
        sequence,
        vital: MAX_STAMINA,
        ranks,
        start: 0,
        xp,
        current,
    })
}

fn bodies(outbox: &mut Outbox) -> Vec<Vec<u8>> {
    outbox.drain().map(|o| o.body).collect()
}

// A raise costs the curve at the rank it reaches less what the stat spent
// (as the character window prices its raise buttons): one rank of
// Melee Defense is 38 * 150 - 4242, of Endurance 12 * 200 - 1234, of
// Stamina 10 * 100 - 777.
#[test]
fn a_raise_is_priced_on_the_curve_less_what_the_stat_spent() {
    let mut state = world();
    let skill = price(&mut state, ranks(AdvancementKind::Skill, MELEE_DEFENSE, 1));
    assert_eq!(
        (skill.status, skill.cost, skill.ranks, skill.name.as_deref()),
        (S::Affordable, 1458, 1, Some("Melee Defense"))
    );
    let attribute = price(&mut state, ranks(AdvancementKind::Attribute, ENDURANCE, 1));
    assert_eq!(
        (attribute.status, attribute.cost, attribute.name.as_deref()),
        (S::Affordable, 1166, Some("Endurance"))
    );
    let vital = price(&mut state, ranks(AdvancementKind::Vital, MAX_STAMINA, 1));
    assert_eq!(
        (vital.status, vital.cost, vital.name.as_deref()),
        (S::Affordable, 223, Some("Stamina"))
    );
    // Ten ranks of Endurance would pass the top (rank 20): nine are bought,
    // for the top's experience.
    let ten = price(&mut state, ranks(AdvancementKind::Attribute, ENDURANCE, 10));
    assert_eq!(
        (ten.status, ten.cost, ten.ranks),
        (S::NotEnoughExperience, 2766, 0)
    );
}

// The character window lights a button only when the character can pay;
// the same checks answer here, each with its reason.
#[test]
fn a_spend_the_window_would_not_offer_is_refused_with_its_reason() {
    let mut state = world();
    let rows = [
        // 47 * 150 - 4242 = 2808, with 2000 unassigned.
        (
            ranks(AdvancementKind::Skill, MELEE_DEFENSE, 10),
            S::NotEnoughExperience,
            2808,
        ),
        (
            ranks(AdvancementKind::Skill, MISSILE_DEFENSE, 1),
            S::NotTrained,
            0,
        ),
        (ranks(AdvancementKind::Skill, TOPPED, 1), S::AtMaximum, 0),
        (ranks(AdvancementKind::Skill, 9999, 1), S::UnknownStat, 0),
        (
            ranks(AdvancementKind::Skill, MELEE_DEFENSE, 0),
            S::NoRanks,
            0,
        ),
        (ranks(AdvancementKind::Attribute, 7, 1), S::UnknownStat, 0),
        // A vital is named by its maximum's id, not its current's.
        (ranks(AdvancementKind::Vital, 4, 1), S::UnknownStat, 0),
        (
            ranks(AdvancementKind::TrainSkill, MELEE_DEFENSE, 0),
            S::NotTrainable,
            0,
        ),
        (
            ranks(AdvancementKind::TrainSkill, NO_COST, 0),
            S::NotTrainable,
            0,
        ),
    ];
    for (request, status, cost) in rows {
        let answer = price(&mut state, request.clone());
        assert_eq!((answer.status, answer.cost), (status, cost), "{request:?}");
        assert!(answer.notice.is_some(), "{request:?}");
    }
}

// Training takes the skill table's training cost in credits, for an
// untrained skill, when the character has the credits.
#[test]
fn training_costs_the_skill_tables_credits_and_needs_them() {
    let tables = || {
        GameTables::empty()
            .with_skills(skill_table())
            .with_experience_curves(curves())
    };
    let mut state = world_with(9, tables());
    let train = price(
        &mut state,
        ranks(AdvancementKind::TrainSkill, MISSILE_DEFENSE, 0),
    );
    assert_eq!(
        (train.status, train.cost, train.ranks, train.name.as_deref()),
        (S::Affordable, 6, 0, Some("Missile Defense"))
    );
    let mut poor = world_with(5, tables());
    let train = price(
        &mut poor,
        ranks(AdvancementKind::TrainSkill, MISSILE_DEFENSE, 0),
    );
    assert_eq!((train.status, train.cost), (S::NotEnoughCredits, 6));
    assert_eq!(
        train.notice.as_deref(),
        Some("Training Missile Defense costs 6 skill credits; 5 are unspent.")
    );
}

// A spend that passes goes out as the character window's raise and
// training do, byte for byte, and the plugin hears what it spent. Each
// goes once the server answered the one before (a raise: the balance, then
// the stat).
#[test]
fn a_spend_by_ranks_goes_out_as_the_windows_raise() {
    let mut state = world();
    let mut outbox = Outbox::new();
    hear(&mut state, &experience(1, 5000));
    let raise = spend(
        &mut state,
        &mut outbox,
        &ranks(AdvancementKind::Skill, MELEE_DEFENSE, 2),
    );
    assert_eq!(raise.status, S::Sent);
    assert_eq!(
        raise.notice.as_deref(),
        Some("Raising Melee Defense by 2 ranks for 1608 experience.")
    );
    hear(&mut state, &experience(2, 3392));
    hear(&mut state, &trained(1, MELEE_DEFENSE, 39, 5850));
    let raise = spend(
        &mut state,
        &mut outbox,
        &ranks(AdvancementKind::Attribute, ENDURANCE, 1),
    );
    assert_eq!(raise.status, S::Sent, "{raise:?}");
    hear(&mut state, &experience(3, 2226));
    hear(&mut state, &endurance(1, 12, 2400));
    let raise = spend(
        &mut state,
        &mut outbox,
        &ranks(AdvancementKind::Vital, MAX_STAMINA, 1),
    );
    assert_eq!(raise.status, S::Sent, "{raise:?}");
    hear(&mut state, &experience(4, 2003));
    hear(&mut state, &stamina(1, 10, 1000, 42));
    let train = spend(
        &mut state,
        &mut outbox,
        &ranks(AdvancementKind::TrainSkill, MISSILE_DEFENSE, 0),
    );
    assert_eq!(train.status, S::Sent, "{train:?}");
    assert_eq!(
        bodies(&mut outbox),
        [
            build_raise_skill(1, MELEE_DEFENSE, 1608),
            build_raise_attribute(2, ENDURANCE, 1166),
            build_raise_vital(3, MAX_STAMINA, 223),
            build_train_skill(4, MISSILE_DEFENSE, 6),
        ]
    );
}

// Two spends back to back would both be priced on the numbers before the
// first: the second is refused and nothing is sent for it, from a plugin or
// the console, also when only its price is asked for. The balance falling
// is half the answer; the stat's new record ends the wait, and the next
// spend is priced on the new numbers.
#[test]
fn a_second_spend_waits_for_the_servers_answer_to_the_first() {
    let mut state = world();
    let mut outbox = Outbox::new();
    let melee = ranks(AdvancementKind::Skill, MELEE_DEFENSE, 1);
    let end = ranks(AdvancementKind::Attribute, ENDURANCE, 1);
    assert_eq!(spend(&mut state, &mut outbox, &melee).status, S::Sent);
    assert_eq!(
        bodies(&mut outbox),
        [build_raise_skill(1, MELEE_DEFENSE, 1458)]
    );

    let waiting = "Still waiting for the server's answer to the last spend (Melee Defense).";
    let refused = |state: &mut SessionState| {
        let mut outbox = Outbox::new();
        for request in [&melee, &end] {
            for answer in [
                spend(state, &mut outbox, request),
                price(state, request.clone()),
            ] {
                assert_eq!(
                    (answer.status, answer.cost, answer.ranks),
                    (S::AwaitingAnswer, 0, 0)
                );
                assert_eq!(answer.notice.as_deref(), Some(waiting));
            }
        }
        state.command(
            SessionCommand::Advance(AdvanceCommand::RaiseAttribute {
                name: "end".into(),
                ranks: 1,
            }),
            &mut outbox,
            true,
            CLOCKS,
        );
        let refusals: Vec<HostEvent> = state
            .drain_host_events()
            .into_iter()
            .filter(|e| matches!(e, HostEvent::CommandRefused(_) | HostEvent::Advanced(_)))
            .collect();
        assert_eq!(refusals, [HostEvent::CommandRefused(waiting.into())]);
        assert!(outbox.is_empty(), "a refused spend sends nothing");
    };
    refused(&mut state);
    // Another stat's update answers nothing.
    hear(&mut state, &endurance(1, 11, 1235));
    refused(&mut state);
    // The balance fell: the stat's update is still on its way.
    hear(&mut state, &experience(1, 542));
    refused(&mut state);
    // The stat changed: answered.
    hear(&mut state, &trained(1, MELEE_DEFENSE, 38, 5700));
    let answer = spend(&mut state, &mut outbox, &end);
    assert_eq!(
        (answer.status, answer.cost),
        (S::NotEnoughExperience, 1165),
        "priced on what the first spend left"
    );
    let answer = spend(&mut state, &mut outbox, &melee);
    assert_eq!((answer.status, answer.cost), (S::Sent, 150));
    assert_eq!(
        bodies(&mut outbox),
        [build_raise_skill(2, MELEE_DEFENSE, 150)]
    );
}

// A spend made at the console holds a plugin's back too: one guard.
#[test]
fn a_console_spend_holds_a_plugins_back() {
    let mut state = world();
    let mut outbox = Outbox::new();
    state.command(
        SessionCommand::Advance(AdvanceCommand::RaiseVital {
            name: "stamina".into(),
            ranks: 1,
        }),
        &mut outbox,
        true,
        CLOCKS,
    );
    assert_eq!(bodies(&mut outbox).len(), 1);
    let melee = ranks(AdvancementKind::Skill, MELEE_DEFENSE, 1);
    let answer = spend(&mut state, &mut outbox, &melee);
    assert_eq!(answer.status, S::AwaitingAnswer);
    assert!(outbox.is_empty());
    // The vital's current value is no answer; its ranks are.
    hear(&mut state, &stamina(1, 9, 777, 30));
    assert_eq!(price(&mut state, melee.clone()).status, S::AwaitingAnswer);
    hear(&mut state, &stamina(2, 10, 1000, 30));
    assert_eq!(price(&mut state, melee).status, S::Affordable);
}

// The server may refuse a spend without a word: the stat never changes, and
// the wait ends when the balance next goes up, counted from where it was
// last seen. The other balance does not count.
#[test]
fn a_silently_refused_spend_is_over_when_its_balance_goes_up() {
    let mut state = world();
    let mut outbox = Outbox::new();
    let melee = ranks(AdvancementKind::Skill, MELEE_DEFENSE, 1);
    let train = ranks(AdvancementKind::TrainSkill, MISSILE_DEFENSE, 0);
    assert_eq!(spend(&mut state, &mut outbox, &melee).status, S::Sent);
    hear(&mut state, &credits(1, 10));
    hear(&mut state, &experience(1, 2000));
    assert_eq!(price(&mut state, melee.clone()).status, S::AwaitingAnswer);
    hear(&mut state, &experience(2, 1500));
    assert_eq!(price(&mut state, melee.clone()).status, S::AwaitingAnswer);
    hear(&mut state, &experience(3, 1501));
    assert_eq!(price(&mut state, melee).status, S::Affordable);

    assert_eq!(spend(&mut state, &mut outbox, &train).status, S::Sent);
    hear(&mut state, &experience(4, 9000));
    assert_eq!(price(&mut state, train.clone()).status, S::AwaitingAnswer);
    hear(&mut state, &credits(2, 11));
    assert_eq!(price(&mut state, train).status, S::Affordable);
}

// The server answers a training with the skill first and the credits after:
// the skill alone does not end the wait, or the next training would be
// priced on credits already spent.
#[test]
fn a_training_is_answered_by_the_skill_and_the_credits() {
    let mut state = world();
    let mut outbox = Outbox::new();
    let train = ranks(AdvancementKind::TrainSkill, MISSILE_DEFENSE, 0);
    assert_eq!(spend(&mut state, &mut outbox, &train).status, S::Sent);
    hear(&mut state, &trained(1, MISSILE_DEFENSE, 0, 0));
    assert_eq!(price(&mut state, train.clone()).status, S::AwaitingAnswer);
    hear(&mut state, &credits(1, 3));
    assert_eq!(price(&mut state, train).status, S::NotTrainable);
}

// The wait is the stay's: leaving the world forgets it, and the next login
// starts without one.
#[test]
fn leaving_the_world_ends_the_wait() {
    let mut state = world();
    let mut outbox = Outbox::new();
    let melee = ranks(AdvancementKind::Skill, MELEE_DEFENSE, 1);
    assert_eq!(spend(&mut state, &mut outbox, &melee).status, S::Sent);
    assert_eq!(price(&mut state, melee.clone()).status, S::AwaitingAnswer);
    state.end_generation(CLOCKS.wall_unix_ms);
    enter(&mut state, 9);
    assert_eq!(price(&mut state, melee).status, S::Affordable);
}

// Nothing goes out outside the world, without a connection, or with no
// experience table to price a raise with.
#[test]
fn a_spend_that_cannot_be_priced_or_sent_is_unavailable() {
    let mut state = world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        b.link.as_mut().unwrap().active = false;
        let answer = call::<calls::CharacterAdvanceRanks>(
            b,
            &ranks(AdvancementKind::Skill, MELEE_DEFENSE, 1),
        );
        assert_eq!(answer.status, S::Unavailable);
        b.link = None;
        let answer = call::<calls::CharacterAdvancePrice>(
            b,
            &ranks(AdvancementKind::Skill, MELEE_DEFENSE, 1),
        );
        assert_eq!(answer.status, S::Unavailable);
    });
    let mut bare = world_with(9, GameTables::empty().with_skills(skill_table()));
    let answer = price(&mut bare, ranks(AdvancementKind::Skill, MELEE_DEFENSE, 1));
    assert_eq!(answer.status, S::Unavailable);
    // Training needs no curve.
    let answer = price(
        &mut bare,
        ranks(AdvancementKind::TrainSkill, MISSILE_DEFENSE, 0),
    );
    assert_eq!(answer.status, S::Affordable);
    assert!(outbox.is_empty());
}

// The console's `/train` and `/raise` name the stat; the session finds it
// (a skill by its whole name or the start of one, an attribute or vital by
// name, any by id), sends what the window would and says what it spent,
// or says why not.
#[test]
fn the_consoles_spend_by_name_goes_out_or_says_why_not() {
    let mut state = world();
    let mut outbox = Outbox::new();
    hear(&mut state, &experience(1, 5000));
    let mut run = |state: &mut SessionState, command| {
        state.command(SessionCommand::Advance(command), &mut outbox, true, CLOCKS);
        state.drain_host_events()
    };
    let said = run(
        &mut state,
        AdvanceCommand::Train {
            skill: "missile defense".into(),
        },
    );
    assert_eq!(
        said,
        [HostEvent::Advanced(
            "Training Missile Defense for 6 skill credits.".into()
        )]
    );
    hear(&mut state, &trained(1, MISSILE_DEFENSE, 0, 0));
    hear(&mut state, &credits(1, 3));
    state.drain_host_events();
    let said = run(
        &mut state,
        AdvanceCommand::RaiseSkill {
            name: "melee d".into(),
            ranks: 1,
        },
    );
    assert_eq!(
        said,
        [HostEvent::Advanced(
            "Raising Melee Defense by 1 rank for 1458 experience.".into()
        )]
    );
    hear(&mut state, &experience(2, 3542));
    hear(&mut state, &trained(1, MELEE_DEFENSE, 38, 5700));
    state.drain_host_events();
    let said = run(
        &mut state,
        AdvanceCommand::RaiseAttribute {
            name: "End".into(),
            ranks: 1,
        },
    );
    assert!(matches!(&said[..], [HostEvent::Advanced(_)]), "{said:?}");
    hear(&mut state, &experience(3, 2376));
    hear(&mut state, &endurance(1, 12, 2400));
    state.drain_host_events();
    let said = run(
        &mut state,
        AdvanceCommand::RaiseVital {
            name: "3".into(),
            ranks: 1,
        },
    );
    assert!(matches!(&said[..], [HostEvent::Advanced(_)]), "{said:?}");
    hear(&mut state, &experience(4, 2153));
    hear(&mut state, &stamina(1, 10, 1000, 42));
    state.drain_host_events();
    // "m" starts four skills' names: none is picked, and they are named.
    let said = run(
        &mut state,
        AdvanceCommand::RaiseSkill {
            name: "m".into(),
            ranks: 1,
        },
    );
    assert_eq!(
        said,
        [HostEvent::CommandRefused(
            "\"m\" could be any of these skills: Magic Defense, Mana Conversion, \
             Melee Defense, Missile Defense."
                .into()
        )]
    );
    let said = run(
        &mut state,
        AdvanceCommand::Train {
            skill: "lockpick".into(),
        },
    );
    assert_eq!(
        said,
        [HostEvent::CommandRefused(
            "\"lockpick\" names no skill this character has.".into()
        )]
    );
    let said = run(
        &mut state,
        AdvanceCommand::RaiseSkill {
            name: "Magic Defense".into(),
            ranks: 1,
        },
    );
    assert_eq!(
        said,
        [HostEvent::CommandRefused(
            "Magic Defense is not trained.".into()
        )]
    );
    assert_eq!(
        bodies(&mut outbox),
        [
            build_train_skill(1, MISSILE_DEFENSE, 6),
            build_raise_skill(2, MELEE_DEFENSE, 1458),
            build_raise_attribute(3, ENDURANCE, 1166),
            build_raise_vital(4, MAX_STAMINA, 223),
        ]
    );
    // Not in the world: nothing goes out.
    state.command(
        SessionCommand::Advance(AdvanceCommand::Train {
            skill: "missile defense".into(),
        }),
        &mut outbox,
        false,
        CLOCKS,
    );
    assert_eq!(
        state.drain_host_events(),
        [HostEvent::CommandRefused("Not in the world.".into())]
    );
    assert!(outbox.is_empty());
}
