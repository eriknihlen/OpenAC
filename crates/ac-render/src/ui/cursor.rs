//! The OS cursor for the window: the retail cursor art the UI decided on
//! ([`ac_ui::cursor`]), decoded from the dats with its key colour made
//! transparent and handed to the window as a custom cursor; a global
//! cursor the dats lack falls back to the nearest system cursor.

use std::collections::{HashMap, HashSet};

use ac_dat::DatCollection;
use ac_dat::objects::{Palette, RenderSurface};
use ac_ui::cursor::{
    CursorAppearance, CursorFeedback, CursorLayer, GlobalCursorKind, plan_application,
    prepare_cursor, resolve_global_cursor,
};
use ac_ui::element_info::CursorMedia;
use winit::event_loop::ActiveEventLoop;
use winit::window::{CursorIcon, CustomCursor, Window};

/// What is on the window now.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Shown {
    Custom(CursorMedia),
    System(CursorIcon),
}

/// Applies the UI's cursor decision to the window (OpenAC
/// `RetailCursorManager`).
#[derive(Debug, Default)]
pub struct CursorManager {
    previous: Option<(GlobalCursorKind, Option<CursorMedia>)>,
    globals: HashMap<GlobalCursorKind, Option<CursorMedia>>,
    customs: HashMap<CursorMedia, Option<CustomCursor>>,
    reported: HashSet<GlobalCursorKind>,
    shown: Option<Shown>,
    appearance: CursorAppearance,
}

impl CursorManager {
    /// No cursor applied yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Show `feedback` on `window` as `appearance` draws it, changing only
    /// the layers that changed and rebuilding the custom cursors when the
    /// size or colour changed. Returns a line for the log the first time a
    /// global cursor falls back to the system one.
    pub fn apply(
        &mut self,
        event_loop: &ActiveEventLoop,
        window: &Window,
        dats: &DatCollection,
        feedback: CursorFeedback,
        appearance: CursorAppearance,
    ) -> Vec<String> {
        if appearance != self.appearance {
            self.appearance = appearance;
            self.customs.clear();
            self.shown = None;
            self.previous = None;
        }
        let mut notices = Vec::new();
        for layer in plan_application(self.previous, feedback.global, feedback.cursor) {
            let custom = match (layer, feedback.cursor) {
                (CursorLayer::Widget, Some(c)) => self.custom(event_loop, dats, c).map(|k| (c, k)),
                _ => None,
            };
            match custom {
                Some((media, cursor)) => self.show_custom(window, media, cursor),
                None => self.show_global(event_loop, window, dats, feedback.global, &mut notices),
            }
        }
        self.previous = Some((feedback.global, feedback.cursor));
        notices
    }

    fn show_global(
        &mut self,
        event_loop: &ActiveEventLoop,
        window: &Window,
        dats: &DatCollection,
        kind: GlobalCursorKind,
        notices: &mut Vec<String>,
    ) {
        let media = *self
            .globals
            .entry(kind)
            .or_insert_with(|| resolve_global_cursor(dats, kind));
        if let Some(media) = media
            && let Some(cursor) = self.custom(event_loop, dats, media)
        {
            self.show_custom(window, media, cursor);
            return;
        }
        if self.reported.insert(kind) {
            notices.push(format!(
                "cursor: the retail {kind:?} cursor is not in the dats; using the system cursor"
            ));
        }
        let icon = system_cursor(kind);
        if self.shown != Some(Shown::System(icon)) {
            window.set_cursor(icon);
            self.shown = Some(Shown::System(icon));
        }
    }

    fn show_custom(&mut self, window: &Window, media: CursorMedia, cursor: CustomCursor) {
        if self.shown == Some(Shown::Custom(media)) {
            return;
        }
        window.set_cursor(cursor);
        self.shown = Some(Shown::Custom(media));
    }

    /// The window cursor for `media`, made once; `None` when the surface
    /// is missing or the platform refuses it.
    fn custom(
        &mut self,
        event_loop: &ActiveEventLoop,
        dats: &DatCollection,
        media: CursorMedia,
    ) -> Option<CustomCursor> {
        let appearance = self.appearance;
        self.customs
            .entry(media)
            .or_insert_with(|| {
                let (rgba, w, h) = cursor_image(dats, media.file)?;
                let image =
                    prepare_cursor(rgba, w, h, media.hotspot_x, media.hotspot_y, appearance)?;
                let source = CustomCursor::from_rgba(
                    image.rgba,
                    u16::try_from(image.width).ok()?,
                    u16::try_from(image.height).ok()?,
                    u16::try_from(image.hotspot_x).ok()?,
                    u16::try_from(image.hotspot_y).ok()?,
                )
                .ok()?;
                Some(event_loop.create_custom_cursor(source))
            })
            .clone()
    }
}

/// Cursor art `file` decoded to RGBA, the retail key colour still in it.
fn cursor_image(dats: &DatCollection, file: u32) -> Option<(Vec<u8>, u32, u32)> {
    let rs = dats.get::<RenderSurface>(file).ok()??;
    let palette = if rs.default_palette_id == 0 {
        None
    } else {
        dats.get::<Palette>(rs.default_palette_id).ok().flatten()
    };
    let decoded = ac_dat::texture::decode(
        &rs,
        palette.as_ref(),
        ac_dat::texture::DecodeOptions::default(),
    )
    .ok()?;
    if decoded.width == 0 || decoded.height == 0 || decoded.rgba.is_empty() {
        return None;
    }
    Some((decoded.rgba, decoded.width, decoded.height))
}

/// The system cursor standing in for a global cursor the dats lack.
fn system_cursor(kind: GlobalCursorKind) -> CursorIcon {
    use GlobalCursorKind as G;
    match kind {
        G::Use | G::UseFound => CursorIcon::Pointer,
        G::TargetPending => CursorIcon::Crosshair,
        G::TargetValid => CursorIcon::Move,
        G::TargetInvalid => CursorIcon::NotAllowed,
        _ => CursorIcon::Default,
    }
}
