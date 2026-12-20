//! Typing in a plugin window's text fields with a real plugin module behind
//! them: the keys go through the window's panels to the plugin, and what the
//! plugin makes of each comes back before the next.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use ac_plugin::abi::{CharacterInfo, LogLevel};
use ac_plugin::fixtures::{fresh_root, install};
use ac_plugin::{
    HostVersion, PluginEngine, PluginSession, PluginSessionOptions, PluginSessionSettings,
    SessionApi,
};
use ac_plugin_ui::{PluginUi, PluginUiView, UiValue};
use ac_ui::event::{Key, Modifiers, MouseButton};
use ac_ui::host::UiHost;
use ac_ui::plugin::{
    Icon, MarkupField, MarkupIcons, PluginOutbox, PluginPanelController, PluginTheme, build_panel,
};
use ac_ui::tree::ElementId;

/// A session with nothing but the plugins' UI.
#[derive(Default)]
struct Session {
    ui: PluginUi,
}

impl SessionApi for Session {
    fn log(&mut self, _plugin_id: &str, _level: LogLevel, _message: &str) {}
    fn window_attached(&self) -> bool {
        true
    }
    fn post_chat(&mut self, _text: &str, _log_text_type: u32) {}
    fn character(&self) -> Option<CharacterInfo> {
        None
    }
    fn plugin_ui(&mut self) -> Option<&mut PluginUi> {
        Some(&mut self.ui)
    }
}

struct NoIcons;

impl MarkupIcons for NoIcons {
    fn surface(&mut self, _id: u32) -> Option<Icon> {
        None
    }
    fn spell(&mut self, _spell: u32) -> Option<Icon> {
        None
    }
    fn item(&mut self, _object: u32) -> Option<Icon> {
        None
    }
}

const WINDOW: &str = "plugin:openac.uidemo:fields";

/// The fixture plugin's window of fields, mounted.
struct Fields {
    root: PathBuf,
    plugins: PluginSession,
    session: Session,
    copy: PluginUiView,
    host: UiHost,
    outbox: PluginOutbox,
    revision: u64,
}

impl Drop for Fields {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Fields {
    fn open(tag: &str) -> Self {
        let root = fresh_root(tag);
        install(&root, "uidemo");
        let options = PluginSessionOptions {
            roots: vec![root.clone()],
            allow_list: None,
            settings: PluginSessionSettings::empty(),
            host_version: HostVersion::new(0, 1, 0),
            storage: ac_plugin::storage::StorageRoots::default(),
            slow_log: None,
        };
        let mut plugins = PluginSession::new(Arc::new(PluginEngine::new()), options);
        let mut session = Session::default();
        plugins.start(&mut session);
        assert!(plugins.handle_line("/uidemo fields", &mut session));
        session.ui.take_changes();
        let mut copy = PluginUiView::new();
        copy.apply_all(session.ui.snapshot());
        let view = copy
            .panels
            .iter()
            .find(|p| p.window_name() == WINDOW)
            .expect("the window of fields");
        let mut host = UiHost::new();
        host.root.set_size(1024.0, 768.0);
        let outbox: PluginOutbox = Rc::new(RefCell::new(Vec::new()));
        let mut controller = build_panel(&mut host.root, view, None, Rc::clone(&outbox));
        let frame = controller.root;
        let top = host.root.root();
        host.root.add_child(top, frame);
        host.root
            .register_window(WINDOW, frame, Some(frame), 0)
            .unwrap();
        controller.sync(&mut host.root, view, 1, &mut NoIcons, PluginTheme::Classic);
        host.attach_controller(WINDOW, Box::new(controller))
            .unwrap();
        Self {
            root,
            plugins,
            session,
            copy,
            host,
            outbox,
            revision: 1,
        }
    }

    /// Clicks into the field whose top is `y` in the window.
    fn enter_field(&mut self, y: i32) -> ElementId {
        let (x, y) = (40 + 20, 300 + y + 10);
        self.host.mouse_down(MouseButton::Left, x, y, 0);
        self.host.mouse_up(MouseButton::Left, x, y, 0);
        self.host.root.keyboard_focus().expect("a field")
    }

    /// The plugin hears what the player did, and the window shows what it
    /// answers.
    fn round_trip(&mut self) {
        for input in self.outbox.borrow_mut().drain(..) {
            self.session.ui.input(input);
        }
        self.plugins.pump(0.0, Some(1), &mut self.session);
        self.copy.apply_all(self.session.ui.take_changes());
        self.revision += 1;
        let view = self
            .copy
            .panels
            .iter()
            .find(|p| p.window_name() == WINDOW)
            .unwrap();
        let revision = self.revision;
        self.host
            .with_controller::<PluginPanelController, _>(WINDOW, |c, ui| {
                c.sync(ui, view, revision, &mut NoIcons, PluginTheme::Classic);
            });
    }

    fn type_each(&mut self, keys: &str) {
        for c in keys.chars() {
            self.host.char_typed(c);
            self.round_trip();
        }
    }

    fn press(&mut self, key: Key) {
        self.host.key_down(key, Modifiers::NONE);
        self.host.key_up(key, Modifiers::NONE);
        self.round_trip();
    }

    fn text(&self, field: ElementId) -> String {
        let field = self.host.root.widget::<MarkupField>(field).unwrap();
        field.inner.text()
    }

    /// What the plugin keeps for `name`.
    fn stored(&self, name: &str) -> Option<UiValue> {
        let view = self.copy.panels.iter().find(|p| p.window_name() == WINDOW);
        view.unwrap().values.get(name).cloned()
    }
}

/// Types `keys` in the field whose top is `y`, bound to `name`: they stand
/// as typed, and leaving the field shows what the plugin `stored`.
fn typed_while_rewritten(y: i32, name: &str, keys: &str, stored: &str) {
    let mut window = Fields::open(&format!("ui-fields-{name}"));
    let field = window.enter_field(y);
    window.type_each(keys);
    assert_eq!(window.text(field), keys);
    assert_eq!(window.stored(name), Some(UiValue::Text(stored.to_owned())));
    window.press(Key::Escape);
    assert_eq!(window.text(field), stored);
}

#[test]
fn a_plugin_that_formats_each_edit_does_not_stop_the_player_typing() {
    typed_while_rewritten(8, "Number", "12", "12.0");
}

#[test]
fn a_plugin_that_limits_each_edit_does_not_stop_the_player_typing() {
    typed_while_rewritten(36, "Limited", "12", "12");
}

#[test]
fn a_plugin_that_trims_each_edit_does_not_stop_the_player_typing() {
    typed_while_rewritten(64, "Trimmed", " a b ", "a b");
}

#[test]
fn a_plugin_clears_the_field_that_keeps_the_cursor_line_after_line() {
    let mut window = Fields::open("ui-fields-line");
    let field = window.enter_field(92);
    for line in ["one", "two"] {
        window.type_each(line);
        assert_eq!(window.text(field), line);
        window.press(Key::Enter);
        assert_eq!(window.text(field), "");
        assert_eq!(window.host.root.keyboard_focus(), Some(field));
    }
}
