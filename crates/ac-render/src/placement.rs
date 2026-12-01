//! The game window opens where it last was. The host remembers the
//! window's position, inner size and whether it was maximized in the
//! settings file (`gameWindow`), saves them a moment after the player stops
//! moving or resizing the window and when it closes, and opens the next
//! window there: at the remembered size instead of the resolution setting,
//! and at the remembered position while that is still on a monitor.

use std::time::{Duration, Instant};

use ac_host::settings::GameWindowPlacement;

/// How long after the last move or resize the placement is saved, so a
/// drag writes the file once rather than on every step.
pub(crate) const SAVE_DELAY: Duration = Duration::from_millis(750);

/// How much of the title bar must lie on a monitor for a remembered
/// position to be used: this far right of and below the corner.
const GRAB_MARGIN: (i32, i32) = (48, 16);

/// A monitor's area on the desktop: position and size, pixels.
pub(crate) type MonitorArea = ((i32, i32), (u32, u32));

/// What the window reports now, over what was remembered: a maximized
/// window keeps the remembered size and position (those it returns to).
pub(crate) fn merge(
    remembered: GameWindowPlacement,
    now: GameWindowPlacement,
) -> GameWindowPlacement {
    if now.maximized {
        GameWindowPlacement {
            maximized: true,
            ..remembered
        }
    } else {
        GameWindowPlacement {
            position: now.position.or(remembered.position),
            size: now.size.or(remembered.size),
            maximized: false,
        }
    }
}

/// Whether a window whose outer corner is at `position` can be grabbed by
/// its title bar on one of `monitors`.
pub(crate) fn on_a_monitor(position: (i32, i32), monitors: &[MonitorArea]) -> bool {
    let (x, y) = (
        i64::from(position.0) + i64::from(GRAB_MARGIN.0),
        i64::from(position.1) + i64::from(GRAB_MARGIN.1),
    );
    monitors.iter().any(|&((mx, my), (w, h))| {
        let (mx, my) = (i64::from(mx), i64::from(my));
        x >= mx && y >= my && x < mx + i64::from(w) && y < my + i64::from(h)
    })
}

/// When the placement is saved: [`SAVE_DELAY`] after the last change.
#[derive(Debug, Default)]
pub(crate) struct PlacementSaver {
    due: Option<Instant>,
}

impl PlacementSaver {
    /// The window moved or changed size at `now`.
    pub(crate) fn changed(&mut self, now: Instant) {
        self.due = Some(now + SAVE_DELAY);
    }

    /// When the loop should wake to save, if a save waits.
    pub(crate) fn due(&self) -> Option<Instant> {
        self.due
    }

    /// Whether the save is due at `now` (it is then no longer waiting).
    pub(crate) fn take_due(&mut self, now: Instant) -> bool {
        match self.due {
            Some(due) if due <= now => {
                self.due = None;
                true
            }
            _ => false,
        }
    }

    /// Forget a waiting save (the window closed and saved at once).
    pub(crate) fn clear(&mut self) {
        self.due = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: GameWindowPlacement = GameWindowPlacement {
        position: Some((100, 50)),
        size: Some((1462, 902)),
        maximized: false,
    };

    #[test]
    fn maximizing_keeps_the_size_to_return_to() {
        let maximized = GameWindowPlacement {
            position: None,
            size: None,
            maximized: true,
        };
        assert_eq!(
            merge(AT, maximized),
            GameWindowPlacement {
                maximized: true,
                ..AT
            }
        );
    }

    #[test]
    fn a_normal_window_replaces_what_was_remembered() {
        let moved = GameWindowPlacement {
            position: Some((-1500, 20)),
            size: Some((1280, 720)),
            maximized: false,
        };
        assert_eq!(merge(AT, moved), moved);
        let unknown_position = GameWindowPlacement {
            position: None,
            ..moved
        };
        assert_eq!(merge(AT, unknown_position).position, AT.position);
    }

    #[test]
    fn a_position_must_leave_the_title_bar_on_a_monitor() {
        let monitors = [((0, 0), (1920, 1080)), ((-1280, 0), (1280, 1024))];
        assert!(on_a_monitor((100, 50), &monitors));
        assert!(on_a_monitor((-1200, 10), &monitors));
        assert!(on_a_monitor((-8, -8), &monitors)); // a maximized-looking corner
        assert!(!on_a_monitor((1900, 50), &monitors)); // grab point off the right
        assert!(!on_a_monitor((100, 1070), &monitors)); // below every monitor
        assert!(!on_a_monitor((-32000, -32000), &monitors)); // Windows' minimized spot
        assert!(!on_a_monitor((100, 50), &[]));
    }

    #[test]
    fn the_save_waits_for_the_drag_to_stop() {
        let start = Instant::now();
        let mut saver = PlacementSaver::default();
        assert!(!saver.take_due(start));
        saver.changed(start);
        saver.changed(start + Duration::from_millis(500));
        assert!(!saver.take_due(start + Duration::from_millis(1000)));
        assert!(saver.take_due(start + Duration::from_millis(1300)));
        assert!(!saver.take_due(start + Duration::from_millis(2000)));
    }
}
