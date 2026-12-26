//! The mouse cursor: which retail cursor the pointer shows. Two layers
//! decide it, as in retail: the global cursor (default, combat, use,
//! examine, busy, target, each with a "found" form over an object) and,
//! over it, the cursor an element authors for its state or the window
//! controls' own (move, resize). The window turns the answer into the OS
//! cursor; this module only decides.

use ac_core::combat::CombatMode;
use ac_host::settings::CursorColor;

use crate::element_info::CursorMedia;
use crate::event::DragAcceptance;
use crate::geometry::ResizeEdges;
use crate::root::UiRoot;
use crate::tree::ElementId;
use crate::widgets::ItemSlot;

/// The client enumeration (in the master enum map) naming the cursors.
pub const CURSOR_ENUM_TABLE: u32 = 6;

/// What the pointer is doing, for the cursor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CursorFeedbackKind {
    /// Nothing special.
    #[default]
    Default,
    /// In a combat mode.
    Combat,
    /// The use mode.
    Use,
    /// The examine mode.
    Examine,
    /// Waiting on the server.
    Busy,
    /// Over an editable text.
    Text,
    /// Over (or dragging) a window's move area.
    WindowMove,
    /// On a left or right edge.
    ResizeHorizontal,
    /// On a top or bottom edge.
    ResizeVertical,
    /// On the top-left or bottom-right corner.
    ResizeDiagonalNwse,
    /// On the top-right or bottom-left corner.
    ResizeDiagonalNesw,
    /// Dragging, over nothing that answers.
    Drag,
    /// Dragging over something that takes it.
    DragAccept,
    /// Dragging over something that refuses it.
    DragReject,
    /// Using an item on a target, over no object.
    TargetPending,
    /// Using an item on a target, over one it can be used on.
    TargetValid,
    /// Using an item on a target, over one it cannot.
    TargetInvalid,
}

/// The click mode the cursor shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CursorTargetMode {
    /// Clicks select.
    #[default]
    None,
    /// The object clicked is used.
    Use,
    /// The object clicked is examined.
    Examine,
    /// An item is used on the object clicked.
    UseTarget,
}

/// The global cursors: the ones the game picks from the player's state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum GlobalCursorKind {
    /// The arrow.
    #[default]
    Default,
    /// The arrow over an object.
    DefaultFound,
    /// Melee or missile combat.
    MeleeOrMissile,
    /// Melee or missile combat over an object.
    MeleeOrMissileFound,
    /// Magic combat.
    Magic,
    /// Magic combat over an object.
    MagicFound,
    /// The examine mode.
    Examine,
    /// The examine mode over an object.
    ExamineFound,
    /// The use mode.
    Use,
    /// The use mode over an object.
    UseFound,
    /// Waiting on the server.
    Busy,
    /// Waiting on the server, over an object.
    BusyFound,
    /// Choosing a target, over none.
    TargetPending,
    /// Over a target the item can be used on.
    TargetValid,
    /// Over a target it cannot.
    TargetInvalid,
}

/// A global cursor's entry in the cursor enumeration, and its hot spot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorSpec {
    /// The enumeration value.
    pub enum_id: u32,
    /// Hot spot x, pixels.
    pub hotspot_x: i32,
    /// Hot spot y, pixels.
    pub hotspot_y: i32,
}

/// The enumeration entry of global cursor `kind`.
#[must_use]
pub fn global_cursor(kind: GlobalCursorKind) -> CursorSpec {
    use GlobalCursorKind as G;
    let (enum_id, hotspot) = match kind {
        G::Default => (0x01, 0),
        G::DefaultFound => (0x02, 0),
        G::MeleeOrMissile => (0x03, 0),
        G::MeleeOrMissileFound => (0x04, 0),
        G::Magic => (0x05, 0),
        G::MagicFound => (0x06, 0),
        G::Examine => (0x0A, 0),
        G::ExamineFound => (0x0B, 0),
        G::Use => (0x0C, 14),
        G::UseFound => (0x0D, 14),
        G::Busy => (0x0E, 0),
        G::BusyFound => (0x0F, 0),
        G::TargetPending => (0x27, 14),
        G::TargetValid => (0x28, 14),
        G::TargetInvalid => (0x29, 14),
    };
    CursorSpec {
        enum_id,
        hotspot_x: hotspot,
        hotspot_y: hotspot,
    }
}

/// The cursor art of a window control (the retail layout's move and resize
/// cursors), if `kind` is one.
#[must_use]
pub fn window_control_cursor(kind: CursorFeedbackKind) -> Option<CursorMedia> {
    use CursorFeedbackKind as K;
    let file = match kind {
        K::WindowMove => 0x0600_6119,
        K::ResizeHorizontal => 0x0600_6128,
        K::ResizeVertical => 0x0600_5E66,
        K::ResizeDiagonalNwse => 0x0600_6126,
        K::ResizeDiagonalNesw => 0x0600_6127,
        _ => return None,
    };
    Some(CursorMedia {
        file,
        hotspot_x: 16,
        hotspot_y: 16,
    })
}

/// What the cursor shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CursorFeedback {
    /// What the pointer is doing.
    pub kind: CursorFeedbackKind,
    /// The widget layer's cursor (an element's or a window control's);
    /// `None` shows the global cursor.
    pub cursor: Option<CursorMedia>,
    /// The global cursor.
    pub global: GlobalCursorKind,
}

/// The facts the cursor is decided from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CursorSnapshot {
    /// A drag is in the air.
    pub dragging: bool,
    /// What the item cell under the pointer says to the drag.
    pub drag_accept: DragAcceptance,
    /// The edges of the window being resized.
    pub active_resize_edges: ResizeEdges,
    /// The edges a press would resize.
    pub hover_resize_edges: ResizeEdges,
    /// A window is being moved.
    pub window_move_active: bool,
    /// A press would move a window.
    pub hover_window_move: bool,
    /// The pointer is over the UI.
    pub hover_ui: bool,
    /// The pointer is over an editable text.
    pub hover_text_edit: bool,
    /// The object under the pointer (0: none).
    pub hover_target: u32,
    /// Whether the item in target mode can be used on it.
    pub hover_target_compatible: Option<bool>,
    /// Requests and questions in flight.
    pub busy_count: u32,
    /// The click mode.
    pub target_mode: CursorTargetMode,
    /// The combat mode.
    pub combat_mode: CombatMode,
}

/// What the client tells the cursor each frame besides the UI.
pub struct CursorFacts<'a> {
    /// The click mode.
    pub target_mode: CursorTargetMode,
    /// Requests and questions in flight.
    pub busy_count: u32,
    /// The combat mode.
    pub combat_mode: CombatMode,
    /// The object under the pointer in the world (0: none).
    pub world_target: u32,
    /// Whether the item in target mode can be used on an object.
    pub target_compatible: &'a dyn Fn(u32) -> bool,
}

impl std::fmt::Debug for CursorFacts<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CursorFacts")
            .field("target_mode", &self.target_mode)
            .field("busy_count", &self.busy_count)
            .finish_non_exhaustive()
    }
}

/// Decides the cursor.
#[derive(Debug, Default)]
pub struct CursorFeedbackController {
    current: CursorFeedback,
}

impl CursorFeedbackController {
    /// A controller showing the default cursor.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The cursor as last decided.
    #[must_use]
    pub fn current(&self) -> CursorFeedback {
        self.current
    }

    /// Decide the cursor from the UI under the pointer and `facts`.
    pub fn update(&mut self, ui: &mut UiRoot, facts: &CursorFacts<'_>) -> CursorFeedback {
        let (x, y) = ui.mouse();
        let hover = ui.pick(x, y);
        let slot = hover.and_then(|h| hovered_item_slot(ui, h));
        let hover_target = match slot {
            Some(s) => ui.widget::<ItemSlot>(s).map_or(0, |w| w.object_id),
            None => hover
                .and_then(|h| represented_object(ui, h))
                .unwrap_or(facts.world_target),
        };
        let hover_target_compatible = (facts.target_mode == CursorTargetMode::UseTarget
            && hover_target != 0)
            .then(|| (facts.target_compatible)(hover_target));
        let own_edges = |ui: &UiRoot, id: Option<ElementId>| {
            id.and_then(|id| ui.widget_dyn(id))
                .and_then(|w| w.resize_cursor_edges())
                .unwrap_or(ResizeEdges::NONE)
        };
        let active_resize_edges = ui.active_resize_edges() | own_edges(ui, ui.captured());
        let hover_resize_edges = ui.hover_resize_edges() | own_edges(ui, hover);
        let snapshot = CursorSnapshot {
            dragging: ui.drag_payload().is_some(),
            drag_accept: slot
                .and_then(|s| ui.widget::<ItemSlot>(s))
                .map_or(DragAcceptance::None, ItemSlot::drag_acceptance),
            active_resize_edges,
            hover_resize_edges,
            window_move_active: ui.is_window_move_active(),
            hover_window_move: ui.hover_window_move(),
            hover_ui: hover.is_some(),
            hover_text_edit: hover
                .and_then(|h| ui.element(h))
                .is_some_and(|e| e.is_edit_control),
            hover_target,
            hover_target_compatible,
            busy_count: facts.busy_count,
            target_mode: facts.target_mode,
            combat_mode: facts.combat_mode,
        };
        let kind = resolve_kind(&snapshot);
        let authored = authored_cursor(ui, ui.captured(), hover);
        self.current = CursorFeedback {
            kind,
            cursor: effective_cursor(kind, &snapshot, authored),
            global: resolve_global(&snapshot),
        };
        self.current
    }

    /// Decide the cursor from `snapshot` alone (no element cursor).
    pub fn resolve(&mut self, snapshot: &CursorSnapshot) -> CursorFeedback {
        let kind = resolve_kind(snapshot);
        self.current = CursorFeedback {
            kind,
            cursor: effective_cursor(kind, snapshot, None),
            global: resolve_global(snapshot),
        };
        self.current
    }
}

/// The compatibility of the hovered target: the one given, else false.
fn compatible(snapshot: &CursorSnapshot) -> bool {
    snapshot.hover_target_compatible.unwrap_or(false)
}

fn resolve_kind(s: &CursorSnapshot) -> CursorFeedbackKind {
    use CursorFeedbackKind as K;
    if s.dragging {
        return match s.drag_accept {
            DragAcceptance::Accept => K::DragAccept,
            DragAcceptance::Reject => K::DragReject,
            DragAcceptance::None => K::Drag,
        };
    }
    let edges = if s.active_resize_edges == ResizeEdges::NONE {
        s.hover_resize_edges
    } else {
        s.active_resize_edges
    };
    if edges != ResizeEdges::NONE {
        return kind_for_resize(edges);
    }
    if s.window_move_active {
        return K::WindowMove;
    }
    if s.target_mode == CursorTargetMode::UseTarget {
        return if s.hover_target == 0 {
            K::TargetPending
        } else if compatible(s) {
            K::TargetValid
        } else {
            K::TargetInvalid
        };
    }
    if s.busy_count > 0 {
        return K::Busy;
    }
    match s.target_mode {
        CursorTargetMode::Use => return K::Use,
        CursorTargetMode::Examine => return K::Examine,
        _ => {}
    }
    if s.hover_window_move {
        return K::WindowMove;
    }
    if s.hover_text_edit {
        return K::Text;
    }
    if in_combat(s.combat_mode) {
        return K::Combat;
    }
    K::Default
}

fn in_combat(mode: CombatMode) -> bool {
    mode == CombatMode::MELEE || mode == CombatMode::MISSILE || mode == CombatMode::MAGIC
}

fn resolve_global(s: &CursorSnapshot) -> GlobalCursorKind {
    use GlobalCursorKind as G;
    let found = s.hover_target != 0;
    let pick = |plain, over| if found { over } else { plain };
    if s.busy_count > 0 {
        return pick(G::Busy, G::BusyFound);
    }
    match s.target_mode {
        CursorTargetMode::Use => return pick(G::Use, G::UseFound),
        CursorTargetMode::Examine => return pick(G::Examine, G::ExamineFound),
        CursorTargetMode::UseTarget => {
            return if !found {
                G::TargetPending
            } else if compatible(s) {
                G::TargetValid
            } else {
                G::TargetInvalid
            };
        }
        CursorTargetMode::None => {}
    }
    if s.combat_mode == CombatMode::MELEE || s.combat_mode == CombatMode::MISSILE {
        pick(G::MeleeOrMissile, G::MeleeOrMissileFound)
    } else if s.combat_mode == CombatMode::MAGIC {
        pick(G::Magic, G::MagicFound)
    } else {
        pick(G::Default, G::DefaultFound)
    }
}

fn kind_for_resize(edges: ResizeEdges) -> CursorFeedbackKind {
    use CursorFeedbackKind as K;
    let horizontal = edges.intersects(ResizeEdges::LEFT | ResizeEdges::RIGHT);
    let vertical = edges.intersects(ResizeEdges::TOP | ResizeEdges::BOTTOM);
    if horizontal && vertical {
        let nwse = edges.contains(ResizeEdges::LEFT | ResizeEdges::TOP)
            || edges.contains(ResizeEdges::RIGHT | ResizeEdges::BOTTOM);
        return if nwse {
            K::ResizeDiagonalNwse
        } else {
            K::ResizeDiagonalNesw
        };
    }
    if horizontal {
        K::ResizeHorizontal
    } else if vertical {
        K::ResizeVertical
    } else {
        K::Default
    }
}

/// The captured element's authored cursor, else the hovered one's; a
/// window's move handle shows none while the UI is locked.
fn authored_cursor(
    ui: &UiRoot,
    captured: Option<ElementId>,
    hover: Option<ElementId>,
) -> Option<CursorMedia> {
    let of = |id: Option<ElementId>| {
        let id = id?;
        let e = ui.element(id)?;
        if ui.ui_locked() && e.window_move_handle {
            return None;
        }
        ui.active_cursor(id).filter(CursorMedia::is_valid)
    };
    of(captured).or_else(|| of(hover))
}

/// The window control's cursor while it owns the pointer, else the
/// element's authored one, else the control's for `kind`.
fn effective_cursor(
    kind: CursorFeedbackKind,
    s: &CursorSnapshot,
    authored: Option<CursorMedia>,
) -> Option<CursorMedia> {
    let control_owns = s.active_resize_edges != ResizeEdges::NONE
        || s.hover_resize_edges != ResizeEdges::NONE
        || s.window_move_active;
    if control_owns && let Some(c) = window_control_cursor(kind) {
        return Some(c);
    }
    authored.or_else(|| window_control_cursor(kind))
}

fn hovered_item_slot(ui: &UiRoot, from: ElementId) -> Option<ElementId> {
    let mut at = Some(from);
    while let Some(e) = at {
        if ui.widget::<ItemSlot>(e).is_some() {
            return Some(e);
        }
        at = ui.parent(e);
    }
    None
}

fn represented_object(ui: &UiRoot, from: ElementId) -> Option<u32> {
    let mut at = Some(from);
    while let Some(e) = at {
        let guid = ui.widget_dyn(e).map_or(0, |w| w.represented_object());
        if guid != 0 {
            return Some(guid);
        }
        at = ui.parent(e);
    }
    None
}

/// Which cursor layers to set when the cursor changes: the global one
/// when it changed (or first), then the widget layer's when that changed
/// (its own cursor, or the global one again when it has none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorLayer {
    /// Set the global cursor.
    Global,
    /// Set the widget layer's cursor.
    Widget,
}

/// The layers to set going from the previous cursor to the current one;
/// `previous` is `None` before the first.
#[must_use]
pub fn plan_application(
    previous: Option<(GlobalCursorKind, Option<CursorMedia>)>,
    current_global: GlobalCursorKind,
    current_widget: Option<CursorMedia>,
) -> Vec<CursorLayer> {
    let global_changed = previous.is_none_or(|(g, _)| g != current_global);
    let widget_changed = previous.is_none_or(|(_, w)| w != current_widget);
    let mut layers = Vec::with_capacity(2);
    if global_changed {
        layers.push(CursorLayer::Global);
    }
    if widget_changed {
        let layer = if current_widget.is_some() {
            CursorLayer::Widget
        } else {
            CursorLayer::Global
        };
        if layers.last() != Some(&layer) {
            layers.push(layer);
        }
    }
    layers
}

/// Make the key colour of opaque cursor art transparent: retail cursor
/// surfaces are fully opaque, pure white standing for "nothing here" (as
/// the item icons). Art that already carries transparency is left alone.
pub fn knock_out_key_color(rgba: &mut [u8]) {
    if rgba.chunks_exact(4).any(|p| p[3] != 255) {
        return;
    }
    for p in rgba.chunks_exact_mut(4) {
        if p[0] == 255 && p[1] == 255 && p[2] == 255 {
            p[3] = 0;
        }
    }
}

/// The render surface of global cursor `kind` (through the master enum
/// map's cursor table), with its hot spot; `None` when the dats lack it.
#[must_use]
pub fn resolve_global_cursor(
    dats: &ac_dat::DatCollection,
    kind: GlobalCursorKind,
) -> Option<CursorMedia> {
    let spec = global_cursor(kind);
    let table = crate::panels::appraisal::client_enum_map(dats, CURSOR_ENUM_TABLE)?;
    let file = table.client_id(spec.enum_id)?;
    (file != 0).then_some(CursorMedia {
        file,
        hotspot_x: spec.hotspot_x,
        hotspot_y: spec.hotspot_y,
    })
}

/// How the window cursor is drawn: the game's own art, or the player's
/// chosen size and colour (Options, Configuration, Interface).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorAppearance {
    /// Size, percent of the game's own cursor art (100 keeps its size).
    pub size_percent: i32,
    /// Colour; [`CursorColor::Default`] keeps the game's own cursor art.
    pub color: CursorColor,
}

impl Default for CursorAppearance {
    fn default() -> Self {
        Self {
            size_percent: ac_host::settings::CURSOR_SIZE_DEFAULT_PERCENT,
            color: CursorColor::Default,
        }
    }
}

impl CursorAppearance {
    /// The appearance `display` asks for.
    #[must_use]
    pub fn from_display(display: &ac_host::settings::DisplaySettings) -> Self {
        Self {
            size_percent: display.cursor_size_percent,
            color: display.cursor_color,
        }
    }
}

/// A cursor image ready for the window: RGBA pixels, their size and the hot
/// spot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorImage {
    /// RGBA pixels, `width * height` of them.
    pub rgba: Vec<u8>,
    /// Width, pixels.
    pub width: u32,
    /// Height, pixels.
    pub height: u32,
    /// Hot spot x, pixels.
    pub hotspot_x: i32,
    /// Hot spot y, pixels.
    pub hotspot_y: i32,
}

/// Prepare decoded cursor `rgba` (a `width` x `height` surface with its hot
/// spot) as `appearance` draws it: the retail key colour is knocked out,
/// the visible pixels take shades of the chosen colour (unless
/// [`CursorColor::Default`]), and the image and its hot spot scale to the
/// chosen size with whole pixels repeated (nearest neighbour). `None` when
/// the pixels do not match the size.
#[must_use]
pub fn prepare_cursor(
    mut rgba: Vec<u8>,
    width: u32,
    height: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    appearance: CursorAppearance,
) -> Option<CursorImage> {
    let pixels = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?;
    if width == 0 || height == 0 || rgba.len() != pixels.checked_mul(4)? {
        return None;
    }
    knock_out_key_color(&mut rgba);
    if let Some(rgb) = appearance.color.rgb() {
        for pixel in rgba.chunks_exact_mut(4) {
            if pixel[3] != 0 {
                let shade = tint([pixel[0], pixel[1], pixel[2]], rgb);
                pixel[..3].copy_from_slice(&shade);
            }
        }
    }
    let percent = ac_host::settings::cursor_size_percent(appearance.size_percent);
    let (rgba, new_width, new_height) = if percent == 100 {
        (rgba, width, height)
    } else {
        let scale = u64::try_from(percent).ok()?;
        let scaled = |size: u32| -> Option<u32> {
            let size = (u64::from(size) * scale + 50) / 100;
            u32::try_from(size.max(1)).ok()
        };
        let new_width = scaled(width)?;
        let new_height = scaled(height)?;
        let count = usize::try_from(new_width)
            .ok()?
            .checked_mul(usize::try_from(new_height).ok()?)?;
        let mut out = Vec::with_capacity(count.checked_mul(4)?);
        for y in 0..new_height {
            let source_y = u64::from(y) * u64::from(height) / u64::from(new_height);
            for x in 0..new_width {
                let source_x = u64::from(x) * u64::from(width) / u64::from(new_width);
                let at = usize::try_from(source_y * u64::from(width) + source_x).ok()? * 4;
                out.extend_from_slice(&rgba[at..at + 4]);
            }
        }
        (out, new_width, new_height)
    };
    Some(CursorImage {
        rgba,
        width: new_width,
        height: new_height,
        hotspot_x: scaled_hotspot(hotspot_x, width, new_width),
        hotspot_y: scaled_hotspot(hotspot_y, height, new_height),
    })
}

/// `pixel` as a shade of `color`, as bright as its strongest channel makes
/// it and half again. Black stays black, so the outline, the bright edge
/// over an object and the crossed-out target all still show; the lift keeps
/// the arrow's darker body easy to find.
fn tint(pixel: [u8; 3], color: [u8; 3]) -> [u8; 3] {
    let strongest = u16::from(pixel.into_iter().max().unwrap_or(0));
    let brightness = (strongest * 3 / 2).min(255);
    color.map(|channel| u8::try_from(u16::from(channel) * brightness / 255).unwrap_or(u8::MAX))
}

fn scaled_hotspot(value: i32, from: u32, to: u32) -> i32 {
    if from == 0 || to == 0 {
        return 0;
    }
    let scaled = (i64::from(value.max(0)) * i64::from(to) + i64::from(from) / 2) / i64::from(from);
    let max = i32::try_from(to - 1).unwrap_or(i32::MAX);
    i32::try_from(scaled).unwrap_or(i32::MAX).clamp(0, max)
}
