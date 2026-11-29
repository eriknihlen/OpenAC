//! The timing of portal space. It lives with the session
//! ([`ac_runtime::world::portal_timing`]), which runs the same timing
//! without a window; the window drives it with its tunnel's own frame.

pub use ac_runtime::world::portal_timing::{
    EXIT_WINDOW_HIGH, EXIT_WINDOW_LOW, FADE_TIME, LAST_VISIBLE_OUTGOING_ANIMATION_LEVEL,
    MAX_CONTINUE, MIN_CONTINUE, TUNNEL_END_FRAME, TUNNEL_FIRST_FRAME, TUNNEL_FRAMES_PER_SECOND,
    TeleportAnimEvent, TeleportAnimSequencer, TeleportAnimSnapshot, TeleportAnimState,
    TeleportEntryKind, retail_animation_level,
};
