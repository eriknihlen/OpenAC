//! Portal space against the retail dats: the tunnel's Setup and animation
//! resolve through the client enum maps to the ids OpenAC pins, the
//! animation is long enough for the exit window, and the tunnel plays (its
//! one sound hook fires, its parts stay finite). Ignored by default;
//! `scripts/check.*` runs them when the dats are present.

use std::path::PathBuf;
use std::sync::Arc;

use ac_core::sky::DotNetRandom;
use ac_dat::objects::{Animation, HookData};
use ac_render::animation::source::{AnimationSource, ContentAnimationSource};
use ac_render::content::Content;
use ac_render::portal_space::sequencer::TUNNEL_END_FRAME;
use ac_render::portal_space::tunnel::{
    ANIMATION_CLIENT_ENUM, CLIENT_ENUM_CATEGORY, PortalTunnel, SETUP_CLIENT_ENUM,
    resolve_client_enum,
};

fn content() -> Arc<Content> {
    let dir = std::env::var_os("OPENAC_DAT_DIR")
        .map(PathBuf::from)
        .or_else(ac_dat::default_dat_dir)
        .expect("no dat directory: set OPENAC_DAT_DIR");
    Arc::new(Content::open(&dir).expect("open the retail dats"))
}

#[test]
#[ignore = "needs the retail dat files"]
fn the_tunnel_setup_and_animation_resolve_to_the_retail_ids() {
    // OpenAC PortalTunnelAssetTests.InstalledDat_ResolvesRetailPortalSetupAndAnimation.
    let content = content();
    let dats = content.dats.uncached();
    let setup_id = resolve_client_enum(dats, SETUP_CLIENT_ENUM, CLIENT_ENUM_CATEGORY);
    let animation_id = resolve_client_enum(dats, ANIMATION_CLIENT_ENUM, CLIENT_ENUM_CATEGORY);
    assert_eq!(setup_id, 0x0200_0306);
    assert_eq!(animation_id, 0x0300_05AC);
    let source = ContentAnimationSource::new(Arc::clone(&content));
    let setup = source.setup(setup_id).expect("the tunnel's Setup");
    let animation = dats
        .get::<Animation>(animation_id)
        .unwrap()
        .expect("the tunnel's animation");
    assert!(!setup.parts.is_empty());
    assert!(setup.parts.iter().all(|part| part >> 24 == 0x01));
    assert_eq!(setup.default_animation, 0);
    assert_eq!(setup.default_script, 0);
    assert_eq!(setup.default_script_table, 0);
    // Frames 0 to 119: the session's portal clock, which has no tunnel to
    // play, loops over the same frames.
    assert_eq!(animation.part_frames.len(), TUNNEL_END_FRAME as usize);
    let hooks: Vec<_> = animation
        .part_frames
        .iter()
        .flat_map(|f| &f.hooks)
        .collect();
    assert_eq!(hooks.len(), 1);
    assert!(matches!(hooks[0].data, HookData::SoundTweaked { .. }));
}

#[test]
#[ignore = "needs the retail dat files"]
fn the_tunnel_plays_its_animation_and_its_sound() {
    let content = content();
    let dats = content.dats.uncached();
    let setup_id = resolve_client_enum(dats, SETUP_CLIENT_ENUM, CLIENT_ENUM_CATEGORY);
    let animation_id = resolve_client_enum(dats, ANIMATION_CLIENT_ENUM, CLIENT_ENUM_CATEGORY);
    let source = ContentAnimationSource::new(Arc::clone(&content));
    let setup = source.setup(setup_id).unwrap();
    let mut tunnel = PortalTunnel::new(
        setup_id,
        setup,
        animation_id,
        source.animations(),
        DotNetRandom::new(1),
    );
    tunnel.enter();
    assert!(tunnel.is_visible());
    // Three and a half seconds at 60 frames per second: 140 frames of the
    // animation from frame 1, so it reaches its end and loops.
    let mut sounds = 0;
    let mut turns = 0;
    let mut highest = 0;
    let mut played = 0.0_f64;
    for _ in 0..210 {
        let (hooks, new_turn) = tunnel.tick(1.0 / 60.0);
        played += f64::from(1.0_f32 / 60.0);
        // The session's clock works out the same frame from the time (to
        // the rounding of the summed steps, either way round the loop).
        let worked_out = ac_runtime::world::portal_timing::tunnel_animation_frame(played);
        let apart =
            (tunnel.current_animation_frame() - worked_out).rem_euclid(TUNNEL_END_FRAME - 1);
        assert!(
            apart <= 1 || apart == TUNNEL_END_FRAME - 2,
            "{played}: {} against {worked_out}",
            tunnel.current_animation_frame()
        );
        sounds += hooks
            .iter()
            .filter(|h| matches!(h.data, HookData::SoundTweaked { .. }))
            .count();
        turns += usize::from(new_turn);
        highest = highest.max(tunnel.current_animation_frame());
        assert_eq!(tunnel.poses().len(), tunnel.setup().parts.len());
        assert!(
            tunnel
                .poses()
                .iter()
                .all(|p| p.visual.is_finite() && p.rigid.is_finite())
        );
    }
    // Frames 0 to 119: the last one was reached.
    assert_eq!(highest, TUNNEL_END_FRAME - 1);
    assert!(sounds >= 1, "the tunnel's sound hook never fired");
    // A camera turn lasts 0.6 to 1.8 s: at least two began.
    assert!(turns >= 2, "{turns}");
    tunnel.exit();
    assert!(!tunnel.is_visible());
}

/// A session no window holds times its arrival on its own portal clock:
/// for the same moment the destination is ready, it ends portal space on
/// the same frame as a window playing the retail tunnel, whether the
/// destination is ready at once, after the exit window has gone by, or
/// late.
#[test]
#[ignore = "needs the retail dat files"]
fn the_sessions_portal_clock_ends_portal_space_when_a_window_does() {
    use ac_render::portal_space::{PortalCue, PortalSpace, view_plane};
    use ac_render::reveal::ReadinessSnapshot;
    use ac_runtime::world::portal_timing::{PortalClock, TeleportEntryKind};
    use ac_runtime::world::transit::PortalSpaceEvent;
    use std::time::Duration;

    const CELL: u32 = 0xA9B4_0031;
    let content = content();
    let dats = content.dats.uncached();
    let setup_id = resolve_client_enum(dats, SETUP_CLIENT_ENUM, CLIENT_ENUM_CATEGORY);
    let animation_id = resolve_client_enum(dats, ANIMATION_CLIENT_ENUM, CLIENT_ENUM_CATEGORY);
    let source = ContentAnimationSource::new(Arc::clone(&content));
    let projection = view_plane::perspective(1.0, 16.0 / 9.0, 0.1, 5000.0);
    let readiness = |loaded: bool| ReadinessSnapshot {
        destination_cell: CELL,
        is_indoor: false,
        is_unhydratable: false,
        required_render_radius: 4,
        required_near_radius: 2,
        render_ready: loaded,
        composites_ready: loaded,
        collision_ready: loaded,
    };
    for ready_after in [0.0_f32, 0.2, 1.9, 3.0, 6.5] {
        let mut tunnel = PortalTunnel::new(
            setup_id,
            source.setup(setup_id).unwrap(),
            animation_id,
            source.animations(),
            DotNetRandom::new(1),
        );
        let mut window = PortalSpace::new();
        window.on_event(
            PortalSpaceEvent::Entered {
                teleport_sequence: 1,
            },
            &projection,
        );
        window.on_event(
            PortalSpaceEvent::Destination {
                generation: 1,
                teleport_sequence: 1,
                destination_cell: CELL,
            },
            &projection,
        );
        let mut clock = PortalClock::new();
        clock.begin(TeleportEntryKind::Portal, Duration::ZERO);
        let step = 1.0_f32 / 60.0;
        let (mut window_end, mut clock_end) = (None, None);
        for frame in 1..=(20 * 60) {
            let now = frame as f32 * step;
            let loaded = now >= ready_after;
            if window_end.is_none() {
                let cues = window.tick(step, readiness(loaded), Some(&mut tunnel));
                if cues
                    .iter()
                    .any(|cue| matches!(cue, PortalCue::DestinationShown(_)))
                {
                    window_end = Some(now);
                }
            }
            if clock_end.is_none() {
                if loaded {
                    clock.set_ready();
                }
                if clock.advance(Duration::from_secs_f32(now)) {
                    clock_end = Some(now);
                }
            }
        }
        let (window_end, clock_end) = (window_end.unwrap(), clock_end.unwrap());
        println!(
            "ready after {ready_after} s: the window at {window_end} s, the clock at {clock_end} s"
        );
        assert!(
            (window_end - clock_end).abs() <= step * 1.5,
            "ready after {ready_after} s: the window ended at {window_end} s, the clock at {clock_end} s"
        );
    }
}
