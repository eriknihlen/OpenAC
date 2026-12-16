//! A portal arrival in a session no window holds waits for its
//! destination's collision, as OpenAC's headless host waits for its
//! collision neighbourhood, and then for the portal space a window would
//! show to end: a plugin sees portal space meanwhile. Cases
//! from OpenAC `HeadlessSessionHostTests`
//! (`HeadlessPortalPrepareDestinationParksThenCommitsOnCollisionGenerationWake`,
//! `WorldProjectionHydratesCanonicalMovementAndTeleportState`) and
//! `RuntimeLiveEntitySessionControllerTests`
//! (`DirectSinkRetiresAPortalRevealReplacedWhileItWaitsForItsDestination`,
//! `DirectSinkEndsAWaitingPortalRevealAtTheSessionResetEdge`), run against
//! the retail dats. These tests need the dats: set `OPENAC_DAT_DIR` or
//! install them under `Documents\Asheron's Call`; run with
//! `cargo test -- --include-ignored`.

use ac_physics::movement::PlayerState;
use ac_physics::{CollisionWorld, PhysicsEngine};
use ac_plugin::abi::{Wire, calls};
use ac_plugin::{Caller, SessionApi};
use ac_proto::{Inbound, Position, Quaternion, Vector3, build_login_complete};
use glam::Vec3;

use super::PluginBinding;
use super::tests::with_binding;
use crate::navigation::walk_tests::{PLAYER, Session, content};
use crate::world::transit::PortalSnapshot;

/// Yaraq, far from Holtburg: none of its collision is loaded.
const FAR: u32 = 0x7D64_FFFF;
/// Another far landblock (Rithwic).
const OTHER_FAR: u32 = 0xC98C_FFFF;

fn call_as<C: ac_plugin::abi::Call>(
    binding: &mut PluginBinding<'_>,
    request: &C::Request,
) -> C::Reply {
    let bytes = binding
        .call(
            Caller {
                plugin_id: "a",
                api_version: ac_plugin::abi::API_CURRENT,
            },
            C::IMPORT,
            &request.to_bytes(),
        )
        .expect("a well-formed request");
    C::Reply::from_bytes(&bytes).expect("a well-formed reply")
}

/// What a plugin reads now: whether the character is in portal space.
fn plugin_sees_portal_space(session: &mut Session) -> bool {
    let Session { state, outbox, .. } = session;
    with_binding(state, outbox, |b| {
        call_as::<calls::NavigationSnapshot>(b, &()).is_portal_space
    })
}

/// The cell holding landblock-local `(x, y)` and the ground there.
fn spot(landblock: u32, x: f32, y: f32) -> Position {
    let content = content();
    let mut engine = PhysicsEngine::new();
    engine.attach_world(CollisionWorld::new());
    ac_physics::content::publish_landblock(
        &mut engine,
        content.dats(),
        content.height_table(),
        landblock,
        Vec3::ZERO,
    )
    .unwrap();
    let z = engine.sample_terrain_z(x, y).unwrap();
    Position {
        cell_id: (landblock & 0xFFFF_0000) | (1 + (x / 24.0) as u32 * 8 + (y / 24.0) as u32),
        origin: Vector3 { x, y, z },
        orientation: Quaternion::IDENTITY,
    }
}

/// The server's teleport start and the destination it sends with it.
fn teleport(session: &mut Session, sequence: u16, to: Position) {
    let clocks = session.clocks();
    let start = Inbound::PlayerTeleport(ac_proto::PlayerTeleport {
        teleport_sequence: sequence,
    });
    session
        .state
        .apply(&start, &mut session.outbox, true, clocks);
    let position = Inbound::UpdatePosition(ac_proto::UpdatePosition {
        guid: PLAYER,
        flags: 0,
        position: to,
        velocity: None,
        placement_id: None,
        instance_sequence: 1,
        position_sequence: 1 + sequence,
        teleport_sequence: sequence,
        force_position_sequence: 0,
    });
    session
        .state
        .apply(&position, &mut session.outbox, true, clocks);
}

/// Sends the character to another place of the landblock it stands in.
pub(super) fn teleport_nearby(session: &mut Session, x: f32, y: f32) {
    teleport(session, 1, spot(0xA9B4_FFFF, x, y));
}

/// Runs the session until the character is out of portal space.
pub(super) fn come_out(session: &mut Session) {
    for _ in 0..(10 * 60) {
        pass(session);
        if session.state.transit.snapshot().completed {
            return;
        }
    }
    panic!("still in portal space");
}

/// How many login completes went out since the last call.
fn login_completes(session: &mut Session) -> usize {
    session
        .outbox
        .drain()
        .filter(|o| o.body == build_login_complete())
        .count()
}

/// One pass after the network: the movement step, the owners' tick (the
/// held arrival's retry), and what goes out.
fn pass(session: &mut Session) -> usize {
    session.now += std::time::Duration::from_micros(16_667);
    let clocks = session.clocks();
    session
        .state
        .advance_movement(&mut session.outbox, true, clocks);
    session.state.tick(&mut session.outbox, true, clocks);
    session.events.extend(session.state.drain_host_events());
    login_completes(session)
}

fn state(session: &Session) -> PlayerState {
    session.state.movement.controller().unwrap().state
}

fn active(portal: PortalSnapshot) -> bool {
    portal.generation != 0 && !portal.completed && !portal.cancelled
}

/// OpenAC `HeadlessPortalPrepareDestinationParksThenCommitsOnCollisionGenerationWake`:
/// the destination's collision is not loaded, so the arrival parks in
/// portal space (no login complete), and a plugin sees portal space on
/// its ticks; the destination's square loads over the passes, the centre
/// first, and once it is in the player is placed there; it leaves portal
/// space and the server hears login complete when the portal space a
/// window would show is over.
#[test]
#[ignore = "needs the retail dat files"]
fn a_teleport_to_an_unloaded_landblock_holds_portal_space_until_its_collision_is_loaded() {
    let mut session = Session::at(60.0, 150.0);
    login_completes(&mut session);
    let to = spot(FAR, 100.0, 100.0);
    teleport(&mut session, 1, to);

    assert_eq!(
        login_completes(&mut session),
        0,
        "parked: no login complete"
    );
    assert!(active(session.state.transit.snapshot()));
    assert_eq!(state(&session), PlayerState::PortalSpace);
    assert!(session.state.movement.residency().is_recentring());
    assert!(plugin_sees_portal_space(&mut session));
    // The network pass loaded the destination's centre first.
    let resident: Vec<u32> = session.state.movement.residency().resident().collect();
    assert_eq!(resident, [FAR]);

    let mut held_passes = 0;
    let mut placed_after = None;
    let mut sent = 0;
    for _ in 0..(10 * 60) {
        sent = pass(&mut session);
        if session.state.transit.snapshot().completed {
            break;
        }
        held_passes += 1;
        if placed_after.is_none() && !session.state.movement.residency().is_recentring() {
            placed_after = Some(held_passes);
        }
        assert!(plugin_sees_portal_space(&mut session), "pass {held_passes}");
        assert_eq!(state(&session), PlayerState::PortalSpace);
        assert_eq!(sent, 0);
    }
    println!("placed after {placed_after:?} passes, held for {held_passes} passes");
    assert!(
        placed_after.is_some_and(|passes| passes < 20),
        "the collision loads over a few passes"
    );
    // About 6.6 s at 60 passes a second.
    assert!((390..=405).contains(&held_passes), "{held_passes}");
    let portal = session.state.transit.snapshot();
    assert!(portal.completed && portal.materialized && !portal.cancelled);
    assert_eq!(portal.readiness.destination_cell, to.cell_id);
    assert_eq!(sent, 1, "login complete once, at the arrival");
    assert!(!session.state.transit.is_teleport_active());
    assert!(!plugin_sees_portal_space(&mut session));

    let residency = session.state.movement.residency();
    assert!(!residency.is_recentring());
    assert_eq!(residency.frame_center(), Some(FAR));
    assert_eq!(residency.resident().count(), 9);
    let controller = session.state.movement.controller().unwrap();
    assert_eq!(controller.state, PlayerState::InWorld);
    assert_eq!(controller.cell_id() & 0xFFFF_0000, FAR & 0xFFFF_0000);
    let placed = controller.current_cell_position().frame.origin;
    assert!((placed.x - 100.0).abs() < 0.05 && (placed.y - 100.0).abs() < 0.05);

    // It walks on the new collision.
    for _ in 0..3 {
        assert_eq!(pass(&mut session), 0);
    }
    assert_eq!(state(&session), PlayerState::InWorld);
}

/// What went out since the last call, by its game action (0 for anything
/// else).
fn sent_actions(session: &mut Session) -> Vec<u32> {
    session
        .outbox
        .drain()
        .map(|o| {
            let word = |at: usize| {
                o.body
                    .get(at..at + 4)
                    .map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
            };
            if word(0) == 0xF7B1 { word(8) } else { 0 }
        })
        .collect()
}

const LOGIN_COMPLETE: u32 = 0x00A1;
const MOVE_TO_STATE: u32 = 0xF61C;
const AUTONOMOUS_POSITION: u32 = 0xF753;

/// The recall's passes at 60 a second from its start until login
/// complete: each action sent, with the seconds since the start. With a
/// `window` attached, it answers that it has shown the destination
/// `window` seconds after the start.
fn recall(window: Option<f32>) -> Vec<(f32, u32)> {
    let mut session = Session::at(60.0, 150.0);
    let _ = sent_actions(&mut session);
    if window.is_some() {
        session.state.set_window_attached(true, &mut session.outbox);
    }
    let started = session.now;
    teleport(&mut session, 1, spot(FAR, 100.0, 100.0));
    let mut sent: Vec<(f32, u32)> = sent_actions(&mut session)
        .into_iter()
        .map(|a| (0.0, a))
        .collect();
    while !sent.iter().any(|(_, a)| *a == LOGIN_COMPLETE) {
        session.now += std::time::Duration::from_micros(16_667);
        let at = (session.now - started).as_secs_f32();
        assert!(at < 10.0, "no login complete in ten seconds: {sent:?}");
        let clocks = session.clocks();
        if let Some(shown) = window
            && at >= shown
            && let Some(crate::world::transit::PortalSpaceEvent::Destination {
                generation,
                teleport_sequence,
                destination_cell,
            }) = session.state.held_arrival()
        {
            session.state.command(
                crate::session::SessionCommand::DestinationShown(
                    crate::world::transit::DestinationShown {
                        teleport_sequence,
                        readiness: crate::world::transit::DestinationReadiness::immediate(
                            generation,
                            destination_cell,
                        ),
                    },
                ),
                &mut session.outbox,
                true,
                clocks,
            );
        }
        session
            .state
            .advance_movement(&mut session.outbox, true, clocks);
        session.state.tick(&mut session.outbox, true, clocks);
        sent.extend(sent_actions(&mut session).into_iter().map(|a| (at, a)));
    }
    sent
}

/// A recall in a session without a window: the server hears login
/// complete when a window's portal space would have ended (about 6.6 s
/// after the start for a destination ready at once), not as soon as the
/// destination's collision is in, and meanwhile what a session with a
/// window sends: the placement's position when the player is placed, then
/// nothing while the body waits in portal space; the placement's movement
/// event goes as the arrival completes, just before login complete, never
/// from portal space.
#[test]
#[ignore = "needs the retail dat files"]
fn a_recall_without_a_window_tells_the_server_what_a_window_does_when_it_does() {
    let windowless = recall(None);
    println!("without a window: {windowless:?}");
    let (arrived, last) = *windowless.last().unwrap();
    assert_eq!(last, LOGIN_COMPLETE);
    assert!((6.55..=6.75).contains(&arrived), "{windowless:?}");
    // A window that shows the destination when the session's own clock
    // ended it.
    let windowed = recall(Some(arrived));
    println!("with a window: {windowed:?}");
    assert_eq!(*windowed.last().unwrap(), (arrived, LOGIN_COMPLETE));
    for sent in [&windowless, &windowed] {
        let (in_portal_space, arrival) = sent.split_at(sent.len() - 2);
        // The window loads the destination's collision at once, the
        // session without one over a few passes (the body waits at the
        // destination meanwhile, and its position names it).
        assert!(
            in_portal_space
                .iter()
                .all(|(at, a)| *at < 0.5 && *a == AUTONOMOUS_POSITION),
            "only the placement's position goes out in portal space: {sent:?}"
        );
        assert_eq!(
            arrival,
            [(arrived, MOVE_TO_STATE), (arrived, LOGIN_COMPLETE)],
            "the placement's movement event goes with the arrival: {sent:?}"
        );
    }
}

/// OpenAC `WorldProjectionHydratesCanonicalMovementAndTeleportState`: a
/// teleport within the landblock the collision is built around is ready
/// at once, so the player is placed in the pass it arrives; the body waits
/// there in portal space until the portal space a window would show is
/// over.
#[test]
#[ignore = "needs the retail dat files"]
fn a_teleport_within_the_loaded_landblock_is_placed_in_the_same_pass() {
    let mut session = Session::at(60.0, 150.0);
    login_completes(&mut session);
    let to = spot(0xA9B4_FFFF, 96.0, 97.0);
    teleport(&mut session, 1, to);

    assert_eq!(login_completes(&mut session), 0);
    assert!(!session.state.movement.residency().is_recentring());
    let controller = session.state.movement.controller().unwrap();
    assert_eq!(controller.state, PlayerState::PortalSpace);
    let placed = controller.current_cell_position().frame.origin;
    assert!((placed.x - 96.0).abs() < 0.05 && (placed.y - 97.0).abs() < 0.05);
    assert!(plugin_sees_portal_space(&mut session));

    let mut sent = 0;
    for _ in 0..(10 * 60) {
        sent += pass(&mut session);
        if session.state.transit.snapshot().completed {
            break;
        }
    }
    assert_eq!(sent, 1);
    let portal = session.state.transit.snapshot();
    assert!(portal.completed && !portal.cancelled);
    assert!(!plugin_sees_portal_space(&mut session));
    assert_eq!(state(&session), PlayerState::InWorld);
}

/// OpenAC `DirectSinkRetiresAPortalRevealReplacedWhileItWaitsForItsDestination`:
/// a newer teleport replaces an arrival still waiting for its collision;
/// the old reveal ends, and the newer one completes once its own
/// destination is loaded.
#[test]
#[ignore = "needs the retail dat files"]
fn a_newer_teleport_replaces_an_arrival_waiting_for_its_collision() {
    let mut session = Session::at(60.0, 150.0);
    login_completes(&mut session);
    teleport(&mut session, 1, spot(FAR, 100.0, 100.0));
    let first = session.state.transit.snapshot().generation;
    assert!(active(session.state.transit.snapshot()));

    let to = spot(OTHER_FAR, 60.0, 60.0);
    teleport(&mut session, 2, to);
    let second = session.state.transit.snapshot().generation;
    assert!(second > first);
    assert_eq!(login_completes(&mut session), 0);

    let mut sent = 0;
    for _ in 0..(10 * 60) {
        sent += pass(&mut session);
        if session.state.transit.snapshot().completed {
            break;
        }
    }
    let portal = session.state.transit.snapshot();
    assert!(portal.completed);
    assert_eq!(portal.generation, second);
    assert_eq!(portal.readiness.destination_cell, to.cell_id);
    assert_eq!(sent, 1);
    assert_eq!(
        session.state.movement.residency().frame_center(),
        Some(OTHER_FAR)
    );
}

/// OpenAC `DirectSinkEndsAWaitingPortalRevealAtTheSessionResetEdge`: a
/// session that ends while its arrival waits ends that reveal, and nothing
/// is left for a later pass to finish.
#[test]
#[ignore = "needs the retail dat files"]
fn the_end_of_a_generation_ends_an_arrival_waiting_for_its_collision() {
    let mut session = Session::at(60.0, 150.0);
    login_completes(&mut session);
    teleport(&mut session, 1, spot(FAR, 100.0, 100.0));
    assert!(active(session.state.transit.snapshot()));

    let wall = session.clocks().wall_unix_ms;
    session.state.end_generation(wall);
    assert_eq!(session.state.transit.snapshot(), PortalSnapshot::IDLE);
    for _ in 0..12 {
        assert_eq!(pass(&mut session), 0);
    }
    assert_eq!(session.state.transit.snapshot(), PortalSnapshot::IDLE);
}

/// A minimized window holds nothing, so the arrival waits for its
/// collision as it does without a window (OpenAC's update loop runs on
/// while minimized and completes the arrival when the destination is
/// ready); a shown window still holds the arrival itself, on collision
/// loaded at once.
#[test]
#[ignore = "needs the retail dat files"]
fn a_minimized_window_waits_for_the_collision_as_without_a_window() {
    let mut session = Session::at(60.0, 150.0);
    login_completes(&mut session);
    let clocks = session.clocks();
    session.state.set_window_attached(true, &mut session.outbox);
    session.state.command(
        crate::session::SessionCommand::WindowMinimized(true),
        &mut session.outbox,
        true,
        clocks,
    );
    teleport(&mut session, 1, spot(FAR, 100.0, 100.0));
    assert!(session.state.held_arrival().is_none());
    assert!(session.state.movement.residency().is_recentring());
    assert_eq!(login_completes(&mut session), 0);
    let mut held_passes = 0;
    while !session.state.transit.snapshot().completed && held_passes < 10 * 60 {
        pass(&mut session);
        held_passes += 1;
    }
    assert!(session.state.transit.snapshot().completed);
    assert!(held_passes > 1);

    // Shown again, the window holds the next arrival itself.
    let clocks = session.clocks();
    session.state.command(
        crate::session::SessionCommand::WindowMinimized(false),
        &mut session.outbox,
        true,
        clocks,
    );
    teleport(&mut session, 2, spot(OTHER_FAR, 60.0, 60.0));
    assert!(session.state.held_arrival().is_some());
    assert!(!session.state.movement.residency().is_recentring());
    assert_eq!(
        session.state.movement.residency().frame_center(),
        Some(OTHER_FAR)
    );
}
