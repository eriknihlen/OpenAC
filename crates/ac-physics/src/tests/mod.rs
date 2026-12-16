//! Ported OpenAC physics tests (slice 2). Each module names its source
//! file; golden values come from those tests.

pub(crate) mod support;

mod apparatus_replays;
mod body_tests;
mod bsp_step_up;
mod cell_sweeps;
mod cell_transit_tests;
mod cellar_replays;
mod check_other_cells;
mod collision_families;
mod collision_info_tests;
mod collision_rules;
mod edge_ordering_tests;
mod engine_tests;
mod ethereal_overlap;
mod fixtures;
mod ground_tests;
mod indoor_walkable;
mod insert_retry_tests;
mod interpolation_tests;
mod mover_ethereal;
mod object_clock;
mod placement;
mod placement_room_tests;
mod projectile_tests;
mod remote_recovery_tests;
mod remote_tests;
mod retail_conformance;
mod retail_replays;
mod set_position_tests;
mod shadow_registry_tests;
mod step_down_placement;
mod transition_tests;
mod ts4_conformance;
