//! Notes about the character's own movement for the client log, always on
//! (unlike the position log), to diagnose a server that stops answering
//! the character's positions:
//!
//! - one line per move-to order the server gives the character (a walk or
//!   charge to an object or a place), saying whether the body followed it
//!   and, when not, why; turn orders are only remembered;
//! - one line when the body lands after at least [`AIRBORNE_NOTE_MIN`] in
//!   the air (where it left the ground, where it landed, how long), and one
//!   when it has been in the air for [`AIRBORNE_LONG`] without landing;
//! - the last [`RECENT_ORDERS`] orders of either kind, for the report the
//!   session writes when the server stops answering.
//!
//! Every line carries the session clock (`s=`), as the position trail does.

use std::collections::VecDeque;
use std::time::Duration;

use super::position_log::Place;

/// Shorter flights (a step off a kerb, a bump while running) are not
/// noted.
pub const AIRBORNE_NOTE_MIN: Duration = Duration::from_millis(500);

/// A body still in the air after this long is noted once without waiting
/// for it to land.
pub const AIRBORNE_LONG: Duration = Duration::from_secs(5);

/// How many orders the report shows.
pub const RECENT_ORDERS: usize = 10;

/// What the body did with a server order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderOutcome {
    /// The body carried it out, steering as said.
    Followed(&'static str),
    /// The body did not move for it: why.
    NotFollowed(&'static str),
    /// The body's movement refused it with this error code.
    Refused(u32),
}

impl std::fmt::Display for OrderOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Followed(how) => write!(f, "followed ({how})"),
            Self::NotFollowed(why) => write!(f, "not followed ({why})"),
            Self::Refused(code) => write!(f, "refused 0x{code:04X}"),
        }
    }
}

/// A server order for the character, as noted.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderNote {
    /// The movement type's name.
    pub kind: &'static str,
    /// The target, 0 for none.
    pub target: u32,
    /// The target's name (empty for none or unknown).
    pub name: String,
    /// The place the order names (move-to orders only).
    pub place: Option<Place>,
    /// The order's server-control counter.
    pub server_control: u16,
    /// What the body did with it.
    pub outcome: OrderOutcome,
}

/// The notes and the state they come from.
#[derive(Debug, Default)]
pub struct OwnLog {
    lines: Vec<String>,
    orders: VecDeque<String>,
    /// When and where the body left the ground, while it is in the air.
    airborne: Option<(Duration, Option<Place>)>,
    /// The current flight has been noted as long.
    long_noted: bool,
}

impl OwnLog {
    /// A server order at session time `now`: remembered for the report,
    /// and a line for the log when it is a move-to order.
    pub fn order(&mut self, now: Duration, note: &OrderNote) {
        let mut line = format!("server order s={:.3}: {}", now.as_secs_f64(), note.kind);
        if note.target != 0 {
            line.push_str(&format!(" target 0x{:08X}", note.target));
            if !note.name.is_empty() {
                line.push_str(&format!(" \"{}\"", note.name));
            }
        }
        if let Some(place) = note.place {
            line.push_str(&format!(" place {place}"));
        }
        line.push_str(&format!(" ctl {}: {}", note.server_control, note.outcome));
        if self.orders.len() == RECENT_ORDERS {
            self.orders.pop_front();
        }
        self.orders.push_back(line.clone());
        if note.place.is_some() {
            self.lines.push(line);
        }
    }

    /// The body's ground contact at session time `now`, standing at `place`.
    pub fn ground(&mut self, now: Duration, on_ground: bool, place: Option<Place>) {
        match (self.airborne, on_ground) {
            (None, false) => {
                self.airborne = Some((now, place));
                self.long_noted = false;
            }
            (Some((left, from)), true) => {
                self.airborne = None;
                let flight = now.saturating_sub(left);
                if flight >= AIRBORNE_NOTE_MIN {
                    self.lines.push(format!(
                        "body landed s={:.3} at {} after {:.2} s in the air (left the ground \
                         s={:.3} at {}{})",
                        now.as_secs_f64(),
                        place_or_unknown(place),
                        flight.as_secs_f64(),
                        left.as_secs_f64(),
                        place_or_unknown(from),
                        drop_text(from, place),
                    ));
                }
            }
            (Some((left, from)), false) => {
                let flight = now.saturating_sub(left);
                if !self.long_noted && flight >= AIRBORNE_LONG {
                    self.long_noted = true;
                    self.lines.push(format!(
                        "body in the air s={:.3} for {:.2} s, now at {} (left the ground s={:.3} \
                         at {})",
                        now.as_secs_f64(),
                        flight.as_secs_f64(),
                        place_or_unknown(place),
                        left.as_secs_f64(),
                        place_or_unknown(from),
                    ));
                }
            }
            (None, true) => {}
        }
    }

    /// The body is out of the world (portal space, hidden): a flight in
    /// progress is forgotten.
    pub fn out_of_world(&mut self) {
        self.airborne = None;
        self.long_noted = false;
    }

    /// The lines since the last call, oldest first.
    pub fn take_lines(&mut self) -> Vec<String> {
        std::mem::take(&mut self.lines)
    }

    /// The last [`RECENT_ORDERS`] orders, oldest first.
    #[must_use]
    pub fn recent_orders(&self) -> Vec<String> {
        self.orders.iter().cloned().collect()
    }
}

fn place_or_unknown(place: Option<Place>) -> String {
    place.map_or_else(|| "an unknown place".to_owned(), |p| p.to_string())
}

/// ", 12.34 m lower" for a flight that started and ended in the same
/// landblock (heights are comparable only there).
fn drop_text(from: Option<Place>, to: Option<Place>) -> String {
    match (from, to) {
        (Some(a), Some(b)) if a.cell >> 16 == b.cell >> 16 => {
            let drop = a.local[2] - b.local[2];
            if drop >= 0.0 {
                format!(", {drop:.2} m lower")
            } else {
                format!(", {:.2} m higher", -drop)
            }
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn place(z: f32) -> Option<Place> {
        Some(Place {
            cell: 0x2628_0011,
            local: [51.4, 4.8, z],
        })
    }

    fn charge(outcome: OrderOutcome) -> OrderNote {
        OrderNote {
            kind: "MoveToObject",
            target: 0x8000_0343,
            name: "Drudge".to_owned(),
            place: place(139.6),
            server_control: 62_474,
            outcome,
        }
    }

    #[test]
    fn a_move_to_order_is_logged_with_what_the_body_did() {
        let mut log = OwnLog::default();
        log.order(at(157_071_100), &charge(OrderOutcome::Followed("its body")));
        log.order(
            at(157_072_000),
            &charge(OrderOutcome::NotFollowed("no body or resident place")),
        );
        log.order(at(157_073_000), &charge(OrderOutcome::Refused(0x24)));
        assert_eq!(
            log.take_lines(),
            [
                "server order s=157071.100: MoveToObject target 0x80000343 \"Drudge\" place \
                 0x26280011 (51.40, 4.80, 139.60) ctl 62474: followed (its body)",
                "server order s=157072.000: MoveToObject target 0x80000343 \"Drudge\" place \
                 0x26280011 (51.40, 4.80, 139.60) ctl 62474: not followed (no body or resident \
                 place)",
                "server order s=157073.000: MoveToObject target 0x80000343 \"Drudge\" place \
                 0x26280011 (51.40, 4.80, 139.60) ctl 62474: refused 0x0024",
            ]
        );
        assert!(log.take_lines().is_empty(), "taken once");
    }

    #[test]
    fn a_turn_order_is_only_remembered() {
        let mut log = OwnLog::default();
        log.order(
            at(1_000),
            &OrderNote {
                kind: "TurnToObject",
                target: 0x8000_0343,
                name: String::new(),
                place: None,
                server_control: 7,
                outcome: OrderOutcome::Followed("its body"),
            },
        );
        assert!(log.take_lines().is_empty());
        assert_eq!(
            log.recent_orders(),
            ["server order s=1.000: TurnToObject target 0x80000343 ctl 7: followed (its body)"]
        );
    }

    #[test]
    fn the_report_keeps_the_last_orders_only() {
        let mut log = OwnLog::default();
        for i in 0..(RECENT_ORDERS as u64 + 3) {
            log.order(at(i * 1_000), &charge(OrderOutcome::Followed("its body")));
        }
        let orders = log.recent_orders();
        assert_eq!(orders.len(), RECENT_ORDERS);
        assert!(
            orders[0].starts_with("server order s=3.000:"),
            "{}",
            orders[0]
        );
    }

    #[test]
    fn a_flight_is_logged_when_the_body_lands() {
        let mut log = OwnLog::default();
        log.ground(at(10_000), true, place(143.4));
        log.ground(at(10_100), false, place(143.4));
        log.ground(at(11_300), false, place(130.0));
        log.ground(at(11_350), true, place(128.4));
        assert_eq!(
            log.take_lines(),
            [
                "body landed s=11.350 at 0x26280011 (51.40, 4.80, 128.40) after 1.25 s in the air \
              (left the ground s=10.100 at 0x26280011 (51.40, 4.80, 143.40), 15.00 m lower)"
            ]
        );
    }

    #[test]
    fn a_short_hop_is_not_logged() {
        let mut log = OwnLog::default();
        log.ground(at(10_000), false, place(143.4));
        log.ground(at(10_400), true, place(143.2));
        assert!(log.take_lines().is_empty());
    }

    #[test]
    fn a_long_flight_is_logged_once_before_it_lands() {
        let mut log = OwnLog::default();
        log.ground(at(0), false, place(143.4));
        log.ground(at(4_900), false, place(120.0));
        assert!(log.take_lines().is_empty());
        log.ground(at(5_000), false, place(119.0));
        log.ground(at(6_000), false, place(110.0));
        assert_eq!(
            log.take_lines(),
            [
                "body in the air s=5.000 for 5.00 s, now at 0x26280011 (51.40, 4.80, 119.00) (left \
              the ground s=0.000 at 0x26280011 (51.40, 4.80, 143.40))"
            ]
        );
    }

    #[test]
    fn leaving_the_world_forgets_a_flight() {
        let mut log = OwnLog::default();
        log.ground(at(0), false, place(143.4));
        log.out_of_world();
        log.ground(at(9_000), true, place(20.0));
        assert!(log.take_lines().is_empty());
    }
}
