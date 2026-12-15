//! The world graph and its planner, from small world files written here
//! (places are made up; only the shapes matter).

use super::*;

/// Two towns far apart outdoors, joined by a portal; a dungeon reached by
/// a portal from the first town; a gem anywhere to the second town for
/// those who carry it; a level-limited portal.
const WORLD: &str = r#"{
  "version": 1,
  "weights": {"walk_meters_per_second": 5, "max_walk_meters": 1000},
  "places": [
    {"id": "a-square", "name": "Town A Square", "kind": "town", "cell": "0x10100001", "east_west": 0.0, "north_south": 0.0},
    {"id": "a-portal", "name": "Town A Portal", "kind": "portal", "cell": "0x10100002", "east_west": 0.5, "north_south": 0.0, "aliases": ["A gate"]},
    {"id": "b-square", "name": "Town B Square", "kind": "town", "cell": "0x60600001", "east_west": 40.0, "north_south": 40.0},
    {"id": "b-vendor", "name": "Town B Grocer", "kind": "vendor", "cell": "0x60600105", "east_west": 40.1, "north_south": 40.0},
    {"id": "deep", "name": "Deep Hall", "kind": "dungeon", "cell": "0x01DA0102", "east_west": 0.0, "north_south": 0.0},
    {"id": "high", "name": "High Hall", "kind": "dungeon", "cell": "0x02DA0102", "east_west": 0.0, "north_south": 0.0}
  ],
  "links": [
    {"from": "a-portal", "to": "b-square", "kind": "portal", "object": "Portal to Town B", "seconds": 12, "two_way": true},
    {"from": "a-portal", "to": "deep", "kind": "portal", "object": "Deep Portal"},
    {"from": "a-square", "to": "high", "kind": "portal", "object": "High Portal", "min_level": 80},
    {"from": "*", "to": "b-square", "kind": "gem", "item": "Town B Gem", "seconds": 3}
  ]
}"#;

fn world() -> WorldGraph {
    WorldGraph::parse(WORLD).expect("the world file reads")
}

fn at_town_a() -> RouteContext {
    RouteContext {
        from: position(0x1010_0001, 0.01, 0.0, 0.0),
        level: Some(20),
        ..RouteContext::default()
    }
}

fn kinds(route: &Route) -> Vec<&'static str> {
    route
        .legs
        .iter()
        .map(|l| match l {
            Leg::Walk { .. } => "walk",
            Leg::Use { .. } => "use",
            Leg::Recall { .. } => "recall",
            Leg::Item { .. } => "item",
            Leg::Spell { .. } => "spell",
        })
        .collect()
}

#[test]
fn places_are_found_by_id_name_alias_or_a_unique_part() {
    let w = world();
    assert_eq!(w.find("a-square"), Ok(0));
    assert_eq!(w.find("town b grocer"), Ok(3));
    assert_eq!(w.find("A GATE"), Ok(1));
    assert_eq!(w.find("grocer"), Ok(3));
    assert!(w.find("square").unwrap_err().contains("several"));
    assert!(w.find("nowhere").unwrap_err().contains("no place"));
    assert_eq!(w.places_matching(Some("dungeon")).len(), 2);
}

#[test]
fn a_far_town_is_reached_through_the_portal_not_a_long_walk() {
    let route = world().plan(&at_town_a(), &RouteGoal::Place(3)).unwrap();
    // Walk to the portal, use it, walk to the grocer (same landblock).
    assert_eq!(kinds(&route), ["walk", "use", "walk"]);
    let Leg::Use {
        object, teleports, ..
    } = &route.legs[1]
    else {
        panic!("{route:?}");
    };
    assert_eq!(object, "Portal to Town B");
    assert!(teleports);
}

#[test]
fn a_gem_in_the_packs_is_quicker_than_walking_to_the_portal() {
    let mut context = at_town_a();
    context.items.push("town b gem".into());
    let route = world().plan(&context, &RouteGoal::Place(2)).unwrap();
    assert_eq!(kinds(&route), ["item"]);
    assert!((route.seconds - 3.0).abs() < 1e-9);
}

#[test]
fn a_portal_with_a_level_limit_is_refused_with_the_reason() {
    let error = world()
        .plan(&at_town_a(), &RouteGoal::Place(5))
        .unwrap_err();
    assert!(error.contains("levels 80"), "{error}");
    let mut strong = at_town_a();
    strong.level = Some(90);
    let route = world().plan(&strong, &RouteGoal::Place(5)).unwrap();
    assert_eq!(kinds(&route), ["walk", "use"]);
}

#[test]
fn a_two_way_link_leads_back() {
    let context = RouteContext {
        from: position(0x6060_0001, 40.0, 40.0, 0.0),
        level: Some(20),
        ..RouteContext::default()
    };
    let route = world().plan(&context, &RouteGoal::Place(0)).unwrap();
    assert_eq!(kinds(&route), ["use", "walk"]);
}

#[test]
fn a_recall_is_taken_when_it_lands_near_the_goal() {
    let mut context = at_town_a();
    context.recalls.push((
        RecallKind::Lifestone,
        position(0x6060_0003, 40.05, 40.0, 0.0),
    ));
    let route = world().plan(&context, &RouteGoal::Place(3)).unwrap();
    assert_eq!(kinds(&route), ["recall", "walk"]);
}

#[test]
fn a_point_with_no_way_there_says_so() {
    let goal = RouteGoal::Point(position(0x7070_0001, 60.0, 60.0, 0.0));
    let error = world().plan(&at_town_a(), &goal).unwrap_err();
    assert!(error.contains("no way there"), "{error}");
}

#[test]
fn a_near_point_outdoors_is_a_plain_walk() {
    let goal = RouteGoal::Point(position(0x1010_0003, 1.0, 1.0, 0.0));
    let route = world().plan(&at_town_a(), &goal).unwrap();
    assert_eq!(kinds(&route), ["walk"]);
}

#[test]
fn bad_world_files_are_refused_with_what_is_wrong() {
    for (text, says) in [
        ("[", "not JSON"),
        (r#"{"version": 2}"#, "version 2"),
        (r#"{"places": [{"id": "x"}]}"#, "no cell"),
        (
            r#"{"places": [{"id": "x", "cell": 1, "east_west": 0, "north_south": 0}, {"id": "X", "cell": 1, "east_west": 0, "north_south": 0}]}"#,
            "twice",
        ),
        (
            r#"{"places": [{"id": "x", "cell": 1, "east_west": 0, "north_south": 0}], "links": [{"from": "x", "to": "y"}]}"#,
            "no place y",
        ),
        (
            r#"{"places": [{"id": "x", "cell": 1, "east_west": 0, "north_south": 0}], "links": [{"from": "x", "to": "x", "kind": "portal"}]}"#,
            "names its object",
        ),
        (
            r#"{"places": [{"id": "x", "cell": 1, "east_west": 0, "north_south": 0}], "links": [{"from": "*", "to": "x", "kind": "portal", "object": "p"}]}"#,
            "starts anywhere",
        ),
        (r#"{"weights": {"max_walk_meters": 0}}"#, "above 0"),
    ] {
        let error = WorldGraph::parse(text).unwrap_err();
        assert!(error.contains(says), "{text}: {error}");
    }
}

#[test]
fn a_long_walk_outdoors_is_cut_into_steps_on_the_map() {
    let from = position(0x1010_0001, 0.0, 0.0, 0.0);
    let to = position(0x1010_0001, 1.0, 0.0, 0.0);
    let steps = walk_steps(&from, &to, 100.0);
    // 240 metres in steps of at most 100: three.
    assert_eq!(steps.len(), 3);
    assert_eq!(steps.last(), Some(&to));
    for pair in steps.windows(2) {
        assert!(pair[0].horizontal_distance_metres(&pair[1]) <= 100.0 + 1e-6);
    }
    // Each step names the landblock under it, as Position::from_cell reads
    // it back to the same point.
    for step in &steps[..2] {
        let local = step.landblock_local();
        assert!((0.0..192.0).contains(&local[0]), "{local:?}");
        assert!((0.0..192.0).contains(&local[1]), "{local:?}");
        assert!(step.is_outdoor);
    }
    // Indoors the planner is handed the goal at once.
    let inside = position(0x01DA_0102, 0.0, 0.0, 0.0);
    assert_eq!(walk_steps(&from, &inside, 100.0), vec![inside]);
}

#[test]
fn routes_are_written_with_their_legs() {
    let route = world().plan(&at_town_a(), &RouteGoal::Place(3)).unwrap();
    let line = crate::agent::to_line(&route_json(&route));
    assert!(
        line.contains(r#""kind":"use","object":"Portal to Town B""#),
        "{line}"
    );
    assert!(line.contains(r#""place":"Town B Grocer""#), "{line}");
}
