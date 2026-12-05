//! The secure-trade window: who the partner is, what each side staged, who
//! accepted. The server drives it; this keeps what it said.

use std::collections::VecDeque;

use ac_proto::trade::{
    AddToTrade, RegisterTrade, RemoveFromTrade, TRADE_STATUS_REGISTERED, TradeAcceptance,
    TradeFailure,
};

/// Which side of the window an item was staged on (the wire's side word).
pub const SIDE_SELF: u32 = 1;
/// The partner's side.
pub const SIDE_PARTNER: u32 = 2;

/// The trade as a host shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TradeView {
    /// The window is open.
    pub open: bool,
    /// The other player.
    pub partner_guid: u32,
    /// The player accepted.
    pub self_accepted: bool,
    /// The partner accepted.
    pub partner_accepted: bool,
    /// The player's staged items, in stage order.
    pub self_items: Vec<u32>,
    /// The partner's staged items, in stage order.
    pub partner_items: Vec<u32>,
    /// The last item the server refused.
    pub last_failure_item: u32,
    /// Why (an error code).
    pub last_failure_reason: u32,
    /// Bumped by every change.
    pub revision: u64,
    /// The partner's name, when known (filled in for a host; the state
    /// itself keeps none).
    pub partner_name: Option<String>,
    /// The staged items' names, where known (filled in for a host).
    pub item_names: std::collections::BTreeMap<u32, String>,
}

/// The trade window's state. Staging marks the player's own items as being
/// traded (their item records' trade state), which the caller applies to
/// the item table from the returned guids.
#[derive(Debug, Default)]
pub struct TradeState {
    view: TradeView,
    /// The stamp the trade was registered with; an accept sends it back.
    stamp: f64,
    /// The player opened the trade (the registered initiator is the
    /// player).
    player_initiated: bool,
    /// Who last cleared the open trade, 0 for no one since it opened.
    last_reset_by: u32,
    /// What happened to the trade window, in order, numbered from 0 (the
    /// most recent [`HAPPENINGS_KEPT`]).
    happenings: VecDeque<(u64, TradeHappening)>,
    /// How many happenings were ever noted (the next one's number).
    happening_count: u64,
}

/// How many trade happenings are kept for followers that read them once a
/// pass.
pub const HAPPENINGS_KEPT: usize = 256;

/// One thing the server said happened to the trade window, in the order it
/// said them. The view keeps only the outcome (an item offered and taken
/// back leaves no trace, a clear does not say who, a trade opened and
/// closed between two looks is not seen at all); a follower that reads
/// these in order hears each step, each with its own trade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TradeHappening {
    /// A trade opened with this partner (one opening while another shows
    /// open replaces it).
    Opened(u32),
    /// The open trade closed: with the reason code the server gave when
    /// it closed it; none when the client forgot it without a word from
    /// the server (the session's end).
    Closed(Option<u32>),
    /// An item was staged: (item, on the player's side).
    Added(u32, bool),
    /// An item left the trade: (item, it was on the player's side).
    Removed(u32, bool),
    /// Someone accepted (their guid).
    Accepted(u32),
    /// Someone withdrew their acceptance (their guid).
    Declined(u32),
    /// Someone cleared the trade (their guid).
    Reset(u32),
    /// Both acceptances came down; the items stay.
    AcceptancesCleared,
    /// The server refused an item: (item, failure code).
    Refused(u32, u32),
    /// The items changed hands.
    Completed,
}

/// A trade-state mark to set on an item record: (guid, 1 staged / 0 not).
pub type TradeMark = (u32, i32);

impl TradeState {
    /// No trade open.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The trade as it stands.
    #[must_use]
    pub fn view(&self) -> &TradeView {
        &self.view
    }

    /// Who last cleared the open trade, as the server named them; 0 when
    /// no one has since it opened (or none is open).
    #[must_use]
    pub fn last_reset_by(&self) -> u32 {
        self.last_reset_by
    }

    /// The happenings numbered `from` or later that are still kept, oldest
    /// first, with their numbers.
    pub fn happenings_from(&self, from: u64) -> impl Iterator<Item = (u64, TradeHappening)> + '_ {
        self.happenings
            .iter()
            .copied()
            .filter(move |(number, _)| *number >= from)
    }

    /// The number the next happening will take.
    #[must_use]
    pub fn happening_count(&self) -> u64 {
        self.happening_count
    }

    fn note(&mut self, happening: TradeHappening) {
        if self.happenings.len() == HAPPENINGS_KEPT {
            self.happenings.pop_front();
        }
        self.happenings.push_back((self.happening_count, happening));
        self.happening_count += 1;
    }

    /// The server said the items changed hands (its trade-complete
    /// notice): noted while a trade is open. The window stays open; the
    /// server clears it next.
    pub fn apply_completed(&mut self) {
        if self.view.open {
            self.note(TradeHappening::Completed);
        }
    }

    /// The window opened on both clients. The partner is whichever of the
    /// two named players is not this one; staged items and acceptances
    /// from an earlier trade are dropped.
    pub fn apply_register(&mut self, update: &RegisterTrade, self_guid: u32) {
        self.stamp = update.stamp;
        self.player_initiated = update.initiator == self_guid;
        let v = &mut self.view;
        v.open = true;
        v.partner_guid = if update.initiator != self_guid && update.initiator != 0 {
            update.initiator
        } else {
            update.partner
        };
        v.self_items.clear();
        v.partner_items.clear();
        v.self_accepted = false;
        v.partner_accepted = false;
        v.last_failure_item = 0;
        v.last_failure_reason = 0;
        v.revision += 1;
        self.last_reset_by = 0;
        let partner = v.partner_guid;
        self.note(TradeHappening::Opened(partner));
    }

    /// The trade the player accepts, as an accept sends it: the partner,
    /// the registered stamp and status, whether the player opened it, the
    /// player's acceptance (accepting sets it), the partner's, and both
    /// sides' items.
    #[must_use]
    pub fn acceptance(&self) -> TradeAcceptance {
        let v = &self.view;
        TradeAcceptance {
            partner_guid: v.partner_guid,
            trade_stamp: self.stamp,
            trade_status: TRADE_STATUS_REGISTERED,
            player_initiated: self.player_initiated,
            self_accepts: true,
            partner_accepts: v.partner_accepted,
            self_items: v.self_items.clone(),
            partner_items: v.partner_items.clone(),
        }
    }

    /// The server closed the window, saying why (its reason code):
    /// everything goes.
    pub fn apply_close(&mut self, reason: u32) -> Vec<TradeMark> {
        self.forget(Some(reason))
    }

    /// An item was staged: side 1 is the player's own offer coming back,
    /// side 2 the partner's. A staging change withdraws both acceptances.
    pub fn apply_add(&mut self, update: &AddToTrade) -> Vec<TradeMark> {
        let v = &mut self.view;
        if !v.open {
            return Vec::new();
        }
        let partner = update.side == SIDE_PARTNER;
        let items = if partner {
            &mut v.partner_items
        } else {
            &mut v.self_items
        };
        if !items.contains(&update.item_guid) {
            items.push(update.item_guid);
        }
        v.self_accepted = false;
        v.partner_accepted = false;
        v.revision += 1;
        self.note(TradeHappening::Added(update.item_guid, !partner));
        if partner {
            Vec::new()
        } else {
            vec![(update.item_guid, 1)]
        }
    }

    /// An item left the trade, from the side the server names (1 the
    /// player's, as for a staging). It is noted as the server said it,
    /// whether or not it was staged here.
    pub fn apply_remove(&mut self, update: &RemoveFromTrade) -> Vec<TradeMark> {
        let v = &mut self.view;
        if !v.open {
            return Vec::new();
        }
        let before = v.self_items.len() + v.partner_items.len();
        v.self_items.retain(|&id| id != update.item_guid);
        v.partner_items.retain(|&id| id != update.item_guid);
        let staged = v.self_items.len() + v.partner_items.len() != before;
        if staged {
            v.revision += 1;
        }
        let own = update.side != SIDE_PARTNER;
        self.note(TradeHappening::Removed(update.item_guid, own));
        if staged {
            vec![(update.item_guid, 0)]
        } else {
            Vec::new()
        }
    }

    /// Someone accepted; the player when it is their guid.
    pub fn apply_accept(&mut self, who: u32, self_guid: u32) {
        let v = &mut self.view;
        if !v.open {
            return;
        }
        if who == self_guid {
            v.self_accepted = true;
        } else {
            v.partner_accepted = true;
        }
        v.revision += 1;
        self.note(TradeHappening::Accepted(who));
    }

    /// Someone withdrew their acceptance.
    pub fn apply_decline(&mut self, who: u32, self_guid: u32) {
        let v = &mut self.view;
        if !v.open {
            return;
        }
        if who == self_guid {
            v.self_accepted = false;
        } else {
            v.partner_accepted = false;
        }
        v.revision += 1;
        self.note(TradeHappening::Declined(who));
    }

    /// A player cleared the trade (`who`, as the server names them): both
    /// sides' items and acceptances go; the window stays open.
    pub fn apply_reset(&mut self, who: u32) -> Vec<TradeMark> {
        if !self.view.open {
            return Vec::new();
        }
        let marks = self.unmark_self_items();
        let v = &mut self.view;
        v.self_items.clear();
        v.partner_items.clear();
        v.self_accepted = false;
        v.partner_accepted = false;
        v.revision += 1;
        self.last_reset_by = who;
        self.note(TradeHappening::Reset(who));
        marks
    }

    /// The server refused an item: it leaves the trade and the reason is
    /// kept.
    pub fn apply_failure(&mut self, failure: &TradeFailure) -> Vec<TradeMark> {
        let v = &mut self.view;
        if !v.open {
            return Vec::new();
        }
        v.self_items.retain(|&id| id != failure.item_guid);
        v.partner_items.retain(|&id| id != failure.item_guid);
        v.last_failure_item = failure.item_guid;
        v.last_failure_reason = failure.reason;
        v.revision += 1;
        self.note(TradeHappening::Refused(failure.item_guid, failure.reason));
        vec![(failure.item_guid, 0)]
    }

    /// Both acceptances come down.
    pub fn apply_clear_acceptance(&mut self) {
        let v = &mut self.view;
        if !v.open {
            return;
        }
        v.self_accepted = false;
        v.partner_accepted = false;
        v.revision += 1;
        self.note(TradeHappening::AcceptancesCleared);
    }

    /// Session end: the trade is forgotten.
    pub fn clear(&mut self) -> Vec<TradeMark> {
        self.forget(None)
    }

    /// The trade is forgotten; an open one is noted closed, with the
    /// server's reason when it gave one.
    fn forget(&mut self, reason: Option<u32>) -> Vec<TradeMark> {
        if self.view.open {
            self.note(TradeHappening::Closed(reason));
        }
        let v = &self.view;
        let changed = v.open
            || !v.self_items.is_empty()
            || !v.partner_items.is_empty()
            || v.self_accepted
            || v.partner_accepted;
        let marks = self.unmark_self_items();
        let revision = self.view.revision + u64::from(changed);
        self.view = TradeView {
            revision,
            ..TradeView::default()
        };
        self.stamp = 0.0;
        self.player_initiated = false;
        self.last_reset_by = 0;
        marks
    }

    fn unmark_self_items(&self) -> Vec<TradeMark> {
        self.view.self_items.iter().map(|&id| (id, 0)).collect()
    }
}

#[cfg(test)]
mod tests {
    //! Ported from OpenAC `tests/AcDream.Runtime.Tests/Gameplay/RuntimeTradeStateTests.cs`.

    use super::*;

    const SELF: u32 = 0x5000_0001;
    const PARTNER: u32 = 0x5000_0002;
    const ITEM_A: u32 = 0x6000_0001;
    const ITEM_B: u32 = 0x6000_0002;

    fn registered() -> TradeState {
        let mut trade = TradeState::new();
        // The server names the partner twice; the partner is still derived.
        trade.apply_register(
            &RegisterTrade {
                initiator: PARTNER,
                partner: PARTNER,
                stamp: 0.0,
            },
            SELF,
        );
        trade
    }

    fn add(item: u32, side: u32) -> AddToTrade {
        AddToTrade {
            item_guid: item,
            side,
            slot_index: 0,
        }
    }

    #[test]
    fn register_opens_and_derives_the_partner_despite_the_doubled_guid() {
        let trade = registered();
        let v = trade.view();
        assert!(v.open);
        assert_eq!(v.partner_guid, PARTNER);
        assert!(!v.self_accepted && !v.partner_accepted);
    }

    #[test]
    fn add_stages_per_side_and_drops_both_acceptances() {
        let mut trade = registered();
        trade.apply_accept(SELF, SELF);
        trade.apply_accept(PARTNER, SELF);
        assert_eq!(trade.apply_add(&add(ITEM_A, SIDE_SELF)), [(ITEM_A, 1)]);
        assert!(trade.apply_add(&add(ITEM_B, SIDE_PARTNER)).is_empty());
        // A duplicate echo stages nothing new.
        trade.apply_add(&add(ITEM_A, SIDE_SELF));
        let v = trade.view();
        assert_eq!(v.self_items, [ITEM_A]);
        assert_eq!(v.partner_items, [ITEM_B]);
        assert!(!v.self_accepted && !v.partner_accepted);
    }

    #[test]
    fn accept_and_decline_track_self_versus_partner_by_guid() {
        let mut trade = registered();
        trade.apply_accept(PARTNER, SELF);
        assert!(trade.view().partner_accepted && !trade.view().self_accepted);
        trade.apply_accept(SELF, SELF);
        assert!(trade.view().self_accepted);
        trade.apply_decline(PARTNER, SELF);
        assert!(!trade.view().partner_accepted && trade.view().self_accepted);
    }

    #[test]
    fn reset_clears_both_sides_but_keeps_the_window_open() {
        let mut trade = registered();
        trade.apply_add(&add(ITEM_A, SIDE_SELF));
        trade.apply_add(&add(ITEM_B, SIDE_PARTNER));
        trade.apply_accept(SELF, SELF);
        assert_eq!(trade.apply_reset(PARTNER), [(ITEM_A, 0)]);
        let v = trade.view();
        assert!(v.open);
        assert!(v.self_items.is_empty() && v.partner_items.is_empty());
        assert!(!v.self_accepted);
    }

    #[test]
    fn failure_removes_the_item_and_records_the_reason() {
        let mut trade = registered();
        trade.apply_add(&add(ITEM_A, SIDE_SELF));
        assert_eq!(
            trade.apply_failure(&TradeFailure {
                item_guid: ITEM_A,
                reason: 0x426,
            }),
            [(ITEM_A, 0)]
        );
        let v = trade.view();
        assert!(v.self_items.is_empty());
        assert_eq!(
            (v.last_failure_item, v.last_failure_reason),
            (ITEM_A, 0x426)
        );
    }

    #[test]
    fn close_and_clear_converge_the_ledger() {
        let mut trade = registered();
        trade.apply_add(&add(ITEM_A, SIDE_SELF));
        assert_eq!(trade.apply_close(0x51), [(ITEM_A, 0)]);
        assert!(!trade.view().open);
        assert!(trade.view().self_items.is_empty());
        let mut trade = registered();
        trade.clear();
        assert!(!trade.view().open);
    }

    // The server's close is noted with its reason code; a trade forgotten
    // at the session's end without a word from the server, with none; a
    // close with no trade open is not noted.
    #[test]
    fn a_close_is_noted_with_the_servers_reason() {
        let closes = |trade: &TradeState| -> Vec<TradeHappening> {
            trade
                .happenings_from(0)
                .map(|(_, h)| h)
                .filter(|h| matches!(h, TradeHappening::Closed(_)))
                .collect()
        };
        let mut trade = registered();
        trade.apply_close(0x51);
        trade.apply_close(2);
        assert_eq!(closes(&trade), [TradeHappening::Closed(Some(0x51))]);
        let mut trade = registered();
        trade.clear();
        assert_eq!(closes(&trade), [TradeHappening::Closed(None)]);
    }

    #[test]
    fn events_before_register_are_ignored() {
        let mut trade = TradeState::new();
        trade.apply_add(&add(ITEM_A, SIDE_SELF));
        trade.apply_accept(PARTNER, SELF);
        trade.apply_reset(PARTNER);
        let v = trade.view();
        assert!(!v.open);
        assert!(v.self_items.is_empty());
        assert!(!v.partner_accepted);
    }
}
