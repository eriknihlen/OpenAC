//! Ported from OpenAC `tests/AcDream.Runtime.Tests/Gameplay/LocalPlayerImmediatePositionTests.cs`
//! (the bytes of the forced-position answer) and the outbound cadence of
//! `RuntimeLocalPlayerFrameControllerTests.cs` / `HeadlessLocalPlayerFrameHost`
//! (movement event and jump before the network pass, the autonomous
//! position after it). The position-event gate itself is the controller's
//! and is tested in `ac-physics` (`PlayerOutboundPositionTests`).

use ac_physics::movement::{
    MovementEnv, MovementInput, MovementStruct, NoTargets, PlayerMovementController, PlayerState,
};
use ac_physics::{PhysicsEngine, Quat, TerrainSurface, Vec3};
use ac_proto::movement_out::MotionTimestamps;

use super::*;
use crate::session::Outbox;

fn u32_at(body: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(body[at..at + 4].try_into().unwrap())
}

fn u16_at(body: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(body[at..at + 2].try_into().unwrap())
}

fn f32_at(body: &[u8], at: usize) -> f32 {
    f32::from_le_bytes(body[at..at + 4].try_into().unwrap())
}

fn flat_engine() -> PhysicsEngine {
    let table: [f32; 256] = std::array::from_fn(|i| i as f32);
    let mut engine = PhysicsEngine::new();
    engine.add_landblock(
        0xA9B4_FFFF,
        TerrainSurface::new(&[50; 81], &table, 0xA9, 0xB4, None),
        Vec::new(),
        Vec::new(),
        0.0,
        0.0,
    );
    engine
}

fn grounded_player(engine: &mut PhysicsEngine) -> PlayerMovementController {
    let mut player = PlayerMovementController::new();
    let mut env = MovementEnv::new(engine, &NoTargets);
    player.seed_placement(
        &mut env,
        Vec3::new(96.0, 97.0, 50.0),
        0xA9B4_0001,
        Vec3::new(96.0, 97.0, 50.0),
    );
    assert!(player.can_send_position_event());
    player
}

const STAMPS: MotionTimestamps = MotionTimestamps {
    instance: 11,
    server_control: 12,
    teleport: 13,
    force_position: 14,
};

#[test]
fn the_forced_position_answer_is_one_exact_autonomous_position_and_is_stamped() {
    let mut engine = flat_engine();
    let mut player = grounded_player(&mut engine);
    let rotation = Quat::from_rotation_z(0.7);
    player.set_body_orientation(rotation);
    let outbound_position = player.try_get_outbound_position().unwrap();
    let mut outbox = Outbox::new();
    let mut sender = LocalPlayerOutbound::new(false);

    sender.send_immediate_position(&mut outbox, &mut player, &STAMPS);

    let bodies: Vec<Vec<u8>> = outbox.drain().map(|o| o.body).collect();
    assert_eq!(bodies.len(), 1);
    let body = &bodies[0];
    assert_eq!(body.len(), 56);
    assert_eq!(u32_at(body, 0), 0xF7B1);
    assert_eq!(u32_at(body, 4), 1);
    assert_eq!(u32_at(body, 8), 0xF753);
    assert_eq!(u32_at(body, 12), outbound_position.obj_cell_id);
    assert_eq!(f32_at(body, 16), outbound_position.frame.origin.x);
    assert_eq!(f32_at(body, 20), outbound_position.frame.origin.y);
    assert_eq!(f32_at(body, 24), outbound_position.frame.origin.z);
    assert!((f32_at(body, 28) - rotation.w).abs() < 1e-6);
    assert!((f32_at(body, 40) - rotation.z).abs() < 1e-6);
    assert_eq!(
        [
            u16_at(body, 44),
            u16_at(body, 46),
            u16_at(body, 48),
            u16_at(body, 50)
        ],
        [11, 12, 13, 14]
    );
    assert_eq!(body[52], 1);
    let current = player.try_get_outbound_position().unwrap();
    assert!(!player.should_send_position_event(
        current,
        player.contact_plane(),
        player.sim_time_seconds()
    ));
}

#[test]
fn the_immediate_answer_needs_a_body_on_the_ground() {
    let mut outbox = Outbox::new();
    let mut sender = LocalPlayerOutbound::new(false);
    let mut unplaced = PlayerMovementController::new();
    sender.send_immediate_position(&mut outbox, &mut unplaced, &STAMPS);
    assert!(outbox.is_empty());
}

#[test]
fn walking_sends_a_movement_event_before_and_a_position_after_the_network_pass() {
    let mut engine = flat_engine();
    let mut player = grounded_player(&mut engine);
    let mut outbox = Outbox::new();
    let mut sender = LocalPlayerOutbound::new(true);
    let forward = MovementInput {
        forward: true,
        run: true,
        ..MovementInput::default()
    };

    let movement = {
        let mut env = MovementEnv::new(&mut engine, &NoTargets);
        player.update(&mut env, 0.05, forward)
    };
    assert!(movement.should_send_movement_event);
    sender.send_pre_network_actions(&mut outbox, &mut player, &movement, &STAMPS, false);
    sender.send_post_network_position(&mut outbox, &mut player, &STAMPS, false);
    let records = sender.take_records();
    let kinds: Vec<OutboundKind> = records.iter().map(|r| r.kind).collect();
    assert_eq!(
        kinds,
        [OutboundKind::MoveToState, OutboundKind::AutonomousPosition]
    );
    // Run forward on the wire is walk forward with the run key held.
    assert_eq!(records[0].forward_command, 0x4500_0005);
    assert_eq!(records[0].sequence, 1);
    assert_eq!(records[1].sequence, 2);

    // Held keys do not repeat the movement event; the position follows the
    // gate (a cell or plane change within the second, else a moved frame).
    let movement = {
        let mut env = MovementEnv::new(&mut engine, &NoTargets);
        player.update(&mut env, 0.05, forward)
    };
    assert!(!movement.should_send_movement_event);
    sender.send_pre_network_actions(&mut outbox, &mut player, &movement, &STAMPS, false);
    assert!(sender.take_records().is_empty());
}

#[test]
fn a_hidden_player_sends_nothing() {
    let mut engine = flat_engine();
    let mut player = grounded_player(&mut engine);
    let mut outbox = Outbox::new();
    let mut sender = LocalPlayerOutbound::new(false);
    let movement = {
        let mut env = MovementEnv::new(&mut engine, &NoTargets);
        player.update(
            &mut env,
            0.05,
            MovementInput {
                forward: true,
                ..MovementInput::default()
            },
        )
    };
    sender.send_pre_network_actions(&mut outbox, &mut player, &movement, &STAMPS, true);
    sender.send_post_network_position(&mut outbox, &mut player, &STAMPS, true);
    assert!(outbox.is_empty());
}

/// Step the player one frame with `input`.
fn step(
    engine: &mut PhysicsEngine,
    player: &mut PlayerMovementController,
    input: MovementInput,
) -> ac_physics::movement::MovementResult {
    let mut env = MovementEnv::new(engine, &NoTargets);
    player.update(&mut env, 0.1, input)
}

/// Send one movement event and return its flags byte (contact bit 0,
/// standing long jump bit 1), which ends the event before its padding.
fn movement_flags(
    player: &mut PlayerMovementController,
    movement: &ac_physics::movement::MovementResult,
) -> u8 {
    let mut outbox = Outbox::new();
    let mut sender = LocalPlayerOutbound::new(false);
    assert!(sender.try_send_movement(&mut outbox, player, movement, &STAMPS));
    let bodies: Vec<Vec<u8>> = outbox.drain().map(|o| o.body).collect();
    assert_eq!(bodies.len(), 1);
    let body = &bodies[0];
    // Every field before the flags byte is whole four-byte words.
    assert_eq!(body.len() % 4, 0);
    assert_eq!(body[body.len() - 3..], [0, 0, 0]);
    body[body.len() - 4]
}

fn run_forward() -> MovementInput {
    MovementInput {
        forward: true,
        run: true,
        ..MovementInput::default()
    }
}

#[test]
fn a_standing_jump_charge_sends_the_standing_long_jump_bit() {
    // Ported from OpenAC `LocalPlayerMoveToStateLongJumpTests`.
    let mut engine = flat_engine();
    let mut player = grounded_player(&mut engine);
    let jump = MovementInput {
        jump: true,
        ..MovementInput::default()
    };
    step(&mut engine, &mut player, jump);
    assert!(player.jump_charge().is_charging);
    assert!(player.object().interp.standing_long_jump);

    let movement = step(
        &mut engine,
        &mut player,
        MovementInput {
            jump: true,
            ..run_forward()
        },
    );

    assert_eq!(movement_flags(&mut player, &movement), 0x03);
}

#[test]
fn without_a_charge_only_contact_is_sent() {
    let mut engine = flat_engine();
    let mut player = grounded_player(&mut engine);

    let movement = step(&mut engine, &mut player, run_forward());

    assert_eq!(movement_flags(&mut player, &movement), 0x01);
}

#[test]
fn a_charge_begun_while_moving_is_not_a_standing_long_jump() {
    let mut engine = flat_engine();
    let mut player = grounded_player(&mut engine);
    step(&mut engine, &mut player, run_forward());
    let movement = step(
        &mut engine,
        &mut player,
        MovementInput {
            jump: true,
            ..run_forward()
        },
    );
    assert!(player.jump_charge().is_charging);

    assert_eq!(movement_flags(&mut player, &movement), 0x01);
}

#[test]
fn every_position_sent_waits_for_the_session_with_its_counters_records_kept_or_not() {
    let mut engine = flat_engine();
    let mut player = grounded_player(&mut engine);
    let at = player.try_get_outbound_position().unwrap();
    let mut outbox = Outbox::new();
    let mut sender = LocalPlayerOutbound::new(false);
    sender.send_immediate_position(&mut outbox, &mut player, &STAMPS);
    let sent: Vec<OutboundRecord> = sender.drain_sent().collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].kind, OutboundKind::AutonomousPosition);
    assert_eq!(sent[0].sequence, 1);
    assert_eq!(sent[0].position.cell_id, at.obj_cell_id);
    assert_eq!(sent[0].timestamps, STAMPS);
    assert!(sent[0].contact);
    assert!(
        sender.take_records().is_empty(),
        "records were not asked for"
    );
    assert_eq!(sender.drain_sent().count(), 0, "taken once");
}

// ── A character that has been in the world for days ────────────────────

/// Hours in the world before the test starts, and lengths of one pass
/// (seconds).
const HOURS: [f32; 5] = [0.0, 30.0, 70.0, 100.0, 1000.0];
const PASSES: [f32; 3] = [0.004, 0.008, 0.016];

/// A character on flat ground, in the middle of a cell (18 m can be walked
/// north without leaving it, so only the clock makes a position due), and
/// what the server has heard of it.
struct LongSession {
    engine: PhysicsEngine,
    player: PlayerMovementController,
    outbox: Outbox,
    sender: LocalPlayerOutbound,
    dt: f32,
}

impl LongSession {
    fn new(hours: f32, dt: f32) -> Self {
        let mut engine = flat_engine();
        let mut player = PlayerMovementController::new();
        let at = Vec3::new(60.0, 50.0, 50.0);
        let mut env = MovementEnv::new(&mut engine, &NoTargets);
        player.seed_placement(&mut env, at, 0xA9B4_0001, at);
        // Portal space passes time and moves nothing.
        player.state = PlayerState::PortalSpace;
        player.update(&mut env, hours * 3600.0, MovementInput::default());
        player.state = PlayerState::InWorld;
        // Facing north.
        player.set_yaw(std::f32::consts::FRAC_PI_2);
        let mut session = Self {
            engine,
            player,
            outbox: Outbox::new(),
            sender: LocalPlayerOutbound::new(true),
            dt,
        };
        session.pass(MovementInput::default());
        session
    }

    /// One pass; the messages it sent.
    fn pass(&mut self, input: MovementInput) -> Vec<OutboundRecord> {
        let mut env = MovementEnv::new(&mut self.engine, &NoTargets);
        let movement = self.player.update(&mut env, self.dt, input);
        let (outbox, player) = (&mut self.outbox, &mut self.player);
        self.sender
            .send_pre_network_actions(outbox, player, &movement, &STAMPS, false);
        self.sender
            .send_post_network_position(outbox, player, &STAMPS, false);
        self.sender.take_records()
    }

    /// Metres north of where it began.
    fn walked(&self) -> f32 {
        self.player.position().y - 50.0
    }
}

/// Runs `check` for every session age and pass length and fails with every
/// case that did not hold.
fn every_case(check: impl Fn(&mut LongSession) -> Result<(), String>) {
    let mut failed = Vec::new();
    for hours in HOURS {
        for dt in PASSES {
            if let Err(error) = check(&mut LongSession::new(hours, dt)) {
                failed.push(format!("{hours} h, {:.0} ms: {error}", dt * 1000.0));
            }
        }
    }
    assert!(failed.is_empty(), "\n{}", failed.join("\n"));
}

#[test]
fn a_walking_character_reports_its_position_every_second_however_long_it_is_in() {
    every_case(|s| {
        let forward = MovementInput {
            forward: true,
            ..MovementInput::default()
        };
        let dt = s.dt;
        let passes = (5.5 / dt) as u16;
        let sent: Vec<f32> = (0..passes)
            .filter(|_| {
                s.pass(forward)
                    .iter()
                    .any(|r| r.kind == OutboundKind::AutonomousPosition)
            })
            .map(|pass| f32::from(pass) * dt)
            .collect();
        let late = 0.05 + 2.0 * dt;
        let steady = sent
            .windows(2)
            .all(|pair| (1.0 - dt..=1.0 + late).contains(&(pair[1] - pair[0])));
        if sent.len() == 6 && steady {
            Ok(())
        } else {
            Err(format!("positions at {sent:.2?} s of 5.5 s"))
        }
    });
}

/// A walk the server orders (to a vendor, say) sends no movement event, so
/// the position reports are all the server hears of it: without them it
/// would hold the character where the walk began.
#[test]
fn a_walk_the_server_ordered_leaves_the_server_with_the_place_it_ended() {
    every_case(|s| {
        s.player.object_mut().can_move_to = true;
        s.player.object_mut().complete_without_sink = true;
        s.player.set_last_move_was_autonomous(false);
        let to = Vec3::new(60.0, 62.0, 50.0);
        let order = MovementStruct {
            kind: ac_motion::MovementType::MoveToPosition,
            pos: CellPosition::new(s.player.cell_id(), to, Quat::IDENTITY),
            params: Some(ac_motion::MovementParameters::default()),
            ..MovementStruct::default()
        };
        let mut env = MovementEnv::new(&mut s.engine, &NoTargets);
        s.player.perform_movement(&mut env, &order);

        // Metres north the server has the character at.
        let mut heard = 0.0;
        let mut furthest_behind = 0.0f32;
        // Twelve metres at a walk or a run, and over a second standing.
        for _ in 0..(8.0 / s.dt) as u16 {
            for record in s.pass(MovementInput::default()) {
                assert_eq!(record.kind, OutboundKind::AutonomousPosition);
                heard = record.position.origin.y - 50.0;
            }
            furthest_behind = furthest_behind.max(s.walked() - heard);
        }
        assert!(!s.player.object().move_to.is_moving_to(), "still walking");
        assert!(s.walked() > 10.0, "walked {} m", s.walked());
        if (s.walked() - heard).abs() < 0.01 {
            Ok(())
        } else {
            Err(format!(
                "stands {:.1} m along, the server has it at {heard:.1} m (at most {furthest_behind:.1} m behind)",
                s.walked()
            ))
        }
    });
}
