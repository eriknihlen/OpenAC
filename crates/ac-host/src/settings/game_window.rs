//! Where the game window was when it last closed (the `gameWindow`
//! section): its position and inner size, in the unit window sizes are
//! counted in on this system (pixels; points on macOS), and whether it was
//! maximized. A window opens there again; the resolution setting sizes it
//! only until the player first moves or resizes it.

use super::{SettingsStore, Unreadable, bool_text, member, object_text, read_bool, read_int};
use crate::json::{Member, Value};

/// The section's name in the settings file.
const SECTION: &str = "gameWindow";

/// The game window's last placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GameWindowPlacement {
    /// The outer top-left corner on the desktop, when known.
    pub position: Option<(i32, i32)>,
    /// The inner size, when known.
    pub size: Option<(u32, u32)>,
    /// It was maximized; `position` and `size` are then those it returns
    /// to when restored.
    pub maximized: bool,
}

impl GameWindowPlacement {
    /// Nothing remembered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.position.is_none() && self.size.is_none() && !self.maximized
    }
}

fn read_placement(m: &[Member]) -> Result<GameWindowPlacement, Unreadable> {
    let present = |name| member(m, name).is_some_and(|n| matches!(n.value, Value::Number(_)));
    let position = if present("x") && present("y") {
        Some((read_int(m, "x", 0)?, read_int(m, "y", 0)?))
    } else {
        None
    };
    let size = if present("width") && present("height") {
        let (w, h) = (read_int(m, "width", 0)?, read_int(m, "height", 0)?);
        // A size of nothing (a minimized window's) is no size to open at.
        (w > 0 && h > 0).then(|| (w.unsigned_abs(), h.unsigned_abs()))
    } else {
        None
    };
    Ok(GameWindowPlacement {
        position,
        size,
        maximized: read_bool(m, "maximized", false),
    })
}

impl SettingsStore {
    /// The game window's last placement: nothing remembered when the
    /// section is missing, and also (with a warning) when it or the file
    /// cannot be read.
    #[must_use]
    pub fn load_game_window(&self) -> (GameWindowPlacement, Option<String>) {
        match self.section(SECTION) {
            Ok(None) => (GameWindowPlacement::default(), None),
            Ok(Some(members)) => match read_placement(&members) {
                Ok(placement) => (placement, None),
                Err(Unreadable) => (
                    GameWindowPlacement::default(),
                    Some(self.failed("a gameWindow value has the wrong type")),
                ),
            },
            Err(why) => (GameWindowPlacement::default(), Some(self.failed(&why))),
        }
    }

    /// Write the game window's placement (the other sections are kept).
    pub fn save_game_window(&self, p: &GameWindowPlacement) -> std::io::Result<()> {
        let mut fields: Vec<(&str, String)> = vec![("maximized", bool_text(p.maximized))];
        if let Some((width, height)) = p.size {
            fields.push(("width", width.to_string()));
            fields.push(("height", height.to_string()));
        }
        if let Some((x, y)) = p.position {
            fields.push(("x", x.to_string()));
            fields.push(("y", y.to_string()));
        }
        // Written in name order, as the other sections are.
        fields.sort_unstable_by_key(|&(name, _)| name);
        self.save_section(SECTION, &object_text(&fields))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A settings file of its own in the temporary folder, removed after.
    struct Temp(std::path::PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "openac-game-window-{name}-{}.json",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&path);
            Self(path)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn store(t: &Temp) -> SettingsStore {
        SettingsStore::new(t.0.clone())
    }

    #[test]
    fn nothing_is_remembered_without_the_section() {
        let dir = Temp::new("missing");
        let (placement, warning) = store(&dir).load_game_window();
        assert!(placement.is_empty());
        assert!(warning.is_none());
    }

    #[test]
    fn a_placement_round_trips_and_keeps_other_sections() {
        let dir = Temp::new("round-trip");
        let s = store(&dir);
        std::fs::write(
            s.path(),
            r#"{ "version": 4, "display": { "resolution": "1600x900" } }"#,
        )
        .unwrap();
        let placement = GameWindowPlacement {
            position: Some((-1200, 40)),
            size: Some((1462, 902)),
            maximized: true,
        };
        s.save_game_window(&placement).unwrap();
        assert_eq!(s.load_game_window(), (placement, None));
        assert_eq!(s.load_display().0.resolution, "1600x900");
    }

    #[test]
    fn a_zero_size_is_not_remembered() {
        let dir = Temp::new("zero-size");
        let s = store(&dir);
        std::fs::write(
            s.path(),
            r#"{ "gameWindow": { "x": 10, "y": 20, "width": 0, "height": 0 } }"#,
        )
        .unwrap();
        let (placement, _) = s.load_game_window();
        assert_eq!(placement.position, Some((10, 20)));
        assert_eq!(placement.size, None);
    }

    #[test]
    fn a_wrong_type_forgets_the_placement_and_says_so() {
        let dir = Temp::new("wrong-type");
        let s = store(&dir);
        std::fs::write(s.path(), r#"{ "gameWindow": { "x": 1.5, "y": 2 } }"#).unwrap();
        let (placement, warning) = s.load_game_window();
        assert!(placement.is_empty());
        assert!(warning.is_some());
    }
}
