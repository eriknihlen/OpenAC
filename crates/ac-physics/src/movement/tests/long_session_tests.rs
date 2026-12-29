//! What the movement clock times, for a character that has been in the world
//! for a long while: a pass of a few milliseconds still counts after days, so
//! every timed rule ends when it does in a fresh session.

use ac_motion::{MovementParameters, MovementType};
use glam::{Quat, Vec3};

use super::player_tests::Rig;
use crate::body::CellPosition;
use crate::movement::{
    MovementEnv, MovementInput, MovementStruct, NoTargets, PlayerMovementController, PlayerState,
    PositionOps, TargetManager, TargetOps, TargetStatus, WeenieError,
};

/// Hours in the world before the test starts.
const HOURS: [f32; 5] = [0.0, 30.0, 70.0, 100.0, 1000.0];
/// Lengths of one pass, seconds.
const PASSES: [f32; 3] = [0.004, 0.008, 0.016];

/// A player standing on flat ground after `hours` in the world.
fn after(hours: f32) -> Rig {
    let mut r = Rig::new();
    let at = Vec3::new(60.0, 50.0, 50.0);
    r.seed(at, 0xA9B4_0001, at);
    // Portal space passes time and moves nothing.
    r.c.state = PlayerState::PortalSpace;
    r.update(hours * 3600.0, MovementInput::default());
    r.c.state = PlayerState::InWorld;
    r
}

/// Runs `check` for every session age and pass length and fails with every
/// case that did not hold.
fn every_case(check: impl Fn(f32, f32) -> Result<(), String>) {
    let failed: Vec<String> = HOURS
        .iter()
        .flat_map(|&hours| PASSES.iter().map(move |&dt| (hours, dt)))
        .filter_map(|(hours, dt)| {
            let error = check(hours, dt).err()?;
            Some(format!("{hours} h, {:.0} ms: {error}", dt * 1000.0))
        })
        .collect();
    assert!(failed.is_empty(), "\n{}", failed.join("\n"));
}

/// Passes `r` until `done`, and checks that took `expected` seconds (up to a
/// physics step and two passes more).
fn ends_after(
    r: &mut Rig,
    dt: f32,
    expected: f32,
    mut done: impl FnMut(&mut Rig) -> bool,
) -> Result<(), String> {
    let mut passes = 0u16;
    while !done(r) {
        r.update(dt, MovementInput::default());
        passes += 1;
        if f32::from(passes) * dt > expected * 2.0 {
            return Err(format!("not after {:.1} s", expected * 2.0));
        }
    }
    let took = f32::from(passes) * dt;
    if took < expected - dt || took > expected + 0.05 + 2.0 * dt {
        return Err(format!("after {took:.3} s, not {expected} s"));
    }
    Ok(())
}

#[test]
fn sticking_to_a_target_ends_after_its_second() {
    every_case(|hours, dt| {
        let mut r = after(hours);
        r.obj().position_attached = true;
        r.obj().cx(&NoTargets).stick_to(0x7000_0001, 0.5, 1.8);
        ends_after(&mut r, dt, 1.0, |r| {
            r.obj().position.get_sticky_object_id() == 0
        })
    });
}

#[test]
fn a_target_never_heard_from_times_out() {
    every_case(|hours, dt| {
        let mut r = after(hours);
        r.obj().targeting_attached = true;
        r.obj().cx(&NoTargets).set_target(0, 0x7000_0001, 0.5, 0.5);
        // Looked at twice a second, so up to one look later.
        let limit = (TargetManager::STALENESS_SECONDS + TargetManager::THROTTLE_SECONDS) as f32;
        let timed_out = |r: &mut Rig| {
            r.obj()
                .target
                .target_info()
                .is_none_or(|info| info.status == TargetStatus::TimedOut)
        };
        let mut passes = 0u16;
        while !timed_out(&mut r) {
            r.update(dt, MovementInput::default());
            passes += 1;
            if f32::from(passes) * dt > limit + 0.1 {
                return Err("never timed out".to_owned());
            }
        }
        let took = f32::from(passes) * dt;
        if took < TargetManager::STALENESS_SECONDS as f32 - dt {
            return Err(format!("already after {took:.3} s"));
        }
        Ok(())
    });
}

#[test]
fn a_walk_that_gets_nowhere_is_noticed_after_a_second() {
    every_case(|hours, dt| {
        let mut r = after(hours);
        // The walk's animation carries the body nowhere.
        r.attach(|_, _| {});
        r.obj().can_move_to = true;
        r.obj().complete_without_sink = true;
        let to = Vec3::new(60.0, 68.0, 50.0);
        let mut env = MovementEnv::new(&mut r.engine, &NoTargets);
        let began = r.c.perform_movement(
            &mut env,
            &MovementStruct {
                kind: MovementType::MoveToPosition,
                pos: CellPosition::new(r.c.cell_id(), to, Quat::IDENTITY),
                params: Some(MovementParameters::default()),
                ..MovementStruct::default()
            },
        );
        assert_eq!(began, WeenieError::NONE);
        ends_after(&mut r, dt, 1.0, |r| r.obj().move_to.fail_progress_count > 0)
    });
}

#[test]
fn mouse_look_reports_keep_their_interval() {
    every_case(|hours, dt| {
        let mut r = after(hours);
        let still = MovementInput::default();
        let mut env = MovementEnv::new(&mut r.engine, &NoTargets);
        r.c.begin_mouse_look(&mut env, still, false);
        let now = r.c.sim_time_seconds();
        r.c.note_movement_sent(now, true);
        let mut passes = 0u16;
        loop {
            let mut env = MovementEnv::new(&mut r.engine, &NoTargets);
            r.c.submit_mouse_turn_adjustment(&mut env, 0.4, still);
            passes += 1;
            let took = f32::from(passes) * dt;
            if r.update(dt, still).is_mouse_look_movement_event {
                let interval = PlayerMovementController::MOUSE_MOVEMENT_EVENT_INTERVAL;
                if took < interval - dt || took > interval + 2.0 * dt {
                    return Err(format!("after {took:.3} s, not {interval} s"));
                }
                return Ok(());
            }
            if took > 2.0 {
                return Err("no report in 2 s".to_owned());
            }
        }
    });
}
