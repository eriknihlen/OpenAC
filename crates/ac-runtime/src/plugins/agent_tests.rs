//! The agent bridge's requests against the runtime owners, through the
//! same binding the plugin tests use.

use std::sync::mpsc;

use ac_plugin::abi::Event;
use ac_plugin::abi::world::{ObjectChange, ObjectChangeKind};

use super::agent::{AgentListener, serve};
use super::tests::{PLAYER, in_world, with_binding};
use super::*;
use crate::agent::{AgentFeed, AgentRequest, GoToTarget, to_line};
use crate::communication::CommunicationPaths;
use crate::session::Outbox;

fn line(binding: &mut PluginBinding<'_>, request: AgentRequest) -> String {
    to_line(&serve(binding, &mut AgentListener::default(), request).expect("answered"))
}

#[test]
fn state_names_the_character_in_the_world() {
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let answer = line(b, AgentRequest::State);
        assert!(
            answer.starts_with(r#"{"in_world":true,"character":{"id":"#),
            "{answer}"
        );
        assert!(answer.contains(&format!(r#""id":{PLAYER}"#)), "{answer}");
        // Nothing is open and nothing is selected.
        assert!(answer.contains(r#""question":null"#), "{answer}");
        assert!(answer.contains(r#""vendor":null"#), "{answer}");
        assert!(
            answer.contains(r#""selection":{"selected":null"#),
            "{answer}"
        );
    });
}

#[test]
fn character_reads_the_ranks_and_experience_the_plugins_read() {
    // The fixture character of the plugin tests: melee defence (6) at 37
    // ranks and 4242 spent, endurance (2) at 11 ranks and 1234 spent.
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let answer = line(b, AgentRequest::Character);
        assert!(
            answer.contains(r#""id":6,"name":"#)
                && answer.contains(r#""ranks":37,"xp_spent":4242"#),
            "{answer}"
        );
        assert!(answer.contains(r#""ranks":11,"xp_spent":1234"#), "{answer}");
    });
}

#[test]
fn before_the_world_actions_are_unavailable_and_reads_are_empty() {
    let mut state = SessionState::new(CommunicationPaths::default());
    let (events, _host) = mpsc::channel();
    let mut binding = PluginBinding::offline(&mut state, &events, 0);
    let answer = line(&mut binding, AgentRequest::State);
    assert!(
        answer.starts_with(r#"{"in_world":false,"character":null"#),
        "{answer}"
    );
    assert_eq!(line(&mut binding, AgentRequest::Inventory), "[]");
    let give = line(
        &mut binding,
        AgentRequest::Give {
            item: 1,
            target: 2,
            amount: 0,
        },
    );
    assert!(
        give.starts_with(r#"{"ok":false,"status":"unavailable""#),
        "{give}"
    );
    let walk = line(
        &mut binding,
        AgentRequest::GoTo {
            target: GoToTarget::Object(5),
            arrival: 1.0,
        },
    );
    assert!(walk.starts_with(r#"{"ok":false"#), "{walk}");
    assert!(binding.deferred.is_empty());
}

#[test]
fn an_answer_needs_an_open_question() {
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let answer = line(
            b,
            AgentRequest::Answer {
                accept: true,
                context: None,
            },
        );
        assert_eq!(
            answer,
            r#"{"ok":false,"status":"unavailable","notice":"no question is open"}"#
        );
    });
}

#[test]
fn speech_goes_to_the_server() {
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let answer = line(b, AgentRequest::Say("hello".into()));
        assert!(
            answer.starts_with(r#"{"ok":true,"status":"sent""#),
            "{answer}"
        );
    });
    assert!(!outbox.is_empty(), "the speech went out");
}

#[test]
fn a_spell_named_that_does_not_exist_is_a_bad_request() {
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let error = serve(
            b,
            &mut AgentListener::default(),
            AgentRequest::Cast {
                spell: crate::agent::SpellRef::Name("No Such Spell".into()),
                target: None,
            },
        )
        .unwrap_err();
        assert_eq!(error.code, crate::agent::codes::BAD_PARAMS);
    });
}

#[test]
fn the_listener_hears_events_but_not_the_plugins_chat_copy() {
    let mut listener = AgentListener::default();
    // Nobody listens: nothing is kept.
    listener.hear_event(&Event::LoginComplete);
    let (to, heard) = mpsc::channel();
    listener.listen(Some(to));
    listener.hear_event(&Event::ObjectChanged(ObjectChange {
        object_id: 9,
        kind: ObjectChangeKind::Created,
        ..ObjectChange::default()
    }));
    listener.hear_event(&Event::StatusTextReceived("twice".into()));
    listener.hear_host_events(&[crate::session::HostEvent::StatusNotice {
        sequence: 1,
        text: "once".into(),
    }]);
    let got: Vec<AgentFeed> = heard.try_iter().collect();
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(matches!(&got[0], AgentFeed::Plugin(e) if matches!(**e, Event::ObjectChanged(_))));
    assert!(matches!(&got[1], AgentFeed::Status(t) if t == "once"));
    // A listener that has gone is forgotten.
    drop(heard);
    listener.hear_event(&Event::LoginComplete);
    assert!(!listener.is_listening());
}

#[test]
fn the_watch_seeds_quietly_then_tells_only_changes() {
    use std::time::Duration;
    let mut state = in_world();
    let mut outbox = Outbox::new();
    let mut watch = super::agent_watch::AgentWatch::default();
    with_binding(&mut state, &mut outbox, |b| {
        // The first reading only seeds: entering the world is no change.
        let first = watch.observe(b, Duration::from_secs(1));
        assert!(first.is_empty(), "{first:?}");
        // Nothing changed a second later.
        let again = watch.observe(b, Duration::from_secs(2));
        assert!(again.is_empty(), "{again:?}");
        // Ten minutes in the world without experience is told once.
        let later = watch.observe(b, Duration::from_secs(1 + 10 * 60));
        let kinds: Vec<&str> = later.iter().map(|(k, _)| *k).collect();
        if super::character::experience(b.state).is_some() {
            assert_eq!(kinds, ["no_experience"]);
        } else {
            assert!(kinds.is_empty(), "{kinds:?}");
        }
    });
}

#[test]
fn the_watch_forgets_a_stay_that_ended() {
    let mut state = SessionState::new(CommunicationPaths::default());
    let (events, _host) = mpsc::channel();
    let mut binding = PluginBinding::offline(&mut state, &events, 0);
    let mut watch = super::agent_watch::AgentWatch::default();
    assert!(
        watch
            .observe(&mut binding, std::time::Duration::from_secs(1))
            .is_empty()
    );
}

#[test]
fn travel_without_a_world_file_says_how_to_get_one() {
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let mut agent = AgentListener::default();
        let error = serve(
            b,
            &mut agent,
            AgentRequest::Travel {
                to: crate::agent::TravelTarget::Named("Nowhere In Particular".into()),
                arrival: 2.0,
            },
        )
        .unwrap_err();
        assert!(error.message.contains("OPENAC_AGENT_WORLD"), "{error}");
        let places = serve(
            b,
            &mut agent,
            AgentRequest::Places {
                name: None,
                limit: 5,
            },
        )
        .unwrap();
        assert_eq!(to_line(&places), "[]");
        let status = serve(b, &mut agent, AgentRequest::RouteStatus).unwrap();
        assert_eq!(to_line(&status), "null");
        assert!(!agent.is_driving());
    });
}

#[test]
fn a_route_leg_that_cannot_be_taken_fails_with_the_reason_and_a_stuck_event() {
    use crate::agent_route::{Leg, Route, position};
    let mut state = in_world();
    let mut outbox = Outbox::new();
    with_binding(&mut state, &mut outbox, |b| {
        let route = Route {
            legs: vec![Leg::Item {
                item: "A Gem Nobody Carries".into(),
                to: position(0x1010_0001, 0.0, 0.0, 0.0),
                place: "Somewhere".into(),
            }],
            seconds: 3.0,
        };
        let mut run = super::agent_route_run::RouteRun::new(route, "Somewhere".into(), 2.0, 120.0);
        let mut out = Vec::new();
        let outcome = run.tick(b, std::time::Duration::from_secs(1), &mut out);
        assert!(
            matches!(&outcome, super::agent_route_run::RouteOutcome::Failed(why) if why.contains("no A Gem Nobody Carries")),
            "{outcome:?}"
        );
        let kinds: Vec<&str> = out.iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds, ["route", "route", "stuck"]);
        assert!(to_line(&out[1].1).contains(r#""state":"failed""#));
    });
}
