//! The agent bridge's vocabulary: what a program driving a session (an AI
//! agent, a test, a script) may ask of it, how much each request is allowed
//! to do, and the JSON it is answered in.
//!
//! A request is read from a method name and its JSON parameters
//! ([`AgentRequest::parse`]) and carried to the session thread in a
//! [`crate::session::SessionCommand::Agent`]. There it is answered through
//! the same functions the plugin API serves plugins with (so an agent reads
//! and acts on the world exactly as a plugin does, through the same busy
//! checks and refusals), and the answer comes back as JSON on the call's
//! reply channel. What happens in the session reaches a listener as
//! [`AgentFeed`] items ([`crate::session::SessionCommand::AgentListen`]),
//! turned into JSON events by [`feed_event`].
//!
//! The transport, the token, the permission level and the audit log are the
//! host's (the `openac` binary's agent bridge); this module only says which
//! [`Access`] each request needs.

use std::fmt::{self, Debug, Write as _};
use std::sync::mpsc::Sender;

use ac_host::json::{Member, Node, Value, write_string};
use ac_plugin_abi::Event;
use ac_plugin_abi::combat::{AttackHeight, CombatMode};
use ac_plugin_abi::magic::SpellList;
use ac_plugin_abi::social::RecallKind;
use ac_plugin_abi::world::{ObjectChangeKind, Position, WorldObject};

/// The navigation owner the agent's walks and moves are held under, beside
/// the plugins' own (a plugin id is a reverse domain name of its author's).
pub const AGENT_OWNER: &str = "openac.agent";

/// The version of the request and event vocabulary below. A change that
/// renames or removes a method, a parameter or a member raises it; adding
/// one does not.
pub const AGENT_VOCABULARY_VERSION: u32 = 1;

/// How much a request may do. Ordered: a connection allowed `Act` may also
/// read; one allowed `Command` may do everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Access {
    /// Reads the session; changes nothing.
    Read,
    /// Acts in the game through the client's own game actions (move, use,
    /// give, cast, attack, buy, sell, answer, speak).
    Act,
    /// Types any line into the chat box: client commands, `@` server
    /// commands and plugin verbs included.
    Command,
}

impl Access {
    /// Its name as the bridge's settings and answers write it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Act => "act",
            Self::Command => "command",
        }
    }

    /// The level a setting names (`read`, `act`, `command`, any case).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        [Self::Read, Self::Act, Self::Command]
            .into_iter()
            .find(|level| level.name().eq_ignore_ascii_case(text.trim()))
    }
}

/// A request that could not be read or answered. `code` follows JSON-RPC:
/// -32601 no such method, -32602 bad parameters; the bridge's own are
/// listed in [`codes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentError {
    /// The JSON-RPC error code.
    pub code: i32,
    /// What went wrong, for the agent to read.
    pub message: String,
}

/// The JSON-RPC error codes the bridge answers with.
pub mod codes {
    /// The method does not exist.
    pub const NO_SUCH_METHOD: i32 = -32601;
    /// The parameters are not what the method takes.
    pub const BAD_PARAMS: i32 = -32602;
    /// The request was not JSON-RPC.
    pub const INVALID_REQUEST: i32 = -32600;
    /// The text was not JSON.
    pub const PARSE_ERROR: i32 = -32700;
    /// The connection has not presented the token yet, or presented a
    /// wrong one.
    pub const NOT_AUTHENTICATED: i32 = -32001;
    /// The connection's access level does not allow the method.
    pub const NOT_PERMITTED: i32 = -32002;
    /// The action budget is spent; try again later.
    pub const BUDGET_SPENT: i32 = -32003;
    /// No session by that id, or the session has ended.
    pub const NO_SESSION: i32 = -32004;
    /// The session did not answer in time.
    pub const TIMED_OUT: i32 = -32005;
    /// The method is planned but not offered yet.
    pub const NOT_YET: i32 = -32006;
    /// The agent is paused (by the player, or while a player has the
    /// window); reads still answer.
    pub const PAUSED: i32 = -32007;
}

impl AgentError {
    /// An error with `code` and `message`.
    #[must_use]
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// The parameters are wrong.
    #[must_use]
    pub fn bad_params(message: impl Into<String>) -> Self {
        Self::new(codes::BAD_PARAMS, message)
    }
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

/// The answer to a request: its JSON result, or why there is none.
pub type AgentReply = Result<Node, AgentError>;

/// A request on its way to the session thread, with where its answer goes.
#[derive(Debug, Clone)]
pub struct AgentCall {
    /// What is asked.
    pub request: AgentRequest,
    /// Where the answer goes (the asker may have stopped waiting).
    pub reply: Sender<AgentReply>,
}

/// What happens in the session, for an agent listening to it.
#[derive(Debug, Clone)]
pub enum AgentFeed {
    /// An event as the plugins hear it.
    Plugin(Box<Event>),
    /// A chat line, as a plugin reads one.
    Chat(Box<ac_plugin_abi::ChatLine>),
    /// A notice on the status line.
    Status(String),
    /// A change the session noticed by comparing its readings between
    /// passes (a level-up, a vital running low, an item gained, ...): its
    /// event kind and body.
    Derived {
        /// The event kind (one of [`EVENT_KINDS`]).
        kind: &'static str,
        /// The event body.
        data: Node,
    },
}

/// The player's (or the agent's own) hold on an agent's actions. While
/// either holds, actions are refused, goals and routes wait, and the walk
/// and attack under way stop. The two are kept apart so that the agent can
/// never lift the player's hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentPause {
    /// The player pauses (`true`) or resumes (`false`) the agent, at the
    /// console; resuming lifts the agent's own hold too.
    Player(bool),
    /// The agent pauses or resumes itself (`agent.pause`); its resume lifts
    /// only its own hold, never the player's.
    Agent(bool),
    /// Whether the agent may act while a window is attached to the session
    /// (off: an attached player always overrides the agent).
    ActWithWindow(bool),
}

/// A place to walk to: an object, or a point on the map.
#[derive(Debug, Clone, PartialEq)]
pub enum GoToTarget {
    /// An object, by id.
    Object(u32),
    /// A point: the full cell id and map coordinates (map units of 240
    /// metres, as the plugin API's positions are).
    Place {
        /// The full cell id.
        cell_id: u32,
        /// East (positive) or west, map units.
        east_west: f64,
        /// North (positive) or south, map units.
        north_south: f64,
        /// Height, map units.
        elevation: f64,
    },
}

/// Where a long-distance walk goes (the world file's routes).
#[derive(Debug, Clone, PartialEq)]
pub enum TravelTarget {
    /// A place of the world file by its id, name or alias, or else an
    /// object of that name in view.
    Named(String),
    /// A point anywhere: the full cell id and map coordinates.
    Point {
        /// The full cell id.
        cell_id: u32,
        /// East (positive) or west, map units.
        east_west: f64,
        /// North (positive) or south, map units.
        north_south: f64,
        /// Height, map units.
        elevation: f64,
    },
}

/// A spell, by id or by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpellRef {
    /// Its id.
    Id(u32),
    /// Its name: exact ignoring case, else the first that contains it.
    Name(String),
}

/// Which objects an `objects` request lists.
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectQuery {
    /// Only those this close to the character, metres.
    pub max_distance: f32,
    /// Only those of this object class (snake case, as answers write it).
    pub class: Option<String>,
    /// Only those whose name contains this, ignoring case.
    pub name: Option<String>,
    /// At most this many, nearest first.
    pub limit: usize,
}

/// Everything an agent can ask of a session.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentRequest {
    /// The character, vitals, place, combat state, what is open and busy.
    State,
    /// Attributes, vitals and skills.
    Character,
    /// Objects in the world near the character.
    Objects(ObjectQuery),
    /// One object, whatever it is.
    Object(u32),
    /// What the character carries and wears.
    Inventory,
    /// One of the known-spell lists.
    Spells(SpellList),
    /// The creatures worth attacking within a distance (metres).
    Hostiles(f32),
    /// The corpses within a distance (metres).
    Corpses(f32),
    /// What the open outside container (a corpse, a chest) holds.
    LootContents,
    /// The open vendor, its goods and the lists.
    Vendor,
    /// The secure trade.
    Trade,
    /// The tracked contracts (quests).
    Contracts,

    /// Select an object.
    Select(u32),
    /// Use an object: an owned item on its own or on a target, or a world
    /// object (a door, a lever, a portal, an NPC, a corpse).
    Use {
        /// What is used.
        object: u32,
        /// What it is used on, if anything.
        target: Option<u32>,
    },
    /// Pick an item up into the packs (the main pack with `main_pack`).
    PickUp {
        /// The item.
        object: u32,
        /// Into the main pack rather than wherever it fits.
        main_pack: bool,
    },
    /// Give an item (or part of a stack) to a creature or player.
    Give {
        /// The item.
        item: u32,
        /// Who receives it.
        target: u32,
        /// How many of a stack (0 for all).
        amount: u32,
    },
    /// Drop an item (or part of a stack) to the ground.
    Drop {
        /// The item.
        item: u32,
        /// How many of a stack (0 for all).
        amount: u32,
    },
    /// Wear or wield an item.
    Equip {
        /// The item.
        item: u32,
        /// The equip location mask (0: where the item goes).
        location: u32,
    },
    /// Open an outside container (a corpse, a chest).
    LootOpen(u32),
    /// Close an outside container.
    LootClose(u32),
    /// Enter a combat mode.
    CombatMode(CombatMode),
    /// Start attacking a creature (the attack repeats until stopped).
    Attack {
        /// The creature.
        target: u32,
        /// High, medium or low.
        height: AttackHeight,
        /// The power or accuracy bar, 0 to 1.
        power: f32,
    },
    /// Stop attacking.
    StopAttack,
    /// Cast a spell, on a target or (none) as the spell aims itself.
    Cast {
        /// The spell.
        spell: SpellRef,
        /// The target, if the spell takes one.
        target: Option<u32>,
    },
    /// The places of the world file (whose name or kind holds `name`).
    Places {
        /// Only those whose name, alias or kind holds this.
        name: Option<String>,
        /// At most this many, nearest first.
        limit: usize,
    },
    /// The route the client would take to a place or point, without
    /// taking it.
    RoutePlan(TravelTarget),
    /// The route being walked, if any.
    RouteStatus,
    /// Hand the session a goal to run on its own.
    GoalStart(crate::agent_goal::Goal),
    /// The goal running, if any.
    GoalStatus,
    /// Stop the goal.
    GoalStop,
    /// Answer the goal's question.
    GoalAnswer(String),
    /// Go anywhere: plan through the world file (walks, portals, doors,
    /// gems, spells, recalls) and take the route leg by leg.
    Travel {
        /// Where to.
        to: TravelTarget,
        /// How close counts as there at the end, metres.
        arrival: f32,
    },
    /// Walk to an object or a place, the client planning the path.
    GoTo {
        /// Where to.
        target: GoToTarget,
        /// How close counts as there, metres.
        arrival: f32,
    },
    /// Walk onto the top of an object (a platform, a crate, a bridge).
    StandOn {
        /// The object.
        object: u32,
        /// How close counts as there, metres.
        arrival: f32,
    },
    /// Follow a player at a distance (metres).
    Follow {
        /// The player.
        player: u32,
        /// How far behind, metres.
        distance: f32,
    },
    /// Stop walking and moving.
    Stop,
    /// Turn to a compass heading, degrees (0 north, 90 east).
    Face(f32),
    /// Recall somewhere.
    Recall(RecallKind),
    /// Answer the open yes/no question.
    Answer {
        /// Yes or no.
        accept: bool,
        /// The question's context id, when the agent wants to be sure it
        /// answers the one it read.
        context: Option<u32>,
    },
    /// Buy from the open vendor: (template id, count) pairs.
    Buy(Vec<(u32, i32)>),
    /// Sell items to the open vendor.
    Sell(Vec<u32>),
    /// Ask a player to trade.
    TradeOpen(u32),
    /// Put an item into the trade.
    TradeAdd(u32),
    /// Accept the trade as it stands.
    TradeAccept,
    /// Decline the trade.
    TradeDecline,
    /// End the trade.
    TradeEnd,
    /// Say something aloud.
    Say(String),
    /// Tell a player or creature something.
    Tell {
        /// Who.
        target: u32,
        /// What.
        text: String,
    },
    /// Type a line into the chat box, as the player would.
    Command(String),
}

/// What a parameter holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamKind {
    /// An object or spell id (a non-negative integer).
    Id,
    /// An integer.
    Integer,
    /// A number.
    Number,
    /// Text.
    Text,
    /// `true` or `false`.
    Bool,
    /// One of the names.
    Choice(&'static [&'static str]),
    /// A list of ids.
    Ids,
    /// A list of `{template, count}`.
    Purchases,
    /// A JSON object (a goal's spec).
    Object,
}

/// One parameter of a method.
#[derive(Debug, Clone, Copy)]
pub struct Param {
    /// Its name.
    pub name: &'static str,
    /// What it holds.
    pub kind: ParamKind,
    /// Whether it must be given.
    pub required: bool,
    /// What it means.
    pub doc: &'static str,
}

/// One method of the bridge.
#[derive(Debug, Clone, Copy)]
pub struct Method {
    /// Its name.
    pub name: &'static str,
    /// What it needs.
    pub access: Access,
    /// What it does.
    pub doc: &'static str,
    /// Its parameters.
    pub params: &'static [Param],
}

const fn param(name: &'static str, kind: ParamKind, required: bool, doc: &'static str) -> Param {
    Param {
        name,
        kind,
        required,
        doc,
    }
}

const COMBAT_MODES: &[&str] = &["peace", "melee", "missile", "magic"];
const HEIGHTS: &[&str] = &["high", "medium", "low"];
const SPELL_LISTS: &[&str] = &["self_buffs", "attacks", "combat"];
const RECALLS: &[&str] = &["lifestone", "marketplace", "house", "mansion", "allegiance"];

/// Every method the session answers, with what it needs. The bridge's own
/// methods (`auth`, `bridge.info`, `sessions`, `events.subscribe`,
/// `events.unsubscribe`) are the host's and not listed here.
pub const METHODS: &[Method] = &[
    Method {
        name: "state",
        access: Access::Read,
        doc: "The character (id, name, level, vitals), where it stands, its combat state, \
              what is selected, busy or open (question, vendor, trade, container) and the walk.",
        params: &[],
    },
    Method {
        name: "character",
        access: Access::Read,
        doc: "Attributes, vitals and skills with ranks and experience spent.",
        params: &[],
    },
    Method {
        name: "objects",
        access: Access::Read,
        doc: "Objects in the world near the character, nearest first.",
        params: &[
            param(
                "max_distance",
                ParamKind::Number,
                false,
                "Metres; default 60.",
            ),
            param(
                "class",
                ParamKind::Text,
                false,
                "Only this object class (e.g. monster, portal, misc).",
            ),
            param(
                "name",
                ParamKind::Text,
                false,
                "Only names containing this, ignoring case.",
            ),
            param(
                "limit",
                ParamKind::Integer,
                false,
                "At most this many; default 100.",
            ),
        ],
    },
    Method {
        name: "object",
        access: Access::Read,
        doc: "One object the client knows, in the world or in a pack.",
        params: &[param("id", ParamKind::Id, true, "The object id.")],
    },
    Method {
        name: "inventory",
        access: Access::Read,
        doc: "What the character carries and wears.",
        params: &[],
    },
    Method {
        name: "spells",
        access: Access::Read,
        doc: "One of the known-spell lists.",
        params: &[param(
            "list",
            ParamKind::Choice(SPELL_LISTS),
            false,
            "Default self_buffs.",
        )],
    },
    Method {
        name: "hostiles",
        access: Access::Read,
        doc: "Creatures worth attacking near the character, with what is known of their health.",
        params: &[param(
            "max_distance",
            ParamKind::Number,
            false,
            "Metres; default 40.",
        )],
    },
    Method {
        name: "corpses",
        access: Access::Read,
        doc: "Corpses near the character.",
        params: &[param(
            "max_distance",
            ParamKind::Number,
            false,
            "Metres; default 40.",
        )],
    },
    Method {
        name: "loot.contents",
        access: Access::Read,
        doc: "What the open corpse or chest holds.",
        params: &[],
    },
    Method {
        name: "vendor",
        access: Access::Read,
        doc: "The open vendor: its goods with prices, and the buy and sell lists.",
        params: &[],
    },
    Method {
        name: "trade",
        access: Access::Read,
        doc: "The secure trade window.",
        params: &[],
    },
    Method {
        name: "contracts",
        access: Access::Read,
        doc: "The tracked contracts (quests).",
        params: &[],
    },
    Method {
        name: "select",
        access: Access::Act,
        doc: "Select an object.",
        params: &[param("id", ParamKind::Id, true, "The object id.")],
    },
    Method {
        name: "use",
        access: Access::Act,
        doc: "Use an object: an owned item (on a target if given), or a door, lever, portal, NPC or corpse.",
        params: &[
            param("id", ParamKind::Id, true, "What is used."),
            param("target", ParamKind::Id, false, "What it is used on."),
        ],
    },
    Method {
        name: "pickup",
        access: Access::Act,
        doc: "Pick an item up from the ground or the open container.",
        params: &[
            param("id", ParamKind::Id, true, "The item."),
            param(
                "main_pack",
                ParamKind::Bool,
                false,
                "Into the main pack; default false.",
            ),
        ],
    },
    Method {
        name: "give",
        access: Access::Act,
        doc: "Give an item to a creature, NPC or player.",
        params: &[
            param("item", ParamKind::Id, true, "The item."),
            param("target", ParamKind::Id, true, "Who receives it."),
            param(
                "amount",
                ParamKind::Integer,
                false,
                "How many of a stack; default all.",
            ),
        ],
    },
    Method {
        name: "drop",
        access: Access::Act,
        doc: "Drop an item to the ground.",
        params: &[
            param("item", ParamKind::Id, true, "The item."),
            param(
                "amount",
                ParamKind::Integer,
                false,
                "How many of a stack; default all.",
            ),
        ],
    },
    Method {
        name: "equip",
        access: Access::Act,
        doc: "Wear or wield an item.",
        params: &[
            param("item", ParamKind::Id, true, "The item."),
            param(
                "location",
                ParamKind::Integer,
                false,
                "Equip location mask; default where it goes.",
            ),
        ],
    },
    Method {
        name: "loot.open",
        access: Access::Act,
        doc: "Open a corpse or chest.",
        params: &[param("id", ParamKind::Id, true, "The container.")],
    },
    Method {
        name: "loot.close",
        access: Access::Act,
        doc: "Close a corpse or chest.",
        params: &[param("id", ParamKind::Id, true, "The container.")],
    },
    Method {
        name: "combat.mode",
        access: Access::Act,
        doc: "Enter a combat mode.",
        params: &[param(
            "mode",
            ParamKind::Choice(COMBAT_MODES),
            true,
            "The mode.",
        )],
    },
    Method {
        name: "attack",
        access: Access::Act,
        doc: "Attack a creature; the attack repeats until attack.stop.",
        params: &[
            param("target", ParamKind::Id, true, "The creature."),
            param(
                "height",
                ParamKind::Choice(HEIGHTS),
                false,
                "Default medium.",
            ),
            param(
                "power",
                ParamKind::Number,
                false,
                "Power or accuracy, 0 to 1; default 1.",
            ),
        ],
    },
    Method {
        name: "attack.stop",
        access: Access::Act,
        doc: "Stop attacking.",
        params: &[],
    },
    Method {
        name: "cast",
        access: Access::Act,
        doc: "Cast a known spell, by id or name, on a target if it takes one.",
        params: &[
            param("spell", ParamKind::Id, false, "The spell id."),
            param(
                "name",
                ParamKind::Text,
                false,
                "Or its name (exact, else the first containing it).",
            ),
            param("target", ParamKind::Id, false, "The target."),
        ],
    },
    Method {
        name: "go_to",
        access: Access::Act,
        doc: "Walk to an object or a map point; the client plans the path. Progress arrives as navigation events. \
              With place (a world file place, or an object in view, by name) or route: true, it goes anywhere: \
              walks, portals, doors, gems, spells and recalls, leg by leg; progress arrives as route events.",
        params: &[
            param("id", ParamKind::Id, false, "An object to walk to."),
            param(
                "place",
                ParamKind::Text,
                false,
                "Or a place by name: the world file's (id, name or alias), else an object in view.",
            ),
            param(
                "route",
                ParamKind::Bool,
                false,
                "With cell: plan through the world file instead of one local walk.",
            ),
            param(
                "cell",
                ParamKind::Id,
                false,
                "Or a full cell id, with east_west, north_south and elevation.",
            ),
            param(
                "east_west",
                ParamKind::Number,
                false,
                "Map units (240 m), east positive.",
            ),
            param(
                "north_south",
                ParamKind::Number,
                false,
                "Map units (240 m), north positive.",
            ),
            param("elevation", ParamKind::Number, false, "Map units (240 m)."),
            param(
                "arrival",
                ParamKind::Number,
                false,
                "How close counts as there, metres; default 1.",
            ),
        ],
    },
    Method {
        name: "places",
        access: Access::Read,
        doc: "The world file's places (towns, lifestones, vendors, NPCs, portals, dungeons), nearest first.",
        params: &[
            param(
                "name",
                ParamKind::Text,
                false,
                "Only those whose name, alias or kind holds this.",
            ),
            param(
                "limit",
                ParamKind::Integer,
                false,
                "At most this many (default 50).",
            ),
        ],
    },
    Method {
        name: "route.plan",
        access: Access::Read,
        doc: "The route go_to would take to a place or point (legs and planned seconds), without taking it.",
        params: &[
            param("place", ParamKind::Text, false, "A place by name."),
            param(
                "cell",
                ParamKind::Id,
                false,
                "Or a full cell id, with east_west, north_south and elevation.",
            ),
            param(
                "east_west",
                ParamKind::Number,
                false,
                "Map units (240 m), east positive.",
            ),
            param(
                "north_south",
                ParamKind::Number,
                false,
                "Map units (240 m), north positive.",
            ),
            param("elevation", ParamKind::Number, false, "Map units."),
        ],
    },
    Method {
        name: "route.status",
        access: Access::Read,
        doc: "The route being taken: its legs, the leg under way, or null.",
        params: &[],
    },
    Method {
        name: "goal.start",
        access: Access::Act,
        doc: "Hand the client a goal to run on its own: fight, loot, shop, travel, recover (after a death) \
              or quest (steps). It takes the navigation and (for fights) the combat hold, reports goal \
              events, and asks (an ask event) only when stuck; answer with goal.answer. One goal at a time.",
        params: &[
            param(
                "kind",
                ParamKind::Choice(crate::agent_goal::GOAL_KINDS),
                true,
                "The kind of goal.",
            ),
            param(
                "spec",
                ParamKind::Object,
                false,
                "The goal's settings (see the launch options page).",
            ),
        ],
    },
    Method {
        name: "goal.status",
        access: Access::Read,
        doc: "The goal running: kind, progress, seconds, and its open question, or null.",
        params: &[],
    },
    Method {
        name: "goal.stop",
        access: Access::Act,
        doc: "Stop the goal; its holds are let go.",
        params: &[],
    },
    Method {
        name: "goal.answer",
        access: Access::Act,
        doc: "Answer the goal's open question with one of its options.",
        params: &[param(
            "choice",
            ParamKind::Text,
            true,
            "One of the question's options.",
        )],
    },
    Method {
        name: "stand_on",
        access: Access::Act,
        doc: "Walk onto the top of an object (a platform, a crate, a bridge), as /nav stand on does.",
        params: &[
            param("id", ParamKind::Id, true, "The object."),
            param(
                "arrival",
                ParamKind::Number,
                false,
                "How close counts as there, metres; default 1.",
            ),
        ],
    },
    Method {
        name: "follow",
        access: Access::Act,
        doc: "Follow a player.",
        params: &[
            param("id", ParamKind::Id, true, "The player."),
            param(
                "distance",
                ParamKind::Number,
                false,
                "Metres behind; default 3.",
            ),
        ],
    },
    Method {
        name: "stop",
        access: Access::Act,
        doc: "Stop walking and moving.",
        params: &[],
    },
    Method {
        name: "face",
        access: Access::Act,
        doc: "Turn to a compass heading.",
        params: &[param(
            "heading",
            ParamKind::Number,
            true,
            "Degrees, 0 north, 90 east.",
        )],
    },
    Method {
        name: "recall",
        access: Access::Act,
        doc: "Recall to the lifestone, marketplace, house, mansion or allegiance hometown.",
        params: &[param("to", ParamKind::Choice(RECALLS), true, "Where.")],
    },
    Method {
        name: "answer",
        access: Access::Act,
        doc: "Answer the open yes/no question.",
        params: &[
            param("accept", ParamKind::Bool, true, "Yes or no."),
            param(
                "context",
                ParamKind::Id,
                false,
                "The question's context id, to be sure it is the one read.",
            ),
        ],
    },
    Method {
        name: "vendor.buy",
        access: Access::Act,
        doc: "Buy from the open vendor.",
        params: &[param(
            "items",
            ParamKind::Purchases,
            true,
            "[{template, count}].",
        )],
    },
    Method {
        name: "vendor.sell",
        access: Access::Act,
        doc: "Sell items to the open vendor.",
        params: &[param("items", ParamKind::Ids, true, "Item ids.")],
    },
    Method {
        name: "trade.open",
        access: Access::Act,
        doc: "Ask a player to trade.",
        params: &[param("id", ParamKind::Id, true, "The player.")],
    },
    Method {
        name: "trade.add",
        access: Access::Act,
        doc: "Put an item into the trade.",
        params: &[param("id", ParamKind::Id, true, "The item.")],
    },
    Method {
        name: "trade.accept",
        access: Access::Act,
        doc: "Accept the trade as it stands.",
        params: &[],
    },
    Method {
        name: "trade.decline",
        access: Access::Act,
        doc: "Decline the trade.",
        params: &[],
    },
    Method {
        name: "trade.end",
        access: Access::Act,
        doc: "End the trade.",
        params: &[],
    },
    Method {
        name: "say",
        access: Access::Act,
        doc: "Say something aloud (plain speech; a line starting with / or @ is refused here).",
        params: &[param("text", ParamKind::Text, true, "What.")],
    },
    Method {
        name: "tell",
        access: Access::Act,
        doc: "Tell a player or creature something.",
        params: &[
            param("id", ParamKind::Id, true, "Who."),
            param("text", ParamKind::Text, true, "What."),
        ],
    },
    Method {
        name: "command",
        access: Access::Command,
        doc: "Type a line into the chat box as the player would: client commands, @ server \
              commands and plugin verbs (e.g. a bot plugin's).",
        params: &[param("line", ParamKind::Text, true, "The line.")],
    },
];

/// The method named `name`.
#[must_use]
pub fn method(name: &str) -> Option<&'static Method> {
    METHODS.iter().find(|m| m.name == name)
}

/// The parameters of a request, read by name.
struct Params<'a> {
    members: &'a [Member],
}

impl<'a> Params<'a> {
    fn of(params: Option<&'a Node>) -> Result<Self, AgentError> {
        match params.map(|p| &p.value) {
            None | Some(Value::Null) => Ok(Self { members: &[] }),
            Some(Value::Object(members)) => Ok(Self { members }),
            Some(_) => Err(AgentError::bad_params("params must be an object")),
        }
    }

    fn get(&self, name: &str) -> Option<&'a Node> {
        self.members
            .iter()
            .find(|m| m.name == name)
            .map(|m| &m.value)
            .filter(|n| !matches!(n.value, Value::Null))
    }

    fn id(&self, name: &str) -> Result<Option<u32>, AgentError> {
        self.get(name).map(|n| node_id(n, name)).transpose()
    }

    fn required_id(&self, name: &str) -> Result<u32, AgentError> {
        self.id(name)?
            .ok_or_else(|| AgentError::bad_params(format!("{name} is required")))
    }

    fn number(&self, name: &str) -> Result<Option<f64>, AgentError> {
        self.get(name)
            .map(|n| match &n.value {
                Value::Number(text) => text
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| AgentError::bad_params(format!("{name} is not a number"))),
                _ => Err(AgentError::bad_params(format!("{name} must be a number"))),
            })
            .transpose()
    }

    fn integer(&self, name: &str) -> Result<Option<i64>, AgentError> {
        self.get(name)
            .map(|n| match &n.value {
                Value::Number(text) => text
                    .parse::<i64>()
                    .map_err(|_| AgentError::bad_params(format!("{name} must be an integer"))),
                _ => Err(AgentError::bad_params(format!("{name} must be an integer"))),
            })
            .transpose()
    }

    fn text(&self, name: &str) -> Result<Option<String>, AgentError> {
        self.get(name)
            .map(|n| match &n.value {
                Value::String(text) => Ok(text.clone()),
                _ => Err(AgentError::bad_params(format!("{name} must be text"))),
            })
            .transpose()
    }

    fn required_text(&self, name: &str) -> Result<String, AgentError> {
        self.text(name)?
            .ok_or_else(|| AgentError::bad_params(format!("{name} is required")))
    }

    fn boolean(&self, name: &str) -> Result<Option<bool>, AgentError> {
        self.get(name)
            .map(|n| match n.value {
                Value::Bool(value) => Ok(value),
                _ => Err(AgentError::bad_params(format!(
                    "{name} must be true or false"
                ))),
            })
            .transpose()
    }

    fn choice<T: Copy + Debug>(&self, name: &str, all: &[T]) -> Result<Option<T>, AgentError> {
        self.text(name)?
            .map(|text| {
                parse_name(all, &text)
                    .ok_or_else(|| AgentError::bad_params(format!("{name}: unknown value")))
            })
            .transpose()
    }

    fn amount(&self, name: &str) -> Result<u32, AgentError> {
        match self.integer(name)? {
            None => Ok(0),
            Some(value) => u32::try_from(value)
                .map_err(|_| AgentError::bad_params(format!("{name} must not be negative"))),
        }
    }

    fn distance(&self, name: &str, default: f32) -> Result<f32, AgentError> {
        #[allow(clippy::cast_possible_truncation)]
        let value = self.number(name)?.map_or(default, |v| v as f32);
        if value < 0.0 {
            return Err(AgentError::bad_params(format!(
                "{name} must not be negative"
            )));
        }
        Ok(value)
    }
}

fn node_id(node: &Node, name: &str) -> Result<u32, AgentError> {
    match &node.value {
        Value::Number(text) => text
            .parse::<u32>()
            .map_err(|_| AgentError::bad_params(format!("{name} must be an id (0 to 4294967295)"))),
        _ => Err(AgentError::bad_params(format!("{name} must be an id"))),
    }
}

/// `MeleeWeapon` as `melee_weapon`: how answers write a value's name.
#[must_use]
pub fn snake_name<T: Debug>(value: T) -> String {
    let debug = format!("{value:?}");
    let mut out = String::with_capacity(debug.len() + 4);
    for (i, c) in debug.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// The value of `all` whose [`snake_name`] is `text` (any case).
#[must_use]
pub fn parse_name<T: Copy + Debug>(all: &[T], text: &str) -> Option<T> {
    let wanted = text.trim().to_ascii_lowercase();
    all.iter().copied().find(|v| snake_name(*v) == wanted)
}

impl AgentRequest {
    /// The request a method name and its parameters make.
    ///
    /// # Errors
    /// No such method, or parameters it does not take.
    pub fn parse(name: &str, params: Option<&Node>) -> Result<Self, AgentError> {
        let Some(method) = method(name) else {
            return Err(AgentError::new(
                codes::NO_SUCH_METHOD,
                format!("no method {name}"),
            ));
        };
        let p = Params::of(params)?;
        if let Some(unknown) = p
            .members
            .iter()
            .find(|m| !method.params.iter().any(|known| known.name == m.name))
        {
            return Err(AgentError::bad_params(format!(
                "{name} takes no parameter {}",
                unknown.name
            )));
        }
        Ok(match name {
            "state" => Self::State,
            "character" => Self::Character,
            "objects" => Self::Objects(ObjectQuery {
                max_distance: p.distance("max_distance", 60.0)?,
                class: p.text("class")?.map(|c| c.trim().to_ascii_lowercase()),
                name: p.text("name")?,
                limit: match p.integer("limit")? {
                    None => 100,
                    Some(limit) => usize::try_from(limit)
                        .map_err(|_| AgentError::bad_params("limit must not be negative"))?,
                },
            }),
            "object" => Self::Object(p.required_id("id")?),
            "inventory" => Self::Inventory,
            "spells" => Self::Spells(
                p.choice("list", SpellList::ALL)?
                    .unwrap_or(SpellList::SelfBuffs),
            ),
            "hostiles" => Self::Hostiles(p.distance("max_distance", 40.0)?),
            "corpses" => Self::Corpses(p.distance("max_distance", 40.0)?),
            "loot.contents" => Self::LootContents,
            "vendor" => Self::Vendor,
            "trade" => Self::Trade,
            "contracts" => Self::Contracts,
            "select" => Self::Select(p.required_id("id")?),
            "use" => Self::Use {
                object: p.required_id("id")?,
                target: p.id("target")?,
            },
            "pickup" => Self::PickUp {
                object: p.required_id("id")?,
                main_pack: p.boolean("main_pack")?.unwrap_or(false),
            },
            "give" => Self::Give {
                item: p.required_id("item")?,
                target: p.required_id("target")?,
                amount: p.amount("amount")?,
            },
            "drop" => Self::Drop {
                item: p.required_id("item")?,
                amount: p.amount("amount")?,
            },
            "equip" => Self::Equip {
                item: p.required_id("item")?,
                location: p.amount("location")?,
            },
            "loot.open" => Self::LootOpen(p.required_id("id")?),
            "loot.close" => Self::LootClose(p.required_id("id")?),
            "combat.mode" => {
                let mode = p
                    .choice("mode", CombatMode::ALL)?
                    .filter(|m| *m != CombatMode::Unknown)
                    .ok_or_else(|| AgentError::bad_params("mode is required"))?;
                Self::CombatMode(mode)
            }
            "attack" => {
                let power = p.number("power")?.unwrap_or(1.0);
                if !(0.0..=1.0).contains(&power) {
                    return Err(AgentError::bad_params("power must be 0 to 1"));
                }
                #[allow(clippy::cast_possible_truncation)]
                Self::Attack {
                    target: p.required_id("target")?,
                    height: p
                        .choice("height", AttackHeight::ALL)?
                        .unwrap_or(AttackHeight::Medium),
                    power: power as f32,
                }
            }
            "attack.stop" => Self::StopAttack,
            "cast" => Self::Cast {
                spell: match (p.id("spell")?, p.text("name")?) {
                    (Some(id), None) => SpellRef::Id(id),
                    (None, Some(name)) if !name.trim().is_empty() => SpellRef::Name(name),
                    _ => return Err(AgentError::bad_params("give spell or name, not both")),
                },
                target: p.id("target")?,
            },
            "places" => Self::Places {
                name: p.text("name")?.filter(|n| !n.trim().is_empty()),
                limit: match p.integer("limit")? {
                    None => 50,
                    Some(limit) => usize::try_from(limit)
                        .map_err(|_| AgentError::bad_params("limit must not be negative"))?,
                },
            },
            "route.plan" => Self::RoutePlan(travel_target(&p)?.ok_or_else(|| {
                AgentError::bad_params("give place, or cell with east_west and north_south")
            })?),
            "route.status" => Self::RouteStatus,
            "goal.start" => Self::GoalStart(crate::agent_goal::Goal::parse(
                &p.required_text("kind")?,
                p.get("spec"),
            )?),
            "goal.status" => Self::GoalStatus,
            "goal.stop" => Self::GoalStop,
            "goal.answer" => Self::GoalAnswer(p.required_text("choice")?),
            "go_to" if p.get("place").is_some() || p.boolean("route")? == Some(true) => {
                if p.get("id").is_some() {
                    return Err(AgentError::bad_params(
                        "give id, place or cell, one of them",
                    ));
                }
                Self::Travel {
                    to: travel_target(&p)?.ok_or_else(|| {
                        AgentError::bad_params("give place, or cell with east_west and north_south")
                    })?,
                    arrival: p.distance("arrival", 1.0)?,
                }
            }
            "go_to" => {
                let arrival = p.distance("arrival", 1.0)?;
                let target = match (p.id("id")?, p.id("cell")?) {
                    (Some(id), None) => GoToTarget::Object(id),
                    (None, Some(cell_id)) => GoToTarget::Place {
                        cell_id,
                        east_west: p
                            .number("east_west")?
                            .ok_or_else(|| AgentError::bad_params("east_west is required"))?,
                        north_south: p
                            .number("north_south")?
                            .ok_or_else(|| AgentError::bad_params("north_south is required"))?,
                        elevation: p.number("elevation")?.unwrap_or(0.0),
                    },
                    _ => return Err(AgentError::bad_params("give id or cell, not both")),
                };
                Self::GoTo { target, arrival }
            }
            "stand_on" => Self::StandOn {
                object: p.required_id("id")?,
                arrival: p.distance("arrival", 1.0)?,
            },
            "follow" => Self::Follow {
                player: p.required_id("id")?,
                distance: p.distance("distance", 3.0)?,
            },
            "stop" => Self::Stop,
            "face" => {
                let heading = p
                    .number("heading")?
                    .ok_or_else(|| AgentError::bad_params("heading is required"))?;
                #[allow(clippy::cast_possible_truncation)]
                Self::Face(heading.rem_euclid(360.0) as f32)
            }
            "recall" => Self::Recall(
                p.choice("to", RecallKind::ALL)?
                    .ok_or_else(|| AgentError::bad_params("to is required"))?,
            ),
            "answer" => Self::Answer {
                accept: p
                    .boolean("accept")?
                    .ok_or_else(|| AgentError::bad_params("accept is required"))?,
                context: p.id("context")?,
            },
            "vendor.buy" => Self::Buy(purchases(p.get("items"))?),
            "vendor.sell" => Self::Sell(ids(p.get("items"), "items")?),
            "trade.open" => Self::TradeOpen(p.required_id("id")?),
            "trade.add" => Self::TradeAdd(p.required_id("id")?),
            "trade.accept" => Self::TradeAccept,
            "trade.decline" => Self::TradeDecline,
            "trade.end" => Self::TradeEnd,
            "say" => {
                let text = p.required_text("text")?;
                if text.trim().is_empty() {
                    return Err(AgentError::bad_params("text is empty"));
                }
                // Plain speech only: a line the chat box would read as a
                // command needs the command level.
                if text.trim_start().starts_with(['/', '@', '!']) {
                    return Err(AgentError::bad_params(
                        "say is plain speech; a command line needs the command method",
                    ));
                }
                Self::Say(text)
            }
            "tell" => Self::Tell {
                target: p.required_id("id")?,
                text: p.required_text("text")?,
            },
            "command" => {
                let line = p.required_text("line")?;
                if line.trim().is_empty() || line.contains(['\n', '\r']) {
                    return Err(AgentError::bad_params("line must be one non-empty line"));
                }
                Self::Command(line)
            }
            other => {
                return Err(AgentError::new(
                    codes::NO_SUCH_METHOD,
                    format!("no method {other}"),
                ));
            }
        })
    }

    /// What the request needs.
    #[must_use]
    pub fn access(&self) -> Access {
        match self {
            Self::State
            | Self::Character
            | Self::Objects(_)
            | Self::Object(_)
            | Self::Inventory
            | Self::Spells(_)
            | Self::Hostiles(_)
            | Self::Corpses(_)
            | Self::LootContents
            | Self::Vendor
            | Self::Trade
            | Self::Contracts
            | Self::Places { .. }
            | Self::RoutePlan(_)
            | Self::RouteStatus
            | Self::GoalStatus => Access::Read,
            Self::Command(_) => Access::Command,
            _ => Access::Act,
        }
    }
}

/// A place (by name) or a point (cell and map coordinates), if given.
fn travel_target(p: &Params<'_>) -> Result<Option<TravelTarget>, AgentError> {
    match (p.text("place")?, p.id("cell")?) {
        (Some(_), Some(_)) => Err(AgentError::bad_params("give place or cell, not both")),
        (Some(name), None) if name.trim().is_empty() => {
            Err(AgentError::bad_params("place is empty"))
        }
        (Some(name), None) => Ok(Some(TravelTarget::Named(name.trim().to_owned()))),
        (None, Some(cell_id)) => Ok(Some(TravelTarget::Point {
            cell_id,
            east_west: p
                .number("east_west")?
                .ok_or_else(|| AgentError::bad_params("east_west is required"))?,
            north_south: p
                .number("north_south")?
                .ok_or_else(|| AgentError::bad_params("north_south is required"))?,
            elevation: p.number("elevation")?.unwrap_or(0.0),
        })),
        (None, None) => Ok(None),
    }
}

fn ids(node: Option<&Node>, name: &str) -> Result<Vec<u32>, AgentError> {
    let Some(Value::Array(items)) = node.map(|n| &n.value) else {
        return Err(AgentError::bad_params(format!(
            "{name} must be a list of ids"
        )));
    };
    if items.is_empty() {
        return Err(AgentError::bad_params(format!("{name} is empty")));
    }
    items.iter().map(|n| node_id(n, name)).collect()
}

fn purchases(node: Option<&Node>) -> Result<Vec<(u32, i32)>, AgentError> {
    let Some(Value::Array(items)) = node.map(|n| &n.value) else {
        return Err(AgentError::bad_params(
            "items must be a list of {template, count}",
        ));
    };
    if items.is_empty() {
        return Err(AgentError::bad_params("items is empty"));
    }
    items
        .iter()
        .map(|item| {
            let p = Params::of(Some(item))?;
            let template = p.required_id("template")?;
            let count = p.integer("count")?.unwrap_or(1);
            let count = i32::try_from(count)
                .ok()
                .filter(|c| *c > 0)
                .ok_or_else(|| AgentError::bad_params("count must be 1 or more"))?;
            Ok((template, count))
        })
        .collect()
}

// --- JSON values ------------------------------------------------------------

/// `null`.
#[must_use]
pub fn null() -> Node {
    Node::made(Value::Null)
}

/// `true` or `false`.
#[must_use]
pub fn boolean(value: bool) -> Node {
    Node::made(Value::Bool(value))
}

/// An integer.
#[must_use]
pub fn integer(value: impl Into<i128>) -> Node {
    Node::made(Value::Number(value.into().to_string()))
}

/// A number; `null` when it is not finite.
#[must_use]
pub fn number(value: f64) -> Node {
    if value.is_finite() {
        Node::made(Value::Number(format!("{value}")))
    } else {
        null()
    }
}

/// A single-precision number, written as short as it reads back; `null`
/// when it is not finite.
#[must_use]
pub fn number32(value: f32) -> Node {
    if value.is_finite() {
        Node::made(Value::Number(format!("{value}")))
    } else {
        null()
    }
}

/// Text.
#[must_use]
pub fn text(value: &str) -> Node {
    Node::made(Value::String(value.to_owned()))
}

/// A value's [`snake_name`] as text.
#[must_use]
pub fn name<T: Debug>(value: T) -> Node {
    Node::made(Value::String(snake_name(value)))
}

/// `value`, or `null`.
#[must_use]
pub fn optional<T>(value: Option<T>, make: impl FnOnce(T) -> Node) -> Node {
    value.map_or_else(null, make)
}

/// A list.
#[must_use]
pub fn array(items: impl IntoIterator<Item = Node>) -> Node {
    Node::made(Value::Array(items.into_iter().collect()))
}

/// An object, members in the order given.
#[must_use]
pub fn object<'a>(members: impl IntoIterator<Item = (&'a str, Node)>) -> Node {
    Node::made(Value::Object(
        members
            .into_iter()
            .map(|(name, value)| Member {
                name: name.to_owned(),
                value,
                at: value_at(),
            })
            .collect(),
    ))
}

fn value_at() -> ac_host::json::Position {
    ac_host::json::Position { line: 0, column: 0 }
}

/// `node` as one line of JSON (no spaces, no newlines), for a line-based
/// transport.
#[must_use]
pub fn to_line(node: &Node) -> String {
    let mut out = String::new();
    write_compact(&mut out, node);
    out
}

fn write_compact(out: &mut String, node: &Node) {
    match &node.value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(raw) => out.push_str(raw),
        Value::String(text) => write_string(out, text),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_compact(out, item);
            }
            out.push(']');
        }
        Value::Object(members) => {
            out.push('{');
            for (i, member) in members.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(out, &member.name);
                out.push(':');
                write_compact(out, &member.value);
            }
            out.push('}');
        }
    }
}

/// An id as `0x` and eight hex digits, beside the number, for people
/// reading logs.
#[must_use]
pub fn hex(id: u32) -> String {
    let mut out = String::with_capacity(10);
    let _ = write!(out, "0x{id:08X}");
    out
}

// --- Shared projections ------------------------------------------------------

/// A map position as answers write it: the cell (and its landblock), map
/// coordinates (units of 240 metres), the heading, indoors or out.
#[must_use]
pub fn position_json(p: &Position) -> Node {
    object([
        ("cell", integer(p.cell_id)),
        ("landblock", integer(p.cell_id >> 16)),
        ("east_west", number(p.east_west)),
        ("north_south", number(p.north_south)),
        ("elevation", number(p.elevation)),
        ("heading", number32(p.heading_degrees)),
        ("outdoor", boolean(p.is_outdoor)),
    ])
}

/// An object as an `objects` answer or an event lists it.
#[must_use]
pub fn world_object_json(o: &WorldObject, distance: Option<f32>) -> Node {
    object([
        ("id", integer(o.object_id)),
        ("name", text(&o.name)),
        ("class", name(o.object_class)),
        ("wcid", integer(o.weenie_class_id)),
        ("distance", optional(distance, number32)),
        ("position", optional(o.position.as_ref(), position_json)),
        ("container", integer(o.container_id)),
        ("wielder", integer(o.wielder_id)),
        ("owned", boolean(o.is_owned)),
        ("stack", integer(o.stack_size)),
        ("door_open", boolean(o.is_door_open)),
        (
            "portal_destination",
            optional(o.portal_destination.as_deref(), text),
        ),
    ])
}

// --- Events --------------------------------------------------------------------

/// Which events a listener hears.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EventFilter {
    /// Also objects changing description or place (many a second in a
    /// crowd); off by default.
    pub object_updates: bool,
    /// Only these kinds (a name also takes the kinds under it: `object`
    /// takes `object.created`); empty: every kind.
    pub kinds: Vec<String>,
}

impl EventFilter {
    /// Whether events of `kind` pass the kind list.
    #[must_use]
    pub fn takes(&self, kind: &str) -> bool {
        self.kinds.is_empty()
            || self.kinds.iter().any(|k| {
                kind == k
                    || kind
                        .strip_prefix(k.as_str())
                        .is_some_and(|rest| rest.starts_with('.'))
            })
    }
}

/// Every event kind an agent may hear, with what it tells. The plugin
/// projection's kinds come first, then the chat and status lines, then the
/// kinds the session finds by comparing its readings between passes.
pub const EVENT_KINDS: &[(&str, &str)] = &[
    (
        "entered_world",
        "The character finished entering the world (again after a reconnect).",
    ),
    ("leaving_world", "The character is leaving the world."),
    ("died", "The character died: the server's death message."),
    ("object.created", "An object came into view."),
    ("object.released", "An object left view."),
    ("object.appraised", "An object's appraisal arrived."),
    (
        "object.updated",
        "An object's description changed (only with object_updates).",
    ),
    (
        "object.moved",
        "An object moved (only with object_updates).",
    ),
    ("portal", "A portal or login transition moved on."),
    (
        "question",
        "The server asked a yes/no question (answer it with answer).",
    ),
    (
        "container.opened",
        "An outside container (corpse, chest) opened.",
    ),
    ("container.closed", "The open outside container closed."),
    ("selection", "The selection changed."),
    (
        "activation",
        "An activation (door, lever, portal, NPC) ended.",
    ),
    ("use_completed", "A use ended."),
    ("equipment", "An item went on or came off."),
    ("trade", "The secure trade changed."),
    ("vendor", "The vendor changed."),
    ("navigation", "A walk changed state."),
    ("experience", "The experience reading changed."),
    ("chat", "A chat line."),
    ("status", "A status line notice."),
    ("level_up", "The character's level rose: from, to."),
    (
        "experience_gained",
        "Experience was earned: amount, total, unassigned.",
    ),
    (
        "no_experience",
        "No experience earned for a while (every 10 minutes in the world).",
    ),
    (
        "stat_raised",
        "An attribute, vital or skill base rose: kind, id, name, from, to.",
    ),
    (
        "skill_trained",
        "A skill's training changed: id, name, from, to.",
    ),
    (
        "vital_low",
        "Health, stamina or mana fell below half, then below a quarter.",
    ),
    (
        "vital_recovered",
        "A vital that was low is at half or more again.",
    ),
    (
        "item_gained",
        "An item joined the inventory (with the open container it came from, if any).",
    ),
    ("item_lost", "An item left the inventory."),
    (
        "enchantment_gained",
        "An enchantment took hold on the character.",
    ),
    (
        "enchantment_expiring",
        "An enchantment has a minute or less left (once).",
    ),
    ("enchantment_lost", "An enchantment ended or was dispelled."),
    (
        "contract_changed",
        "A contract (quest) was added, moved on a stage, or removed.",
    ),
    (
        "teleported",
        "The character came out of portal space: from, to.",
    ),
    (
        "stuck",
        "A walk failed (no route, blocked, lost) or replanned three times.",
    ),
    (
        "walk",
        "A walk (go_to, stand_on, a route's leg, a plugin's or the player's) ended: arrived, no route, blocked, lost, stopped; with its owner.",
    ),
    (
        "route",
        "A route moved on: started, a leg began (with the leg), arrived, failed (why) or stopped.",
    ),
    (
        "goal",
        "A goal moved on: started, kill, asking, done, failed (why) or stopped.",
    ),
    (
        "ask",
        "A goal is stuck and asks: question and options; answer with goal.answer.",
    ),
    (
        "agent",
        "The agent was paused or resumed (by the player or itself), or a window came or went.",
    ),
];

/// A feed item as an event: its kind and its JSON body (without the
/// envelope the bridge adds), or none for what agents are not told (the
/// plugins' own window, verb, network and interface traffic).
#[must_use]
pub fn feed_event(feed: &AgentFeed, filter: &EventFilter) -> Option<(&'static str, Node)> {
    match feed {
        AgentFeed::Chat(line) => Some((
            "chat",
            object([
                ("sequence", integer(line.sequence)),
                ("kind", integer(line.kind)),
                ("sender", text(&line.sender)),
                ("sender_id", integer(line.sender_id)),
                ("channel", text(&line.channel)),
                ("text", text(&line.text)),
                ("display_text", text(&line.display_text)),
            ]),
        )),
        AgentFeed::Status(notice) => Some(("status", object([("text", text(notice))]))),
        AgentFeed::Plugin(event) => plugin_event(event, filter),
        AgentFeed::Derived { kind, data } => Some((*kind, data.clone())),
    }
    .filter(|(kind, _)| filter.takes(kind))
}

fn plugin_event(event: &Event, filter: &EventFilter) -> Option<(&'static str, Node)> {
    Some(match event {
        Event::LoginComplete => ("entered_world", object([])),
        Event::Logoff => ("leaving_world", object([])),
        Event::LocalPlayerDied(message) => ("died", object([("message", text(message))])),
        Event::ObjectChanged(change) => {
            let kind = match change.kind {
                ObjectChangeKind::Created => "object.created",
                ObjectChangeKind::Released => "object.released",
                ObjectChangeKind::Updated if filter.object_updates => "object.updated",
                ObjectChangeKind::IdentReceived => "object.appraised",
                ObjectChangeKind::Moved if filter.object_updates => "object.moved",
                ObjectChangeKind::Updated | ObjectChangeKind::Moved => return None,
            };
            (
                kind,
                object([
                    ("id", integer(change.object_id)),
                    (
                        "object",
                        optional(change.current.as_ref(), |o| world_object_json(o, None)),
                    ),
                ]),
            )
        }
        Event::PortalTransition(t) => (
            "portal",
            object([
                ("destination_cell", integer(t.destination_cell)),
                ("ready", boolean(t.is_ready)),
                ("materialized", boolean(t.is_materialized)),
                ("completed", boolean(t.is_completed)),
                ("cancelled", boolean(t.is_cancelled)),
                ("kind", integer(t.kind)),
            ]),
        ),
        Event::ConfirmationRequested(c) => (
            "question",
            object([
                ("context", integer(c.context_id)),
                ("kind", integer(c.kind)),
                ("text", text(&c.text)),
            ]),
        ),
        Event::ContainerOpened(id) => ("container.opened", object([("id", integer(*id))])),
        Event::ContainerClosed(id) => ("container.closed", object([("id", integer(*id))])),
        Event::SelectionChanged(s) => (
            "selection",
            object([
                ("selected", optional(s.selected, integer)),
                ("previous", optional(s.previous, integer)),
            ]),
        ),
        Event::ActivationCompleted(a) => (
            "activation",
            object([
                ("id", integer(a.object_id)),
                ("outcome", name(a.outcome)),
                ("error", integer(a.weenie_error)),
            ]),
        ),
        Event::ItemUseCompleted(u) => (
            "use_completed",
            object([
                ("id", integer(u.source_id)),
                ("target", integer(u.target_id)),
                ("error", integer(u.weenie_error)),
            ]),
        ),
        Event::EquipmentPlacement(e) => (
            "equipment",
            object([
                ("id", integer(e.object_id)),
                ("location", integer(e.equipped_location)),
                ("removed", boolean(e.is_removal)),
            ]),
        ),
        Event::Trade(t) => ("trade", object([("change", text(&format!("{t:?}")))])),
        Event::Vendor(v) => ("vendor", object([("change", text(&format!("{v:?}")))])),
        Event::NavigationChanged(r) => (
            "navigation",
            object([
                ("state", name(r.state)),
                ("id", integer(r.object_id)),
                ("remaining", number32(r.remaining_meters)),
                ("replans", integer(r.replans)),
                ("reason", optional(r.reason.as_deref(), text)),
                ("blocked_by", integer(r.blocked_by_object_id)),
                ("owner", optional(r.owner.as_deref(), text)),
            ]),
        ),
        Event::ExperienceChanged(x) => (
            "experience",
            optional(x.as_ref(), |x| {
                object([
                    ("total", integer(x.total)),
                    ("unassigned", integer(x.unassigned)),
                    ("to_next_level", optional(x.to_next_level, integer)),
                ])
            }),
        ),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(method: &str, params: &str) -> Result<AgentRequest, AgentError> {
        let node = ac_host::json::parse(params.as_bytes()).unwrap();
        AgentRequest::parse(method, Some(&node))
    }

    #[test]
    fn every_listed_method_reads_with_its_required_parameters() {
        // Each method, given every required parameter a plausible value,
        // reads; the table and the reader cannot drift apart.
        for method in METHODS {
            let members: Vec<String> = method
                .params
                .iter()
                .filter(|p| p.required)
                .map(|p| {
                    let value = match p.kind {
                        ParamKind::Id | ParamKind::Integer | ParamKind::Number => "1".to_owned(),
                        ParamKind::Text => "\"hello\"".to_owned(),
                        ParamKind::Bool => "true".to_owned(),
                        ParamKind::Choice(names) => format!("\"{}\"", names[0]),
                        ParamKind::Ids => "[1]".to_owned(),
                        ParamKind::Purchases => "[{\"template\":1,\"count\":2}]".to_owned(),
                        ParamKind::Object => "{}".to_owned(),
                    };
                    format!("\"{}\":{value}", p.name)
                })
                .collect();
            let params = format!("{{{}}}", members.join(","));
            let request = parse(method.name, &params);
            // `cast` and `go_to` take one of two parameters, none required.
            if matches!(method.name, "cast" | "go_to" | "route.plan") {
                continue;
            }
            let request = request.unwrap_or_else(|e| panic!("{}: {e}", method.name));
            assert_eq!(request.access(), method.access, "{}", method.name);
        }
    }

    #[test]
    fn every_choice_names_a_value_of_its_type() {
        for name in COMBAT_MODES {
            assert!(parse_name(CombatMode::ALL, name).is_some(), "{name}");
        }
        for name in HEIGHTS {
            assert!(parse_name(AttackHeight::ALL, name).is_some(), "{name}");
        }
        for name in SPELL_LISTS {
            assert!(parse_name(SpellList::ALL, name).is_some(), "{name}");
        }
        for name in RECALLS {
            assert!(parse_name(RecallKind::ALL, name).is_some(), "{name}");
        }
    }

    #[test]
    fn reads_are_read_and_the_chat_box_is_command() {
        assert_eq!(parse("state", "{}").unwrap().access(), Access::Read);
        assert_eq!(
            parse("give", r#"{"item":1,"target":2}"#).unwrap().access(),
            Access::Act
        );
        assert_eq!(
            parse("command", r#"{"line":"/vt start"}"#)
                .unwrap()
                .access(),
            Access::Command
        );
        assert!(Access::Read < Access::Act && Access::Act < Access::Command);
    }

    #[test]
    fn speech_cannot_smuggle_a_command() {
        for line in ["/quit", "  @tele", "!roll"] {
            let error = parse("say", &format!("{{\"text\":\"{line}\"}}")).unwrap_err();
            assert_eq!(error.code, codes::BAD_PARAMS, "{line}");
        }
        assert_eq!(
            parse("say", r#"{"text":"hello there"}"#).unwrap(),
            AgentRequest::Say("hello there".into())
        );
        let error = parse("command", r#"{"line":"/a\n/b"}"#).unwrap_err();
        assert_eq!(error.code, codes::BAD_PARAMS);
    }

    #[test]
    fn unknown_methods_and_parameters_are_refused() {
        assert_eq!(
            parse("teleport", "{}").unwrap_err().code,
            codes::NO_SUCH_METHOD
        );
        assert_eq!(
            parse("state", r#"{"verbose":true}"#).unwrap_err().code,
            codes::BAD_PARAMS
        );
        assert_eq!(
            parse("select", r#"{"id":-1}"#).unwrap_err().code,
            codes::BAD_PARAMS
        );
        assert_eq!(
            parse("select", r#"{"id":"0x10"}"#).unwrap_err().code,
            codes::BAD_PARAMS
        );
    }

    #[test]
    fn defaults_fill_what_is_left_out() {
        assert_eq!(
            parse("attack", r#"{"target":7}"#).unwrap(),
            AgentRequest::Attack {
                target: 7,
                height: AttackHeight::Medium,
                power: 1.0
            }
        );
        assert_eq!(
            parse("objects", "{}").unwrap(),
            AgentRequest::Objects(ObjectQuery {
                max_distance: 60.0,
                class: None,
                name: None,
                limit: 100
            })
        );
        assert_eq!(
            parse("face", r#"{"heading":-90}"#).unwrap(),
            AgentRequest::Face(270.0)
        );
    }

    #[test]
    fn stand_on_takes_an_object() {
        assert_eq!(
            parse("stand_on", r#"{"id":9}"#).unwrap(),
            AgentRequest::StandOn {
                object: 9,
                arrival: 1.0
            }
        );
        assert_eq!(parse("stand_on", "{}").unwrap_err().code, codes::BAD_PARAMS);
        assert_eq!(
            parse("stand_on", r#"{"id":9,"arrival":-1}"#)
                .unwrap_err()
                .code,
            codes::BAD_PARAMS
        );
    }

    #[test]
    fn go_to_takes_an_object_or_a_place() {
        assert_eq!(
            parse("go_to", r#"{"id":5,"arrival":2.5}"#).unwrap(),
            AgentRequest::GoTo {
                target: GoToTarget::Object(5),
                arrival: 2.5
            }
        );
        assert_eq!(
            parse(
                "go_to",
                r#"{"cell":2847146009,"east_west":12.5,"north_south":-3.25}"#
            )
            .unwrap(),
            AgentRequest::GoTo {
                target: GoToTarget::Place {
                    cell_id: 2_847_146_009,
                    east_west: 12.5,
                    north_south: -3.25,
                    elevation: 0.0
                },
                arrival: 1.0
            }
        );
        assert_eq!(
            parse("go_to", r#"{"place":"Holtburg Lifestone","arrival":3}"#).unwrap(),
            AgentRequest::Travel {
                to: TravelTarget::Named("Holtburg Lifestone".into()),
                arrival: 3.0
            }
        );
        assert!(matches!(
            parse(
                "go_to",
                r#"{"cell":1,"east_west":1,"north_south":2,"route":true}"#
            )
            .unwrap(),
            AgentRequest::Travel {
                to: TravelTarget::Point { cell_id: 1, .. },
                ..
            }
        ));
        assert!(parse("go_to", r#"{"id":5,"place":"x"}"#).is_err());
        assert!(parse("go_to", r#"{"place":" "}"#).is_err());
        assert!(parse("route.plan", "{}").is_err());
        assert_eq!(
            parse("route.plan", r#"{"place":"Town"}"#).unwrap().access(),
            Access::Read
        );
        assert!(parse("go_to", r#"{"id":5,"cell":1}"#).is_err());
        assert!(parse("go_to", r#"{"cell":1}"#).is_err());
    }

    #[test]
    fn purchases_need_a_template_and_a_positive_count() {
        assert_eq!(
            parse(
                "vendor.buy",
                r#"{"items":[{"template":9,"count":3},{"template":4}]}"#
            )
            .unwrap(),
            AgentRequest::Buy(vec![(9, 3), (4, 1)])
        );
        assert!(parse("vendor.buy", r#"{"items":[{"template":9,"count":0}]}"#).is_err());
        assert!(parse("vendor.buy", r#"{"items":[]}"#).is_err());
        assert!(parse("vendor.sell", r#"{"items":[1,2,-3]}"#).is_err());
    }

    #[test]
    fn values_are_written_as_one_line() {
        let node = object([
            ("a", integer(-5)),
            ("b", array([boolean(true), null(), number(0.5)])),
            ("c", text("say \"hi\"\n")),
            ("d", number(f64::NAN)),
            ("e", number32(0.1)),
        ]);
        assert_eq!(
            to_line(&node),
            r#"{"a":-5,"b":[true,null,0.5],"c":"say \"hi\"\n","d":null,"e":0.1}"#
        );
        // What is written reads back.
        assert!(ac_host::json::parse(to_line(&node).as_bytes()).is_ok());
    }

    #[test]
    fn names_are_snake_case() {
        assert_eq!(
            snake_name(ac_plugin_abi::world::ObjectClass::MeleeWeapon),
            "melee_weapon"
        );
        assert_eq!(snake_name(SpellList::SelfBuffs), "self_buffs");
        assert_eq!(
            parse_name(SpellList::ALL, "SELF_BUFFS"),
            Some(SpellList::SelfBuffs)
        );
    }

    #[test]
    fn a_kind_list_takes_the_kinds_under_a_name() {
        let filter = EventFilter {
            object_updates: false,
            kinds: vec!["object".into(), "level_up".into()],
        };
        assert!(filter.takes("object.created"));
        assert!(filter.takes("level_up"));
        assert!(!filter.takes("objects"));
        assert!(!filter.takes("chat"));
        assert!(EventFilter::default().takes("chat"));
        let status = AgentFeed::Status("x".into());
        assert!(feed_event(&status, &filter).is_none());
        let derived = AgentFeed::Derived {
            kind: "level_up",
            data: object([]),
        };
        assert_eq!(feed_event(&derived, &filter).unwrap().0, "level_up");
    }

    #[test]
    fn every_event_kind_is_listed_once() {
        let mut kinds: Vec<&str> = EVENT_KINDS.iter().map(|(k, _)| *k).collect();
        kinds.sort_unstable();
        let before = kinds.len();
        kinds.dedup();
        assert_eq!(before, kinds.len());
    }

    #[test]
    fn moves_are_heard_only_when_asked_for() {
        let change = |kind| {
            AgentFeed::Plugin(Box::new(Event::ObjectChanged(
                ac_plugin_abi::world::ObjectChange {
                    object_id: 3,
                    kind,
                    ..Default::default()
                },
            )))
        };
        let quiet = EventFilter::default();
        let busy = EventFilter {
            object_updates: true,
            ..EventFilter::default()
        };
        assert!(feed_event(&change(ObjectChangeKind::Moved), &quiet).is_none());
        assert_eq!(
            feed_event(&change(ObjectChangeKind::Moved), &busy).map(|(k, _)| k),
            Some("object.moved")
        );
        assert_eq!(
            feed_event(&change(ObjectChangeKind::Created), &quiet).map(|(k, _)| k),
            Some("object.created")
        );
        let died = AgentFeed::Plugin(Box::new(Event::LocalPlayerDied("x".into())));
        assert_eq!(feed_event(&died, &quiet).map(|(k, _)| k), Some("died"));
        let attached = AgentFeed::Plugin(Box::new(Event::WindowAttached(true)));
        assert!(feed_event(&attached, &quiet).is_none());
    }
}
