//! Running an agent's goal on the session thread: plain state machines
//! over the plugin API's own functions (the loop a bot runs: pick a target,
//! attack, loot, travel, shop), so a goal is refused where a plugin is and
//! obeys the same busy checks. A goal moves on once a pass; when it cannot
//! go on it asks the agent (an `ask` event, answered with `goal.answer`)
//! instead of guessing.

use std::collections::BTreeSet;
use std::time::Duration;

use ac_host::json::Node;
use ac_plugin::abi::combat::AttackRequest;
use ac_plugin::abi::items::{ItemAmount, PickupRequest};
use ac_plugin::abi::navigation::{FindObject, GoToState, NavigationStatus};
use ac_plugin::abi::world::Position;

use super::PluginBinding;
use super::agent::AgentListener;
use super::agent_route_run::{RouteOutcome, RouteRun};
use super::agent_watch::Observation;
use crate::agent::{AGENT_OWNER, TravelTarget, array, integer, object, optional, snake_name, text};
use crate::agent_goal::{FightGoal, Goal, LootGoal, QuestStep, RecoverGoal, ShopGoal};

/// How far an object a goal names is looked for, metres.
const FIND_WITHIN: f64 = 60.0;
/// How close to a corpse, a vendor or an NPC before using it, metres.
const USE_ARRIVAL: f32 = 2.0;
/// The longest a step waits for its answer (a walk, a container opening,
/// a vendor, a mode change) before it counts as stuck.
const STEP_PATIENCE: Duration = Duration::from_secs(60);
/// The longest one creature is fought before it is left.
const TARGET_PATIENCE: Duration = Duration::from_secs(90);
/// How often an attack that stopped is started again on a living target.
const ATTACK_RETRIES: u32 = 3;
/// How long a goal waits after the agent answers "wait".
const WAIT_AFTER_ASK: Duration = Duration::from_secs(10);

/// How a goal stands after a pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalOutcome {
    /// Still going.
    Going,
    /// Done.
    Done,
    /// Given up, and why.
    Failed(String),
}

/// A question the goal asks the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    /// What is asked.
    pub question: String,
    /// The answers it takes.
    pub options: Vec<&'static str>,
}

/// Where a fight stands.
#[derive(Debug, Clone, PartialEq)]
enum FightStep {
    Pick,
    Mode {
        since: Duration,
    },
    Approach {
        target: u32,
        walk: i64,
        since: Duration,
    },
    Attack {
        target: u32,
        since: Duration,
        retries: u32,
    },
    Loot(Box<LootRun>),
    Waiting {
        until: Duration,
    },
}

#[derive(Debug, Clone, PartialEq)]
struct FightRun {
    goal: FightGoal,
    step: FightStep,
    kills: u32,
    left: BTreeSet<u32>,
    max_distance: f32,
}

impl FightRun {
    /// After a hold: see [`GoalRun::resume`].
    fn resume(&mut self, now: Duration) {
        match &mut self.step {
            FightStep::Pick | FightStep::Waiting { .. } => {}
            // The walk and the attack were stopped; the target is not
            // given up on, it is picked again.
            FightStep::Approach { .. } | FightStep::Attack { .. } => self.step = FightStep::Pick,
            FightStep::Mode { since } => *since = now,
            FightStep::Loot(l) => l.resume(now),
        }
    }
}

/// Where looting stands.
#[derive(Debug, Clone, PartialEq)]
enum LootStep {
    Pick,
    Approach {
        corpse: u32,
        walk: i64,
        since: Duration,
    },
    Opening {
        corpse: u32,
        since: Duration,
    },
    Taking {
        corpse: u32,
        since: Duration,
    },
}

#[derive(Debug, Clone, PartialEq)]
struct LootRun {
    goal: LootGoal,
    step: LootStep,
    done: BTreeSet<u32>,
    taken: u32,
}

#[derive(Debug, Clone, PartialEq)]
enum ShopStep {
    Travel(Box<RouteRun>),
    Approach {
        vendor: u32,
        walk: i64,
        since: Duration,
    },
    Opening {
        vendor: u32,
        since: Duration,
    },
    Selling {
        since: Duration,
    },
    Buying {
        since: Duration,
    },
}

#[derive(Debug, Clone, PartialEq)]
struct ShopRun {
    goal: ShopGoal,
    step: Option<ShopStep>,
}

#[derive(Debug, Clone, PartialEq)]
enum RecoverStep {
    Alive,
    Travel(Box<RouteRun>),
    Loot(Box<LootRun>),
    Rest { since: Duration },
}

#[derive(Debug, Clone, PartialEq)]
struct RecoverRun {
    goal: RecoverGoal,
    step: RecoverStep,
    corpse_at: Option<Position>,
}

#[derive(Debug, Clone, PartialEq)]
enum QuestRunStep {
    Next,
    Inner(Box<GoalRun>),
    Use {
        object: u32,
        walk: i64,
        since: Duration,
    },
    Settle {
        until: Duration,
    },
}

#[derive(Debug, Clone, PartialEq)]
struct QuestRun {
    steps: Vec<QuestStep>,
    index: usize,
    step: QuestRunStep,
}

#[derive(Debug, Clone, PartialEq)]
enum Run {
    Fight(FightRun),
    Loot(LootRun),
    Shop(ShopRun),
    Travel(Option<Box<RouteRun>>),
    Recover(RecoverRun),
    Quest(QuestRun),
}

/// A goal being run.
#[derive(Debug, Clone, PartialEq)]
pub struct GoalRun {
    goal: Goal,
    run: Run,
    started: Duration,
    ask: Option<Ask>,
    answer: Option<String>,
    progress: String,
}

/// What a running goal needs from the agent's session state.
pub struct Context<'a> {
    /// The listener (world file, death place).
    pub agent: &'a AgentListener,
    /// Session time.
    pub now: Duration,
}

impl GoalRun {
    /// After a hold (the agent paused, or a player at the window): the hold
    /// stopped the walk and the attack under way, so a step that was
    /// walking or attacking picks up again from where it chooses its
    /// target, and the held time does not count against a step's patience.
    pub fn resume(&mut self, now: Duration) {
        match &mut self.run {
            Run::Fight(f) => f.resume(now),
            Run::Loot(l) => l.resume(now),
            Run::Shop(s) => match &mut s.step {
                Some(ShopStep::Travel(route)) => route.resume(now),
                Some(ShopStep::Approach { .. }) => s.step = None,
                Some(
                    ShopStep::Opening { since, .. }
                    | ShopStep::Selling { since }
                    | ShopStep::Buying { since },
                ) => *since = now,
                None => {}
            },
            Run::Travel(route) => {
                if let Some(route) = route {
                    route.resume(now);
                }
            }
            Run::Recover(r) => match &mut r.step {
                RecoverStep::Alive => {}
                RecoverStep::Travel(route) => route.resume(now),
                RecoverStep::Loot(l) => l.resume(now),
                RecoverStep::Rest { since } => *since = now,
            },
            Run::Quest(q) => match &mut q.step {
                QuestRunStep::Next | QuestRunStep::Settle { .. } => {}
                QuestRunStep::Inner(inner) => inner.resume(now),
                // The same step begins again: its walk to the object.
                QuestRunStep::Use { .. } => q.step = QuestRunStep::Next,
            },
        }
    }

    /// A goal to start; `died_at` is where the character last died (for
    /// `recover`).
    #[must_use]
    pub fn new(goal: Goal, now: Duration, died_at: Option<Position>) -> Self {
        let run = match &goal {
            Goal::Fight(f) => Run::Fight(FightRun {
                max_distance: f.max_distance,
                goal: f.clone(),
                step: FightStep::Pick,
                kills: 0,
                left: BTreeSet::new(),
            }),
            Goal::Loot(l) => Run::Loot(LootRun::new(l.clone())),
            Goal::Shop(s) => Run::Shop(ShopRun {
                goal: s.clone(),
                step: None,
            }),
            Goal::Travel { .. } => Run::Travel(None),
            Goal::Recover(r) => Run::Recover(RecoverRun {
                goal: r.clone(),
                step: RecoverStep::Alive,
                corpse_at: died_at,
            }),
            Goal::Quest(steps) => Run::Quest(QuestRun {
                steps: steps.clone(),
                index: 0,
                step: QuestRunStep::Next,
            }),
        };
        Self {
            goal,
            run,
            started: now,
            ask: None,
            answer: None,
            progress: String::new(),
        }
    }

    /// The goal's kind.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        self.goal.kind()
    }

    /// The agent answers the open question.
    ///
    /// # Errors
    /// No question is open, or the answer is not one it takes.
    pub fn answer(&mut self, choice: &str) -> Result<(), String> {
        let Some(ask) = &self.ask else {
            return Err("the goal asks nothing".into());
        };
        let choice = choice.trim().to_ascii_lowercase();
        if !ask.options.contains(&choice.as_str()) {
            return Err(format!("answer one of: {}", ask.options.join(", ")));
        }
        self.answer = Some(choice);
        self.ask = None;
        Ok(())
    }

    /// How it stands, as `goal.status` answers.
    #[must_use]
    pub fn status(&self, now: Duration) -> Node {
        object([
            ("kind", text(self.kind())),
            (
                "seconds",
                integer(now.saturating_sub(self.started).as_secs()),
            ),
            ("progress", text(&self.progress)),
            (
                "asking",
                optional(self.ask.as_ref(), |a| {
                    object([
                        ("question", text(&a.question)),
                        ("options", array(a.options.iter().map(|o| text(o)))),
                    ])
                }),
            ),
        ])
    }

    /// The event that the goal moved on (`state`: started, done, failed,
    /// stopped, asking).
    #[must_use]
    pub fn event(&self, state: &str, reason: Option<&str>) -> Observation {
        let mut members = vec![
            ("state", text(state)),
            ("kind", text(self.kind())),
            ("progress", text(&self.progress)),
            ("reason", optional(reason, text)),
        ];
        if let Some(a) = &self.ask {
            members.push(("question", text(&a.question)));
            members.push(("options", array(a.options.iter().map(|o| text(o)))));
        }
        ("goal", object(members))
    }

    fn ask(&mut self, question: String, options: &[&'static str], out: &mut Vec<Observation>) {
        if self.ask.is_none() {
            self.ask = Some(Ask {
                question,
                options: options.to_vec(),
            });
            out.push(self.event("asking", None));
            let a = self
                .ask
                .as_ref()
                .map(|a| (a.question.clone(), a.options.clone()));
            if let Some((question, options)) = a {
                out.push((
                    "ask",
                    object([
                        ("goal", text(self.kind())),
                        ("question", text(&question)),
                        ("options", array(options.iter().map(|o| text(o)))),
                    ]),
                ));
            }
        }
    }

    /// One pass.
    pub fn tick(
        &mut self,
        binding: &mut PluginBinding<'_>,
        cx: &Context<'_>,
        out: &mut Vec<Observation>,
    ) -> GoalOutcome {
        if self.ask.is_some() {
            return GoalOutcome::Going;
        }
        let answer = self.answer.take();
        let quest = matches!(self.run, Run::Quest(_));
        if answer.as_deref() == Some("stop") || (answer.as_deref() == Some("skip") && !quest) {
            let _ = binding.combat_abort_attack();
            out.push(self.event("done", Some("the agent said so")));
            return GoalOutcome::Done;
        }
        let mut run = std::mem::replace(&mut self.run, Run::Travel(None));
        let result = match &mut run {
            Run::Fight(f) => self.fight(f, binding, cx, answer.as_deref(), out),
            Run::Loot(l) => match l.tick(binding, cx.now) {
                Ok(Some(_)) => Step::Done,
                Ok(None) => Step::Going,
                Err(why) => Step::Stuck(why),
            },
            Run::Shop(s) => shop(s, binding, cx, out),
            Run::Travel(route) => travel(route, &self.goal, binding, cx, out),
            Run::Recover(r) => recover(r, binding, cx, out),
            Run::Quest(q) => self.quest(q, binding, cx, answer.as_deref(), out),
        };
        self.run = run;
        match result {
            Step::Going => GoalOutcome::Going,
            Step::Done => {
                out.push(self.event("done", None));
                GoalOutcome::Done
            }
            Step::Stuck(why) => {
                self.progress = why.clone();
                self.ask(why, &["retry", "skip", "stop"], out);
                // A retry starts the goal's stuck part again.
                self.restart_stuck();
                GoalOutcome::Going
            }
            Step::Failed(why) => {
                out.push(self.event("failed", Some(&why)));
                GoalOutcome::Failed(why)
            }
        }
    }

    fn restart_stuck(&mut self) {
        match &mut self.run {
            Run::Fight(f) => f.step = FightStep::Pick,
            Run::Loot(l) => l.step = LootStep::Pick,
            Run::Shop(s) => s.step = None,
            Run::Travel(route) => *route = None,
            Run::Recover(r) => r.step = RecoverStep::Alive,
            Run::Quest(q) => q.step = QuestRunStep::Next,
        }
    }

    fn fight(
        &mut self,
        f: &mut FightRun,
        binding: &mut PluginBinding<'_>,
        cx: &Context<'_>,
        answer: Option<&str>,
        out: &mut Vec<Observation>,
    ) -> Step {
        let now = cx.now;
        match answer {
            Some("widen") => f.max_distance *= 2.0,
            Some("wait") => {
                f.step = FightStep::Waiting {
                    until: now + WAIT_AFTER_ASK,
                }
            }
            _ => {}
        }
        let elapsed = now.saturating_sub(self.started);
        let finished = f.goal.kills.is_some_and(|k| f.kills >= k)
            || f.goal.seconds.is_some_and(|s| elapsed.as_secs() >= s);
        self.progress = format!("{} kills", f.kills);
        if finished && !matches!(f.step, FightStep::Loot(_)) {
            let _ = binding.combat_abort_attack();
            return Step::Done;
        }
        match &mut f.step {
            FightStep::Waiting { until } => {
                if now >= *until {
                    f.step = FightStep::Pick;
                }
                Step::Going
            }
            FightStep::Loot(l) => match l.tick(binding, now) {
                Ok(Some(_)) | Err(_) => {
                    f.step = FightStep::Pick;
                    Step::Going
                }
                Ok(None) => Step::Going,
            },
            FightStep::Pick => {
                if binding.combat_snapshot().mode != f.goal.mode {
                    let r = binding.combat_enter_mode(f.goal.mode);
                    if !taken(&snake_name(r.status)) {
                        return Step::Stuck(r.notice.unwrap_or_else(|| {
                            format!("cannot enter {} mode", snake_name(f.goal.mode))
                        }));
                    }
                    f.step = FightStep::Mode { since: now };
                    return Step::Going;
                }
                let wanted = |name: &str| {
                    let name = name.to_lowercase();
                    f.goal.names.is_empty()
                        || f.goal
                            .names
                            .iter()
                            .any(|n| name.contains(&n.to_lowercase()))
                };
                let target = binding
                    .combat_hostile_targets(f.max_distance)
                    .into_iter()
                    .filter(|t| !t.is_dead && !f.left.contains(&t.object_id) && wanted(&t.name))
                    .min_by(|a, b| a.distance.total_cmp(&b.distance));
                let Some(target) = target else {
                    if let Some(rules) = &f.goal.loot {
                        let mut l = LootRun::new(rules.clone());
                        if l.has_work(binding) {
                            l.step = LootStep::Pick;
                            f.step = FightStep::Loot(Box::new(l));
                            return Step::Going;
                        }
                    }
                    self.ask(
                        format!("no creature to fight within {} m", f.max_distance),
                        &["wait", "widen", "stop"],
                        out,
                    );
                    return Step::Going;
                };
                if f.goal.approach > 0.0 && target.distance > f.goal.approach {
                    let status =
                        binding.navigation_go_to(AGENT_OWNER, (target.object_id, f.goal.approach));
                    if status != NavigationStatus::Accepted {
                        f.left.insert(target.object_id);
                        return Step::Going;
                    }
                    f.step = FightStep::Approach {
                        target: target.object_id,
                        walk: binding.navigation_go_to_report().sequence,
                        since: now,
                    };
                    return Step::Going;
                }
                f.step = attack(binding, &f.goal, target.object_id, now, 0, &mut f.left);
                Step::Going
            }
            FightStep::Mode { since } => {
                if binding.combat_snapshot().mode == f.goal.mode {
                    f.step = FightStep::Pick;
                } else if now.saturating_sub(*since) > STEP_PATIENCE {
                    return Step::Stuck(format!(
                        "the character did not enter {} mode",
                        snake_name(f.goal.mode)
                    ));
                }
                Step::Going
            }
            FightStep::Approach {
                target,
                walk,
                since,
            } => {
                let target = *target;
                let report = binding.navigation_go_to_report();
                let alive = alive(binding, target, f.max_distance * 2.0);
                if !alive {
                    f.step = FightStep::Pick;
                } else if report.sequence != *walk
                    || matches!(
                        report.state,
                        GoToState::NoRoute
                            | GoToState::Blocked
                            | GoToState::Lost
                            | GoToState::Stopped
                            | GoToState::Interrupted
                    )
                    || now.saturating_sub(*since) > STEP_PATIENCE
                {
                    f.left.insert(target);
                    f.step = FightStep::Pick;
                } else if matches!(
                    report.state,
                    GoToState::Arrived | GoToState::ArrivedWithoutSight
                ) {
                    f.step = attack(binding, &f.goal, target, now, 0, &mut f.left);
                }
                Step::Going
            }
            FightStep::Attack {
                target,
                since,
                retries,
            } => {
                let (target, since, retries) = (*target, *since, *retries);
                let still = binding
                    .combat_hostile_targets(f.max_distance * 2.0)
                    .into_iter()
                    .find(|t| t.object_id == target);
                match still {
                    Some(t) if !t.is_dead => {
                        if now.saturating_sub(since) > TARGET_PATIENCE {
                            let _ = binding.combat_abort_attack();
                            f.left.insert(target);
                            f.step = FightStep::Pick;
                        } else if !binding.combat_snapshot().repeat_attack_in_progress
                            && !binding.combat_snapshot().request_in_progress
                        {
                            if retries >= ATTACK_RETRIES {
                                f.left.insert(target);
                                f.step = FightStep::Pick;
                            } else {
                                f.step = attack(
                                    binding,
                                    &f.goal,
                                    target,
                                    since,
                                    retries + 1,
                                    &mut f.left,
                                );
                            }
                        }
                    }
                    Some(_) => {
                        f.kills += 1;
                        out.push((
                            "goal",
                            object([
                                ("state", text("kill")),
                                ("kind", text("fight")),
                                ("target", integer(target)),
                                ("kills", integer(f.kills)),
                            ]),
                        ));
                        f.step = FightStep::Pick;
                    }
                    None => f.step = FightStep::Pick,
                }
                Step::Going
            }
        }
    }

    fn quest(
        &mut self,
        q: &mut QuestRun,
        binding: &mut PluginBinding<'_>,
        cx: &Context<'_>,
        answer: Option<&str>,
        out: &mut Vec<Observation>,
    ) -> Step {
        let now = cx.now;
        if answer == Some("skip") {
            q.index += 1;
            q.step = QuestRunStep::Next;
        }
        loop {
            let Some(step) = q.steps.get(q.index).cloned() else {
                return Step::Done;
            };
            self.progress = format!("step {} of {}", q.index + 1, q.steps.len());
            let moved = match &mut q.step {
                QuestRunStep::Next => match begin_quest_step(&step, binding, now, cx) {
                    Ok(next) => {
                        q.step = next;
                        false
                    }
                    Err(why) => return Step::Stuck(format!("step {}: {why}", q.index + 1)),
                },
                QuestRunStep::Inner(inner) => {
                    let outcome = inner.tick(binding, cx, out);
                    if let Some(a) = inner.ask.take() {
                        // The inner goal's question is the quest's.
                        self.ask(a.question, &a.options, out);
                        q.step = QuestRunStep::Next;
                        return Step::Going;
                    }
                    match outcome {
                        GoalOutcome::Going => return Step::Going,
                        GoalOutcome::Done => true,
                        GoalOutcome::Failed(why) => {
                            return Step::Stuck(format!("step {}: {why}", q.index + 1));
                        }
                    }
                }
                QuestRunStep::Use {
                    object,
                    walk,
                    since,
                } => {
                    let report = binding.navigation_go_to_report();
                    if report.sequence != *walk || now.saturating_sub(*since) > STEP_PATIENCE {
                        return Step::Stuck(format!(
                            "step {}: the walk did not get there",
                            q.index + 1
                        ));
                    }
                    match report.state {
                        GoToState::Arrived | GoToState::ArrivedWithoutSight => {
                            let r = binding.world_activate(*object);
                            if !taken(&snake_name(r.status)) {
                                return Step::Stuck(r.notice.unwrap_or_else(|| {
                                    format!("step {}: the use was refused", q.index + 1)
                                }));
                            }
                            q.step = QuestRunStep::Settle {
                                until: now + Duration::from_secs(2),
                            };
                            false
                        }
                        GoToState::NoRoute
                        | GoToState::Blocked
                        | GoToState::Lost
                        | GoToState::Stopped
                        | GoToState::Interrupted => {
                            return Step::Stuck(format!("step {}: no way to it", q.index + 1));
                        }
                        _ => return Step::Going,
                    }
                }
                QuestRunStep::Settle { until } => {
                    if now < *until {
                        return Step::Going;
                    }
                    true
                }
            };
            if !moved {
                return Step::Going;
            }
            q.index += 1;
            q.step = QuestRunStep::Next;
        }
    }
}

/// How a goal's part went this pass.
enum Step {
    Going,
    Done,
    /// Cannot go on without the agent: ask.
    Stuck(String),
    /// Cannot go on at all.
    #[allow(dead_code)]
    Failed(String),
}

fn taken(status: &str) -> bool {
    matches!(
        status,
        "started" | "completed" | "sent" | "accepted" | "mode_change_sent" | "already_ready"
    )
}

/// Whether a creature is still there and alive.
fn alive(binding: &PluginBinding<'_>, target: u32, within: f32) -> bool {
    binding
        .combat_hostile_targets(within)
        .iter()
        .any(|t| t.object_id == target && !t.is_dead)
}

fn attack(
    binding: &mut PluginBinding<'_>,
    goal: &FightGoal,
    target: u32,
    since: Duration,
    retries: u32,
    left: &mut BTreeSet<u32>,
) -> FightStep {
    let r = binding.combat_begin_attack(AttackRequest {
        target_id: target,
        height: goal.height,
        power: goal.power,
    });
    if taken(&snake_name(r.status)) {
        FightStep::Attack {
            target,
            since,
            retries,
        }
    } else {
        left.insert(target);
        FightStep::Pick
    }
}

impl LootRun {
    /// After a hold: see [`GoalRun::resume`].
    fn resume(&mut self, now: Duration) {
        match &mut self.step {
            LootStep::Pick => {}
            // Not given up on: picked again.
            LootStep::Approach { .. } => self.step = LootStep::Pick,
            LootStep::Opening { since, .. } | LootStep::Taking { since, .. } => *since = now,
        }
    }
    fn new(goal: LootGoal) -> Self {
        Self {
            goal,
            step: LootStep::Pick,
            done: BTreeSet::new(),
            taken: 0,
        }
    }

    /// The corpses this would open, nearest first.
    fn corpses(&self, binding: &PluginBinding<'_>) -> Vec<(u32, f32)> {
        let me = binding.character_info().map(|c| c.name.to_lowercase());
        let mut found: Vec<(u32, f32)> = binding
            .loot_corpses(self.goal.max_distance)
            .into_iter()
            .filter(|c| !self.done.contains(&c.object_id))
            .filter(|c| {
                let own = me
                    .as_ref()
                    .is_some_and(|me| c.name.to_lowercase().ends_with(&format!(" {me}")));
                if self.goal.own_corpse {
                    own
                } else {
                    !c.has_been_opened && !own
                }
            })
            .map(|c| (c.object_id, c.distance))
            .collect();
        found.sort_by(|a, b| a.1.total_cmp(&b.1));
        found
    }

    fn has_work(&self, binding: &PluginBinding<'_>) -> bool {
        !self.corpses(binding).is_empty()
    }

    fn wanted(&self, item: &ac_plugin::abi::items::InventoryItem) -> bool {
        let name = item.name.to_lowercase();
        self.goal.everything
            || self
                .goal
                .names
                .iter()
                .any(|n| name.contains(&n.to_lowercase()))
            || self.goal.classes.contains(&snake_name(item.object_class))
    }

    /// One pass: `Ok(Some(n))` when no corpse is left (n items taken).
    fn tick(
        &mut self,
        binding: &mut PluginBinding<'_>,
        now: Duration,
    ) -> Result<Option<u32>, String> {
        match self.step.clone() {
            LootStep::Pick => {
                let Some((corpse, distance)) = self.corpses(binding).first().copied() else {
                    return Ok(Some(self.taken));
                };
                if distance > USE_ARRIVAL * 1.5 {
                    let status = binding.navigation_go_to(AGENT_OWNER, (corpse, USE_ARRIVAL));
                    if status != NavigationStatus::Accepted {
                        self.done.insert(corpse);
                        return Ok(None);
                    }
                    self.step = LootStep::Approach {
                        corpse,
                        walk: binding.navigation_go_to_report().sequence,
                        since: now,
                    };
                } else {
                    self.open(binding, corpse, now);
                }
                Ok(None)
            }
            LootStep::Approach {
                corpse,
                walk,
                since,
            } => {
                let report = binding.navigation_go_to_report();
                if report.sequence != walk || now.saturating_sub(since) > STEP_PATIENCE {
                    self.done.insert(corpse);
                    self.step = LootStep::Pick;
                } else {
                    match report.state {
                        GoToState::Arrived | GoToState::ArrivedWithoutSight => {
                            self.open(binding, corpse, now);
                        }
                        GoToState::NoRoute
                        | GoToState::Blocked
                        | GoToState::Lost
                        | GoToState::Stopped
                        | GoToState::Interrupted => {
                            self.done.insert(corpse);
                            self.step = LootStep::Pick;
                        }
                        _ => {}
                    }
                }
                Ok(None)
            }
            LootStep::Opening { corpse, since } => {
                if binding.world_open_container() == corpse {
                    self.step = LootStep::Taking { corpse, since: now };
                } else if now.saturating_sub(since) > Duration::from_secs(10) {
                    self.done.insert(corpse);
                    self.step = LootStep::Pick;
                }
                Ok(None)
            }
            LootStep::Taking { corpse, since } => {
                if binding.world_open_container() != corpse
                    || now.saturating_sub(since) > STEP_PATIENCE
                {
                    self.done.insert(corpse);
                    self.step = LootStep::Pick;
                    return Ok(None);
                }
                if binding.items_state().is_busy {
                    return Ok(None);
                }
                let next = binding.loot_contents().into_iter().find(|i| self.wanted(i));
                match next {
                    Some(item) => {
                        let r = binding.loot_pickup(PickupRequest {
                            object_id: item.object_id,
                            main_pack: false,
                        });
                        let status = snake_name(r.status);
                        if taken(&status) {
                            self.taken += 1;
                        } else if status != "busy" {
                            // What cannot be taken (packs full) ends this
                            // corpse.
                            let _ = binding.loot_close(corpse);
                            self.done.insert(corpse);
                            self.step = LootStep::Pick;
                            return Err(r.notice.unwrap_or_else(|| {
                                format!("{} could not be taken ({status})", item.name)
                            }));
                        }
                    }
                    None => {
                        let _ = binding.loot_close(corpse);
                        self.done.insert(corpse);
                        self.step = LootStep::Pick;
                    }
                }
                Ok(None)
            }
        }
    }

    fn open(&mut self, binding: &mut PluginBinding<'_>, corpse: u32, now: Duration) {
        let r = binding.loot_open(corpse);
        if taken(&snake_name(r.status)) || snake_name(r.status) == "already_open" {
            self.step = LootStep::Opening { corpse, since: now };
        } else {
            self.done.insert(corpse);
            self.step = LootStep::Pick;
        }
    }
}

/// Plans a route to `to` through the agent's world file (or straight to
/// an object of that name in view).
fn start_route(
    binding: &mut PluginBinding<'_>,
    cx: &Context<'_>,
    to: &TravelTarget,
    arrival: f32,
    out: &mut Vec<Observation>,
) -> Result<RouteRun, String> {
    let run = super::agent::route_to(binding, cx.agent, to, arrival).map_err(|e| e.message)?;
    out.push(run.started());
    Ok(run)
}

/// A route moves on: `Ok(true)` there.
fn drive(
    route: &mut RouteRun,
    binding: &mut PluginBinding<'_>,
    now: Duration,
    out: &mut Vec<Observation>,
) -> Result<bool, String> {
    match route.tick(binding, now, out) {
        RouteOutcome::Going => Ok(false),
        RouteOutcome::Arrived => Ok(true),
        RouteOutcome::Failed(why) => Err(why),
    }
}

fn travel(
    route: &mut Option<Box<RouteRun>>,
    goal: &Goal,
    binding: &mut PluginBinding<'_>,
    cx: &Context<'_>,
    out: &mut Vec<Observation>,
) -> Step {
    let Goal::Travel { to, arrival } = goal else {
        return Step::Failed("not a travel goal".into());
    };
    if route.is_none() {
        match start_route(binding, cx, to, *arrival, out) {
            Ok(run) => *route = Some(Box::new(run)),
            Err(why) => return Step::Stuck(why),
        }
    }
    let Some(run) = route.as_mut() else {
        return Step::Going;
    };
    match drive(run, binding, cx.now, out) {
        Ok(true) => Step::Done,
        Ok(false) => Step::Going,
        Err(why) => Step::Stuck(why),
    }
}

fn shop(
    s: &mut ShopRun,
    binding: &mut PluginBinding<'_>,
    cx: &Context<'_>,
    out: &mut Vec<Observation>,
) -> Step {
    let now = cx.now;
    let Some(step) = &mut s.step else {
        if binding.vendor_state().is_open {
            s.step = Some(ShopStep::Selling { since: now });
            return Step::Going;
        }
        // Walk there first when the vendor is not in reach.
        let here = binding.navigation_snapshot().position;
        let near = binding.navigation_find(&FindObject {
            name: s.goal.vendor.clone(),
            near: here,
            maximum_distance_meters: FIND_WITHIN,
        });
        s.step = Some(match near {
            Some(v) => {
                if binding.navigation_go_to(AGENT_OWNER, (v.object_id, USE_ARRIVAL))
                    != NavigationStatus::Accepted
                {
                    return Step::Stuck(format!("no way to {}", s.goal.vendor));
                }
                ShopStep::Approach {
                    vendor: v.object_id,
                    walk: binding.navigation_go_to_report().sequence,
                    since: now,
                }
            }
            None => match start_route(
                binding,
                cx,
                &TravelTarget::Named(s.goal.vendor.clone()),
                USE_ARRIVAL * 2.0,
                out,
            ) {
                Ok(run) => ShopStep::Travel(Box::new(run)),
                Err(why) => return Step::Stuck(why),
            },
        });
        return Step::Going;
    };
    match step {
        ShopStep::Travel(route) => match drive(route, binding, now, out) {
            Ok(true) => {
                s.step = None;
                Step::Going
            }
            Ok(false) => Step::Going,
            Err(why) => Step::Stuck(why),
        },
        ShopStep::Approach {
            vendor,
            walk,
            since,
        } => {
            let vendor = *vendor;
            let report = binding.navigation_go_to_report();
            if report.sequence != *walk || now.saturating_sub(*since) > STEP_PATIENCE {
                return Step::Stuck(format!("the walk to {} did not get there", s.goal.vendor));
            }
            match report.state {
                GoToState::Arrived | GoToState::ArrivedWithoutSight => {
                    let r = binding.world_activate(vendor);
                    if !taken(&snake_name(r.status)) {
                        return Step::Stuck(
                            r.notice
                                .unwrap_or_else(|| format!("{} would not trade", s.goal.vendor)),
                        );
                    }
                    s.step = Some(ShopStep::Opening { vendor, since: now });
                    Step::Going
                }
                GoToState::NoRoute
                | GoToState::Blocked
                | GoToState::Lost
                | GoToState::Stopped
                | GoToState::Interrupted => Step::Stuck(format!("no way to {}", s.goal.vendor)),
                _ => Step::Going,
            }
        }
        ShopStep::Opening { vendor, since } => {
            let v = binding.vendor_state();
            if v.is_open && v.vendor_id == *vendor {
                s.step = Some(ShopStep::Selling { since: now });
            } else if now.saturating_sub(*since) > Duration::from_secs(15) {
                return Step::Stuck(format!("{} did not open its goods", s.goal.vendor));
            }
            Step::Going
        }
        ShopStep::Selling { since } => {
            if binding.vendor_state().is_busy {
                return if now.saturating_sub(*since) > STEP_PATIENCE {
                    Step::Stuck("the vendor stayed busy".into())
                } else {
                    Step::Going
                };
            }
            let sell: Vec<u32> = binding
                .items_owned()
                .into_iter()
                .filter(|i| i.equipped_location == 0)
                .filter(|i| {
                    let name = i.name.to_lowercase();
                    s.goal.sell.iter().any(|n| name.contains(&n.to_lowercase()))
                })
                .map(|i| i.object_id)
                .collect();
            if !sell.is_empty()
                && let Ok(answer) = super::agent::sell(binding, &sell)
                && !ok_of(&answer)
            {
                return Step::Stuck(format!(
                    "selling was refused: {}",
                    crate::agent::to_line(&answer)
                ));
            }
            s.step = Some(ShopStep::Buying { since: now });
            Step::Going
        }
        ShopStep::Buying { since } => {
            let v = binding.vendor_state();
            if v.is_busy {
                return if now.saturating_sub(*since) > STEP_PATIENCE {
                    Step::Stuck("the vendor stayed busy".into())
                } else {
                    Step::Going
                };
            }
            if s.goal.buy.is_empty() {
                return Step::Done;
            }
            let mut wanted = Vec::new();
            for (name, count) in &s.goal.buy {
                let lower = name.to_lowercase();
                let item = v
                    .items
                    .iter()
                    .find(|i| i.name.to_lowercase() == lower)
                    .or_else(|| {
                        v.items
                            .iter()
                            .find(|i| i.name.to_lowercase().contains(&lower))
                    });
                match item {
                    Some(i) => wanted.push((i.template_id, *count)),
                    None => return Step::Stuck(format!("{} sells no {name}", s.goal.vendor)),
                }
            }
            match super::agent::buy(binding, &wanted) {
                Ok(answer) if ok_of(&answer) => Step::Done,
                Ok(answer) => Step::Stuck(format!(
                    "buying was refused: {}",
                    crate::agent::to_line(&answer)
                )),
                Err(e) => Step::Stuck(e.message),
            }
        }
    }
}

fn ok_of(answer: &Node) -> bool {
    match &answer.value {
        ac_host::json::Value::Object(members) => members
            .iter()
            .any(|m| m.name == "ok" && matches!(m.value.value, ac_host::json::Value::Bool(true))),
        _ => false,
    }
}

fn recover(
    r: &mut RecoverRun,
    binding: &mut PluginBinding<'_>,
    cx: &Context<'_>,
    out: &mut Vec<Observation>,
) -> Step {
    let now = cx.now;
    match &mut r.step {
        RecoverStep::Alive => {
            let ready = binding.in_world()
                && !binding.navigation_snapshot().is_portal_space
                && binding.character_info().is_some_and(|c| c.health.0 > 0);
            if !ready {
                return Step::Going;
            }
            r.step = match (&r.corpse_at, r.goal.corpse) {
                (Some(at), true) => {
                    let to = TravelTarget::Point {
                        cell_id: at.cell_id,
                        east_west: at.east_west,
                        north_south: at.north_south,
                        elevation: at.elevation,
                    };
                    match start_route(binding, cx, &to, 5.0, out) {
                        Ok(run) => RecoverStep::Travel(Box::new(run)),
                        Err(why) => {
                            return Step::Stuck(format!("no way back to the corpse: {why}"));
                        }
                    }
                }
                _ => RecoverStep::Rest { since: now },
            };
            Step::Going
        }
        RecoverStep::Travel(route) => match drive(route, binding, now, out) {
            Ok(true) => {
                r.step = RecoverStep::Loot(Box::new(LootRun::new(LootGoal {
                    max_distance: 30.0,
                    names: Vec::new(),
                    classes: Vec::new(),
                    everything: true,
                    own_corpse: true,
                })));
                Step::Going
            }
            Ok(false) => Step::Going,
            Err(why) => Step::Stuck(format!("no way back to the corpse: {why}")),
        },
        RecoverStep::Loot(l) => match l.tick(binding, now) {
            Ok(Some(_)) => {
                r.step = RecoverStep::Rest { since: now };
                Step::Going
            }
            Ok(None) => Step::Going,
            Err(why) => Step::Stuck(why),
        },
        RecoverStep::Rest { since } => {
            let rested = binding.character_info().is_some_and(|c| {
                [c.health, c.stamina, c.mana]
                    .iter()
                    .all(|(current, maximum, _)| {
                        *maximum == 0 || f64::from(*current) >= f64::from(*maximum) * r.goal.rest_to
                    })
            });
            if rested {
                Step::Done
            } else if now.saturating_sub(*since).as_secs() > r.goal.rest_seconds {
                Step::Stuck("the vitals did not come back in time".into())
            } else {
                Step::Going
            }
        }
    }
}

fn begin_quest_step(
    step: &QuestStep,
    binding: &mut PluginBinding<'_>,
    now: Duration,
    cx: &Context<'_>,
) -> Result<QuestRunStep, String> {
    let find = |binding: &PluginBinding<'_>, name: &str, near: Position| {
        binding.navigation_find(&FindObject {
            name: name.to_owned(),
            near,
            maximum_distance_meters: FIND_WITHIN,
        })
    };
    match step {
        QuestStep::Goal(goal) => Ok(QuestRunStep::Inner(Box::new(GoalRun::new(
            (**goal).clone(),
            now,
            cx.agent.died_at(),
        )))),
        QuestStep::Use(name) => {
            let near = binding.navigation_snapshot().position;
            let found = find(binding, name, near)
                .ok_or_else(|| format!("no {name} within {FIND_WITHIN} m"))?;
            if binding.navigation_go_to(AGENT_OWNER, (found.object_id, USE_ARRIVAL))
                != NavigationStatus::Accepted
            {
                return Err(format!("no way to {name}"));
            }
            Ok(QuestRunStep::Use {
                object: found.object_id,
                walk: binding.navigation_go_to_report().sequence,
                since: now,
            })
        }
        QuestStep::Give { item, to } => {
            let near = binding.navigation_snapshot().position;
            let target =
                find(binding, to, near).ok_or_else(|| format!("no {to} within {FIND_WITHIN} m"))?;
            let owned = binding
                .items_owned()
                .into_iter()
                .find(|i| i.name.eq_ignore_ascii_case(item))
                .ok_or_else(|| format!("no {item} in the packs"))?;
            let r = binding.items_give(ItemAmount {
                object_id: owned.object_id,
                target_id: target.object_id,
                amount: 0,
            });
            if !taken(&snake_name(r.status)) {
                return Err(r
                    .notice
                    .unwrap_or_else(|| format!("{item} could not be given")));
            }
            Ok(QuestRunStep::Settle {
                until: now + Duration::from_secs(2),
            })
        }
        QuestStep::Say(words) => {
            match binding.run(crate::session::SessionCommand::Say(words.clone())) {
                super::Ran::Done => Ok(QuestRunStep::Settle { until: now }),
                super::Ran::Refused(why) => Err(why),
                super::Ran::NoConnection => Err("not connected".into()),
            }
        }
        QuestStep::Answer(accept) => {
            let open = binding.dialog_open().ok_or("no question is open")?;
            if binding.dialog_answer((open.context_id, *accept)) {
                Ok(QuestRunStep::Settle { until: now })
            } else {
                Err("the answer was refused".into())
            }
        }
        QuestStep::Wait(seconds) => Ok(QuestRunStep::Settle {
            until: now + Duration::from_secs(*seconds),
        }),
    }
}
