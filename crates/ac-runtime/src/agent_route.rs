//! Long-distance routes for the agent bridge's "go to X": a graph of named
//! places joined by walks, portals, doors, gems, spells and recalls, and a
//! planner that finds the quickest way through it.
//!
//! The graph is data, read at run time from a world file the user keeps
//! (`OPENAC_AGENT_WORLD`); the client ships none, because places, portal
//! names and the Town Network come from the game world, not from this code.
//! The planner adds what the session knows on its own: where the character
//! stands, its level (portals can have level limits), the recall
//! destinations it has, the items it carries (gems, keys) and the spells it
//! knows.
//!
//! Costs are planning weights in seconds, not game rules: a walk costs its
//! straight-line metres over `walk_meters_per_second`, and a portal, door,
//! gem, spell or recall the seconds the file gives (or the file's default).
//! Each walk leg is then walked by the client's own local planner, in steps
//! short enough to lie in the world it has loaded.

use std::collections::BTreeMap;

use ac_host::json::{Node, Value};
use ac_plugin_abi::social::RecallKind;
use ac_plugin_abi::world::Position;

use crate::agent::{
    array, integer, name, number, object, optional, position_json, snake_name, text,
};

/// The version of the world file format this reads.
pub const WORLD_FORMAT_VERSION: i64 = 1;

/// The planning weights, from the world file (or these defaults).
#[derive(Debug, Clone, PartialEq)]
pub struct Weights {
    /// The pace a walk is planned at, metres a second.
    pub walk_meters_per_second: f64,
    /// The longest walk outdoors between two places the planner takes on
    /// its own (without a link naming it), metres.
    pub max_walk_meters: f64,
    /// The longest step of a walk handed to the local planner, metres.
    pub walk_step_meters: f64,
    /// What a link without its own seconds costs.
    pub link_seconds: f64,
    /// What a recall costs.
    pub recall_seconds: f64,
}

impl Default for Weights {
    fn default() -> Self {
        Self {
            walk_meters_per_second: 4.0,
            max_walk_meters: 2500.0,
            walk_step_meters: 120.0,
            link_seconds: 10.0,
            recall_seconds: 30.0,
        }
    }
}

/// A named place.
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    /// Its id in the file.
    pub id: String,
    /// Its name.
    pub name: String,
    /// Other names it answers to.
    pub aliases: Vec<String>,
    /// What it is (free text: `lifestone`, `vendor`, `npc`, `portal`,
    /// `town`, `door`, ...).
    pub kind: String,
    /// Where it is.
    pub position: Position,
}

/// How a link is crossed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkKind {
    /// Walk (a way the planner would not take on its own: a door, a stair,
    /// a detour round a cliff).
    Walk,
    /// Use the object of this name near the link's start (a portal, a
    /// door, a lever, an NPC that teleports).
    Use(String),
    /// Use an item of this name the character carries (a portal gem).
    Item(String),
    /// Cast the spell of this name (a portal recall or tie spell).
    Spell(String),
}

/// A way from one place to another.
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    /// Where it starts (none: anywhere, for an item or a spell).
    pub from: Option<usize>,
    /// Where it leads.
    pub to: usize,
    /// How it is crossed.
    pub kind: LinkKind,
    /// What it costs, seconds.
    pub seconds: f64,
    /// The lowest level it takes.
    pub min_level: Option<i32>,
    /// The highest level it takes.
    pub max_level: Option<i32>,
    /// An item the character must carry (a key), by name.
    pub requires: Option<String>,
}

/// The world file, read.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WorldGraph {
    /// The places.
    pub places: Vec<Place>,
    /// The links between them.
    pub links: Vec<Link>,
    /// The planning weights.
    pub weights: Weights,
}

/// What the planner knows of the character.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RouteContext {
    /// Where it stands.
    pub from: Position,
    /// Its level, when known.
    pub level: Option<i32>,
    /// The recalls it has and where each lands.
    pub recalls: Vec<(RecallKind, Position)>,
    /// The names of the items it carries (any case).
    pub items: Vec<String>,
    /// The names of the spells it knows (any case).
    pub spells: Vec<String>,
}

/// One leg of a route.
#[derive(Debug, Clone, PartialEq)]
pub enum Leg {
    /// Walk to a point.
    Walk {
        /// Where to.
        to: Position,
        /// The place it is, if one.
        place: Option<String>,
    },
    /// Use an object near where the character stands.
    Use {
        /// The object's name.
        object: String,
        /// Where it is looked for.
        near: Position,
        /// Where it leads.
        to: Position,
        /// The place it leads to.
        place: String,
        /// The use moves the character through portal space.
        teleports: bool,
    },
    /// Recall.
    Recall {
        /// Which.
        kind: RecallKind,
        /// Where it lands.
        to: Position,
    },
    /// Use a carried item (a portal gem).
    Item {
        /// The item's name.
        item: String,
        /// Where it leads.
        to: Position,
        /// The place it leads to.
        place: String,
    },
    /// Cast a spell that moves the character.
    Spell {
        /// The spell's name.
        spell: String,
        /// Where it leads.
        to: Position,
        /// The place it leads to.
        place: String,
    },
}

/// A planned route.
#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    /// Its legs, in order.
    pub legs: Vec<Leg>,
    /// What it costs in all, seconds (planning weight).
    pub seconds: f64,
}

/// Where a route goes.
#[derive(Debug, Clone, PartialEq)]
pub enum RouteGoal {
    /// A place of the graph, by index.
    Place(usize),
    /// A point.
    Point(Position),
}

/// A position from a cell id and map coordinates; outdoors when the cell
/// is a landscape cell (1 to 0x40 in its landblock, as
/// [`Position::from_cell`] reads it).
#[must_use]
pub fn position(cell_id: u32, east_west: f64, north_south: f64, elevation: f64) -> Position {
    Position {
        cell_id,
        east_west,
        north_south,
        elevation,
        heading_degrees: 0.0,
        is_outdoor: (1..=0x40).contains(&(cell_id & 0xFFFF)),
    }
}

fn landblock(p: &Position) -> u32 {
    p.cell_id >> 16
}

/// Straight-line metres between two positions on the map (height counted).
#[must_use]
pub fn metres(a: &Position, b: &Position) -> f64 {
    let flat = a.horizontal_distance_metres(b);
    let up = (a.elevation - b.elevation) * ac_plugin_abi::world::METRES_PER_MAP_UNIT;
    flat.hypot(up)
}

impl WorldGraph {
    /// Reads a world file.
    ///
    /// # Errors
    /// Not JSON, not version 1, or a place or link that is not well formed
    /// (the message names it).
    pub fn parse(text: &str) -> Result<Self, String> {
        let root = ac_host::json::parse(text.as_bytes()).map_err(|e| format!("not JSON: {e:?}"))?;
        let version = int(member(&root, "version")).unwrap_or(WORLD_FORMAT_VERSION);
        if version != WORLD_FORMAT_VERSION {
            return Err(format!(
                "world file version {version}; this client reads {WORLD_FORMAT_VERSION}"
            ));
        }
        let mut weights = Weights::default();
        if let Some(w) = member(&root, "weights") {
            for (field, slot) in [
                (
                    "walk_meters_per_second",
                    &mut weights.walk_meters_per_second,
                ),
                ("max_walk_meters", &mut weights.max_walk_meters),
                ("walk_step_meters", &mut weights.walk_step_meters),
                ("link_seconds", &mut weights.link_seconds),
                ("recall_seconds", &mut weights.recall_seconds),
            ] {
                if let Some(value) = num(member(w, field)) {
                    if value <= 0.0 {
                        return Err(format!("weights.{field} must be above 0"));
                    }
                    *slot = value;
                }
            }
        }
        let mut places = Vec::new();
        let mut index = BTreeMap::new();
        for (n, p) in items(member(&root, "places")).iter().enumerate() {
            let id = string(member(p, "id")).ok_or_else(|| format!("places[{n}]: no id"))?;
            let cell = cell(member(p, "cell")).ok_or_else(|| format!("place {id}: no cell"))?;
            let at = |field: &str| num(member(p, field));
            let place = Place {
                name: string(member(p, "name")).unwrap_or_else(|| id.clone()),
                aliases: items(member(p, "aliases"))
                    .iter()
                    .filter_map(|a| string(Some(a)))
                    .collect(),
                kind: string(member(p, "kind")).unwrap_or_default(),
                position: position(
                    cell,
                    at("east_west").ok_or_else(|| format!("place {id}: no east_west"))?,
                    at("north_south").ok_or_else(|| format!("place {id}: no north_south"))?,
                    at("elevation").unwrap_or(0.0),
                ),
                id: id.clone(),
            };
            if index
                .insert(id.to_ascii_lowercase(), places.len())
                .is_some()
            {
                return Err(format!("place {id} is listed twice"));
            }
            places.push(place);
        }
        let find = |id: &str, n: usize| {
            index
                .get(&id.to_ascii_lowercase())
                .copied()
                .ok_or_else(|| format!("links[{n}]: no place {id}"))
        };
        let mut links = Vec::new();
        for (n, l) in items(member(&root, "links")).iter().enumerate() {
            let from_id =
                string(member(l, "from")).ok_or_else(|| format!("links[{n}]: no from"))?;
            let to = find(
                &string(member(l, "to")).ok_or_else(|| format!("links[{n}]: no to"))?,
                n,
            )?;
            let kind_name = string(member(l, "kind")).unwrap_or_else(|| "walk".into());
            let named = |field: &str| {
                string(member(l, field))
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| format!("links[{n}]: a {kind_name} link names its {field}"))
            };
            let kind = match kind_name.as_str() {
                "walk" => LinkKind::Walk,
                "use" | "portal" | "door" | "npc" => LinkKind::Use(named("object")?),
                "item" | "gem" => LinkKind::Item(named("item")?),
                "spell" => LinkKind::Spell(named("spell")?),
                other => return Err(format!("links[{n}]: unknown kind {other}")),
            };
            let from = if from_id == "*" {
                if matches!(kind, LinkKind::Walk | LinkKind::Use(_)) {
                    return Err(format!(
                        "links[{n}]: only an item or spell link starts anywhere"
                    ));
                }
                None
            } else {
                Some(find(&from_id, n)?)
            };
            let level = |field: &str| int(member(l, field)).and_then(|v| i32::try_from(v).ok());
            let link = Link {
                from,
                to,
                seconds: num(member(l, "seconds")).unwrap_or(match kind {
                    LinkKind::Walk => f64::NAN,
                    _ => weights.link_seconds,
                }),
                kind,
                min_level: level("min_level"),
                max_level: level("max_level"),
                requires: string(member(l, "requires")),
            };
            let back = matches!(
                member(l, "two_way").map(|n| &n.value),
                Some(Value::Bool(true))
            );
            if back && let Some(start) = link.from {
                links.push(Link {
                    from: Some(link.to),
                    to: start,
                    ..link.clone()
                });
            }
            links.push(link);
        }
        Ok(Self {
            places,
            links,
            weights,
        })
    }

    /// The place a name means: its id, name or an alias (any case), else
    /// the one place whose name contains it.
    ///
    /// # Errors
    /// No place, or several that contain it (named).
    pub fn find(&self, wanted: &str) -> Result<usize, String> {
        let wanted = wanted.trim().to_lowercase();
        if wanted.is_empty() {
            return Err("no place named".into());
        }
        if let Some(i) = self.places.iter().position(|p| {
            p.id.to_lowercase() == wanted
                || p.name.to_lowercase() == wanted
                || p.aliases.iter().any(|a| a.to_lowercase() == wanted)
        }) {
            return Ok(i);
        }
        let partial: Vec<usize> = (0..self.places.len())
            .filter(|i| self.places[*i].name.to_lowercase().contains(&wanted))
            .collect();
        match partial.as_slice() {
            [one] => Ok(*one),
            [] => Err(format!("no place named {wanted} in the world file")),
            many => Err(format!(
                "{wanted} names several places: {}",
                many.iter()
                    .take(8)
                    .map(|i| self.places[*i].name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    /// The places whose name or kind contains `filter` (all with none).
    #[must_use]
    pub fn places_matching(&self, filter: Option<&str>) -> Vec<&Place> {
        let filter = filter.map(str::to_lowercase);
        self.places
            .iter()
            .filter(|p| {
                filter.as_ref().is_none_or(|f| {
                    p.name.to_lowercase().contains(f)
                        || p.kind.to_lowercase() == *f
                        || p.aliases.iter().any(|a| a.to_lowercase().contains(f))
                })
            })
            .collect()
    }

    /// Whether a walk between two points is one the planner takes on its
    /// own: within one landblock, or outdoors both and not too far.
    fn walkable(&self, a: &Position, b: &Position) -> bool {
        landblock(a) == landblock(b)
            || (a.is_outdoor
                && b.is_outdoor
                && a.horizontal_distance_metres(b) <= self.weights.max_walk_meters)
    }

    fn walk_seconds(&self, a: &Position, b: &Position) -> f64 {
        metres(a, b) / self.weights.walk_meters_per_second
    }

    /// The quickest route from where the character stands to `goal`.
    ///
    /// # Errors
    /// No way there with what the character has (and why, when one link
    /// was refused).
    pub fn plan(&self, context: &RouteContext, goal: &RouteGoal) -> Result<Route, String> {
        // Nodes: 0 the start, then the places, then the recall landings,
        // then the goal point (if it is not a place).
        let places = self.places.len();
        let recall_base = 1 + places;
        let point_node = recall_base + context.recalls.len();
        let count = point_node + usize::from(matches!(goal, RouteGoal::Point(_)));
        let goal_node = match goal {
            RouteGoal::Place(i) if *i < places => 1 + i,
            RouteGoal::Place(_) => return Err("no such place".into()),
            RouteGoal::Point(_) => point_node,
        };
        let at = |node: usize| -> &Position {
            if node == 0 {
                &context.from
            } else if node < recall_base {
                &self.places[node - 1].position
            } else if node < point_node {
                &context.recalls[node - recall_base].1
            } else {
                match goal {
                    RouteGoal::Point(p) => p,
                    RouteGoal::Place(_) => &context.from,
                }
            }
        };
        let carries = |name: &str| context.items.iter().any(|i| i.eq_ignore_ascii_case(name));
        let knows = |name: &str| context.spells.iter().any(|s| s.eq_ignore_ascii_case(name));
        let mut refused: Option<String> = None;
        let usable = |link: &Link, refused: &mut Option<String>| {
            let level_ok = context.level.is_none_or(|level| {
                link.min_level.is_none_or(|m| level >= m)
                    && link.max_level.is_none_or(|m| level <= m)
            });
            let key_ok = link.requires.as_deref().is_none_or(carries);
            let means_ok = match &link.kind {
                LinkKind::Item(item) => carries(item),
                LinkKind::Spell(spell) => knows(spell),
                LinkKind::Walk | LinkKind::Use(_) => true,
            };
            if !level_ok && refused.is_none() {
                *refused = Some(format!(
                    "the way to {} takes levels {}..{}",
                    self.places[link.to].name,
                    link.min_level.map_or(String::new(), |l| l.to_string()),
                    link.max_level.map_or(String::new(), |l| l.to_string()),
                ));
            } else if !key_ok && refused.is_none() {
                *refused = Some(format!(
                    "the way to {} needs {}",
                    self.places[link.to].name,
                    link.requires.as_deref().unwrap_or_default()
                ));
            }
            level_ok && key_ok && means_ok
        };
        // How each node was reached: (from node, how).
        #[derive(Clone)]
        enum Via {
            Walk,
            Link(usize),
            Recall(usize),
        }
        let mut best = vec![f64::INFINITY; count];
        let mut via: Vec<Option<(usize, Via)>> = vec![None; count];
        let mut done = vec![false; count];
        best[0] = 0.0;
        while let Some(node) = (0..count)
            .filter(|n| !done[*n] && best[*n].is_finite())
            .min_by(|a, b| best[*a].total_cmp(&best[*b]))
        {
            done[node] = true;
            if node == goal_node {
                break;
            }
            let here = at(node);
            let mut relax = |to: usize, cost: f64, how: Via| {
                let total = best[node] + cost;
                if total < best[to] {
                    best[to] = total;
                    via[to] = Some((node, how));
                }
            };
            for to in 0..count {
                if to != node && to != 0 && self.walkable(here, at(to)) {
                    relax(to, self.walk_seconds(here, at(to)), Via::Walk);
                }
            }
            let place = (1..recall_base).contains(&node).then(|| node - 1);
            for (i, link) in self.links.iter().enumerate() {
                if (link.from.is_none() || link.from == place) && usable(link, &mut refused) {
                    let seconds = if link.seconds.is_finite() {
                        link.seconds
                    } else {
                        self.walk_seconds(here, &self.places[link.to].position)
                    };
                    relax(1 + link.to, seconds, Via::Link(i));
                }
            }
            for r in 0..context.recalls.len() {
                relax(recall_base + r, self.weights.recall_seconds, Via::Recall(r));
            }
        }
        if !best[goal_node].is_finite() {
            let base = "no way there: no walk, portal, gem, spell or recall in the world file \
                        reaches it";
            return Err(match refused {
                Some(why) => format!("{base} (refused on the way: {why})"),
                None => base.to_owned(),
            });
        }
        let mut steps = Vec::new();
        let mut node = goal_node;
        while let Some((from, how)) = via[node].clone() {
            steps.push((from, node, how));
            node = from;
        }
        steps.reverse();
        let place_name = |node: usize| -> Option<String> {
            (1..recall_base)
                .contains(&node)
                .then(|| self.places[node - 1].name.clone())
        };
        let legs = steps
            .into_iter()
            // A walk of no length (the character already stands at a place
            // the route goes through) is no leg.
            .filter(|(from, to, how)| {
                !matches!(how, Via::Walk) || metres(at(*from), at(*to)) >= 1.0
            })
            .map(|(from, to, how)| match how {
                Via::Walk => Leg::Walk {
                    to: at(to).clone(),
                    place: place_name(to),
                },
                Via::Recall(r) => Leg::Recall {
                    kind: context.recalls[r].0,
                    to: context.recalls[r].1.clone(),
                },
                Via::Link(i) => {
                    let link = &self.links[i];
                    let target = &self.places[link.to];
                    match &link.kind {
                        LinkKind::Walk => Leg::Walk {
                            to: target.position.clone(),
                            place: Some(target.name.clone()),
                        },
                        LinkKind::Use(object) => Leg::Use {
                            object: object.clone(),
                            near: at(from).clone(),
                            to: target.position.clone(),
                            place: target.name.clone(),
                            teleports: landblock(at(from)) != landblock(&target.position)
                                || metres(at(from), &target.position) > 50.0,
                        },
                        LinkKind::Item(item) => Leg::Item {
                            item: item.clone(),
                            to: target.position.clone(),
                            place: target.name.clone(),
                        },
                        LinkKind::Spell(spell) => Leg::Spell {
                            spell: spell.clone(),
                            to: target.position.clone(),
                            place: target.name.clone(),
                        },
                    }
                }
            })
            .collect();
        Ok(Route {
            legs,
            seconds: best[goal_node],
        })
    }
}

/// The points a walk is handed to the local planner in: straight-line steps
/// of at most `step` metres outdoors (the last is the goal); one step
/// indoors or within a landblock.
#[must_use]
pub fn walk_steps(from: &Position, to: &Position, step: f64) -> Vec<Position> {
    let distance = from.horizontal_distance_metres(to);
    if !(from.is_outdoor && to.is_outdoor) || distance <= step || step.is_nan() || step <= 0.0 {
        return vec![to.clone()];
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let count = (distance / step).ceil() as usize;
    (1..=count)
        .map(|k| {
            #[allow(clippy::cast_precision_loss)]
            let f = k as f64 / count as f64;
            if k == count {
                return to.clone();
            }
            let east_west = from.east_west + (to.east_west - from.east_west) * f;
            let north_south = from.north_south + (to.north_south - from.north_south) * f;
            Position {
                // The cell is found again by the planner from the map
                // coordinates; the landblock is the one under the point.
                cell_id: outdoor_cell(east_west, north_south).unwrap_or(to.cell_id),
                east_west,
                north_south,
                elevation: from.elevation + (to.elevation - from.elevation) * f,
                heading_degrees: 0.0,
                is_outdoor: true,
            }
        })
        .collect()
}

/// The landscape cell under map coordinates: the inverse of
/// [`Position::landblock_local`] (the landblock whose square holds the
/// point, then the outdoor cell of that square), none off the map.
fn outdoor_cell(east_west: f64, north_south: f64) -> Option<u32> {
    use ac_core::physics::{BLOCK_LENGTH, compute_outdoor_cell_id};
    let block = f64::from(BLOCK_LENGTH);
    // Map coordinate 0 lies this far into landblock 127 (see
    // `Position::from_cell`).
    let along = |map: f64| {
        let metres = map * ac_plugin_abi::world::METRES_PER_MAP_UNIT + 84.0;
        let index = 127.0 + (metres / block).floor();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        ((0.0..=255.0).contains(&index))
            .then_some((index as u32, (metres - (index - 127.0) * block) as f32))
    };
    let (x, local_x) = along(east_west)?;
    let (y, local_y) = along(north_south)?;
    Some(compute_outdoor_cell_id(
        (x << 24) | (y << 16),
        local_x,
        local_y,
    ))
}

/// A leg as answers write it.
#[must_use]
pub fn leg_json(leg: &Leg) -> Node {
    match leg {
        Leg::Walk { to, place } => object([
            ("kind", text("walk")),
            ("to", position_json(to)),
            ("place", optional(place.as_deref(), text)),
        ]),
        Leg::Use {
            object: o,
            near,
            to,
            place,
            teleports,
        } => object([
            ("kind", text("use")),
            ("object", text(o)),
            ("near", position_json(near)),
            ("to", position_json(to)),
            ("place", text(place)),
            ("teleports", crate::agent::boolean(*teleports)),
        ]),
        Leg::Recall { kind, to } => object([
            ("kind", text("recall")),
            ("recall", name(*kind)),
            ("to", position_json(to)),
        ]),
        Leg::Item { item, to, place } => object([
            ("kind", text("item")),
            ("item", text(item)),
            ("to", position_json(to)),
            ("place", text(place)),
        ]),
        Leg::Spell { spell, to, place } => object([
            ("kind", text("spell")),
            ("spell", text(spell)),
            ("to", position_json(to)),
            ("place", text(place)),
        ]),
    }
}

/// A route as answers write it.
#[must_use]
pub fn route_json(route: &Route) -> Node {
    object([
        ("seconds", number(route.seconds)),
        ("legs", array(route.legs.iter().map(leg_json))),
    ])
}

/// A place as answers write it.
#[must_use]
pub fn place_json(place: &Place, distance: Option<f64>) -> Node {
    object([
        ("id", text(&place.id)),
        ("name", text(&place.name)),
        ("kind", text(&place.kind)),
        ("aliases", array(place.aliases.iter().map(|a| text(a)))),
        ("position", position_json(&place.position)),
        ("distance", optional(distance, number)),
    ])
}

/// A recall kind's name as answers write it.
#[must_use]
pub fn recall_name(kind: RecallKind) -> String {
    snake_name(kind)
}

fn member<'a>(node: &'a Node, name: &str) -> Option<&'a Node> {
    match &node.value {
        Value::Object(members) => members.iter().find(|m| m.name == name).map(|m| &m.value),
        _ => None,
    }
}

fn items(node: Option<&Node>) -> &[Node] {
    match node.map(|n| &n.value) {
        Some(Value::Array(items)) => items,
        _ => &[],
    }
}

fn string(node: Option<&Node>) -> Option<String> {
    match node.map(|n| &n.value) {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn num(node: Option<&Node>) -> Option<f64> {
    match node.map(|n| &n.value) {
        Some(Value::Number(n)) => n.parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

fn int(node: Option<&Node>) -> Option<i64> {
    match node.map(|n| &n.value) {
        Some(Value::Number(n)) => n.parse::<i64>().ok(),
        _ => None,
    }
}

/// A cell id as a number or as `0x` hex text.
fn cell(node: Option<&Node>) -> Option<u32> {
    match node.map(|n| &n.value) {
        Some(Value::Number(n)) => n.parse::<u32>().ok(),
        Some(Value::String(s)) => {
            let s = s.trim();
            let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
            u32::from_str_radix(hex, 16).ok()
        }
        _ => None,
    }
}

/// Used by tests and by the answers: an integer value.
#[must_use]
pub fn count(value: usize) -> Node {
    integer(u64::try_from(value).unwrap_or(u64::MAX))
}

#[cfg(test)]
#[path = "agent_route_tests.rs"]
mod tests;
