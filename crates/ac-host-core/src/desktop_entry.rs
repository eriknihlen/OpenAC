//! The programs' desktop entries on Linux: a `.desktop` file and an icon
//! under the user's data folder (`$XDG_DATA_HOME`, else `~/.local/share`).
//!
//! A Linux desktop knows a window by its application id (the X11 window
//! class, the Wayland app id) and shows the icon of the desktop entry that
//! names it. GNOME looks nowhere else, not even at the icon the window sets
//! itself, and Wayland windows cannot set one. The release is a zip with
//! nothing to install, so each program writes its own entry when it opens a
//! window, naming the place it runs from.

use std::io;
use std::path::{Path, PathBuf};

use crate::paths::{KnownFolder, Os, Platform, SystemPlatform};

/// The line that marks an entry as written here. A file without it is the
/// player's or a package's own and is left alone.
const MARKER: &str = "X-OpenAC-Generated=true";

/// One program's desktop entry.
#[derive(Debug, Clone, Copy)]
pub struct DesktopEntry {
    /// The application id its windows carry, and the name of its files.
    pub id: &'static str,
    /// The name the desktop shows.
    pub name: &'static str,
    /// The one-line description.
    pub comment: &'static str,
    /// Whether the application menu lists it.
    pub listed: bool,
    /// The icon: a 256 x 256 PNG.
    pub icon_png: &'static [u8],
}

/// The game client. Not listed: it needs arguments, which the launcher
/// gives it.
pub const CLIENT: DesktopEntry = DesktopEntry {
    id: "openac",
    name: "OpenAC",
    comment: "Asheron's Call client",
    listed: false,
    icon_png: include_bytes!("../../../assets/icons/client-256.png"),
};

/// The launcher.
pub const LAUNCHER: DesktopEntry = DesktopEntry {
    id: "openac-launcher",
    name: "OpenAC Launcher",
    comment: "Play Asheron's Call",
    listed: true,
    icon_png: include_bytes!("../../../assets/icons/launcher-256.png"),
};

impl DesktopEntry {
    /// Writes this program's entry and icon where they are missing or
    /// differ. Does nothing outside Linux and the other free Unixes.
    ///
    /// # Errors
    ///
    /// When a file cannot be read or written. The window then only lacks
    /// its icon: report it and go on.
    pub fn register(&self) -> io::Result<()> {
        if !matches!(SystemPlatform.os(), Os::Linux | Os::OtherUnix) {
            return Ok(());
        }
        self.register_for(&SystemPlatform, &std::env::current_exe()?)
    }

    fn register_for(&self, platform: &dyn Platform, program: &Path) -> io::Result<()> {
        // A relative XDG folder counts as unset, as the specification says.
        let data_home = platform
            .var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                let home = platform.known_folder(KnownFolder::UserProfile)?;
                Some(home.join(".local").join("share"))
            });
        match data_home {
            Some(data_home) => self.write(&data_home, program),
            None => Ok(()),
        }
    }

    fn write(&self, data_home: &Path, program: &Path) -> io::Result<()> {
        let entry = data_home
            .join("applications")
            .join(format!("{}.desktop", self.id));
        let current = read_if_present(&entry)?;
        if let Some(current) = &current
            && !String::from_utf8_lossy(current)
                .lines()
                .any(|line| line == MARKER)
        {
            return Ok(());
        }
        let icon = data_home
            .join("icons")
            .join("hicolor")
            .join("256x256")
            .join("apps")
            .join(format!("{}.png", self.id));
        // The icon first: the desktop reads the entry as soon as it appears.
        if read_if_present(&icon)?.as_deref() != Some(self.icon_png) {
            replace(&icon, self.icon_png)?;
        }
        let text = self.text(program, &icon)?;
        if current.as_deref() != Some(text.as_bytes()) {
            replace(&entry, text.as_bytes())?;
        }
        Ok(())
    }

    /// The desktop entry file.
    fn text(&self, program: &Path, icon: &Path) -> io::Result<String> {
        // The icon by its path: a name is looked up through the icon
        // theme's cache, which may not know a new file yet.
        Ok(format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name={}\n\
             Comment={}\n\
             Exec={}\n\
             Icon={}\n\
             Terminal=false\n\
             Categories=Game;\n\
             StartupWMClass={}\n\
             NoDisplay={}\n\
             {MARKER}\n",
            self.name,
            self.comment,
            escape(&quote(utf8(program)?)),
            escape(utf8(icon)?),
            self.id,
            !self.listed,
        ))
    }
}

fn utf8(path: &Path) -> io::Result<&str> {
    path.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not valid UTF-8", path.display()),
        )
    })
}

/// One argument of an `Exec` line, quoted.
fn quote(argument: &str) -> String {
    let mut quoted = String::from("\"");
    for c in argument.chars() {
        match c {
            '"' | '`' | '$' | '\\' => quoted.extend(['\\', c]),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// A string value as a desktop entry holds it.
fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

fn read_if_present(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Writes `path` whole: neither the desktop nor another client starting at
/// the same moment ever reads half a file.
fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, bytes)
        .and_then(|()| std::fs::rename(&temporary, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temporary);
        })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("openac-desktop-entry-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn entry(&self) -> PathBuf {
            self.0.join("applications/openac.desktop")
        }

        fn icon(&self) -> PathBuf {
            self.0.join("icons/hicolor/256x256/apps/openac.png")
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_entry_names_the_program_the_window_and_the_icon() {
        let folder = Folder::new("new");
        CLIENT
            .write(&folder.0, Path::new("/opt/ac/openac"))
            .unwrap();
        let text = std::fs::read_to_string(folder.entry()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "[Desktop Entry]");
        assert!(lines.contains(&"Exec=\"/opt/ac/openac\""), "{text}");
        assert!(lines.contains(&"StartupWMClass=openac"), "{text}");
        assert!(lines.contains(&"NoDisplay=true"), "{text}");
        let icon = format!("Icon={}", escape(folder.icon().to_str().unwrap()));
        assert!(lines.contains(&icon.as_str()), "{text}");
        assert_eq!(std::fs::read(folder.icon()).unwrap(), CLIENT.icon_png);
        // Nothing temporary stays behind.
        let files = std::fs::read_dir(folder.0.join("applications")).unwrap();
        assert_eq!(files.count(), 1);
    }

    #[test]
    fn a_program_that_moved_is_named_anew() {
        let folder = Folder::new("moved");
        CLIENT.write(&folder.0, Path::new("/v1/openac")).unwrap();
        CLIENT.write(&folder.0, Path::new("/v2/openac")).unwrap();
        let text = std::fs::read_to_string(folder.entry()).unwrap();
        assert!(text.contains("Exec=\"/v2/openac\"\n"), "{text}");
        assert!(!text.contains("/v1/"), "{text}");
    }

    #[test]
    fn an_entry_someone_else_wrote_is_left_alone() {
        let folder = Folder::new("foreign");
        let own = "[Desktop Entry]\nType=Application\nName=Mine\nExec=mine\n";
        std::fs::create_dir_all(folder.0.join("applications")).unwrap();
        std::fs::write(folder.entry(), own).unwrap();
        CLIENT.write(&folder.0, Path::new("/v1/openac")).unwrap();
        assert_eq!(std::fs::read_to_string(folder.entry()).unwrap(), own);
        assert!(!folder.icon().exists());
    }

    #[test]
    fn only_the_launcher_is_listed() {
        let text = LAUNCHER
            .text(Path::new("/opt/openac-launcher"), Path::new("/i.png"))
            .unwrap();
        assert!(text.contains("\nNoDisplay=false\n"), "{text}");
        assert!(
            text.contains("\nStartupWMClass=openac-launcher\n"),
            "{text}"
        );
    }

    // The escapes of the Desktop Entry Specification: the quoting of an Exec
    // argument first, then the escapes every string value takes.
    #[test]
    fn a_path_with_special_characters_is_quoted_and_escaped() {
        assert_eq!(escape(&quote("/my games/openac")), "\"/my games/openac\"");
        assert_eq!(escape(&quote("/a$b")), r#""/a\\$b""#);
        assert_eq!(escape(&quote(r"/a\b")), r#""/a\\\\b""#);
        assert_eq!(escape(&quote("/100%/x")), "\"/100%%/x\"");
    }
}
