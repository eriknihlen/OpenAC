//! Goals against the runtime owners, through the binding the plugin tests
//! use: holds taken and let go, questions asked when stuck, steps run.

use std::time::Duration;

use super::agent::{AgentListener, serve};
use super::tests::{in_world, with_binding};
use crate::agent::{AgentFeed, AgentRequest, to_line};
use crate::agent_goal::Goal;
use crate::session::Outbox;

fn goal(kind: &str, spec: &str) -> Goal {
    let node = ac_host::json::parse(spec.as_bytes()).unwrap();
    Goal::parse(kind, Some(&node)).unwrap()
}

fn answer(
    agent: &mut AgentListener,
    b: &mut super::PluginBinding<'_>,
    request: AgentRequest,
) -> String {
    to_line(&serve(b, agent, request).expect("answered"))
}

#[test]
fn a_fight_takes_the_combat_hold_and_lets_it_go_when_stopped() {
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let mut agent = AgentListener::default();
        let started = answer(&mut agent, b, AgentRequest::GoalStart(goal("fight", "{}")));
        assert!(
            started.starts_with(r#"{"ok":true,"status":"started""#),
            "{started}"
        );
        assert_eq!(
            b.state.plugin_services.combat_control.as_deref(),
            Some(crate::agent::AGENT_OWNER)
        );
        let status = answer(&mut agent, b, AgentRequest::GoalStatus);
        assert!(status.contains(r#""kind":"fight""#), "{status}");
        let stopped = answer(&mut agent, b, AgentRequest::GoalStop);
        assert!(stopped.contains(r#""status":"stopped""#), "{stopped}");
        assert_eq!(b.state.plugin_services.combat_control, None);
        let none = answer(&mut agent, b, AgentRequest::GoalStatus);
        assert_eq!(none, "null");
    });
}

#[test]
fn a_fight_is_refused_while_a_plugin_holds_combat() {
    let mut state = in_world();
    state.plugin_services.combat_control = Some("example.bot".into());
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let mut agent = AgentListener::default();
        let refused = answer(&mut agent, b, AgentRequest::GoalStart(goal("fight", "{}")));
        assert!(
            refused.starts_with(r#"{"ok":false,"status":"refused""#),
            "{refused}"
        );
        assert!(!agent.is_driving());
        // A goal that does not fight runs beside it.
        let shop = goal(
            "shop",
            r#"{"vendor":"Grocer","buy":[{"name":"Mana Stone"}]}"#,
        );
        let started = answer(&mut agent, b, AgentRequest::GoalStart(shop));
        assert!(started.contains(r#""status":"started""#), "{started}");
    });
}

#[test]
fn a_fight_with_nothing_near_asks_and_stops_when_told() {
    let mut state = in_world();
    let mut outbox = Outbox::new();
    let (to, heard) = std::sync::mpsc::channel();
    with_binding(&mut state, &mut outbox, |b| {
        let mut agent = AgentListener::default();
        agent.listen(Some(to));
        // Whether the mode change is refused, never confirmed (no server
        // here) or not needed, nothing to fight ends in a question.
        answer(&mut agent, b, AgentRequest::GoalStart(goal("fight", "{}")));
        for second in [1, 2, 70, 71] {
            agent.pass(b, Duration::from_secs(second));
        }
        let status = answer(&mut agent, b, AgentRequest::GoalStatus);
        assert!(status.contains(r#""asking":{"question":"#), "{status}");
        let wrong = answer(&mut agent, b, AgentRequest::GoalAnswer("dance".into()));
        assert!(wrong.contains(r#""status":"refused""#), "{wrong}");
        let ok = answer(&mut agent, b, AgentRequest::GoalAnswer("stop".into()));
        assert!(ok.contains(r#""status":"accepted""#), "{ok}");
        agent.pass(b, Duration::from_secs(72));
        assert!(!agent.is_driving(), "the goal ended");
    });
    let kinds: Vec<String> = heard
        .try_iter()
        .filter_map(|f| match f {
            AgentFeed::Derived { kind, data } => Some(format!("{kind}:{}", to_line(&data))),
            _ => None,
        })
        .collect();
    assert!(kinds.iter().any(|k| k.starts_with("ask:")), "{kinds:?}");
    assert!(
        kinds
            .iter()
            .any(|k| k.starts_with("goal:") && k.contains(r#""state":"done""#)),
        "{kinds:?}"
    );
}

#[test]
fn a_quest_runs_its_steps_in_order() {
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let mut agent = AgentListener::default();
        let quest = goal("quest", r#"{"steps":[{"wait":1},{"say":"hello there"}]}"#);
        answer(&mut agent, b, AgentRequest::GoalStart(quest));
        agent.pass(b, Duration::from_secs(10));
        agent.pass(b, Duration::from_secs(12));
        agent.pass(b, Duration::from_secs(13));
        assert!(!agent.is_driving(), "the quest is done");
    });
    assert!(!outbox.is_empty(), "the words went to the server");
}

#[test]
fn a_quest_step_that_cannot_be_done_asks() {
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let mut agent = AgentListener::default();
        let quest = goal("quest", r#"{"steps":[{"use":"Nobody Here"}]}"#);
        answer(&mut agent, b, AgentRequest::GoalStart(quest));
        agent.pass(b, Duration::from_secs(1));
        let status = answer(&mut agent, b, AgentRequest::GoalStatus);
        assert!(status.contains("no Nobody Here within"), "{status}");
        answer(&mut agent, b, AgentRequest::GoalAnswer("skip".into()));
        agent.pass(b, Duration::from_secs(2));
        assert!(!agent.is_driving(), "skipped to the end");
    });
}

#[test]
fn a_paused_agent_or_a_player_at_the_window_holds_the_goal() {
    use crate::agent::AgentPause;
    let mut agent = AgentListener::default();
    assert!(agent.blocked(false).is_none());
    // A player at the window overrides the agent, unless it may act then.
    assert!(agent.blocked(true).is_some());
    agent.pause(AgentPause::ActWithWindow(true));
    assert!(agent.blocked(true).is_none());
    agent.pause(AgentPause::Player(true));
    assert!(agent.blocked(false).unwrap().contains("paused"));
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let quest = goal("quest", r#"{"steps":[{"say":"not while paused"}]}"#);
        answer(&mut agent, b, AgentRequest::GoalStart(quest));
        agent.pass(b, Duration::from_secs(1));
        agent.pass(b, Duration::from_secs(2));
        assert!(agent.is_driving(), "the goal waits while paused");
    });
    assert!(outbox.is_empty(), "nothing was said while paused");
    agent.pause(AgentPause::Player(false));
    with_binding(&mut state, &mut outbox, |b| {
        agent.pass(b, Duration::from_secs(3));
        agent.pass(b, Duration::from_secs(4));
        assert!(!agent.is_driving(), "the goal ran once resumed");
    });
    assert!(!outbox.is_empty());
}

#[test]
fn the_agent_never_lifts_the_players_pause() {
    use crate::agent::AgentPause;
    let mut agent = AgentListener::default();
    agent.pause(AgentPause::Player(true));
    agent.pause(AgentPause::Agent(false));
    assert!(
        agent.blocked(false).unwrap().contains("player"),
        "the agent's resume leaves the player's pause"
    );
    agent.pause(AgentPause::Agent(true));
    agent.pause(AgentPause::Player(false));
    assert!(
        agent.blocked(false).is_none(),
        "the player's resume lifts both"
    );
}
