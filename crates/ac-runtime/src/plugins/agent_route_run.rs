//! Taking a planned route leg by leg on the session thread, through the
//! plugin API's own functions: walks with the client's local planner
//! (held under the agent's navigation owner), portals and doors used as a
//! plugin uses them, gems applied, spells cast, recalls asked for. Each
//! pass looks at how the leg is going and moves on, retries, or gives up
//! with the reason.

use std::time::Duration;

use ac_plugin::abi::navigation::{FindObject, GoToPlace, GoToState, NavigationStatus};
use ac_plugin::abi::world::Position;

use super::PluginBinding;
use super::agent_watch::Observation;
use crate::agent::{AGENT_OWNER, array, boolean, integer, number, object, optional, text};
use crate::agent_route::{Leg, Route, leg_json, walk_steps};

/// How close counts as there at a walk step on the way, metres.
const STEP_ARRIVAL: f32 = 5.0;
/// How close the character walks to an object it then uses, metres.
const USE_ARRIVAL: f32 = 2.0;
/// How far from where it stands an object to use is looked for, metres.
const FIND_WITHIN: f64 = 60.0;
/// How often a failed walk step is tried again before the route gives up
/// (or, outdoors on the way, skips to the next step).
const WALK_RETRIES: u32 = 2;
/// The longest a walk step, an approach or a teleport is waited for.
const STEP_PATIENCE: Duration = Duration::from_secs(120);
/// How long after using a door (no teleport) before the next leg.
const DOOR_SETTLE: Duration = Duration::from_secs(2);

/// Where the current leg stands.
#[derive(Debug, Clone, PartialEq)]
enum Step {
    /// Not begun.
    Begin,
    /// Walking to `points[index]` (walk number `walk`).
    Walking {
        points: Vec<Position>,
        index: usize,
        walk: i64,
    },
    /// Walking to an object to use it.
    Approaching { object: u32, walk: i64 },
    /// Waiting to go into portal space and out again.
    Teleporting { entered: bool },
    /// A door was used: a moment for it to open.
    Settling,
}

/// How the route stands after a pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteOutcome {
    /// Still under way.
    Going,
    /// There.
    Arrived,
    /// Given up, and why.
    Failed(String),
}

/// A route being taken.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteRun {
    route: Route,
    /// What the route was asked to reach, for the events.
    goal: String,
    /// How close counts as there at the end, metres.
    arrival: f32,
    /// The longest walk step, metres.
    step_meters: f64,
    leg: usize,
    step: Step,
    retries: u32,
    since: Duration,
}

impl RouteRun {
    /// After a hold (the agent paused, or a player at the window): the hold
    /// stopped the walk under way, so a walk or an approach begins its leg
    /// again; the held time does not count against the leg's patience.
    pub fn resume(&mut self, now: Duration) {
        self.since = now;
        if matches!(self.step, Step::Walking { .. } | Step::Approaching { .. }) {
            self.step = Step::Begin;
        }
    }

    /// A route to start taking.
    #[must_use]
    pub fn new(route: Route, goal: String, arrival: f32, step_meters: f64) -> Self {
        Self {
            route,
            goal,
            arrival,
            step_meters,
            leg: 0,
            step: Step::Begin,
            retries: 0,
            since: Duration::ZERO,
        }
    }

    /// The route and where it stands, as `route.status` answers.
    #[must_use]
    pub fn status(&self) -> ac_host::json::Node {
        object([
            ("goal", text(&self.goal)),
            ("leg", integer(u64::try_from(self.leg).unwrap_or(u64::MAX))),
            ("legs", array(self.route.legs.iter().map(leg_json))),
            ("seconds", number(self.route.seconds)),
            (
                "step",
                text(match self.step {
                    Step::Begin => "begin",
                    Step::Walking { .. } => "walking",
                    Step::Approaching { .. } => "approaching",
                    Step::Teleporting { .. } => "teleporting",
                    Step::Settling => "settling",
                }),
            ),
        ])
    }

    fn event(&self, state: &str, reason: Option<&str>) -> Observation {
        (
            "route",
            object([
                ("state", text(state)),
                ("goal", text(&self.goal)),
                ("leg", integer(u64::try_from(self.leg).unwrap_or(u64::MAX))),
                (
                    "legs",
                    integer(u64::try_from(self.route.legs.len()).unwrap_or(u64::MAX)),
                ),
                ("current", optional(self.route.legs.get(self.leg), leg_json)),
                ("reason", optional(reason, text)),
            ]),
        )
    }

    /// The event that a route was started.
    #[must_use]
    pub fn started(&self) -> Observation {
        self.event("started", None)
    }

    /// The event that a route was stopped.
    #[must_use]
    pub fn stopped(&self) -> Observation {
        self.event("stopped", None)
    }

    /// One pass: the leg moves on. Events go to `out`.
    pub fn tick(
        &mut self,
        binding: &mut PluginBinding<'_>,
        now: Duration,
        out: &mut Vec<Observation>,
    ) -> RouteOutcome {
        if !binding.in_world() {
            return self.fail("the character left the world", out);
        }
        let Some(leg) = self.route.legs.get(self.leg).cloned() else {
            out.push(self.event("arrived", None));
            return RouteOutcome::Arrived;
        };
        let last = self.leg + 1 == self.route.legs.len();
        let result = match self.step.clone() {
            Step::Begin => {
                out.push(self.event("leg", None));
                self.since = now;
                self.retries = 0;
                self.begin(binding, &leg, last)
            }
            _ if now.saturating_sub(self.since) > STEP_PATIENCE => {
                Err("the leg took too long".to_owned())
            }
            Step::Walking {
                points,
                index,
                walk,
            } => self.walking(binding, &leg, last, points, index, walk, now),
            Step::Approaching { object, walk } => self.approaching(binding, &leg, object, walk),
            Step::Teleporting { entered } => {
                let snapshot = binding.navigation_snapshot();
                if snapshot.is_portal_space {
                    self.step = Step::Teleporting { entered: true };
                    Ok(false)
                } else {
                    Ok(entered)
                }
            }
            Step::Settling => Ok(now.saturating_sub(self.since) >= DOOR_SETTLE),
        };
        match result {
            Err(reason) => self.fail(&reason, out),
            Ok(true) => {
                self.leg += 1;
                self.step = Step::Begin;
                if self.leg == self.route.legs.len() {
                    out.push(self.event("arrived", None));
                    RouteOutcome::Arrived
                } else {
                    RouteOutcome::Going
                }
            }
            Ok(false) => RouteOutcome::Going,
        }
    }

    fn fail(&self, reason: &str, out: &mut Vec<Observation>) -> RouteOutcome {
        out.push(self.event("failed", Some(reason)));
        out.push((
            "stuck",
            object([
                ("route", boolean(true)),
                ("goal", text(&self.goal)),
                ("reason", text(reason)),
            ]),
        ));
        RouteOutcome::Failed(reason.to_owned())
    }

    /// Starts `leg`; `Ok(true)` when it is already done.
    fn begin(
        &mut self,
        binding: &mut PluginBinding<'_>,
        leg: &Leg,
        last: bool,
    ) -> Result<bool, String> {
        let here = binding.navigation_snapshot().position;
        match leg {
            Leg::Walk { to, .. } => {
                let points = walk_steps(&here, to, self.step_meters);
                let arrival = self.walk_arrival(points.len() == 1, last);
                let walk = start_walk(binding, &points[0], arrival)?;
                self.step = Step::Walking {
                    points,
                    index: 0,
                    walk,
                };
                Ok(false)
            }
            Leg::Use { object, .. } => {
                let found = binding
                    .navigation_find(&FindObject {
                        name: object.clone(),
                        near: here,
                        maximum_distance_meters: FIND_WITHIN,
                    })
                    .ok_or_else(|| format!("no {object} within {FIND_WITHIN} m"))?;
                let status = binding.navigation_go_to(AGENT_OWNER, (found.object_id, USE_ARRIVAL));
                if status != NavigationStatus::Accepted {
                    return Err(format!("the walk to {object} was refused ({status:?})"));
                }
                self.step = Step::Approaching {
                    object: found.object_id,
                    walk: binding.navigation_go_to_report().sequence,
                };
                Ok(false)
            }
            Leg::Recall { kind, .. } => {
                let r = binding.recall_go(*kind);
                if r.status != ac_plugin::abi::social::RecallStatus::Started {
                    return Err(r
                        .notice
                        .unwrap_or_else(|| format!("the recall was refused ({:?})", r.status)));
                }
                self.step = Step::Teleporting { entered: false };
                Ok(false)
            }
            Leg::Item { item, .. } => {
                let owned = binding
                    .items_owned()
                    .into_iter()
                    .find(|i| i.name.eq_ignore_ascii_case(item))
                    .ok_or_else(|| format!("no {item} in the packs"))?;
                let r = binding.items_apply((owned.object_id, 0));
                if !taken(&crate::agent::snake_name(r.status)) {
                    return Err(r
                        .notice
                        .unwrap_or_else(|| format!("{item} could not be used ({:?})", r.status)));
                }
                self.step = Step::Teleporting { entered: false };
                Ok(false)
            }
            Leg::Spell { spell, .. } => {
                let found = binding
                    .spells_find((spell.clone(), false))
                    .ok_or_else(|| format!("the spell {spell} is not known"))?;
                let r = binding.magic_cast(ac_plugin::abi::magic::CastRequest {
                    spell_id: found.spell_id,
                    target_id: 0,
                });
                if r != ac_plugin::abi::magic::CastResult::Sent {
                    return Err(format!("{spell} could not be cast ({r:?})"));
                }
                self.step = Step::Teleporting { entered: false };
                Ok(false)
            }
        }
    }

    /// How close counts as there for a walk step: the route's own arrival
    /// at its very end, near enough to use an object before a use leg,
    /// otherwise roughly there.
    fn walk_arrival(&self, final_point: bool, last_leg: bool) -> f32 {
        if final_point && last_leg {
            self.arrival
        } else if final_point && matches!(self.route.legs.get(self.leg + 1), Some(Leg::Use { .. }))
        {
            USE_ARRIVAL * 2.0
        } else {
            STEP_ARRIVAL
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walking(
        &mut self,
        binding: &mut PluginBinding<'_>,
        _leg: &Leg,
        last: bool,
        points: Vec<Position>,
        index: usize,
        walk: i64,
        now: Duration,
    ) -> Result<bool, String> {
        let report = binding.navigation_go_to_report();
        if report.sequence != walk {
            return Err(match report.owner {
                Some(owner) if owner != AGENT_OWNER => format!("{owner} took over the walk"),
                _ => "the walk was replaced".to_owned(),
            });
        }
        let next = |this: &mut Self, binding: &mut PluginBinding<'_>, index: usize| {
            let arrival = this.walk_arrival(index + 1 == points.len(), last);
            let walk = start_walk(binding, &points[index], arrival)?;
            this.since = now;
            this.step = Step::Walking {
                points: points.clone(),
                index,
                walk,
            };
            Ok(false)
        };
        match report.state {
            GoToState::Arrived | GoToState::ArrivedWithoutSight => {
                if index + 1 == points.len() {
                    Ok(true)
                } else {
                    self.retries = 0;
                    next(self, binding, index + 1)
                }
            }
            GoToState::NoRoute | GoToState::Blocked | GoToState::Lost => {
                if self.retries < WALK_RETRIES {
                    self.retries += 1;
                    next(self, binding, index)
                } else if index + 1 < points.len() {
                    // A step on the way that cannot be reached (water, a
                    // cliff): the next one may be.
                    self.retries = 0;
                    next(self, binding, index + 1)
                } else {
                    Err(format!(
                        "the walk failed ({}){}",
                        crate::agent::snake_name(report.state),
                        report.reason.map(|r| format!(": {r}")).unwrap_or_default()
                    ))
                }
            }
            GoToState::Stopped | GoToState::Interrupted => Err("the walk was stopped".to_owned()),
            GoToState::None | GoToState::Planning | GoToState::Walking | GoToState::Waiting => {
                Ok(false)
            }
        }
    }

    fn approaching(
        &mut self,
        binding: &mut PluginBinding<'_>,
        leg: &Leg,
        object: u32,
        walk: i64,
    ) -> Result<bool, String> {
        let report = binding.navigation_go_to_report();
        if report.sequence != walk {
            return Err("the walk to the object was replaced".to_owned());
        }
        match report.state {
            GoToState::Arrived | GoToState::ArrivedWithoutSight => {
                let r = binding.world_activate(object);
                if !taken(&crate::agent::snake_name(r.status)) {
                    return Err(r
                        .notice
                        .unwrap_or_else(|| format!("the use was refused ({:?})", r.status)));
                }
                let teleports = matches!(
                    leg,
                    Leg::Use {
                        teleports: true,
                        ..
                    }
                );
                self.step = if teleports {
                    Step::Teleporting { entered: false }
                } else {
                    Step::Settling
                };
                Ok(false)
            }
            GoToState::NoRoute
            | GoToState::Blocked
            | GoToState::Lost
            | GoToState::Stopped
            | GoToState::Interrupted => Err(format!(
                "the walk to the object failed ({})",
                crate::agent::snake_name(report.state)
            )),
            GoToState::None | GoToState::Planning | GoToState::Walking | GoToState::Waiting => {
                Ok(false)
            }
        }
    }
}

/// The plugin API status names that mean an item or world action was
/// taken.
fn taken(status: &str) -> bool {
    matches!(status, "started" | "completed" | "sent" | "accepted")
}

/// Starts a walk to `to` under the agent's owner; its walk number.
fn start_walk(binding: &mut PluginBinding<'_>, to: &Position, arrival: f32) -> Result<i64, String> {
    let status = binding.navigation_go_to_place(
        AGENT_OWNER,
        &GoToPlace {
            position: to.clone(),
            arrival_meters: arrival,
        },
    );
    if status != NavigationStatus::Accepted {
        return Err(format!("the walk was refused ({status:?})"));
    }
    Ok(binding.navigation_go_to_report().sequence)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_route::{Leg, Route, position};

    #[test]
    fn a_route_held_mid_walk_begins_its_leg_again_on_resume() {
        let to = position(0x1234_0001, 10.0, 10.0, 0.0);
        let route = Route {
            legs: vec![Leg::Walk {
                to: to.clone(),
                place: None,
            }],
            seconds: 5.0,
        };
        let mut run = RouteRun::new(route, "there".into(), 2.0, 100.0);
        run.step = Step::Walking {
            points: vec![to],
            index: 0,
            walk: 7,
        };
        run.since = Duration::from_secs(1);
        run.resume(Duration::from_secs(500));
        assert_eq!(run.step, Step::Begin, "the stopped walk is taken up again");
        assert_eq!(run.since, Duration::from_secs(500), "held time not counted");
        run.step = Step::Teleporting { entered: true };
        run.resume(Duration::from_secs(600));
        assert_eq!(run.step, Step::Teleporting { entered: true });
    }
}
