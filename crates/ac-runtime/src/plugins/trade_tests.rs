//! Trade and vendor against the inventory owner. Cases from OpenAC
//! `tests/AcDream.Runtime.Tests/Gameplay/RuntimeTradeAutomationTests.cs`
//! and `RuntimeVendorAutomationTests.cs`.

use ac_core::items::{EquipMask, ItemType, ItemUseable, PublicWeenieFlags, WeenieData};
use ac_plugin::abi::Event;
use ac_plugin::abi::calls;
use ac_plugin::abi::items::EquipRequest;
use ac_plugin::abi::trade::{
    TradeEvent, TradeStatus, VendorEvent, VendorStatus, VendorTransaction, VendorTransactionKind,
};
use ac_proto::{GameEventType, Inbound};

use super::events_tests::described;
use super::tests::{CLOCKS, PLAYER, call, in_world, with_binding};
use super::trade;
use crate::inventory::shop::NOT_ENOUGH_ROOM;
use crate::inventory::{SIDE_PARTNER, SIDE_SELF};
use crate::session::{Outbox, SessionState};
use crate::world::tests::game_event;

const PARTNER: u32 = 0x5000_00BB;
const VENDOR: u32 = 0x7000_0003;
const OTHER_VENDOR: u32 = 0x7000_0004;
const OTHER: u32 = 0x5000_00CC;
const GEM: u32 = 0x8000_0001;
const ORE: u32 = 0x8000_0002;
const SWORD: u32 = 0x8000_0003;

fn server(state: &mut SessionState, event: GameEventType, payload: &[u32]) {
    let body = game_event(event, payload);
    let message = Inbound::parse(&body).expect("a game event");
    let mut outbox = Outbox::new();
    state.apply(&message, &mut outbox, true, CLOCKS);
}

fn trade_events(state: &mut SessionState) -> Vec<TradeEvent> {
    trade::follow(state)
        .into_iter()
        .filter_map(|e| match e {
            Event::Trade(t) => Some(t),
            _ => None,
        })
        .collect()
}

// OpenAC `CommandsReportNotOpenWhenNoTradeIsRegistered` and
// `RejectsAddingAnInvalidItem`.
#[test]
fn trade_commands_need_an_open_trade_and_an_item() {
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        for status in [
            call::<calls::TradeAdd>(b, &GEM).status,
            call::<calls::TradeAccept>(b, &()).status,
            call::<calls::TradeDecline>(b, &()).status,
            call::<calls::TradeReset>(b, &()).status,
            call::<calls::TradeEnd>(b, &()).status,
        ] {
            assert_eq!(status, TradeStatus::NotOpen);
        }
        assert!(!call::<calls::TradeState>(b, &()).is_open);
    });
    server(
        &mut state,
        GameEventType::REGISTER_TRADE,
        &[PLAYER, PARTNER, 0, 0],
    );
    with_binding(&mut state, &mut outbox, |b| {
        assert_eq!(
            call::<calls::TradeAdd>(b, &0).status,
            TradeStatus::InvalidItem
        );
        let trade = call::<calls::TradeState>(b, &());
        assert!(trade.is_open);
        assert_eq!(trade.partner_id, PARTNER);
    });
}

// OpenAC `PollRaisesOpenedClosedAndItemAddedFromStateTransitions`,
// `PollRaisesPartnerTradeAcceptedOnlyOnTheRisingEdge` (except that every
// accept the server reports is heard: see
// `an_acceptance_the_server_took_down_unseen_is_heard_again`) and
// `APartnerSwapWithinOneOpenWindowClosesTheOldTradeAndOpensTheNew`.
#[test]
fn trade_events_follow_the_trade_window() {
    let mut state = in_world();
    assert!(trade_events(&mut state).is_empty());
    server(
        &mut state,
        GameEventType::REGISTER_TRADE,
        &[PLAYER, PARTNER, 0, 0],
    );
    assert_eq!(
        trade_events(&mut state),
        [TradeEvent::Opened((PLAYER, PARTNER))]
    );
    server(
        &mut state,
        GameEventType::ADD_TO_TRADE,
        &[GEM, SIDE_SELF, 0],
    );
    server(
        &mut state,
        GameEventType::ADD_TO_TRADE,
        &[ORE, SIDE_PARTNER, 0],
    );
    assert_eq!(
        trade_events(&mut state),
        [
            TradeEvent::ItemAdded((GEM, true)),
            TradeEvent::ItemAdded((ORE, false))
        ]
    );
    server(&mut state, GameEventType::ACCEPT_TRADE, &[PARTNER]);
    assert_eq!(
        trade_events(&mut state),
        [TradeEvent::PartnerAccepted(PARTNER)]
    );
    server(&mut state, GameEventType::ACCEPT_TRADE, &[PARTNER]);
    assert_eq!(
        trade_events(&mut state),
        [TradeEvent::PartnerAccepted(PARTNER)]
    );
    server(
        &mut state,
        GameEventType::REGISTER_TRADE,
        &[PLAYER, OTHER, 0, 0],
    );
    assert_eq!(
        trade_events(&mut state),
        [TradeEvent::Closed, TradeEvent::Opened((PLAYER, OTHER))]
    );
    // The server's close says why, just before the close (API 1.16).
    server(&mut state, GameEventType::CLOSE_TRADE, &[0x51]);
    assert_eq!(
        trade_events(&mut state),
        [TradeEvent::CloseReason(0x51), TradeEvent::Closed]
    );
}

/// The trade window as a plugin reads it now.
fn trade_state_now(state: &mut SessionState) -> ac_plugin::abi::trade::TradeState {
    let mut outbox = Outbox::new();
    with_binding(state, &mut outbox, |b| call::<calls::TradeState>(b, &()))
}

/// The failure code the server sends each player when the items have
/// changed hands.
const TRADE_COMPLETE: u32 = 0x0529;

/// A trade with `them`, seen from the session whose player is `me`, run to
/// its end as the server runs it: each offers an item, both accept, the
/// items change hands ("Trade Complete!"), and the server clears the trade
/// in the receiving player's own name.
fn completed_trade(state: &mut SessionState, me: u32, them: u32) -> Vec<TradeEvent> {
    server(state, GameEventType::REGISTER_TRADE, &[them, them, 0, 0]);
    server(state, GameEventType::ADD_TO_TRADE, &[GEM, SIDE_SELF, 0]);
    server(state, GameEventType::ADD_TO_TRADE, &[ORE, SIDE_PARTNER, 0]);
    let mut heard = trade_events(state);
    server(state, GameEventType::ACCEPT_TRADE, &[them]);
    server(state, GameEventType::ACCEPT_TRADE, &[me]);
    server(state, GameEventType::WEENIE_ERROR, &[TRADE_COMPLETE]);
    server(state, GameEventType::RESET_TRADE, &[me]);
    heard.extend(trade_events(state));
    heard
}

// After a completed trade the server clears it once on each client, each
// time in that client's own player's name, so a plugin tells a trade that
// went through (its own name after `Completed`) from a partner clearing it
// (the partner's name).
#[test]
fn a_completed_trade_is_heard_then_cleared_in_each_players_own_name() {
    for (me, them) in [(PLAYER, PARTNER), (PARTNER, PLAYER)] {
        let mut state = in_world();
        state.world.set_player(me);
        assert_eq!(
            completed_trade(&mut state, me, them),
            [
                TradeEvent::Opened((me, them)),
                TradeEvent::ItemAdded((GEM, true)),
                TradeEvent::ItemAdded((ORE, false)),
                TradeEvent::PartnerAccepted(them),
                TradeEvent::OwnAccepted(me),
                TradeEvent::Completed,
                TradeEvent::Reset(me),
            ],
            "{me:x}"
        );
        let trade = trade_state_now(&mut state);
        assert!(trade.is_open);
        assert!(trade.my_items.is_empty() && trade.partner_items.is_empty());
        assert_eq!(trade.last_reset_by, me);
    }
}

// The partner clearing the trade is heard in their name; the trade window
// says who cleared it last until another trade opens.
#[test]
fn a_partners_clear_is_heard_in_their_name_until_the_next_trade() {
    let mut state = in_world();
    server(
        &mut state,
        GameEventType::REGISTER_TRADE,
        &[PLAYER, PARTNER, 0, 0],
    );
    assert_eq!(trade_state_now(&mut state).last_reset_by, 0);
    server(
        &mut state,
        GameEventType::ADD_TO_TRADE,
        &[ORE, SIDE_PARTNER, 0],
    );
    server(&mut state, GameEventType::RESET_TRADE, &[PARTNER]);
    assert_eq!(
        trade_events(&mut state),
        [
            TradeEvent::Opened((PLAYER, PARTNER)),
            TradeEvent::ItemAdded((ORE, false)),
            TradeEvent::Reset(PARTNER),
        ]
    );
    assert_eq!(trade_state_now(&mut state).last_reset_by, PARTNER);
    // The same item offered again after the clear is heard again.
    server(
        &mut state,
        GameEventType::ADD_TO_TRADE,
        &[ORE, SIDE_PARTNER, 0],
    );
    assert_eq!(
        trade_events(&mut state),
        [TradeEvent::ItemAdded((ORE, false))]
    );
    server(&mut state, GameEventType::CLOSE_TRADE, &[0]);
    assert_eq!(trade_state_now(&mut state).last_reset_by, 0);
    server(
        &mut state,
        GameEventType::REGISTER_TRADE,
        &[PLAYER, OTHER, 0, 0],
    );
    assert_eq!(trade_state_now(&mut state).last_reset_by, 0);
}

// Everything else the server says of the open trade reaches plugins in the
// order it said it, within one pass too: an item taken back (whose it
// was), an acceptance withdrawn (whose), both acceptances cleared, an item
// refused (with the server's code).
#[test]
fn the_trades_other_steps_are_heard_in_the_servers_order() {
    let mut state = in_world();
    server(
        &mut state,
        GameEventType::REGISTER_TRADE,
        &[PLAYER, PARTNER, 0, 0],
    );
    let _ = trade_events(&mut state);
    server(
        &mut state,
        GameEventType::ADD_TO_TRADE,
        &[GEM, SIDE_SELF, 0],
    );
    server(
        &mut state,
        GameEventType::REMOVE_FROM_TRADE,
        &[GEM, SIDE_SELF],
    );
    server(
        &mut state,
        GameEventType::ADD_TO_TRADE,
        &[ORE, SIDE_PARTNER, 0],
    );
    server(&mut state, GameEventType::ACCEPT_TRADE, &[PARTNER]);
    server(&mut state, GameEventType::DECLINE_TRADE, &[PARTNER]);
    server(&mut state, GameEventType::ACCEPT_TRADE, &[PARTNER]);
    server(&mut state, GameEventType::CLEAR_TRADE_ACCEPTANCE, &[]);
    server(
        &mut state,
        GameEventType::REMOVE_FROM_TRADE,
        &[ORE, SIDE_PARTNER],
    );
    server(
        &mut state,
        GameEventType::ADD_TO_TRADE,
        &[GEM, SIDE_SELF, 0],
    );
    server(&mut state, GameEventType::TRADE_FAILURE, &[GEM, 0x0426]);
    assert_eq!(
        trade_events(&mut state),
        [
            TradeEvent::ItemAdded((GEM, true)),
            TradeEvent::ItemRemoved((GEM, true)),
            TradeEvent::ItemAdded((ORE, false)),
            TradeEvent::PartnerAccepted(PARTNER),
            TradeEvent::AcceptanceWithdrawn(PARTNER),
            TradeEvent::PartnerAccepted(PARTNER),
            TradeEvent::AcceptancesCleared,
            TradeEvent::ItemRemoved((ORE, false)),
            TradeEvent::ItemAdded((GEM, true)),
            TradeEvent::ItemRefused((GEM, 0x0426)),
        ]
    );
    // What happened before a close is heard before it.
    server(&mut state, GameEventType::RESET_TRADE, &[PARTNER]);
    server(&mut state, GameEventType::CLOSE_TRADE, &[0]);
    assert_eq!(
        trade_events(&mut state),
        [
            TradeEvent::Reset(PARTNER),
            TradeEvent::CloseReason(0),
            TradeEvent::Closed
        ]
    );
    // With no trade open, the trade's steps are not heard.
    server(&mut state, GameEventType::RESET_TRADE, &[PARTNER]);
    server(&mut state, GameEventType::WEENIE_ERROR, &[TRADE_COMPLETE]);
    assert!(trade_events(&mut state).is_empty());
}

// API 1.16: every acceptance the server reports is heard, the character's
// own as `OwnAccepted` and the partner's as `PartnerAccepted`, in the
// server's order. The server takes both acceptances down whenever either
// player offers an item, also one it refuses, and tells only the offering
// player, and then only that the item was refused: so a second accept from
// the same side after such a refusal is a new accept and must be heard.
#[test]
fn an_acceptance_the_server_took_down_unseen_is_heard_again() {
    let mut state = in_world();
    server(
        &mut state,
        GameEventType::REGISTER_TRADE,
        &[PLAYER, PARTNER, 0, 0],
    );
    server(
        &mut state,
        GameEventType::ADD_TO_TRADE,
        &[ORE, SIDE_PARTNER, 0],
    );
    let _ = trade_events(&mut state);
    // The character accepts, offers an attuned item the server refuses
    // (both acceptances fall, unsaid), and accepts again.
    server(&mut state, GameEventType::ACCEPT_TRADE, &[PLAYER]);
    server(
        &mut state,
        GameEventType::TRADE_FAILURE,
        &[GEM, ATTUNED_ITEM],
    );
    server(&mut state, GameEventType::ACCEPT_TRADE, &[PLAYER]);
    assert_eq!(
        trade_events(&mut state),
        [
            TradeEvent::OwnAccepted(PLAYER),
            TradeEvent::ItemRefused((GEM, ATTUNED_ITEM)),
            TradeEvent::OwnAccepted(PLAYER),
        ]
    );
    assert!(trade_state_now(&mut state).my_accepted);
    // The partner accepts, offers an attuned item the server refuses (this
    // client hears nothing of it), and accepts again.
    server(&mut state, GameEventType::ACCEPT_TRADE, &[PARTNER]);
    server(&mut state, GameEventType::ACCEPT_TRADE, &[PARTNER]);
    assert_eq!(
        trade_events(&mut state),
        [
            TradeEvent::PartnerAccepted(PARTNER),
            TradeEvent::PartnerAccepted(PARTNER),
        ]
    );
    // A withdrawn acceptance and a clear come between accepts as the
    // server said them.
    server(&mut state, GameEventType::DECLINE_TRADE, &[PLAYER]);
    server(&mut state, GameEventType::ACCEPT_TRADE, &[PLAYER]);
    server(&mut state, GameEventType::CLEAR_TRADE_ACCEPTANCE, &[]);
    server(&mut state, GameEventType::ACCEPT_TRADE, &[PLAYER]);
    assert_eq!(
        trade_events(&mut state),
        [
            TradeEvent::AcceptanceWithdrawn(PLAYER),
            TradeEvent::OwnAccepted(PLAYER),
            TradeEvent::AcceptancesCleared,
            TradeEvent::OwnAccepted(PLAYER),
        ]
    );
}

/// The failure code the server sends with an attuned item it refuses.
const ATTUNED_ITEM: u32 = 0x0426;

// The trade closes and another opens and closes, all within one pass: each
// is heard as its own trade, with its own steps.
#[test]
fn two_trades_within_one_pass_are_heard_as_two() {
    let mut state = in_world();
    server(
        &mut state,
        GameEventType::REGISTER_TRADE,
        &[PLAYER, PARTNER, 0, 0],
    );
    let _ = trade_events(&mut state);
    server(
        &mut state,
        GameEventType::ADD_TO_TRADE,
        &[GEM, SIDE_SELF, 0],
    );
    server(&mut state, GameEventType::CLOSE_TRADE, &[0]);
    server(
        &mut state,
        GameEventType::REGISTER_TRADE,
        &[PLAYER, OTHER, 0, 0],
    );
    server(
        &mut state,
        GameEventType::ADD_TO_TRADE,
        &[ORE, SIDE_PARTNER, 0],
    );
    server(&mut state, GameEventType::RESET_TRADE, &[OTHER]);
    server(&mut state, GameEventType::CLOSE_TRADE, &[0]);
    assert_eq!(
        trade_events(&mut state),
        [
            TradeEvent::ItemAdded((GEM, true)),
            TradeEvent::CloseReason(0),
            TradeEvent::Closed,
            TradeEvent::Opened((PLAYER, OTHER)),
            TradeEvent::ItemAdded((ORE, false)),
            TradeEvent::Reset(OTHER),
            TradeEvent::CloseReason(0),
            TradeEvent::Closed,
        ]
    );
    // A trade that opened and closed between two looks, the plugin having
    // heard no trade open, is heard too.
    server(
        &mut state,
        GameEventType::REGISTER_TRADE,
        &[PLAYER, PARTNER, 0, 0],
    );
    server(&mut state, GameEventType::CLOSE_TRADE, &[0]);
    assert_eq!(
        trade_events(&mut state),
        [
            TradeEvent::Opened((PLAYER, PARTNER)),
            TradeEvent::CloseReason(0),
            TradeEvent::Closed
        ]
    );
    assert!(trade_events(&mut state).is_empty());
}

// An item leaving the trade is heard from the side the server names, also
// one the client had not seen staged.
#[test]
fn an_item_leaving_is_heard_from_the_servers_side() {
    let mut state = in_world();
    server(
        &mut state,
        GameEventType::REGISTER_TRADE,
        &[PLAYER, PARTNER, 0, 0],
    );
    let _ = trade_events(&mut state);
    server(
        &mut state,
        GameEventType::REMOVE_FROM_TRADE,
        &[ORE, SIDE_PARTNER],
    );
    server(
        &mut state,
        GameEventType::REMOVE_FROM_TRADE,
        &[GEM, SIDE_SELF],
    );
    assert_eq!(
        trade_events(&mut state),
        [
            TradeEvent::ItemRemoved((ORE, false)),
            TradeEvent::ItemRemoved((GEM, true)),
        ]
    );
}

// A trade that replaces the open one within a pass: what happened in the
// old one, its close, the new one's opening and what happened in it.
#[test]
fn a_trade_that_replaces_the_open_one_keeps_each_ones_steps_with_it() {
    let mut state = in_world();
    server(
        &mut state,
        GameEventType::REGISTER_TRADE,
        &[PLAYER, PARTNER, 0, 0],
    );
    let _ = trade_events(&mut state);
    server(
        &mut state,
        GameEventType::ADD_TO_TRADE,
        &[GEM, SIDE_SELF, 0],
    );
    server(
        &mut state,
        GameEventType::REGISTER_TRADE,
        &[PLAYER, OTHER, 0, 0],
    );
    server(
        &mut state,
        GameEventType::ADD_TO_TRADE,
        &[ORE, SIDE_PARTNER, 0],
    );
    assert_eq!(
        trade_events(&mut state),
        [
            TradeEvent::ItemAdded((GEM, true)),
            TradeEvent::Closed,
            TradeEvent::Opened((PLAYER, OTHER)),
            TradeEvent::ItemAdded((ORE, false)),
        ]
    );
}

/// The player in the world nearby, as the server describes another player.
fn a_player_nearby(state: &mut SessionState, guid: u32) {
    let player = described(
        guid,
        1,
        "Horan",
        ItemType::CREATURE.bits(),
        PublicWeenieFlags::PLAYER.bits(),
        Some(0x0101_0001),
    );
    state.apply(&player, &mut Outbox::new(), true, CLOCKS);
}

/// The game actions in the outbox, each as its type and first word.
fn sent_actions(outbox: &mut Outbox) -> Vec<(u32, u32)> {
    outbox
        .drain()
        .filter_map(|o| {
            let word = |at: usize| {
                o.body
                    .get(at..at + 4)
                    .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
            };
            (word(0) == Some(0xF7B1)).then(|| (word(8).unwrap_or(0), word(12).unwrap_or(0)))
        })
        .collect()
}

/// The game action that asks for a trade.
const OPEN_TRADE_NEGOTIATIONS: u32 = 0x01F6;

// API 1.16: a plugin asks another player for a trade as using them does;
// an id that is not another player the client knows is refused, saying
// why, and nothing is sent; with the trade already open with them, nothing
// more is sent.
#[test]
fn a_plugin_asks_another_player_for_a_trade() {
    let mut state = in_world();
    a_player_nearby(&mut state, PARTNER);
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        assert_eq!(
            call::<calls::TradeOpen>(b, &PARTNER).status,
            TradeStatus::Sent
        );
    });
    assert_eq!(
        sent_actions(&mut outbox),
        [(OPEN_TRADE_NEGOTIATIONS, PARTNER)]
    );
    with_binding(&mut state, &mut outbox, |b| {
        for refused in [0, PLAYER, GEM, OTHER] {
            let answer = call::<calls::TradeOpen>(b, &refused);
            assert_eq!(answer.status, TradeStatus::Refused, "{refused:x}");
            assert!(answer.notice.is_some_and(|n| !n.is_empty()), "{refused:x}");
        }
    });
    assert!(sent_actions(&mut outbox).is_empty());
    server(
        &mut state,
        GameEventType::REGISTER_TRADE,
        &[PLAYER, PARTNER, 0, 0],
    );
    with_binding(&mut state, &mut outbox, |b| {
        assert_eq!(
            call::<calls::TradeOpen>(b, &PARTNER).status,
            TradeStatus::Sent
        );
    });
    assert!(sent_actions(&mut outbox).is_empty());
}

// Out of the world nothing is asked.
#[test]
fn a_trade_is_not_asked_for_out_of_the_world() {
    let mut state = SessionState::new(crate::communication::CommunicationPaths::default());
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        assert_eq!(
            call::<calls::TradeOpen>(b, &PARTNER).status,
            TradeStatus::Unavailable
        );
    });
    assert!(outbox.is_empty());
}

// OpenAC `ReportsClosedUntilAVendorOpens`,
// `WithNoVendorOpenTheValueLimitsReadNoLimitRatherThanZero`,
// `BuyAllReportsInvalidItemWhenTheBuyListIsEmpty`.
#[test]
fn with_no_vendor_open_the_lists_are_refused_and_limits_read_none() {
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let vendor = call::<calls::VendorState>(b, &());
        assert!(!vendor.is_open);
        assert_eq!(vendor.profile.minimum_value, u32::MAX);
        assert_eq!(vendor.profile.maximum_value, u32::MAX);
        assert_eq!(
            call::<calls::VendorAddBuy>(b, &(GEM, 1)).status,
            VendorStatus::NotOpen
        );
        assert_eq!(
            call::<calls::VendorAddSell>(b, &GEM).status,
            VendorStatus::NotOpen
        );
        assert_eq!(
            call::<calls::VendorBuyAll>(b, &()).status,
            VendorStatus::NotOpen
        );
        assert_eq!(
            call::<calls::VendorClearBuy>(b, &()).status,
            VendorStatus::Sent
        );
    });
}

fn vendor_events(state: &mut SessionState) -> Vec<VendorEvent> {
    trade::follow(state)
        .into_iter()
        .filter_map(|e| match e {
            Event::Vendor(v) => Some(v),
            _ => None,
        })
        .collect()
}

/// The server's shop listing for `vendor`, with no items.
fn approach_vendor(state: &mut SessionState, vendor: u32) {
    // Vendor, item types, value range, magic, rates, alternate currency,
    // its empty plural name, no items.
    server(
        state,
        GameEventType::APPROACH_VENDOR,
        &[vendor, 0, 0, 1000, 0, 0, 0, 0, 0, 0, 0],
    );
}

/// The vendor is used (as a plugin's use, which goes out at once), and the
/// server finishes the use.
fn use_vendor(state: &mut SessionState, outbox: &mut Outbox) {
    let sent = outbox.len();
    with_binding(state, outbox, |b| {
        call::<calls::ItemsUse>(b, &VENDOR);
    });
    assert_eq!(outbox.len(), sent + 1, "the use went out");
    server(state, GameEventType::USE_DONE, &[0]);
}

/// A vendor open with the gem on the plugin's sell list.
fn vendor_with_a_sell_list(outbox: &mut Outbox) -> SessionState {
    let mut state = in_world();
    // The vendor stands in the world: not to be picked up, and useable
    // from a distance, as a vendor is.
    let mut vendor = described(
        VENDOR,
        1,
        "Vendor",
        ItemType::CREATURE.bits(),
        PublicWeenieFlags::STUCK.bits(),
        Some(0x0101_0001),
    );
    if let Inbound::CreateObject(create) = &mut vendor
        && let Some(weenie) = &mut create.weenie
    {
        weenie.useability = Some(ItemUseable::REMOTE.bits());
    }
    state.apply(&vendor, outbox, true, CLOCKS);
    state.world.ingest_item(&WeenieData {
        guid: GEM,
        name: Some("Gem".into()),
        container_id: Some(PLAYER),
        ..WeenieData::default()
    });
    approach_vendor(&mut state, VENDOR);
    assert_eq!(vendor_events(&mut state), [VendorEvent::Opened(VENDOR)]);
    with_binding(&mut state, outbox, |b| {
        assert_eq!(
            call::<calls::VendorAddSell>(b, &GEM).status,
            VendorStatus::Sent
        );
    });
    state
}

fn sell_list(state: &mut SessionState, outbox: &mut Outbox) -> Vec<u32> {
    with_binding(state, outbox, |b| {
        call::<calls::VendorState>(b, &()).sell_list
    })
}

#[test]
fn a_vendor_opens_once_and_no_approach_raises_nothing() {
    let mut state = in_world();
    assert!(vendor_events(&mut state).is_empty());
    approach_vendor(&mut state, VENDOR);
    assert_eq!(vendor_events(&mut state), [VendorEvent::Opened(VENDOR)]);
    assert!(vendor_events(&mut state).is_empty());
}

// OpenAC RuntimeVendorAutomationTests
// .UsingTheOpenVendorAgainOpensItForPluginsButABuyRefreshDoesNot, its first
// half. The lists stay, as the vendor window keeps what is staged when its
// own vendor's listing arrives again.
#[test]
fn using_the_open_vendor_again_opens_it_again_keeping_the_lists() {
    let mut outbox = Outbox::new();
    let mut state = vendor_with_a_sell_list(&mut outbox);
    assert!(vendor_events(&mut state).is_empty());
    use_vendor(&mut state, &mut outbox);
    assert!(
        vendor_events(&mut state).is_empty(),
        "not before the answer"
    );
    approach_vendor(&mut state, VENDOR);
    assert_eq!(vendor_events(&mut state), [VendorEvent::Opened(VENDOR)]);
    assert_eq!(sell_list(&mut state, &mut outbox), [GEM]);
    // The use is spent: the next listing is a refresh.
    approach_vendor(&mut state, VENDOR);
    assert!(vendor_events(&mut state).is_empty());
}

// The same test's second half: the server sends the listing again after
// every purchase and sale, and that is not the player coming to the vendor.
#[test]
fn the_listing_after_a_sale_does_not_open_the_vendor_again() {
    let mut outbox = Outbox::new();
    let mut state = vendor_with_a_sell_list(&mut outbox);
    approach_vendor(&mut state, VENDOR);
    assert!(vendor_events(&mut state).is_empty());

    // Nor when the player used the vendor before selling and the answer to
    // that use never came: the sale's listing is the sale's.
    use_vendor(&mut state, &mut outbox);
    with_binding(&mut state, &mut outbox, |b| {
        assert_eq!(
            call::<calls::VendorSellAll>(b, &()).status,
            VendorStatus::Sent
        );
    });
    approach_vendor(&mut state, VENDOR);
    assert!(
        vendor_events(&mut state)
            .iter()
            .all(|e| !matches!(e, VendorEvent::Opened(_)))
    );
}

#[test]
fn another_vendor_closes_the_first_and_clears_the_lists() {
    let mut outbox = Outbox::new();
    let mut state = vendor_with_a_sell_list(&mut outbox);
    approach_vendor(&mut state, OTHER_VENDOR);
    assert_eq!(
        vendor_events(&mut state),
        [VendorEvent::Closed, VendorEvent::Opened(OTHER_VENDOR)]
    );
    assert!(sell_list(&mut state, &mut outbox).is_empty());
    assert!(vendor_events(&mut state).is_empty());
}

/// A listing the vendor sells.
const LISTING: u32 = 0x7000_0100;

/// The server's shop listing for the vendor, with one gem for sale.
fn approach_vendor_with_a_listing(state: &mut SessionState) {
    let gem = ItemType::GEM.bits();
    // As in `approach_vendor`, dealing in gems.
    let shop = [VENDOR, gem, 0, 1000, 0, 0, 0, 0, 0, 0];
    // One item: unlimited stock, its id, no optional fields, "Gem" with its
    // length, class and icon, type, no description bits.
    let items = [
        1,
        u32::MAX,
        LISTING,
        0,
        0x6547_0003,
        0x0000_006D,
        0x0008_0007,
        gem,
        0,
    ];
    let listing: Vec<u32> = shop.into_iter().chain(items).collect();
    server(state, GameEventType::APPROACH_VENDOR, &listing);
}

/// An open vendor that sells a gem, the player holding another and having
/// room for more: no event of it still to be heard.
fn vendor_to_trade_with(outbox: &mut Outbox) -> SessionState {
    let mut state = vendor_with_a_sell_list(outbox);
    state.world.ingest_item(&WeenieData {
        guid: PLAYER,
        items_capacity: Some(102),
        ..WeenieData::default()
    });
    approach_vendor_with_a_listing(&mut state);
    assert!(vendor_events(&mut state).is_empty());
    state
}

/// The plugin buys the listing, or sells the player's gem.
fn send_transaction(state: &mut SessionState, outbox: &mut Outbox, kind: VendorTransactionKind) {
    let before = outbox.len();
    with_binding(state, outbox, |b| {
        let (listed, sent) = match kind {
            VendorTransactionKind::Buy => (
                call::<calls::VendorAddBuy>(b, &(LISTING, 1)),
                call::<calls::VendorBuyAll>(b, &()),
            ),
            VendorTransactionKind::Sell => (
                call::<calls::VendorAddSell>(b, &GEM),
                call::<calls::VendorSellAll>(b, &()),
            ),
        };
        assert_eq!(listed.status, VendorStatus::Sent);
        assert_eq!(sent.status, VendorStatus::Sent);
        assert!(call::<calls::VendorState>(b, &()).is_busy);
    });
    assert_eq!(outbox.len(), before + 1, "the request went out");
    assert!(vendor_events(state).is_empty(), "not before the answer");
}

/// The session's next pass, which takes in what the server said of items.
fn next_pass(state: &mut SessionState) {
    state.advance_movement(&mut Outbox::new(), true, CLOCKS);
}

/// The server refuses the transaction: the refusal names the player, not
/// an item, and carries `refusal`; the use then ends with `use_error`.
fn refuse_transaction(state: &mut SessionState, refusal: u32, use_error: u32) {
    server(
        state,
        GameEventType::INVENTORY_SERVER_SAVE_FAILED,
        &[PLAYER, refusal],
    );
    server(state, GameEventType::USE_DONE, &[use_error]);
    next_pass(state);
}

/// A transaction ended, with why when it failed.
fn ended(kind: VendorTransactionKind, failure: Option<&str>) -> VendorEvent {
    VendorEvent::TransactionCompleted(VendorTransaction {
        kind,
        success: failure.is_none(),
        notice: failure.map(str::to_owned),
    })
}

/// The server's code for a player who is busy.
const TOO_BUSY: u32 = 0x001D;

// The server refuses a purchase it will not make (no money, no room) and a
// sale it will not take (an unsellable item) with no error code in the
// refusal, and often none at the use's end either: the refusal itself is
// the failure (OpenAC `RuntimeVendorAutomation.OnShopRequestFailed`).
#[test]
fn a_transaction_the_server_refuses_without_a_code_has_failed() {
    for kind in [VendorTransactionKind::Buy, VendorTransactionKind::Sell] {
        for use_error in [0, TOO_BUSY] {
            let mut outbox = Outbox::new();
            let mut state = vendor_to_trade_with(&mut outbox);
            send_transaction(&mut state, &mut outbox, kind);
            refuse_transaction(&mut state, 0, use_error);
            assert_eq!(
                vendor_events(&mut state),
                [ended(kind, Some("Vendor transaction failed."))],
                "{kind:?}, the use ending with {use_error:#x}"
            );
            assert!(vendor_events(&mut state).is_empty());
        }
    }
}

// A refusal that does carry a code says it.
#[test]
fn a_transaction_refused_with_a_code_says_the_code() {
    let mut outbox = Outbox::new();
    let mut state = vendor_to_trade_with(&mut outbox);
    send_transaction(&mut state, &mut outbox, VendorTransactionKind::Buy);
    refuse_transaction(&mut state, TOO_BUSY, 0);
    assert_eq!(
        vendor_events(&mut state),
        [ended(
            VendorTransactionKind::Buy,
            Some("Vendor transaction failed (weenie error 29).")
        )]
    );
}

// The vendor's fresh listing ends a purchase or a sale that went through,
// also right after one that was refused.
#[test]
fn a_transaction_the_server_carries_out_has_succeeded() {
    for kind in [VendorTransactionKind::Buy, VendorTransactionKind::Sell] {
        let mut outbox = Outbox::new();
        let mut state = vendor_to_trade_with(&mut outbox);
        send_transaction(&mut state, &mut outbox, kind);
        refuse_transaction(&mut state, 0, 0);
        assert_eq!(vendor_events(&mut state).len(), 1);

        send_transaction(&mut state, &mut outbox, kind);
        if kind == VendorTransactionKind::Sell {
            // The sold item goes to the vendor first.
            server(
                &mut state,
                GameEventType::INVENTORY_PUT_OBJ_IN_CONTAINER,
                &[GEM, VENDOR, 0, 0],
            );
        }
        approach_vendor_with_a_listing(&mut state);
        server(&mut state, GameEventType::USE_DONE, &[0]);
        next_pass(&mut state);
        assert_eq!(vendor_events(&mut state), [ended(kind, None)]);
        assert!(vendor_events(&mut state).is_empty());
    }
}

/// How many items the player's main pack holds at most.
fn main_pack_slots(state: &mut SessionState, slots: i32) {
    state.world.ingest_item(&WeenieData {
        guid: PLAYER,
        items_capacity: Some(slots),
        ..WeenieData::default()
    });
}

// A purchase the client itself will not make is not sent, so no answer
// will come for it: the plugin hears why at once, can try again, and keeps
// its list (OpenAC `RuntimeVendorAutomation.BuyAll` leaves nothing pending
// and the list whole when nothing was dispatched). It is refused, not busy:
// waiting does not empty a pack.
#[test]
fn a_purchase_with_no_room_for_it_is_refused_and_nothing_is_pending() {
    let mut outbox = Outbox::new();
    let mut state = vendor_to_trade_with(&mut outbox);
    main_pack_slots(&mut state, 1);
    let before = outbox.len();
    with_binding(&mut state, &mut outbox, |b| {
        call::<calls::VendorAddBuy>(b, &(LISTING, 1));
        for _ in 0..2 {
            let bought = call::<calls::VendorBuyAll>(b, &());
            assert_eq!(bought.status, VendorStatus::Refused);
            assert_eq!(bought.notice.as_deref(), Some(NOT_ENOUGH_ROOM));
            let vendor = call::<calls::VendorState>(b, &());
            assert!(!vendor.is_busy);
            assert_eq!(vendor.buy_list, [(LISTING, 1)]);
        }
    });
    assert_eq!(outbox.len(), before, "nothing went out");
    assert!(vendor_events(&mut state).is_empty());

    // With room again the same list is bought.
    main_pack_slots(&mut state, 102);
    with_binding(&mut state, &mut outbox, |b| {
        assert_eq!(
            call::<calls::VendorBuyAll>(b, &()).status,
            VendorStatus::Sent
        );
        let vendor = call::<calls::VendorState>(b, &());
        assert!(vendor.is_busy);
        assert!(vendor.buy_list.is_empty());
    });
    assert_eq!(outbox.len(), before + 1);
}

// An item still being wielded holds a purchase or a sale up even when no
// request is in flight. That passes, so the answer is busy; nothing is sent
// and the lists stay.
#[test]
fn a_transaction_while_an_item_is_being_wielded_is_busy_and_not_sent() {
    for kind in [VendorTransactionKind::Buy, VendorTransactionKind::Sell] {
        let mut outbox = Outbox::new();
        let mut state = vendor_to_trade_with(&mut outbox);
        state.world.ingest_item(&WeenieData {
            guid: SWORD,
            name: Some("Sword".into()),
            item_type: Some(ItemType::MELEE_WEAPON),
            container_id: Some(PLAYER),
            valid_locations: Some(EquipMask::MELEE_WEAPON),
            ..WeenieData::default()
        });
        with_binding(&mut state, &mut outbox, |b| {
            call::<calls::EquipmentEquip>(
                b,
                &EquipRequest {
                    object_id: SWORD,
                    location: 0,
                },
            );
        });
        // A refusal naming the player answers the request, not the wield.
        server(
            &mut state,
            GameEventType::INVENTORY_SERVER_SAVE_FAILED,
            &[PLAYER, 0],
        );
        next_pass(&mut state);
        assert!(state.inventory.transactions().can_begin_request());
        assert!(state.inventory.is_wield_busy());

        let before = outbox.len();
        with_binding(&mut state, &mut outbox, |b| {
            call::<calls::VendorAddBuy>(b, &(LISTING, 1));
            call::<calls::VendorAddSell>(b, &GEM);
            let answer = match kind {
                VendorTransactionKind::Buy => call::<calls::VendorBuyAll>(b, &()),
                VendorTransactionKind::Sell => call::<calls::VendorSellAll>(b, &()),
            };
            assert_eq!(answer.status, VendorStatus::Busy, "{kind:?}");
            let vendor = call::<calls::VendorState>(b, &());
            assert!(!vendor.is_busy);
            assert_eq!(vendor.buy_list, [(LISTING, 1)]);
            assert_eq!(vendor.sell_list, [GEM]);
        });
        assert_eq!(outbox.len(), before, "nothing went out");
        assert!(vendor_events(&mut state).is_empty());
    }
}
