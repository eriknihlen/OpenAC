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
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use ac_host::json::{Member, Node, Value};
use ac_plugin_abi::Event;
use ac_plugin_abi::character::AdvancementKind;
use ac_plugin_abi::combat::{AttackHeight, CombatMode};
use ac_plugin_abi::magic::SpellList;
use ac_plugin_abi::navigation::GoToReport;
use ac_plugin_abi::social::RecallKind;
use ac_plugin_abi::trade::{TradeEvent, VendorEvent};
use ac_plugin_abi::world::{ObjectChangeKind, Position, WorldObject};

/// The navigation owner the agent's walks and moves are held under, beside
/// the plugins' own (a plugin id is a reverse domain name of its author's).
pub const AGENT_OWNER: &str = "openac.agent";

/// The environment variable that holds the agent bridge's token; a process
/// the client starts does not inherit it.
pub const TOKEN_VARIABLE: &str = "OPENAC_AGENT_TOKEN";

/// The version of the request and event vocabulary below. A change that
/// renames or removes a method, a parameter or a member raises it; adding
/// one does not.
///
/// 2: objects, items, spells and creatures leave out the members that say
/// nothing ([`lean`]), where version 1 wrote null, 0 or false; `objects`
/// lists 30 unless asked for more.
pub const AGENT_VOCABULARY_VERSION: u32 = 2;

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
    /// The agent is held (by the player, or by itself) and may not act.
    pub const PAUSED: i32 = -32007;
    /// No plugin offers the service.
    pub const NO_SERVICE: i32 = -32008;
    /// The plugin's service refused the request; the message is its reason.
    pub const SERVICE_REFUSED: i32 = -32009;
    /// The plugin failed while answering, or did not answer in time: it is
    /// stopped, and may have done part of what was asked. Or its answer was
    /// too large to carry.
    pub const SERVICE_FAILED: i32 = -32010;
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
///
/// The session and the asker settle who has it: the session
/// [takes](Self::take) it before carrying it out, and an asker that stops
/// waiting [gives it up](CallHandle::give_up) first. Only one of them can
/// win, so a request the asker was told came to nothing is never carried out
/// later.
#[derive(Debug, Clone)]
pub struct AgentCall {
    /// What is asked.
    pub request: AgentRequest,
    /// Where the answer goes (the asker may have stopped waiting).
    pub reply: Sender<AgentReply>,
    fate: Arc<AtomicU8>,
}

const WAITING: u8 = 0;
const TAKEN: u8 = 1;
const GIVEN_UP: u8 = 2;

impl AgentCall {
    /// `request` as a call, with the asker's end of it.
    #[must_use]
    pub fn new(request: AgentRequest) -> (Self, CallHandle) {
        let (reply, answer) = mpsc::channel();
        let fate = Arc::new(AtomicU8::new(WAITING));
        let handle = CallHandle {
            answer,
            fate: Arc::clone(&fate),
        };
        (
            Self {
                request,
                reply,
                fate,
            },
            handle,
        )
    }

    /// The session is about to carry it out. False when the asker has given
    /// it up: it must not be carried out any more.
    #[must_use]
    pub fn take(&self) -> bool {
        self.fate
            .compare_exchange(WAITING, TAKEN, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// The asker's end of an [`AgentCall`].
#[derive(Debug)]
pub struct CallHandle {
    /// Where the answer arrives.
    pub answer: Receiver<AgentReply>,
    fate: Arc<AtomicU8>,
}

impl CallHandle {
    /// The asker stops waiting. True when the request will now never be
    /// carried out; false when the session already has it (its answer may
    /// still come).
    #[must_use]
    pub fn give_up(&self) -> bool {
        self.fate
            .compare_exchange(WAITING, GIVEN_UP, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// What happens in the session, for an agent listening to it.
#[derive(Debug, Clone)]
pub enum AgentFeed {
    /// An event as the plugins hear it.
    Plugin(Box<Event>),
    /// A chat line, as a plugin reads one.
    Chat(Box<ac_plugin_abi::ChatLine>),
    /// A chat line that is a tell, told a second time as one.
    Tell(Box<ac_plugin_abi::ChatLine>),
    /// A notice on the status line.
    Status(String),
    /// What no plugin event carries: a change the session noticed by
    /// comparing its readings between passes (a level-up, a vital running
    /// low, an item gained, ...), or what the server said of a fight. Its
    /// event kind and body.
    Derived {
        /// The event kind.
        kind: EventKind,
        /// The event body.
        data: Node,
    },
}

/// A listener to the session: where what happens goes.
#[derive(Debug, Clone)]
pub struct AgentEar {
    /// Where it goes.
    pub feed: Sender<AgentFeed>,
    /// Also objects changing description or place (many a second in a
    /// crowd).
    pub object_updates: bool,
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
        /// Height, map units; not a number for the ground there.
        elevation: f64,
    },
}

/// A spell, by id or by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpellRef {
    /// Its id.
    Id(u32),
    /// Its name: exact ignoring case, else the first that contains it; the
    /// spells the character knows before the others.
    Name(String),
}

/// What experience or credits are spent on, by id or by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatRef {
    /// Its id, as `character` lists it.
    Id(u32),
    /// Its name, ignoring case.
    Name(String),
}

/// Which items an `inventory` request lists.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ItemQuery {
    /// Only those of this object class (snake case, as answers write it).
    pub class: Option<String>,
    /// Only those whose name contains this, ignoring case.
    pub name: Option<String>,
    /// At most this many (none: all of them).
    pub limit: Option<usize>,
}

/// What an agent asks of the character's fellowship.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FellowshipAct {
    /// Found one by this name.
    Create(String),
    /// Ask a player to join.
    Recruit(u32),
    /// Put a member out.
    Dismiss(u32),
    /// Leave it.
    Leave,
    /// End it (the leader).
    Disband,
    /// Make a member its leader.
    Leader(u32),
    /// Let every member recruit, or only the leader.
    SetOpen(bool),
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
    /// Everything the client holds about one object: its appraisal.
    Item(u32),
    /// What the character carries and wears.
    Inventory(ItemQuery),
    /// One of the known-spell lists.
    Spells {
        /// Which.
        list: SpellList,
        /// Only those whose name contains this, ignoring case.
        name: Option<String>,
        /// At most this many.
        limit: usize,
    },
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
    /// The enchantments on the character.
    Enchantments,
    /// One spell of the spell table, known or not.
    Spell(SpellRef),
    /// The fellowship and the allegiance.
    Fellowship,
    /// The recall destinations the client has learned.
    Recalls,
    /// The services the plugins offer.
    Plugins,
    /// What a plugin publishes about itself.
    PluginStatus(String),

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
    /// Take a worn or wielded item off, into the packs.
    Unequip(u32),
    /// Put an item (or part of a stack) into one of the character's packs
    /// or into the open container.
    MoveItem {
        /// The item.
        item: u32,
        /// The pack (none: the main pack).
        container: Option<u32>,
        /// The slot, from 0.
        slot: i32,
        /// How many of a stack (0 for all).
        amount: u32,
    },
    /// Put a stack (or part of it) onto another of the same thing.
    Merge {
        /// The stack.
        item: u32,
        /// The stack it goes onto.
        into: u32,
        /// How many (0 for all that fit).
        amount: u32,
    },
    /// Ask the server for an object's appraisal.
    Appraise(u32),
    /// Open an outside container (a corpse, a chest).
    LootOpen(u32),
    /// Close an outside container.
    LootClose(u32),
    /// Enter a combat mode.
    CombatMode(CombatMode),
    /// Swing or shoot at a creature (again and again, until stopped, when
    /// the character's auto-repeat option is on).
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
    /// Cast a spell, on a target or (none) on the selected object, as the
    /// cast key does; a self spell needs neither.
    Cast {
        /// The spell.
        spell: SpellRef,
        /// The target, if the spell takes one.
        target: Option<u32>,
    },
    /// Walk to an object or a place, the client planning the path.
    GoTo {
        /// Where to.
        target: GoToTarget,
        /// How close counts as there, metres.
        arrival: f32,
    },
    /// Walk to an object and up onto its top.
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
    /// Raise a stat by ranks, or train a skill.
    Advance {
        /// What kind of stat.
        kind: AdvancementKind,
        /// Which.
        stat: StatRef,
        /// How many ranks (not read for training).
        ranks: u32,
        /// Only say what it would cost.
        preview: bool,
    },
    /// Something of the character's fellowship.
    FellowshipDo(FellowshipAct),
    /// Call a plugin's service.
    PluginCall {
        /// The service's id.
        service: String,
        /// The request, a JSON object on one line.
        request: String,
    },
    /// The agent holds itself, or lets go of its own hold.
    Pause(bool),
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

    /// The agent has gone: the attack it began and its walk or follow end,
    /// so the character does not go on by itself with nobody there to stop
    /// it. The host's own; no method asks for it.
    LetGo,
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
    /// A JSON object of any members.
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
/// What [`AgentRequest::Advance`] spends on, as the method names it.
const ADVANCES: &[&str] = &["attribute", "vital", "skill", "train"];
const FELLOWSHIP_ACTS: &[&str] = &[
    "create", "recruit", "dismiss", "leave", "disband", "leader", "open", "close",
];
/// The request that ends what a plugin's service does (a hunt, a journey):
/// held or not, an agent may always send it.
const STOP_A_PLUGIN: &str = r#"{"op":"stop"}"#;
const RECALLS: &[&str] = &["lifestone", "marketplace", "house", "mansion", "allegiance"];

/// Every method the session answers, with what it needs. The bridge's own
/// methods (`auth`, `bridge.info`, `sessions`, `events.subscribe`,
/// `events.unsubscribe`, `events.replay`, `events.wait`) are the host's and
/// not listed here.
pub const METHODS: &[Method] = &[
    Method {
        name: "state",
        access: Access::Read,
        doc: "The character (id, name, level, vitals), where it stands, its combat state, \
              what is selected, busy or open (question, vendor, trade, container), the walk, \
              and whether the agent is held.",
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
                "At most this many; default 30.",
            ),
        ],
    },
    Method {
        name: "object",
        access: Access::Read,
        doc: "One object the client knows, in the world or in a pack; a door with whether it is \
              open and, once appraised, locked; a portal with its level limits, once appraised.",
        params: &[param("id", ParamKind::Id, true, "The object id.")],
    },
    Method {
        name: "item",
        access: Access::Read,
        doc: "Everything the client holds about an object, by property name: an item's value, \
              damage, armour, spells and requirements, a creature's health. `appraised` false: \
              appraise it first, most of it is not known yet.",
        params: &[param(
            "id",
            ParamKind::Id,
            true,
            "The object id (a vendor's goods: the template).",
        )],
    },
    Method {
        name: "inventory",
        access: Access::Read,
        doc: "What the character carries and wears.",
        params: &[
            param(
                "name",
                ParamKind::Text,
                false,
                "Only names containing this, ignoring case.",
            ),
            param(
                "class",
                ParamKind::Text,
                false,
                "Only this object class (e.g. melee_weapon, armor, gem).",
            ),
            param(
                "limit",
                ParamKind::Integer,
                false,
                "At most this many; default all.",
            ),
        ],
    },
    Method {
        name: "spells",
        access: Access::Read,
        doc: "One of the known-spell lists. A character can know a thousand spells: narrow it by name.",
        params: &[
            param(
                "list",
                ParamKind::Choice(SPELL_LISTS),
                false,
                "Default self_buffs.",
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
        name: "enchantments",
        access: Access::Read,
        doc: "The enchantments on the character, good and bad, with the seconds left (missing: it \
              does not run out). in_effect true: it is in force; missing: a stronger one of its \
              family stands in for it.",
        params: &[],
    },
    Method {
        name: "spell",
        access: Access::Read,
        doc: "One spell of the whole spell table: what it does, its cost, whether the character \
              knows it and carries its components. A name that fits several lists the others.",
        params: &[
            param("id", ParamKind::Id, false, "The spell id."),
            param(
                "name",
                ParamKind::Text,
                false,
                "Or its name (exact, else the first containing it, known spells first).",
            ),
        ],
    },
    Method {
        name: "fellowship",
        access: Access::Read,
        doc: "The fellowship with its members' vitals, and the allegiance.",
        params: &[],
    },
    Method {
        name: "recalls",
        access: Access::Read,
        doc: "The recall destinations the client has learned (one that is missing may still \
              work), and how the last recall asked for was taken.",
        params: &[],
    },
    Method {
        name: "plugins",
        access: Access::Read,
        doc: "The services the running plugins offer: id, owner, description. Call one with \
              plugin.call.",
        params: &[],
    },
    Method {
        name: "plugin.status",
        access: Access::Read,
        doc: "What a plugin publishes about itself, by key (changes arrive as plugin.status \
              events).",
        params: &[param("owner", ParamKind::Text, true, "The plugin's id.")],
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
        doc: "Pick an item up from the ground (walking to it) or from the open container.",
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
        name: "unequip",
        access: Access::Act,
        doc: "Take a worn or wielded item off, into the packs.",
        params: &[param("item", ParamKind::Id, true, "The item.")],
    },
    Method {
        name: "move_item",
        access: Access::Act,
        doc: "Put one of the character's items into one of its packs, or into the open chest.",
        params: &[
            param("item", ParamKind::Id, true, "The item."),
            param(
                "container",
                ParamKind::Id,
                false,
                "The pack or the open container; default the main pack.",
            ),
            param(
                "slot",
                ParamKind::Integer,
                false,
                "The slot, from 0; default 0.",
            ),
            param(
                "amount",
                ParamKind::Integer,
                false,
                "How many of a stack; default all.",
            ),
        ],
    },
    Method {
        name: "merge",
        access: Access::Act,
        doc: "Put a stack onto another stack of the same thing.",
        params: &[
            param("item", ParamKind::Id, true, "The stack."),
            param("into", ParamKind::Id, true, "The stack it goes onto."),
            param(
                "amount",
                ParamKind::Integer,
                false,
                "How many; default all that fit.",
            ),
        ],
    },
    Method {
        name: "appraise",
        access: Access::Act,
        doc: "Ask the server for an object's appraisal. The answer arrives as an object.appraised \
              event (failed true: it could not be appraised); then read item.",
        params: &[param("id", ParamKind::Id, true, "The object id.")],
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
        doc: "Enter a combat mode. It must suit what is wielded: melee for a melee weapon or bare \
              hands, missile for a bow or the like, magic for a wand, staff or orb; else the server \
              puts the character back in peace.",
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
        doc: "Swing or shoot at a creature (combat.mode melee or missile first). It repeats until \
              attack.stop when the character's auto-repeat option is on, else it is one swing; \
              state.combat says which (attacking) and counts the swings finished.",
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
        doc: "Cast a known spell, by id or name (combat.mode magic first). state.last_cast counts it \
              once the server is done with it, and it and the event cast_done say whether it \
              fizzled; a resist is told as chat.",
        params: &[
            param("spell", ParamKind::Id, false, "The spell id."),
            param(
                "name",
                ParamKind::Text,
                false,
                "Or its name (exact, else the first known spell containing it).",
            ),
            param(
                "target",
                ParamKind::Id,
                false,
                "The target; left out, the selected object (a self spell needs none).",
            ),
        ],
    },
    Method {
        name: "go_to",
        access: Access::Act,
        doc: "Walk to an object or a map point; the client plans the path. Progress arrives as navigation events.",
        params: &[
            param("id", ParamKind::Id, false, "An object to walk to."),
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
            param(
                "elevation",
                ParamKind::Number,
                false,
                "Map units (240 m); left out, the ground there.",
            ),
            param(
                "arrival",
                ParamKind::Number,
                false,
                "How close counts as there, metres; default 1.",
            ),
        ],
    },
    Method {
        name: "stand_on",
        access: Access::Act,
        doc: "Walk to an object and up onto its top (a platform, a rock).",
        params: &[
            param("id", ParamKind::Id, true, "The object."),
            param(
                "arrival",
                ParamKind::Number,
                false,
                "How close counts as there, metres; default 2.5.",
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
        name: "advance",
        access: Access::Act,
        doc: "Raise an attribute, a vital or a trained skill by ranks with unassigned experience, \
              or train a skill with skill credits. It cannot be undone: preview true only \
              answers the cost.",
        params: &[
            param("kind", ParamKind::Choice(ADVANCES), true, "What is raised."),
            param("id", ParamKind::Id, false, "Its id, as character lists it."),
            param(
                "name",
                ParamKind::Text,
                false,
                "Or its whole name (a part of it is enough for a preview).",
            ),
            param(
                "ranks",
                ParamKind::Integer,
                false,
                "How many ranks; default 1 (not read for train).",
            ),
            param(
                "preview",
                ParamKind::Bool,
                false,
                "Spend nothing, answer the cost; default false.",
            ),
        ],
    },
    Method {
        name: "fellowship.do",
        access: Access::Act,
        doc: "Found, run or leave a fellowship; a new one shares experience.",
        params: &[
            param(
                "action",
                ParamKind::Choice(FELLOWSHIP_ACTS),
                true,
                "What. open lets every member recruit, close only the leader.",
            ),
            param(
                "id",
                ParamKind::Id,
                false,
                "The player, for recruit, dismiss and leader.",
            ),
            param("name", ParamKind::Text, false, "The name, for create."),
        ],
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
        name: "plugin.call",
        access: Access::Act,
        doc: "Call a plugin's service (plugins lists them) and get its answer. What a service \
              takes is the plugin's own; its description says, and many answer {\"op\":\"help\"}. \
              {\"op\":\"stop\"} ends what it does and always works, also while you are held.",
        params: &[
            param(
                "service",
                ParamKind::Text,
                true,
                "The service's id, <plugin id>/<name>.",
            ),
            param("request", ParamKind::Object, true, "A JSON object."),
        ],
    },
    Method {
        name: "agent.pause",
        access: Access::Act,
        doc: "Hold yourself: your attack, walk and use end, and actions are refused until you let go. \
              This never lifts the player's own hold (/agent pause).",
        params: &[param(
            "paused",
            ParamKind::Bool,
            true,
            "True holds, false lets go.",
        )],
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

    /// How many of a list at most, when it is said.
    fn limit(&self) -> Result<Option<usize>, AgentError> {
        self.integer("limit")?
            .map(|limit| {
                usize::try_from(limit)
                    .map_err(|_| AgentError::bad_params("limit must not be negative"))
            })
            .transpose()
    }

    /// An object class, as answers write it.
    fn class(&self) -> Result<Option<String>, AgentError> {
        Ok(self.text("class")?.map(|c| c.trim().to_ascii_lowercase()))
    }

    /// Something named by its id in `id`, or else by its `name`.
    fn id_or_name<T>(
        &self,
        id: &str,
        by_id: impl FnOnce(u32) -> T,
        by_name: impl FnOnce(String) -> T,
    ) -> Result<T, AgentError> {
        match (self.id(id)?, self.text("name")?) {
            (Some(id), None) => Ok(by_id(id)),
            (None, Some(name)) if !name.trim().is_empty() => Ok(by_name(name)),
            _ => Err(AgentError::bad_params(format!(
                "give {id} or name, not both"
            ))),
        }
    }

    /// Which of `all` is named.
    fn required_choice(
        &self,
        name: &str,
        all: &'static [&'static str],
    ) -> Result<&'static str, AgentError> {
        let given = self.required_text(name)?;
        all.iter()
            .copied()
            .find(|one| one.eq_ignore_ascii_case(given.trim()))
            .ok_or_else(|| {
                AgentError::bad_params(format!("{name} must be one of {}", all.join(", ")))
            })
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
                class: p.class()?,
                name: p.text("name")?,
                limit: p.limit()?.unwrap_or(30),
            }),
            "object" => Self::Object(p.required_id("id")?),
            "item" => Self::Item(p.required_id("id")?),
            "inventory" => Self::Inventory(ItemQuery {
                class: p.class()?,
                name: p.text("name")?,
                limit: p.limit()?,
            }),
            "spells" => Self::Spells {
                list: p
                    .choice("list", SpellList::ALL)?
                    .unwrap_or(SpellList::SelfBuffs),
                name: p.text("name")?,
                limit: p.limit()?.unwrap_or(100),
            },
            "hostiles" => Self::Hostiles(p.distance("max_distance", 40.0)?),
            "corpses" => Self::Corpses(p.distance("max_distance", 40.0)?),
            "loot.contents" => Self::LootContents,
            "vendor" => Self::Vendor,
            "trade" => Self::Trade,
            "contracts" => Self::Contracts,
            "enchantments" => Self::Enchantments,
            "spell" => Self::Spell(p.id_or_name("id", SpellRef::Id, SpellRef::Name)?),
            "fellowship" => Self::Fellowship,
            "recalls" => Self::Recalls,
            "plugins" => Self::Plugins,
            "plugin.status" => Self::PluginStatus(p.required_text("owner")?),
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
            "unequip" => Self::Unequip(p.required_id("item")?),
            "move_item" => Self::MoveItem {
                item: p.required_id("item")?,
                container: p.id("container")?,
                slot: i32::try_from(p.amount("slot")?)
                    .map_err(|_| AgentError::bad_params("slot is too large"))?,
                amount: p.amount("amount")?,
            },
            "merge" => Self::Merge {
                item: p.required_id("item")?,
                into: p.required_id("into")?,
                amount: p.amount("amount")?,
            },
            "appraise" => Self::Appraise(p.required_id("id")?),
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
                spell: p.id_or_name("spell", SpellRef::Id, SpellRef::Name)?,
                target: p.id("target")?,
            },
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
                        // Not a number: the walk ends on the ground there.
                        elevation: p.number("elevation")?.unwrap_or(f64::NAN),
                    },
                    _ => return Err(AgentError::bad_params("give id or cell, not both")),
                };
                Self::GoTo { target, arrival }
            }
            "stand_on" => Self::StandOn {
                object: p.required_id("id")?,
                arrival: p.distance("arrival", 2.5)?,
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
            "advance" => Self::Advance {
                kind: match p.required_choice("kind", ADVANCES)? {
                    "attribute" => AdvancementKind::Attribute,
                    "vital" => AdvancementKind::Vital,
                    "skill" => AdvancementKind::Skill,
                    _ => AdvancementKind::TrainSkill,
                },
                stat: p.id_or_name("id", StatRef::Id, StatRef::Name)?,
                ranks: p.integer("ranks")?.map_or(Ok(1), |ranks| {
                    u32::try_from(ranks)
                        .ok()
                        .filter(|ranks| *ranks > 0)
                        .ok_or_else(|| AgentError::bad_params("ranks must be 1 or more"))
                })?,
                preview: p.boolean("preview")?.unwrap_or(false),
            },
            "fellowship.do" => Self::FellowshipDo(fellowship_act(&p)?),
            "plugin.call" => {
                let request = p
                    .get("request")
                    .filter(|r| matches!(r.value, Value::Object(_)))
                    .ok_or_else(|| AgentError::bad_params("request must be an object"))?;
                Self::PluginCall {
                    service: p.required_text("service")?,
                    request: to_line(request),
                }
            }
            "agent.pause" => Self::Pause(
                p.boolean("paused")?
                    .ok_or_else(|| AgentError::bad_params("paused is required"))?,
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

    /// Whether it only ends what is under way (a plugin's doings too, by
    /// its service's `stop`), or is the agent's own hold.
    /// Such a request is never refused for the action budget nor while the
    /// agent is held: an agent must always be able to stop.
    #[must_use]
    pub fn only_stops(&self) -> bool {
        matches!(
            self,
            Self::Stop
                | Self::StopAttack
                | Self::TradeDecline
                | Self::TradeEnd
                | Self::Pause(_)
                | Self::LetGo
        ) || matches!(self, Self::PluginCall { request, .. } if request == STOP_A_PLUGIN)
    }

    /// What the request needs.
    #[must_use]
    pub fn access(&self) -> Access {
        match self {
            Self::State
            | Self::Character
            | Self::Objects(_)
            | Self::Object(_)
            | Self::Item(_)
            | Self::Inventory(_)
            | Self::Spells { .. }
            | Self::Hostiles(_)
            | Self::Corpses(_)
            | Self::LootContents
            | Self::Vendor
            | Self::Trade
            | Self::Contracts
            | Self::Enchantments
            | Self::Spell(_)
            | Self::Fellowship
            | Self::Recalls
            | Self::Plugins
            | Self::PluginStatus(_) => Access::Read,
            Self::Command(_) => Access::Command,
            _ => Access::Act,
        }
    }
}

/// What `fellowship.do` asks. A parameter the action does not read is a
/// mistake worth saying.
fn fellowship_act(p: &Params<'_>) -> Result<FellowshipAct, AgentError> {
    let action = p.required_choice("action", FELLOWSHIP_ACTS)?;
    let name = p.text("name")?.filter(|name| !name.trim().is_empty());
    Ok(match (action, p.id("id")?, name) {
        ("create", None, Some(name)) => FellowshipAct::Create(name),
        ("create", ..) => return Err(AgentError::bad_params("create takes a name and no id")),
        ("recruit", Some(id), None) => FellowshipAct::Recruit(id),
        ("dismiss", Some(id), None) => FellowshipAct::Dismiss(id),
        ("leader", Some(id), None) => FellowshipAct::Leader(id),
        ("recruit" | "dismiss" | "leader", ..) => {
            return Err(AgentError::bad_params(format!(
                "{action} takes an id and no name"
            )));
        }
        ("leave", None, None) => FellowshipAct::Leave,
        ("disband", None, None) => FellowshipAct::Disband,
        ("open", None, None) => FellowshipAct::SetOpen(true),
        ("close", None, None) => FellowshipAct::SetOpen(false),
        _ => {
            return Err(AgentError::bad_params(format!(
                "{action} takes neither id nor name"
            )));
        }
    })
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

/// A number to so many `decimals`; `null` when it is not finite. Digits
/// nobody acts on only make an answer longer.
#[must_use]
pub fn rounded(value: f64, decimals: i32) -> Node {
    let scale = 10f64.powi(decimals);
    let value = (value * scale).round() / scale;
    // Not minus zero.
    number(if value == 0.0 { 0.0 } else { value })
}

/// A distance in metres, to the centimetre; `null` when it is not finite.
#[must_use]
pub fn metres(value: f32) -> Node {
    rounded(f64::from(value), 2)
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

/// An object without the members that say nothing (null, 0, false, empty
/// text, an empty list), so a long list stays short: in such an answer a
/// missing member means none, no or 0. Those in `told` are kept whenever
/// they are known, as their 0 says something (a distance of 0 is not an
/// unknown one).
#[must_use]
pub fn lean<'a>(members: impl IntoIterator<Item = (&'a str, Node)>, told: &[&str]) -> Node {
    object(
        members
            .into_iter()
            .filter(|(name, node)| match &node.value {
                Value::Null => false,
                _ if told.contains(name) => true,
                Value::Bool(value) => *value,
                Value::Number(raw) => raw.parse::<f64>() != Ok(0.0),
                Value::String(value) => !value.is_empty(),
                Value::Array(items) => !items.is_empty(),
                Value::Object(members) => !members.is_empty(),
            }),
    )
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
        Value::String(text) => write_text(out, text),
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
                write_text(out, &member.name);
                out.push(':');
                write_compact(out, &member.value);
            }
            out.push('}');
        }
    }
}

/// Text as JSON writes it, only what must be escaped escaped: names and
/// chat are full of apostrophes and plus signs, and an agent reads them.
fn write_text(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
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

/// A map coordinate, to a quarter of a centimetre.
fn map_units(value: f64) -> Node {
    rounded(value, 5)
}

/// A map position as answers write it: the cell (and its landblock), map
/// coordinates (units of 240 metres), the heading, indoors or out.
#[must_use]
pub fn position_json(p: &Position) -> Node {
    object([
        ("cell", integer(p.cell_id)),
        ("landblock", integer(p.cell_id >> 16)),
        ("east_west", map_units(p.east_west)),
        ("north_south", map_units(p.north_south)),
        ("elevation", map_units(p.elevation)),
        ("heading", rounded(f64::from(p.heading_degrees), 1)),
        ("outdoor", boolean(p.is_outdoor)),
    ])
}

/// An object as an `objects` answer or an event lists it.
#[must_use]
pub fn world_object_json(o: &WorldObject, distance: Option<f32>) -> Node {
    lean(
        [
            ("id", integer(o.object_id)),
            ("name", text(&o.name)),
            ("class", name(o.object_class)),
            ("wcid", integer(o.weenie_class_id)),
            ("distance", optional(distance, metres)),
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
            (
                "portal_minimum_level",
                optional(o.portal_minimum_level, integer),
            ),
            (
                "portal_maximum_level",
                optional(o.portal_maximum_level, integer),
            ),
        ],
        &["distance"],
    )
}

/// A walk's members: how it stands and, once it is blocked, what stopped
/// it.
#[must_use]
pub fn walk_members(r: &GoToReport) -> [(&'static str, Node); 10] {
    [
        ("state", name(r.state)),
        ("id", integer(r.object_id)),
        ("remaining", metres(r.remaining_meters)),
        ("replans", integer(r.replans)),
        ("reason", optional(r.reason.as_deref(), text)),
        ("blocked_by", integer(r.blocked_by_object_id)),
        ("blocked_by_struck", boolean(r.blocked_by_object_struck)),
        ("blocked_by_cell", integer(r.blocked_by_cell_id)),
        ("server_corrections", integer(r.server_corrections)),
        ("owner", optional(r.owner.as_deref(), text)),
    ]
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

/// Whether `kind` is `name` or one of the kinds under it (`object` takes
/// `object.created`).
#[must_use]
pub fn kind_under(kind: &str, name: &str) -> bool {
    kind.strip_prefix(name)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// The kinds that tell of objects changing description or place.
const OBJECT_UPDATES: [&str; 2] = ["object.updated", "object.moved"];

impl EventFilter {
    /// The filter a list of kinds and the wish for object updates make.
    /// Naming a kind of object update asks for it.
    ///
    /// # Errors
    /// A name that is no kind, nor the start of any: an agent that
    /// misspelled one would wait for it forever.
    pub fn new(kinds: Vec<String>, object_updates: bool) -> Result<Self, AgentError> {
        for name in &kinds {
            if !EVENT_KINDS.iter().any(|(kind, _)| kind_under(kind, name)) {
                return Err(AgentError::bad_params(format!(
                    "no event kind {name}; bridge.info lists them"
                )));
            }
        }
        let named = kinds.iter().any(|k| OBJECT_UPDATES.contains(&k.as_str()));
        Ok(Self {
            object_updates: object_updates || named,
            kinds,
        })
    }

    /// Whether events of `kind` are wanted.
    #[must_use]
    pub fn takes(&self, kind: &str) -> bool {
        (self.object_updates || !OBJECT_UPDATES.contains(&kind))
            && (self.kinds.is_empty() || self.kinds.iter().any(|name| kind_under(kind, name)))
    }

    /// Whether any object update is wanted: the session is asked for them
    /// only then.
    #[must_use]
    pub fn wants_object_updates(&self) -> bool {
        OBJECT_UPDATES.iter().any(|kind| self.takes(kind))
    }
}

/// Declares [`EventKind`] and [`EVENT_KINDS`] from one list, so that no kind
/// can be told that is not listed.
macro_rules! event_kinds {
    ($($kind:ident = $name:literal, $doc:literal;)*) => {
        /// What an event tells of.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum EventKind {
            $(#[doc = $doc] $kind,)*
        }

        impl EventKind {
            /// Every kind.
            pub const ALL: &'static [Self] = &[$(Self::$kind),*];

            /// Its name as events carry it.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$kind => $name,)*
                }
            }
        }

        /// Every event kind an agent may hear, with what it tells.
        pub const EVENT_KINDS: &[(&str, &str)] = &[$(($name, $doc)),*];
    };
}

// The plugin projection's kinds come first, then the chat and status lines,
// then what the server says of a fight, then the kinds the session finds by
// comparing its readings between passes.
event_kinds! {
    EnteredWorld = "entered_world",
        "The character finished entering the world (again after a reconnect).";
    LeavingWorld = "leaving_world", "The character is leaving the world.";
    Died = "died", "The character died: message, the server's words.";
    ObjectCreated = "object.created",
        "An object came into view: id, object (as objects lists it).";
    ObjectReleased = "object.released", "An object left view: id (object is null).";
    ObjectAppraised = "object.appraised",
        "The answer to an appraisal arrived: id, object (read item for the rest); failed true: \
         it could not be appraised.";
    ObjectUpdated = "object.updated",
        "An object's description changed (only when asked for: object_updates, or by name): id, \
         object.";
    ObjectMoved = "object.moved",
        "An object moved (only when asked for: object_updates, or by name): id, object.";
    Portal = "portal",
        "A portal or login transition moved on: destination_cell, ready, materialized, \
         completed, cancelled, kind (1 login, 2 portal).";
    Question = "question",
        "The server asked a yes/no question (answer it with answer): context, kind, text.";
    ContainerOpened = "container.opened", "An outside container (corpse, chest) opened: id.";
    ContainerClosed = "container.closed", "The open outside container closed: id.";
    Selection = "selection", "The selection changed: selected, previous.";
    Activation = "activation",
        "An activation (door, lever, portal, NPC) ended: id, outcome, error.";
    UseCompleted = "use_completed", "A use ended: id, target, error.";
    ItemRequest = "item_request",
        "The server answered an inventory request (the agent's, a plugin's or the player's): kind \
         (pickup, put_in_container, split_to_container, merge, move, drop_to_world, \
         split_to_world, wield, give), item, refused, error (the server's number; a refusal \
         often carries none, 0).";
    Equipment = "equipment", "An item went on or came off: id, location, removed.";
    Trade = "trade",
        "The secure trade changed: change, with the ids it is about.";
    Vendor = "vendor",
        "The vendor changed: change (opened, closed, transaction_completed), id, transaction, \
         success, notice.";
    Navigation = "navigation",
        "A walk changed state: state, id, remaining, replans, reason, owner; of a blocked one \
         also what stopped it: blocked_by (an object: run into when blocked_by_struck, else only \
         beside the spot), blocked_by_cell (a wall or other fixed thing in that cell), \
         server_corrections (how often the server put the character elsewhere).";
    Experience = "experience",
        "The experience reading changed: total, unassigned, to_next_level.";
    Chat = "chat",
        "A chat line: sequence, kind (0 speech, 1 ranged speech, 2 channel, 3 tell, 4 system, \
         5 popup, 6 emote, 7 soul emote, 8 combat), sender, sender_id, channel, text, \
         display_text.";
    Tell = "tell",
        "A tell, also sent as chat: sequence, sender, sender_id, text; outgoing true when the character \
         sent it (sender is then who it went to).";
    Status = "status", "A status line notice: text.";
    CombatHit = "combat.hit",
        "A melee or missile hit: dealt (true: the character's own), name of the other, damage, \
         damage_type, damage_bits, critical, damage_fraction (the part of the full health of \
         the one hit that it took, 0 to 1).";
    CombatEvade = "combat.evade",
        "A melee or missile attack was evaded: dealt (true: the character's own attack), name \
         of the other.";
    AttackDone = "attack_done",
        "The server answered a melee or missile attack. ended false: a swing is over and the next \
         one follows by itself. ended true: the attack is over, whether it ran its course, killed, \
         missed or was cut short (combat.hit, combat.evade and kill say what it did). code: the \
         server's own number.";
    CastDone = "cast_done",
        "The server answered a cast: spell, target (null: none), fizzled, error (0 and \
         not fizzled: it was cast; the server answers a fizzle with 0 too).";
    Kill = "kill",
        "The character killed something: text, the server's words. The killing blow itself may \
         bring no combat.hit.";
    CreatureDied = "creature_died",
        "A creature in view was seen dying: id. A corpse that is there already is none.";
    LevelUp = "level_up", "The character's level rose: from, to.";
    ExperienceGained = "experience_gained", "Experience was earned: amount, total, unassigned.";
    NoExperience = "no_experience",
        "No experience earned for a while (every 10 minutes in the world): minutes.";
    StatRaised = "stat_raised",
        "An attribute, vital or skill base rose: kind, id, name, from, to.";
    SkillTrained = "skill_trained", "A skill's training changed: id, name, from, to.";
    VitalLow = "vital_low",
        "Health, stamina or mana fell below half, or below a quarter: vital, current, max, \
         fraction.";
    VitalRecovered = "vital_recovered",
        "A vital that was low is at 60% or more again: vital, current, max, fraction.";
    ItemGained = "item_gained",
        "The character has an item more: id, name, wcid, stack, from_container (the corpse or \
         chest it was in; null: none).";
    ItemLost = "item_lost", "The character has an item less: id, name, wcid, stack.";
    ItemCountChanged = "item_count_changed",
        "Stacks of one kind of item grew or shrank (used, merged with what was picked up, \
         partly given): name, wcid, from, to.";
    PackNearlyFull = "pack_nearly_full",
        "The packs have five item slots or fewer left: free, capacity.";
    EnchantmentGained = "enchantment_gained",
        "An enchantment took hold on the character: spell, name, family, tier, \
         seconds_remaining (null: it does not run out), caster.";
    EnchantmentRefreshed = "enchantment_refreshed",
        "An enchantment was cast again and lasts longer: as enchantment_gained.";
    EnchantmentExpiring = "enchantment_expiring",
        "An enchantment has a minute or less left, told once for each casting that lasts \
         longer than that: as enchantment_gained.";
    EnchantmentLost = "enchantment_lost",
        "An enchantment ended or was dispelled: spell, name, caster.";
    ContractChanged = "contract_changed",
        "A contract (quest) was added, changed stage, can be taken again, or was removed: id, \
         name, stage, from_stage, status.";
    Teleported = "teleported", "The character came out of portal space: from, to.";
    Stuck = "stuck",
        "A walk failed (no route, or blocked) or replanned three times: walk (its number), \
         and the members of navigation.";
    PluginStatus = "plugin.status",
        "A value a plugin publishes about itself changed (told at most once a second): owner, \
         key, value (null: withdrawn; text, or JSON where the plugin wrote an object or a list).";
    Agent = "agent",
        "The agent was held or let go (/agent pause, agent.pause): held, by (player or agent), \
         why, changed_by.";
}

/// The event kind a plugin event is told to agents as; none for what they
/// are not told (the plugins' own window, verb, network and interface
/// traffic).
fn plugin_kind(event: &Event) -> Option<EventKind> {
    Some(match event {
        Event::LoginComplete => EventKind::EnteredWorld,
        Event::Logoff => EventKind::LeavingWorld,
        Event::LocalPlayerDied(_) => EventKind::Died,
        Event::ObjectChanged(change) => match change.kind {
            ObjectChangeKind::Created => EventKind::ObjectCreated,
            ObjectChangeKind::Released => EventKind::ObjectReleased,
            ObjectChangeKind::Updated => EventKind::ObjectUpdated,
            ObjectChangeKind::IdentReceived => EventKind::ObjectAppraised,
            ObjectChangeKind::Moved => EventKind::ObjectMoved,
        },
        Event::PortalTransition(_) => EventKind::Portal,
        Event::ConfirmationRequested(_) => EventKind::Question,
        Event::ContainerOpened(_) => EventKind::ContainerOpened,
        Event::ContainerClosed(_) => EventKind::ContainerClosed,
        Event::SelectionChanged(_) => EventKind::Selection,
        Event::ActivationCompleted(_) => EventKind::Activation,
        Event::ItemUseCompleted(_) => EventKind::UseCompleted,
        Event::EquipmentPlacement(_) => EventKind::Equipment,
        Event::Trade(_) => EventKind::Trade,
        Event::Vendor(_) => EventKind::Vendor,
        Event::NavigationChanged(_) => EventKind::Navigation,
        Event::ExperienceChanged(_) => EventKind::Experience,
        _ => return None,
    })
}

/// Whether `kind` tells of an object changing description or place.
#[must_use]
pub fn is_object_update(kind: &str) -> bool {
    OBJECT_UPDATES.contains(&kind)
}

/// Whether agents are told of `event` at all; what they are not told is not
/// worth handing on. Objects changing description or place count only when
/// `object_updates` asks for them.
#[must_use]
pub fn tells(event: &Event, object_updates: bool) -> bool {
    plugin_kind(event).is_some_and(|kind| object_updates || !is_object_update(kind.name()))
}

impl AgentFeed {
    /// The event kind it is told as; none when agents are not told of it.
    #[must_use]
    pub fn kind(&self) -> Option<&'static str> {
        let kind = match self {
            Self::Plugin(event) => plugin_kind(event)?,
            Self::Chat(_) => EventKind::Chat,
            Self::Tell(_) => EventKind::Tell,
            Self::Status(_) => EventKind::Status,
            Self::Derived { kind, .. } => *kind,
        };
        Some(kind.name())
    }
}

fn trade_event(event: &TradeEvent) -> Node {
    let change = |name: &str, more: Vec<(&'static str, Node)>| {
        object(std::iter::once(("change", text(name))).chain(more))
    };
    match event {
        TradeEvent::Opened((me, partner)) => change(
            "opened",
            vec![("me", integer(*me)), ("partner", integer(*partner))],
        ),
        TradeEvent::Closed => change("closed", vec![]),
        TradeEvent::PartnerAccepted(by) => change("partner_accepted", vec![("by", integer(*by))]),
        TradeEvent::ItemAdded((item, mine)) => change(
            "item_added",
            vec![("item", integer(*item)), ("mine", boolean(*mine))],
        ),
        TradeEvent::Reset(by) => change("reset", vec![("by", integer(*by))]),
        TradeEvent::ItemRemoved((item, mine)) => change(
            "item_removed",
            vec![("item", integer(*item)), ("mine", boolean(*mine))],
        ),
        TradeEvent::AcceptanceWithdrawn(by) => {
            change("acceptance_withdrawn", vec![("by", integer(*by))])
        }
        TradeEvent::AcceptancesCleared => change("acceptances_cleared", vec![]),
        TradeEvent::ItemRefused((item, error)) => change(
            "item_refused",
            vec![("item", integer(*item)), ("error", integer(*error))],
        ),
        TradeEvent::Completed => change("completed", vec![]),
        TradeEvent::OwnAccepted(by) => change("own_accepted", vec![("by", integer(*by))]),
        TradeEvent::CloseReason(code) => change("close_reason", vec![("code", integer(*code))]),
    }
}

fn vendor_event(event: &VendorEvent) -> Node {
    match event {
        VendorEvent::Opened(id) => object([("change", text("opened")), ("id", integer(*id))]),
        VendorEvent::Closed => object([("change", text("closed"))]),
        VendorEvent::TransactionCompleted(t) => object([
            ("change", text("transaction_completed")),
            ("transaction", name(t.kind)),
            ("success", boolean(t.success)),
            ("notice", optional(t.notice.as_deref(), text)),
        ]),
    }
}

/// A feed item as an event: its kind and its JSON body (without the
/// envelope the bridge adds), or none when agents are not told of it or
/// `filter` does not take it.
#[must_use]
pub fn feed_event(feed: &AgentFeed, filter: &EventFilter) -> Option<(&'static str, Node)> {
    let kind = feed.kind().filter(|kind| filter.takes(kind))?;
    let body = match feed {
        AgentFeed::Chat(line) => object([
            ("sequence", integer(line.sequence)),
            ("kind", integer(line.kind)),
            ("sender", text(&line.sender)),
            ("sender_id", integer(line.sender_id)),
            ("channel", text(&line.channel)),
            ("text", text(&line.text)),
            ("display_text", text(&line.display_text)),
        ]),
        // The line of a tell the character sent names who it went to, and
        // carries no sender's id.
        AgentFeed::Tell(line) => object([
            ("sequence", integer(line.sequence)),
            ("sender", text(&line.sender)),
            ("sender_id", integer(line.sender_id)),
            ("outgoing", boolean(line.sender_id == 0)),
            ("text", text(&line.text)),
        ]),
        AgentFeed::Status(notice) => object([("text", text(notice))]),
        AgentFeed::Plugin(event) => plugin_event(event)?,
        AgentFeed::Derived { data, .. } => data.clone(),
    };
    Some((kind, body))
}

/// The body of a plugin event agents are told of.
fn plugin_event(event: &Event) -> Option<Node> {
    Some(match event {
        Event::LoginComplete | Event::Logoff => object([]),
        Event::LocalPlayerDied(message) => object([("message", text(message))]),
        Event::ObjectChanged(change) => object([
            ("id", integer(change.object_id)),
            (
                "object",
                optional(change.current.as_ref(), |o| world_object_json(o, None)),
            ),
        ]),
        Event::PortalTransition(t) => object([
            ("destination_cell", integer(t.destination_cell)),
            ("ready", boolean(t.is_ready)),
            ("materialized", boolean(t.is_materialized)),
            ("completed", boolean(t.is_completed)),
            ("cancelled", boolean(t.is_cancelled)),
            ("kind", integer(t.kind)),
        ]),
        Event::ConfirmationRequested(c) => object([
            ("context", integer(c.context_id)),
            ("kind", integer(c.kind)),
            ("text", text(&c.text)),
        ]),
        Event::ContainerOpened(id) => object([("id", integer(*id))]),
        Event::ContainerClosed(id) => object([("id", integer(*id))]),
        Event::SelectionChanged(s) => object([
            ("selected", optional(s.selected, integer)),
            ("previous", optional(s.previous, integer)),
        ]),
        Event::ActivationCompleted(a) => object([
            ("id", integer(a.object_id)),
            ("outcome", name(a.outcome)),
            ("error", integer(a.weenie_error)),
        ]),
        Event::ItemUseCompleted(u) => object([
            ("id", integer(u.source_id)),
            ("target", integer(u.target_id)),
            ("error", integer(u.weenie_error)),
        ]),
        Event::EquipmentPlacement(e) => object([
            ("id", integer(e.object_id)),
            ("location", integer(e.equipped_location)),
            ("removed", boolean(e.is_removal)),
        ]),
        Event::Trade(t) => trade_event(t),
        Event::Vendor(v) => vendor_event(v),
        Event::NavigationChanged(r) => object(walk_members(r)),
        Event::ExperienceChanged(x) => optional(x.as_ref(), |x| {
            object([
                ("total", integer(x.total)),
                ("unassigned", integer(x.unassigned)),
                ("to_next_level", optional(x.to_next_level, integer)),
            ])
        }),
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
                        ParamKind::Object => "{\"op\":\"help\"}".to_owned(),
                    };
                    format!("\"{}\":{value}", p.name)
                })
                .collect();
            let params = format!("{{{}}}", members.join(","));
            let request = parse(method.name, &params);
            // These take one of two parameters, neither required alone.
            if matches!(
                method.name,
                "cast" | "go_to" | "spell" | "advance" | "fellowship.do"
            ) {
                assert!(request.is_err(), "{}", method.name);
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
                limit: 30
            })
        );
        assert_eq!(
            parse("face", r#"{"heading":-90}"#).unwrap(),
            AgentRequest::Face(270.0)
        );
    }

    #[test]
    fn an_advance_names_its_stat_one_way_and_raises_one_rank_by_default() {
        assert_eq!(
            parse("advance", r#"{"kind":"train","name":"Arcane Lore"}"#).unwrap(),
            AgentRequest::Advance {
                kind: AdvancementKind::TrainSkill,
                stat: StatRef::Name("Arcane Lore".into()),
                ranks: 1,
                preview: false
            }
        );
        for wrong in [
            r#"{"kind":"skill"}"#,
            r#"{"kind":"skill","id":6,"name":"Melee Defense"}"#,
            r#"{"kind":"luck","id":6}"#,
            r#"{"kind":"skill","id":6,"ranks":0}"#,
        ] {
            let error = parse("advance", wrong).unwrap_err();
            assert_eq!(error.code, codes::BAD_PARAMS, "{wrong}");
        }
    }

    #[test]
    fn a_fellowship_act_takes_what_it_reads_and_nothing_else() {
        let act = |params: &str| parse("fellowship.do", params);
        for (params, read) in [
            (
                r#"{"action":"create","name":"Friends"}"#,
                FellowshipAct::Create("Friends".into()),
            ),
            (r#"{"action":"recruit","id":7}"#, FellowshipAct::Recruit(7)),
            (r#"{"action":"close"}"#, FellowshipAct::SetOpen(false)),
        ] {
            assert_eq!(act(params).unwrap(), AgentRequest::FellowshipDo(read));
        }
        for wrong in [
            r#"{"action":"create"}"#,
            r#"{"action":"dismiss","name":"Bob"}"#,
            r#"{"action":"leave","id":7}"#,
            r#"{"action":"dance"}"#,
        ] {
            assert!(act(wrong).is_err(), "{wrong}");
        }
        // Each action listed is one the reader knows.
        for action in FELLOWSHIP_ACTS {
            let readable = ["", r#","id":7"#, r#","name":"x""#]
                .iter()
                .any(|rest| act(&format!(r#"{{"action":"{action}"{rest}}}"#)).is_ok());
            assert!(readable, "{action}");
        }
    }

    #[test]
    fn a_plugin_call_carries_a_json_object_on_one_line() {
        let params = r#"{"service":"a.b/c", "request": {"op": "go",  "to": [1, 2.50]}}"#;
        assert_eq!(
            parse("plugin.call", params).unwrap(),
            AgentRequest::PluginCall {
                service: "a.b/c".into(),
                request: r#"{"op":"go","to":[1,2.50]}"#.into()
            }
        );
        assert!(parse("plugin.call", r#"{"service":"a.b/c","request":"help"}"#).is_err());
        assert!(parse("plugin.call", r#"{"service":"a.b/c"}"#).is_err());
    }

    #[test]
    fn numbers_are_rounded_and_what_says_nothing_is_left_out() {
        assert_eq!(to_line(&metres(12.345_678)), "12.35");
        assert_eq!(to_line(&metres(-0.001)), "0");
        assert_eq!(to_line(&metres(f32::INFINITY)), "null");
        assert_eq!(to_line(&rounded(-42.123_456_789, 5)), "-42.12346");
        let node = lean(
            [
                ("id", integer(7)),
                ("distance", integer(0)),
                ("health", null()),
                ("stack", integer(0)),
                ("owned", boolean(false)),
                ("name", text("")),
                ("spells", array([])),
                ("angle", number(0.5)),
            ],
            &["distance", "health"],
        );
        assert_eq!(to_line(&node), r#"{"id":7,"distance":0,"angle":0.5}"#);
    }

    #[test]
    fn a_blocked_walk_says_what_stopped_it() {
        let report = GoToReport {
            state: ac_plugin_abi::navigation::GoToState::Blocked,
            object_id: 5,
            remaining_meters: 4.567,
            blocked_by_object_id: 9,
            blocked_by_cell_id: 0x0007_0145,
            server_corrections: 2,
            blocked_by_object_struck: true,
            ..GoToReport::default()
        };
        let feed = AgentFeed::Plugin(Box::new(Event::NavigationChanged(report)));
        assert_eq!(
            to_line(&feed_event(&feed, &EventFilter::default()).unwrap().1),
            r#"{"state":"blocked","id":5,"remaining":4.57,"replans":0,"reason":null,"blocked_by":9,"blocked_by_struck":true,"blocked_by_cell":459077,"server_corrections":2,"owner":null}"#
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
                r#"{"cell":2847146009,"east_west":12.5,"north_south":-3.25,"elevation":0.5}"#
            )
            .unwrap(),
            AgentRequest::GoTo {
                target: GoToTarget::Place {
                    cell_id: 2_847_146_009,
                    east_west: 12.5,
                    north_south: -3.25,
                    elevation: 0.5
                },
                arrival: 1.0
            }
        );
        // No height given: not height zero, but the ground there.
        let ground = parse("go_to", r#"{"cell":1,"east_west":1,"north_south":1}"#).unwrap();
        assert!(
            matches!(
                ground,
                AgentRequest::GoTo {
                    target: GoToTarget::Place { elevation, .. },
                    ..
                } if elevation.is_nan()
            ),
            "{ground:?}"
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
        // Plain signs and other alphabets stay as they are.
        let said = "+Horan's \\ caf\u{e9} \u{1}\t";
        let written = to_line(&text(said));
        assert_eq!(written, "\"+Horan's \\\\ caf\u{e9} \\u0001\\t\"");
        let read = ac_host::json::parse(written.as_bytes()).unwrap();
        assert_eq!(read.value, Value::String(said.into()));
        // What is written reads back.
        assert!(ac_host::json::parse(to_line(&node).as_bytes()).is_ok());
    }

    #[test]
    fn a_call_is_carried_out_or_given_up_never_both() {
        let (call, asker) = AgentCall::new(AgentRequest::State);
        assert!(asker.give_up());
        assert!(!call.take(), "given up: the session leaves it");
        let (call, asker) = AgentCall::new(AgentRequest::State);
        assert!(call.take());
        assert!(!asker.give_up(), "the session has it");
    }

    #[test]
    fn stopping_is_not_an_action_to_ration() {
        for method in ["stop", "attack.stop", "trade.decline", "trade.end"] {
            assert!(parse(method, "{}").unwrap().only_stops(), "{method}");
        }
        // A plugin's hunt or journey is ended by this and nothing else.
        let call = |request: &str| {
            let params = format!(r#"{{"service":"a.b/c","request":{request}}}"#);
            parse("plugin.call", &params).unwrap()
        };
        assert!(call(r#"{ "op": "stop" }"#).only_stops());
        for other in [
            r#"{"op":"go"}"#,
            r#"{"op":"stop","then":"go"}"#,
            r#"{"op":"stop.hunt"}"#,
            "{}",
        ] {
            assert!(!call(other).only_stops(), "{other}");
        }
        let pause = parse("agent.pause", r#"{"paused":true}"#).unwrap();
        assert!(pause.only_stops());
        assert!(!parse("attack", r#"{"target":1}"#).unwrap().only_stops());
    }

    #[test]
    fn trade_and_vendor_events_are_data() {
        let told = |event| {
            let feed = AgentFeed::Plugin(Box::new(event));
            to_line(&feed_event(&feed, &EventFilter::default()).unwrap().1)
        };
        assert_eq!(
            told(Event::Trade(TradeEvent::ItemAdded((7, true)))),
            r#"{"change":"item_added","item":7,"mine":true}"#
        );
        assert_eq!(
            told(Event::Vendor(VendorEvent::Opened(9))),
            r#"{"change":"opened","id":9}"#
        );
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
        let filter = EventFilter::new(vec!["object".into(), "level_up".into()], false).unwrap();
        assert!(filter.takes("object.created"));
        assert!(filter.takes("level_up"));
        assert!(!filter.takes("objects"));
        assert!(!filter.takes("chat"));
        assert!(EventFilter::default().takes("chat"));
        let status = AgentFeed::Status("x".into());
        assert!(feed_event(&status, &filter).is_none());
        let derived = AgentFeed::Derived {
            kind: EventKind::LevelUp,
            data: object([]),
        };
        assert_eq!(feed_event(&derived, &filter).unwrap().0, "level_up");
    }

    #[test]
    fn an_unknown_kind_is_refused_by_its_name() {
        for unknown in ["level_ups", "object.create", "obj", ""] {
            let error = EventFilter::new(vec!["chat".into(), unknown.into()], false).unwrap_err();
            assert_eq!(error.code, codes::BAD_PARAMS);
            assert!(
                error.message.contains(&format!("no event kind {unknown};")),
                "{error}"
            );
        }
        assert!(EventFilter::new(vec!["combat".into(), "combat.evade".into()], false).is_ok());
    }

    #[test]
    fn naming_an_object_update_asks_for_it() {
        let moved = EventFilter::new(vec!["object.moved".into()], false).unwrap();
        assert!(moved.takes("object.moved") && moved.wants_object_updates());
        assert!(!moved.takes("object.updated"));
        // The group alone does not: a crowd makes many a second.
        let objects = EventFilter::new(vec!["object".into()], false).unwrap();
        assert!(objects.takes("object.created") && !objects.takes("object.moved"));
        assert!(!objects.wants_object_updates());
        // Wished for, but no kind listed would take them.
        let chat = EventFilter::new(vec!["chat".into()], true).unwrap();
        assert!(!chat.wants_object_updates());
        assert!(
            EventFilter::new(vec![], true)
                .unwrap()
                .wants_object_updates()
        );
    }

    // A kind can be told only by its `EventKind`, and each of those can be
    // asked for by the name it is told with.
    #[test]
    fn every_kind_the_code_can_tell_is_listed_and_can_be_asked_for() {
        let mut names: Vec<&str> = EVENT_KINDS.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            EventKind::ALL.iter().map(|k| k.name()).collect::<Vec<_>>()
        );
        for kind in EventKind::ALL {
            let feed = AgentFeed::Derived {
                kind: *kind,
                data: object([]),
            };
            let filter = EventFilter::new(vec![kind.name().into()], false).unwrap();
            assert_eq!(
                feed_event(&feed, &filter).map(|(k, _)| k),
                Some(kind.name())
            );
        }
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), EventKind::ALL.len(), "each once");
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
        // What is handed on is what becomes an event.
        for feed in [
            change(ObjectChangeKind::Moved),
            change(ObjectChangeKind::Created),
            died,
            attached,
        ] {
            let AgentFeed::Plugin(event) = &feed else {
                unreachable!()
            };
            for filter in [&quiet, &busy] {
                assert_eq!(
                    tells(event, filter.object_updates),
                    feed_event(&feed, filter).is_some(),
                    "{event:?}"
                );
            }
        }
    }
}
