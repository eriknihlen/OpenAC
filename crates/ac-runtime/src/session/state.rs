//! Every owner of one session's game state, together: the world, chat and
//! social state, the character options, the inventory and the gameplay
//! owners (magic, combat, book, fellowship, allegiance, house). Server messages
//! are applied to each in turn, host commands go to the one that owns them,
//! and what the host should see comes back as [`HostEvent`]s.
//!
//! Nothing here touches a socket: the runner hands in parsed messages and
//! the session's outbox, which keeps this testable message by message.

use std::sync::Arc;
use std::time::Duration;

use ac_core::combat::CombatMode;
use ac_core::items::PublicWeenieFlags;
use ac_core::properties::{PropertyBool, PropertyInt};
use ac_proto::appraise::IdentifyObjectResponse;
use ac_proto::social::{ConfirmationDone, ConfirmationRequest};
use ac_proto::{GameEventType, Inbound, PlayerDescription, build_login_complete};

use super::Clocks;
use super::Outbox;
use super::Queue;
use super::Recall;
use super::SessionCommand;
use super::portal_failure::{PortalWait, PortalWorldState};
use super::position_trail::{
    Acceptance, AnswerWatch, NotFoundCause, NotFoundContext, PlayerNotFound, PositionTrail,
    SelfCastWatch, TrailEvent, TrailMessage, TrailPosition, TrailStamps,
};
use super::runner::{HostEvent, ObjectSummary};
use crate::character::{CharacterOptions, OPTIONS, option_id};
use crate::communication::{
    ChatChannelKind, ClientCommandId, Communication, CommunicationEvent, CommunicationPaths,
    Defaults, LocalRequest, Membership, Outbound, PlayerFacts, SendChat,
};
use crate::gameplay::{
    GameTables, Gameplay, GameplayCommand, GameplayContext, GameplayEvent, GameplayNotice,
};
use crate::inventory::{
    Inventory, InventoryEvent, ItemAnswer, ItemCommand, ItemContext, Notice, inventory_view,
};
use crate::movement::{Movement, MovementCommand};
use crate::navigation::{Navigation, NavigationContext};
use crate::world::portal_timing::{PortalClock, TeleportEntryKind};
use crate::world::transit::{
    DestinationReadiness, DestinationShown, LogoutStage, PortalSnapshot, PortalSpaceEvent,
    WorldTransit,
};
use crate::world::{PlayerView, World, distance};

impl Clocks {
    fn session_ms(self) -> i64 {
        i64::try_from(self.session.as_millis()).unwrap_or(i64::MAX)
    }

    fn wall(self) -> Duration {
        Duration::from_millis(u64::try_from(self.wall_unix_ms).unwrap_or(0))
    }
}

/// A portal arrival the session holds for the attached window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HeldArrival {
    generation: u64,
    teleport_sequence: u16,
    destination_cell: u32,
}

impl HeldArrival {
    fn event(self) -> PortalSpaceEvent {
        PortalSpaceEvent::Destination {
            generation: self.generation,
            teleport_sequence: self.teleport_sequence,
            destination_cell: self.destination_cell,
        }
    }
}

/// The character's entry into the world, as an attached window presents
/// it: portal space from the enter request until the login destination is
/// shown (OpenAC's login tunnel).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum LoginEntry {
    /// No entry under way.
    #[default]
    Idle,
    /// The enter request went out; the player is not in the world yet.
    Entering,
    /// The player is in the world; login complete waits for the window.
    Held {
        generation: u64,
        destination_cell: u32,
    },
    /// The entry's presentation is over (shown, released, or replaced by a
    /// teleport) while the entry itself still runs.
    Passed,
}

/// One session's owners.
#[derive(Debug)]
pub struct SessionState {
    /// Objects, items and the player's numbers.
    pub world: World,
    /// Chat and social state.
    pub communication: Communication,
    /// The character options.
    pub options: CharacterOptions,
    /// The inventory requests, vendor, trade and appraisals.
    pub inventory: Inventory,
    /// Selection, magic, combat, the book, fellowship, allegiance, house.
    pub gameplay: Gameplay,
    /// The generation the owners hold state for.
    pub(crate) generation: super::Generation,
    /// Log out and portal space.
    pub transit: WorldTransit,
    last_portal: PortalSnapshot,
    last_logout: LogoutStage,
    /// Portal space as an attached window shows it, oldest first.
    portal_events: Vec<PortalSpaceEvent>,
    /// A window is attached: a portal arrival waits for it.
    window_attached: bool,
    /// What is attached is a remote presentation, shown over a link that
    /// may stall: nothing is held for it.
    window_remote: bool,
    /// The attached window draws the world (it presents the login).
    window_presents_world: bool,
    /// The portal arrival waiting for the attached window to show its
    /// destination.
    held_arrival: Option<HeldArrival>,
    /// The portal arrival no window holds, waiting for its destination's
    /// collision (OpenAC's headless pending portal completion).
    destination_hold: Option<HeldArrival>,
    /// The destination hold began in the message being applied: its first
    /// step runs once that message has placed the player.
    destination_hold_began: bool,
    /// Portal space timed as a window presents it, from the teleport's
    /// start: an arrival no window holds completes when it ends.
    portal_clock: PortalClock,
    /// The portal arrival no window holds, placed at its destination (the
    /// body in portal space) and waiting for [`Self::portal_clock`] to end.
    timed_arrival: Option<HeldArrival>,
    /// The character's entry as a window presents it.
    login_entry: LoginEntry,
    /// The held login waits for [`Self::portal_clock`], not for a window.
    login_timed: bool,
    /// The held login complete may go out (the runner sends it).
    login_release: bool,
    /// A teleport started before login complete went: its arrival releases
    /// the held login complete instead of sending its own.
    login_release_on_arrival: bool,
    last_tick: Option<Duration>,
    /// Passes and the world's simulation time (still while no world is up).
    pub frame_clock: crate::frame_clock::FrameClock,
    /// The physics, the local player's movement and other bodies.
    pub movement: Movement,
    /// The world's own messages, kept for a viewer somewhere else.
    pub world_tap: super::world_tap::WorldTap,
    /// The 25-second expiry of objects out of range.
    pub liveness: crate::world::liveness::LivenessController,
    /// Walks the client plans and walks, and moves asked for by chat.
    pub navigation: Navigation,
    host_events: Vec<HostEvent>,
    /// The wall clock of the call being handled (notices are stamped with it).
    wall_unix_ms: i64,
    /// The link panel's ping and its round trip.
    pub ping: super::link::PingClock,
    /// The session document's declared character options.
    options_seeder: crate::character::OptionsSeeder,
    /// The session document's login commands.
    login_commands: crate::communication::LoginCommandSequence,
    /// The generation the login commands were started in.
    login_commands_started: Option<super::Generation>,
    /// Login complete went out in this generation.
    login_complete_seen: bool,
    /// Where the session is in its life, as of the runner's last pass.
    pub(crate) lifecycle_state: super::LifecycleState,
    /// Typed lines naming a plugin verb, for the runner to hand to the
    /// session's plugins (client commands always win over them).
    pub plugin_lines: crate::plugins::PluginLines,
    /// What the runtime keeps only for plugins (revisions, what was last
    /// reported, activations and walks they started).
    pub plugin_services: crate::plugins::PluginServices,
    /// The plugins' UI: their windows, canvases, images, labels and lines
    /// (session state a window only draws, `crate::plugins::ui`).
    pub plugin_ui: ac_plugin_ui::PluginUi,
    /// The session time of the call being handled (the position trail is
    /// stamped with it).
    session_now: Duration,
    /// The positions sent and received for the player lately.
    position_trail: PositionTrail,
    /// The last position the server sent for the player, and when (it
    /// outlives the trail's window, for the not-found report).
    last_server_position: Option<(Duration, TrailPosition)>,
    /// When a refused self cast reports the trail.
    self_cast_watch: SelfCastWatch,
    /// When positions the server does not answer report the trail.
    answer_watch: AnswerWatch,
    /// What the client log hears of the player's vital updates and death
    /// teleports.
    vital_watch: super::vital_watch::VitalWatch,
    /// The teleport (its sequence and destination cell) whose arrival
    /// released the login complete held for the login, until that one goes.
    login_release_teleport: Option<(u16, u32)>,
    /// The spend a plugin or the console sent that the server has not
    /// answered: no other is priced or sent until it has.
    unanswered_spend: Option<crate::character::advancement::UnansweredSpend>,
}

impl SessionState {
    /// Fresh owners keeping chat files where `paths` says.
    #[must_use]
    pub fn new(paths: CommunicationPaths) -> Self {
        Self {
            world: World::new(),
            communication: Communication::new(paths),
            options: CharacterOptions::new(),
            inventory: Inventory::new(),
            gameplay: Gameplay::default(),
            generation: super::Generation::default(),
            transit: WorldTransit::new(),
            last_portal: PortalSnapshot::IDLE,
            last_logout: LogoutStage::None,
            portal_events: Vec::new(),
            window_attached: false,
            window_remote: false,
            window_presents_world: false,
            held_arrival: None,
            destination_hold: None,
            destination_hold_began: false,
            portal_clock: PortalClock::new(),
            timed_arrival: None,
            login_entry: LoginEntry::Idle,
            login_timed: false,
            login_release: false,
            login_release_on_arrival: false,
            last_tick: None,
            frame_clock: crate::frame_clock::FrameClock::default(),
            movement: Movement::default(),
            world_tap: super::world_tap::WorldTap::default(),
            liveness: crate::world::liveness::LivenessController::default(),
            navigation: Navigation::default(),
            host_events: Vec::new(),
            wall_unix_ms: 0,
            ping: super::link::PingClock::default(),
            options_seeder: crate::character::OptionsSeeder::default(),
            login_commands: crate::communication::LoginCommandSequence::default(),
            login_commands_started: None,
            login_complete_seen: false,
            lifecycle_state: super::LifecycleState::Stopped,
            plugin_lines: crate::plugins::PluginLines::default(),
            plugin_services: crate::plugins::PluginServices::default(),
            plugin_ui: ac_plugin_ui::PluginUi::new(),
            session_now: Duration::ZERO,
            position_trail: PositionTrail::default(),
            last_server_position: None,
            self_cast_watch: SelfCastWatch::default(),
            answer_watch: AnswerWatch::default(),
            vital_watch: super::vital_watch::VitalWatch::default(),
            login_release_teleport: None,
            unanswered_spend: None,
        }
    }

    /// What the host will hear next and has not taken yet, oldest first (a
    /// plugin's command reads its owner's answer here in the same pass).
    #[must_use]
    pub fn queued_host_events(&self) -> &[HostEvent] {
        &self.host_events
    }

    /// Gathers what the owners produced since into the queued host events
    /// (their notices become chat lines) without taking them.
    pub(crate) fn collect_host_events(&mut self) {
        self.forward();
    }

    /// Queues `event` for the host (a line the session itself has to
    /// report, such as the peer hub connection's).
    pub(crate) fn push_host_event(&mut self, event: HostEvent) {
        self.host_events.push(event);
    }

    /// Take what the host should see, oldest first.
    pub fn drain_host_events(&mut self) -> Vec<HostEvent> {
        self.forward();
        std::mem::take(&mut self.host_events)
    }

    /// Apply one parsed server message to every owner, in order. Events more
    /// than one owner reads are parsed here, once. `active` is true in the
    /// world.
    pub fn apply(
        &mut self,
        message: &Inbound<'_>,
        outbox: &mut Outbox,
        active: bool,
        clocks: Clocks,
    ) {
        self.wall_unix_ms = clocks.wall_unix_ms;
        self.session_now = clocks.session;
        let selected = self.gameplay.selected_presence(&self.world);
        let mark = self.world.change_count();
        // Only a message that can carry the player's position needs them.
        let player_stamps = matches!(
            message,
            Inbound::UpdatePosition(_) | Inbound::CreateObject(_) | Inbound::UpdateObject(_)
        )
        .then(|| self.player_stamps())
        .flatten();
        self.world.apply(message);
        self.follow_quality_notes();
        self.note_received_position(message, player_stamps);
        self.follow_transit(message);
        self.movement
            .observe(&mut self.world, message, mark, outbox, clocks.session);
        // A destination hold begun by this message takes its first step
        // now that the message has offered the player's placement (OpenAC
        // advances the portal completion in the network handler).
        if std::mem::take(&mut self.destination_hold_began) {
            self.advance_portal_completion(outbox);
        }
        let mut description = None;
        let mut cast_use_done = None;
        if let Inbound::GameEvent(event) = message {
            let failure = 0xF7B0_0000 | event.event_type.0;
            match event.event_type {
                // A use-done names no action: it answers a cast only while
                // no item action is outstanding (an unreadable one is
                // recorded by the inventory, which reads it too).
                GameEventType::USE_DONE => {
                    if let Ok(code) = ac_proto::inventory::parse_inventory_word(event.payload)
                        && self.inventory.transactions().item_busy_count() == 0
                    {
                        cast_use_done = Some(code);
                    }
                }
                GameEventType::PLAYER_DESCRIPTION => {
                    match PlayerDescription::parse(event.payload) {
                        Ok(parsed) => {
                            self.world.apply_player_description(&parsed);
                            self.options.apply_player_description(&parsed);
                            self.inventory.load_shortcuts(&parsed.shortcuts);
                            description = Some(parsed);
                        }
                        Err(_) => self.world.record_parse_failure(failure),
                    }
                }
                GameEventType::IDENTIFY_OBJECT_RESPONSE => {
                    match IdentifyObjectResponse::parse(event.payload) {
                        Ok(response) => {
                            self.world
                                .apply_appraisal(&response, clocks.session.as_secs_f64());
                            self.inventory.accept_appraisal(&response, &self.world);
                        }
                        Err(_) => self.world.record_parse_failure(failure),
                    }
                }
                GameEventType::CHARACTER_CONFIRMATION_REQUEST => {
                    match ConfirmationRequest::parse(event.payload) {
                        Ok(request) => {
                            self.communication.server_confirmation_request(&request);
                        }
                        Err(_) => self.world.record_parse_failure(failure),
                    }
                }
                GameEventType::CHARACTER_CONFIRMATION_DONE => {
                    match ConfirmationDone::parse(event.payload) {
                        Ok(done) => {
                            let player = self.player_facts_now();
                            let mut out = Outbound {
                                outbox,
                                player,
                                now_unix_ms: clocks.wall_unix_ms,
                                active,
                                options: &mut self.options,
                            };
                            self.communication.server_confirmation_done(&done, &mut out);
                        }
                        Err(_) => self.world.record_parse_failure(failure),
                    }
                }
                GameEventType::PING_RESPONSE => {
                    match ac_proto::social::parse_ping_response(event.payload) {
                        Ok(()) => self.ping.answered(clocks.session),
                        Err(_) => self.world.record_parse_failure(failure),
                    }
                }
                _ => {}
            }
        }
        self.follow_unanswered_spend();
        let mut ctx = ItemContext {
            world: &mut self.world,
            outbox,
            options: &self.options,
            active,
            now_ms: clocks.session_ms(),
            in_peace: self.gameplay.combat_mode() == CombatMode::NON_COMBAT,
            approach: None,
        };
        self.inventory.apply(message, &mut ctx);
        let mut player_not_found = None;
        if let Some(code) = cast_use_done {
            let answered = self.gameplay.spell_cast().last_completion().revision;
            self.gameplay.complete_cast_use(code);
            let completion = self.gameplay.spell_cast().last_completion();
            let player = self.world.player_guid().unwrap_or(0);
            if completion.revision != answered
                && self
                    .self_cast_watch
                    .observe(&completion, player, self.session_now)
            {
                player_not_found = Some(completion);
            }
        }
        let teleporting =
            self.transit.is_teleport_active() || self.transit.has_pending_teleport_start();
        let mut ctx = GameplayContext {
            world: &mut self.world,
            outbox,
            options: &self.options,
            active,
            clocks,
            body: Some(&mut self.movement),
            teleporting,
            opened_corpses: Some(self.inventory.external_containers()),
        };
        if let Some(description) = &description {
            self.gameplay
                .apply_player_description(description, &mut ctx);
        }
        self.gameplay.apply(message, &mut ctx);
        // The selection lets go of an object that left the world.
        self.gameplay.follow_selected_object(selected, &mut ctx);
        self.follow_combat(outbox, active, clocks);
        self.communication.apply(message, clocks.wall_unix_ms);
        // The trade's completion arrives as a failure code the
        // communication owner words; the trade hears of it from there.
        if self.communication.take_trade_completed() {
            self.inventory.trade_completed();
        }
        if description.is_some() {
            // The server said what the character's options are: the
            // declared ones go on now if login complete is already out.
            let steps = self.options_seeder.note_options_seeded(&self.options);
            self.seed_options(&steps, outbox, active, clocks);
        }
        self.forward();
        // After the cast's own line, so the log reads in order.
        if let Some(completion) = player_not_found {
            self.host_events
                .push(HostEvent::PlayerNotFound(Box::new(PlayerNotFound {
                    at: self.session_now,
                    cause: NotFoundCause::SelfCastRefused {
                        spell_id: completion.spell_id,
                        target: completion.target_id,
                        weenie_error: completion.weenie_error,
                    },
                    trail: self.position_trail.snapshot(self.session_now),
                    context: self.not_found_context(),
                })));
        }
    }

    /// What the not-found report adds to the trail: the clocks, the last
    /// position the server sent for the player next to where the body
    /// stands, and the server's last orders for the character.
    fn not_found_context(&self) -> NotFoundContext {
        NotFoundContext {
            wall_unix_ms: self.wall_unix_ms,
            last_server_position: self.last_server_position,
            client_position: self
                .movement
                .own_position()
                .as_ref()
                .map(TrailPosition::from),
            recent_orders: self.movement.recent_own_orders(),
        }
    }

    /// What the world did with the player's own vital updates (and refused
    /// updates) of the message just applied goes to the client log.
    fn follow_quality_notes(&mut self) {
        for note in self.world.take_quality_notes() {
            let vital_now = ac_core::player::vital_id_to_kind(note.property)
                .filter(|_| note.kind == ac_core::items::QualityKind::Vital)
                .and_then(|kind| self.own_vital(kind));
            let health_now = self.own_vital(ac_core::player::VitalKind::Health);
            if let Some(line) =
                self.vital_watch
                    .note(&note, vital_now, health_now, self.session_now)
            {
                self.host_events.push(HostEvent::Diagnostic(line));
            }
        }
    }

    /// The current value of the player's own `kind` as the client holds
    /// it (`None` before its full record).
    fn own_vital(&self, kind: ac_core::player::VitalKind) -> Option<u32> {
        self.world
            .player()
            .and_then(|player| player.numbers().get(kind))
            .map(|vital| vital.current)
    }

    /// The local player's counters as the world has them now.
    fn player_stamps(&self) -> Option<ac_core::physics::PhysicsTimestamps> {
        let player = self.world.player_guid()?;
        self.world.object(player).map(|o| o.timestamps())
    }

    /// A position the server sent for the player (or its teleport start)
    /// joins the trail, with what the world did with it: `before` are the
    /// player's counters before the world took the message.
    fn note_received_position(
        &mut self,
        message: &Inbound<'_>,
        before: Option<ac_core::physics::PhysicsTimestamps>,
    ) {
        let Some(player) = self.world.player_guid() else {
            return;
        };
        let (message, position, stamps) = match message {
            Inbound::PlayerTeleport(teleport) => {
                self.answer_watch.answered();
                self.position_trail.push(
                    self.session_now,
                    TrailEvent::TeleportStarted {
                        teleport: teleport.teleport_sequence,
                    },
                );
                return;
            }
            Inbound::UpdatePosition(update) if update.guid == player => (
                TrailMessage::UpdatePosition,
                &update.position,
                TrailStamps {
                    instance: update.instance_sequence,
                    position: Some(update.position_sequence),
                    server_control: None,
                    teleport: update.teleport_sequence,
                    force_position: update.force_position_sequence,
                },
            ),
            Inbound::CreateObject(create) | Inbound::UpdateObject(create)
                if create.guid == player =>
            {
                let Some(position) = &create.physics.position else {
                    return;
                };
                let kind = if matches!(message, Inbound::CreateObject(_)) {
                    TrailMessage::CreateObject
                } else {
                    TrailMessage::UpdateObject
                };
                let ts = create.physics.timestamps;
                (
                    kind,
                    position,
                    TrailStamps {
                        instance: ts.instance,
                        position: Some(ts.position),
                        server_control: None,
                        teleport: ts.teleport,
                        force_position: ts.force_position,
                    },
                )
            }
            _ => return,
        };
        // Whatever the world makes of it, the server still places the
        // player.
        self.answer_watch.answered();
        let after = self.player_stamps();
        let acceptance = match (before, after) {
            (_, None) => Acceptance::NoObject,
            (None, Some(_)) => Acceptance::Taken,
            // A description sent again replaces the object outright.
            _ if message == TrailMessage::UpdateObject => Acceptance::Taken,
            (Some(before), Some(after)) => {
                if before.instance != after.instance {
                    Acceptance::Taken
                } else if before.force_position != after.force_position
                    && after.force_position == stamps.force_position
                    && after.teleport == before.teleport
                {
                    Acceptance::Forced
                } else if before.position == after.position {
                    Acceptance::Refused
                } else {
                    Acceptance::Taken
                }
            }
        };
        self.last_server_position = Some((self.session_now, TrailPosition::from(position)));
        self.position_trail.push(
            self.session_now,
            TrailEvent::Received {
                message,
                position: TrailPosition::from(position),
                stamps,
                acceptance,
            },
        );
    }

    /// The positions the movement owner sent since the last call join the
    /// trail, stamped with the time of the call being handled.
    fn follow_sent_positions(&mut self) {
        let at = self.session_now;
        let mut unanswered_since = None;
        for record in self.movement.drain_sent_positions() {
            if let Some(since) = self.answer_watch.sent(at) {
                unanswered_since = Some(since);
            }
            let message = match record.kind {
                crate::movement::OutboundKind::MoveToState => TrailMessage::MoveToState,
                crate::movement::OutboundKind::AutonomousPosition => {
                    TrailMessage::AutonomousPosition
                }
                crate::movement::OutboundKind::Jump => TrailMessage::Jump,
            };
            let stamps = record.timestamps;
            self.position_trail.push(
                at,
                TrailEvent::Sent {
                    message,
                    action: record.sequence,
                    position: TrailPosition::from(&record.position),
                    stamps: TrailStamps {
                        instance: stamps.instance,
                        position: None,
                        server_control: Some(stamps.server_control),
                        teleport: stamps.teleport,
                        force_position: stamps.force_position,
                    },
                    contact: record.contact,
                },
            );
        }
        if let Some(since) = unanswered_since {
            self.host_events
                .push(HostEvent::PlayerNotFound(Box::new(PlayerNotFound {
                    at,
                    cause: NotFoundCause::PositionsUnanswered { since },
                    trail: self.position_trail.snapshot(at),
                    context: self.not_found_context(),
                })));
        }
    }

    /// Portal space follows the server: its teleport start queues and (with
    /// no presentation to wait for) activates at once, the player's accepted
    /// positions offer the destination, and an arrival completes (with a
    /// window attached, once the window has shown the destination; without
    /// one, once the destination's collision is loaded and the portal space
    /// a window would show has ended on the session's clock).
    fn follow_transit(&mut self, message: &Inbound<'_>) {
        if let Inbound::PlayerTeleport(teleport) = message
            && self
                .transit
                .try_queue_teleport_start(teleport.teleport_sequence)
        {
            // A newer start replaces an arrival still held: the server has
            // sent the player on, so the old one is abandoned unannounced.
            if let Some(held) = self.held_arrival.take() {
                self.transit.cancel(held.generation);
                self.movement.set_arrival_held(false);
            }
            if let Some(held) = self.destination_hold.take() {
                self.transit.cancel(held.generation);
                self.movement.release_destination_hold();
                self.movement.set_arrival_held(false);
            }
            if let Some(held) = self.timed_arrival.take() {
                self.transit.cancel(held.generation);
                self.movement.set_arrival_held(false);
            }
            // Portal space runs from the start, as a window shows it (a
            // window restarts its presentation for a newer start too).
            self.portal_clock
                .begin(TeleportEntryKind::Portal, self.session_now);
            // A teleport replaces the login presentation: its reveal is
            // abandoned and login complete goes out when the teleport
            // arrives (OpenAC `OnTeleportStarted` resets the login tunnel).
            // An entry not presented (no window, the player not yet in
            // the world, or a presentation already over while login
            // complete still waits for the entry) waits the same way:
            // login complete sent before the arrival would end the
            // server's teleport while the character still stands where it
            // left. The runner drops the wait once login complete went.
            match self.login_entry {
                LoginEntry::Held { generation, .. } => {
                    self.transit.cancel(generation);
                    self.login_release_on_arrival = true;
                    self.login_entry = LoginEntry::Passed;
                }
                LoginEntry::Entering | LoginEntry::Passed => {
                    self.login_release_on_arrival = true;
                    self.login_entry = LoginEntry::Passed;
                }
                LoginEntry::Idle => {}
            }
            self.transit.activate_queued_teleport();
            self.portal_events.push(PortalSpaceEvent::Entered {
                teleport_sequence: teleport.teleport_sequence,
            });
        }
        for (destination, advanced) in self.world.take_player_moves() {
            self.transit
                .offer_teleport_destination(destination, advanced);
        }
        self.complete_portal();
    }

    /// Begin the reveal of the accepted destination. With a window attached
    /// the arrival waits for the window to show it (the body, placed at the
    /// destination, stays in portal space). Without one the player is
    /// placed once the destination's collision is loaded, and the body
    /// stays in portal space until the portal space a window would have
    /// shown is over ([`PortalClock`]): the server hears login complete when
    /// it would from a window.
    fn complete_portal(&mut self) {
        let Some(destination) = self.transit.accepted_teleport_destination() else {
            return;
        };
        let (sequence, cell) = (destination.teleport_sequence, destination.cell_id());
        let Some(generation) = self.transit.try_begin_portal_reveal(sequence, cell) else {
            return;
        };
        // The reveal has begun, which is a transition of its own: it is
        // told before an arrival completes it, so a session without a
        // window (whose arrival may complete in this same pass) tells the
        // same two transitions one with a window tells.
        self.publish_portal();
        let held = HeldArrival {
            generation,
            teleport_sequence: sequence,
            destination_cell: cell,
        };
        self.movement.set_arrival_held(true);
        if self.window_holds() {
            self.held_arrival = Some(held);
            // The player is placed in this message: should the window go,
            // the arrival is timed from here.
            self.portal_clock.set_ready();
            self.portal_events.push(held.event());
            return;
        }
        self.destination_hold = Some(held);
        self.destination_hold_began = true;
        self.movement.hold_destination();
    }

    /// The arrival no window holds takes a step toward its destination
    /// (OpenAC
    /// `RuntimeLiveEntitySessionController.TryAdvancePortalCompletion`): in
    /// the pass the destination arrives, then once a pass. Once the
    /// destination's collision is loaded and the player placed on it, the
    /// destination is ready and the arrival waits for the portal clock.
    fn advance_portal_completion(&mut self, outbox: &mut Outbox) {
        let Some(held) = self.destination_hold else {
            return;
        };
        if !self.movement.prepare_destination(&mut self.world, outbox) {
            return;
        }
        self.destination_hold = None;
        self.portal_clock.set_ready();
        self.await_portal_clock(held, outbox);
    }

    /// The placed arrival `held` completes when the portal clock ends; at
    /// once when it runs no more (a window held it until its own
    /// presentation was over).
    fn await_portal_clock(&mut self, held: HeldArrival, outbox: &mut Outbox) {
        if self.portal_clock.is_active() {
            self.timed_arrival = Some(held);
            return;
        }
        let readiness = DestinationReadiness::immediate(held.generation, held.destination_cell);
        self.arrive(held, readiness, outbox);
    }

    /// Once a pass: the portal clock steps to the session's time, and the
    /// arrival (or the login no window presents) waiting for it completes
    /// when it ends.
    fn advance_portal_clock(&mut self, outbox: &mut Outbox) {
        if !self.portal_clock.advance(self.session_now) {
            return;
        }
        if let Some(held) = self.timed_arrival.take() {
            let readiness = DestinationReadiness::immediate(held.generation, held.destination_cell);
            self.arrive(held, readiness, outbox);
        } else if let LoginEntry::Held {
            generation,
            destination_cell,
        } = self.login_entry
            && self.login_timed
        {
            self.complete_login(DestinationReadiness::immediate(
                generation,
                destination_cell,
            ));
        }
    }

    /// The arrival completes: the destination's readiness is acknowledged,
    /// the player materializes and enters the world, the reveal completes,
    /// and the server hears login complete, which ends its portal space.
    fn arrive(&mut self, held: HeldArrival, readiness: DestinationReadiness, outbox: &mut Outbox) {
        let HeldArrival {
            generation,
            teleport_sequence,
            destination_cell,
        } = held;
        let refused = if !self.transit.acknowledge_destination_readiness(readiness) {
            Some("its readiness")
        } else if !self.transit.acknowledge_portal_materialized(
            generation,
            teleport_sequence,
            destination_cell,
        ) {
            Some("its materialization")
        } else if !self.transit.acknowledge_world_viewport_visible(generation) {
            Some("its world view")
        } else if !self.transit.complete(generation) {
            Some("its completion")
        } else {
            None
        };
        self.movement.arrive();
        if let Some(step) = refused {
            // No newer teleport replaced this one (that cancels the held
            // arrival before it gets here), so the server never hears that
            // this teleport ended and keeps the character in portal space.
            let snapshot = self.transit.snapshot();
            self.movement.refuse(&format!(
                "portal arrival {generation} (teleport {teleport_sequence}) to \
                 0x{destination_cell:08X} refused at {step}: the server is not told \
                 the teleport ended (reveal {} to 0x{:08X}, {} stale, {} invariant failures)",
                snapshot.generation,
                snapshot.destination_cell(),
                self.transit.rejection_count(),
                snapshot.invariant_failure_count,
            ));
            self.movement.discard_arrival_movement();
            self.transit.cancel(generation);
        } else {
            // The movement the placement held back from portal space goes
            // first, then login complete ends the teleport.
            self.movement.send_arrival_movement(&self.world, outbox);
            if std::mem::take(&mut self.login_release_on_arrival) {
                // The login complete a window held at login goes out now.
                self.login_release = true;
                self.login_release_teleport = Some((teleport_sequence, destination_cell));
                self.host_events.push(HostEvent::Diagnostic(format!(
                    "login complete: teleport {teleport_sequence} arrived at \
                     0x{destination_cell:08X} before the login's own went; that one is \
                     released and ends the teleport"
                )));
            } else {
                // Login complete carries sequence 0 and does not use the
                // counter.
                outbox.send(build_login_complete(), Queue::Ui);
                self.host_events.push(HostEvent::Diagnostic(format!(
                    "login complete sent: teleport {teleport_sequence} arrived at \
                     0x{destination_cell:08X}"
                )));
            }
            let health = self.own_vital(ac_core::player::VitalKind::Health);
            self.vital_watch.arrived(
                self.session_now,
                teleport_sequence,
                destination_cell,
                health,
            );
            self.portal_events.push(PortalSpaceEvent::Arrived {
                teleport_sequence,
                destination_cell,
            });
            // The server takes positions again from the arrival on.
            self.answer_watch.answered();
            self.position_trail.push(
                self.session_now,
                TrailEvent::TeleportArrived {
                    teleport: teleport_sequence,
                    cell_id: destination_cell,
                },
            );
        }
        self.transit.end_teleport();
    }

    /// The attached window showed the destination: the held arrival
    /// completes with the readiness the window found. An answer for any
    /// other reveal (one already released or replaced) changes nothing.
    fn destination_shown(&mut self, shown: DestinationShown, outbox: &mut Outbox) {
        let Some(held) = self.held_arrival else {
            return;
        };
        if shown.teleport_sequence != held.teleport_sequence
            || shown.readiness.generation != held.generation
            || shown.readiness.destination_cell != held.destination_cell
        {
            return;
        }
        self.held_arrival = None;
        self.arrive(held, shown.readiness, outbox);
    }

    /// Whether a window is attached. A held arrival (and a held login) is
    /// released the moment the window goes: nobody is left to show the
    /// destination, so it completes as it does without a window.
    pub fn set_window_attached(&mut self, attached: bool, outbox: &mut Outbox) {
        let changed = attached != self.window_attached;
        self.window_attached = attached;
        if changed {
            // A window reports its own minimized state once it is up.
            self.plugin_services.window_minimized = false;
            if !attached {
                // Nobody is at the movement keys any more, however the
                // window went (detached, or its receiver dropped).
                self.movement.release_keys();
            }
        }
        self.navigation.set_drawable(attached);
        if !attached {
            // The window's inventory showed the open pack and its salvage
            // window held the staged items; both went with it.
            self.inventory.window_detached(&mut self.world);
            self.release_holds(outbox);
        }
    }

    /// What is attached is a remote presentation (`true`) or a window.
    pub fn set_window_remote(&mut self, remote: bool) {
        self.window_remote = remote;
    }

    /// The attached window draws the world (it has the dats): it presents
    /// the login, and login complete waits for it (OpenAC holds login
    /// complete only for a window with a world to show).
    fn set_window_presents_world(&mut self, presents: bool) {
        self.window_presents_world = presents;
    }

    /// Whether an attached window holds the arrivals: one shown here (a
    /// remote presentation holds nothing) that is not
    /// minimized (a minimized window draws nothing, while OpenAC's update
    /// loop runs its presentation on and completes the arrival).
    fn window_holds(&self) -> bool {
        self.window_attached && !self.window_remote && !self.plugin_services.window_minimized
    }

    /// Whether the attached window presents the login (login complete
    /// waits for it).
    #[must_use]
    pub fn window_holds_login(&self) -> bool {
        self.window_holds() && self.window_presents_world
    }

    /// A held arrival and a held login complete as they do without a
    /// window: each when the portal space the window was showing would
    /// have ended on the session's clock, at once if that clock no longer
    /// runs.
    fn release_holds(&mut self, outbox: &mut Outbox) {
        if let Some(held) = self.held_arrival.take() {
            self.await_portal_clock(held, outbox);
            self.forward();
        }
        if let LoginEntry::Held {
            generation,
            destination_cell,
        } = self.login_entry
            && !self.login_timed
        {
            if self.portal_clock.is_active() {
                // The player is in the world (its login reveal began): the
                // login's portal space plays on from here.
                self.login_timed = true;
                self.portal_clock.set_ready();
            } else {
                self.complete_login(DestinationReadiness::immediate(
                    generation,
                    destination_cell,
                ));
            }
            self.forward();
        }
    }

    /// Once a pass, after the window learned who the player is: the
    /// character's entry runs while `entering` (the enter request is out
    /// and login complete is not). A window shows portal space from the
    /// start of the entry; an entry that goes back to selection before the
    /// player is in the world withdraws it.
    pub fn follow_entry(&mut self, entering: bool) {
        match (entering, self.login_entry) {
            (true, LoginEntry::Idle) => {
                self.login_entry = LoginEntry::Entering;
                self.portal_events.push(PortalSpaceEvent::LoginEntering);
                // The login's portal space, timed for a session that no
                // window presents it in ([`Self::times_login`]).
                if !self.transit.is_teleport_active() {
                    self.portal_clock
                        .begin(TeleportEntryKind::Login, self.session_now);
                }
            }
            (false, LoginEntry::Entering) => {
                self.login_entry = LoginEntry::Idle;
                self.portal_events.push(PortalSpaceEvent::LoginWithdrawn);
                if !self.transit.is_teleport_active() {
                    self.portal_clock.reset();
                }
            }
            (false, LoginEntry::Held { .. } | LoginEntry::Passed) => {
                self.login_entry = LoginEntry::Idle;
                // Login complete went: the login's portal space is over
                // (a window presented it, or none was needed).
                if !self.transit.is_teleport_active() {
                    self.portal_clock.reset();
                }
            }
            _ => {}
        }
    }

    /// The player's object is in the world at `destination_cell` and login
    /// complete waits for the attached window: the login reveal begins and
    /// the window hears the destination. False when a teleport already
    /// replaced the login presentation (login complete then waits for its
    /// arrival).
    pub fn hold_login(&mut self, destination_cell: u32) -> bool {
        if self.login_entry == LoginEntry::Passed {
            return self.login_release_on_arrival;
        }
        let generation = self.transit.begin_login_reveal(destination_cell);
        self.login_entry = LoginEntry::Held {
            generation,
            destination_cell,
        };
        self.login_timed = false;
        self.portal_events.push(PortalSpaceEvent::LoginDestination {
            generation,
            destination_cell,
        });
        self.forward();
        true
    }

    /// Whether login complete waits for the login's portal space timed on
    /// the session's own clock: no window presents the login, and the
    /// session simulates the world (it enters the character, as a window
    /// with a world to show does; without one login complete goes with the
    /// player's object, as it does with a window that shows no world).
    #[must_use]
    pub fn times_login(&self) -> bool {
        !self.window_holds_login() && self.movement.has_content()
    }

    /// The character has entered the world at `destination_cell` and no
    /// window presents the login ([`Self::times_login`]): the login reveal
    /// begins, its destination is ready, and login complete waits for the
    /// login's portal space to end on the session's clock, as a window's
    /// presentation would. False as [`Self::hold_login`] is.
    pub fn hold_login_timed(&mut self, destination_cell: u32) -> bool {
        if self.login_entry == LoginEntry::Passed {
            return self.login_release_on_arrival;
        }
        if !self.portal_clock.is_active() {
            // The login presentation starts with the destination when the
            // entry was not seen starting.
            self.portal_clock
                .begin(TeleportEntryKind::Login, self.session_now);
        }
        let held = self.hold_login(destination_cell);
        self.login_timed = true;
        self.portal_clock.set_ready();
        held
    }

    /// Login complete waits for the window's login presentation or for
    /// the arrival of a teleport that started before it went.
    #[must_use]
    pub fn is_login_held(&self) -> bool {
        matches!(self.login_entry, LoginEntry::Held { .. }) || self.login_release_on_arrival
    }

    /// The character's entry is being presented (a log out is refused
    /// meanwhile, as OpenAC refuses it while its login tunnel runs).
    #[must_use]
    pub fn is_login_presenting(&self) -> bool {
        matches!(
            self.login_entry,
            LoginEntry::Entering | LoginEntry::Held { .. }
        )
    }

    /// The held login complete may go out now; true once per release.
    pub fn take_login_release(&mut self) -> bool {
        std::mem::take(&mut self.login_release)
    }

    /// No login complete waits (it went, or never waited): a release is
    /// moot, and a teleport under way sends its own on arrival.
    pub fn login_complete_not_held(&mut self) {
        self.login_release = false;
        self.login_release_on_arrival = false;
        self.login_release_teleport = None;
    }

    /// The login complete `flow` holds goes out (nothing when it holds
    /// none), and the client log hears it when a teleport's arrival
    /// released it.
    pub(crate) fn send_held_login_complete(&mut self, flow: &mut super::SessionFlow) {
        if !flow.login_complete_held() {
            return;
        }
        flow.send_held_login_complete();
        if let Some((teleport, cell)) = self.login_release_teleport.take() {
            self.host_events.push(HostEvent::Diagnostic(format!(
                "login complete sent: the login's own, released by teleport {teleport} \
                 at 0x{cell:08X}"
            )));
        }
    }

    /// The attached window showed the login destination (its presentation
    /// ended): the reveal completes with the readiness the window found and
    /// login complete may go out. An answer for another reveal changes
    /// nothing.
    fn login_shown(&mut self, readiness: DestinationReadiness) {
        let LoginEntry::Held {
            generation,
            destination_cell,
        } = self.login_entry
        else {
            return;
        };
        if readiness.generation != generation || readiness.destination_cell != destination_cell {
            return;
        }
        self.complete_login(readiness);
    }

    /// The login reveal completes: the destination's readiness, the
    /// materialization, the world seen again and the completion are
    /// acknowledged together, and login complete is released.
    fn complete_login(&mut self, readiness: DestinationReadiness) {
        let generation = readiness.generation;
        let completed = self.transit.acknowledge_destination_readiness(readiness)
            && self.transit.acknowledge_login_materialized(generation)
            && self.transit.acknowledge_world_viewport_visible(generation)
            && self.transit.complete(generation);
        if !completed {
            self.transit.cancel(generation);
        }
        self.login_entry = LoginEntry::Passed;
        self.login_release = true;
    }

    /// The attached window has held a reveal (`generation`) for `waited`
    /// without its destination being ready: from five seconds on the
    /// reveal records that its wait cue showed.
    fn reveal_waited(&mut self, generation: u64, waited: Duration) {
        self.transit.observe_wait(generation, waited);
    }

    /// The portal arrival waiting for the attached window, if any.
    #[must_use]
    pub fn held_arrival(&self) -> Option<PortalSpaceEvent> {
        self.held_arrival.map(HeldArrival::event)
    }

    /// Portal space since the last call, oldest first (an attached window
    /// shows it).
    pub fn take_portal_events(&mut self) -> Vec<PortalSpaceEvent> {
        std::mem::take(&mut self.portal_events)
    }

    /// The portal space a window attaching now joins: the start of the
    /// teleport under way, if any, and its destination when the arrival is
    /// held; the character's entry under way (and its destination when
    /// login complete is held); the log out's portal space once its hold
    /// ended.
    #[must_use]
    pub fn portal_space_now(&self) -> Vec<PortalSpaceEvent> {
        if self.transit.logout_stage() == LogoutStage::PresentationActive {
            return vec![PortalSpaceEvent::LogoutStarted];
        }
        if !self.transit.is_teleport_active() {
            return match self.login_entry {
                LoginEntry::Entering => vec![PortalSpaceEvent::LoginEntering],
                LoginEntry::Held {
                    generation,
                    destination_cell,
                } => vec![
                    PortalSpaceEvent::LoginEntering,
                    PortalSpaceEvent::LoginDestination {
                        generation,
                        destination_cell,
                    },
                ],
                LoginEntry::Idle | LoginEntry::Passed => Vec::new(),
            };
        }
        let entered = PortalSpaceEvent::Entered {
            teleport_sequence: self.transit.active_teleport_sequence(),
        };
        std::iter::once(entered)
            .chain(self.held_arrival())
            .collect()
    }

    /// The wait portal space is in, if it is in one: a teleport under way,
    /// or the character's entry while login complete has not gone. The log
    /// out's portal space is not a wait (its confirmation has a limit of
    /// its own).
    #[must_use]
    pub fn portal_wait(&self) -> Option<PortalWait> {
        if self.transit.is_teleport_active() {
            return Some(PortalWait::Teleport);
        }
        match self.login_entry {
            LoginEntry::Entering | LoginEntry::Held { .. } => Some(PortalWait::Login),
            LoginEntry::Idle | LoginEntry::Passed => None,
        }
    }

    /// What the world and the arrival look like now, for the record of a
    /// portal space that did not end.
    #[must_use]
    pub fn portal_world_state(&self) -> PortalWorldState {
        let player_guid = self.world.player_guid();
        let mut parse_failures = self.world.parse_failures().clone();
        for (code, count) in self.communication.parse_failures() {
            *parse_failures.entry(*code).or_default() += count;
        }
        PortalWorldState {
            teleport_sequence: self.transit.active_teleport_sequence(),
            reveal: self.transit.snapshot(),
            stale_acknowledgements: self.transit.rejection_count(),
            player_guid,
            player_object: player_guid.is_some_and(|guid| self.world.object(guid).is_some()),
            player_described: self.world.player().is_some(),
            objects: self.world.object_count(),
            parse_failures,
            window_attached: self.window_attached,
            window_minimized: self.plugin_services.window_minimized,
            held_for_window: self.held_arrival.is_some()
                || matches!(self.login_entry, LoginEntry::Held { .. }),
            held_for_collision: self.destination_hold.is_some(),
            collision_ready: self.movement.destination_collision_ready(),
            simulates_world: self.movement.has_content(),
            player_placed: self.movement.controller().is_some(),
        }
    }

    /// Whether the player is a player killer (the longer log-out hold).
    #[must_use]
    pub fn is_player_killer(&self) -> bool {
        let flags = self
            .world
            .player_guid()
            .and_then(|guid| self.world.item(guid))
            .and_then(|item| item.public_weenie_bitfield)
            .unwrap_or_default();
        flags.contains(PublicWeenieFlags::PLAYER_KILLER)
            || flags.contains(PublicWeenieFlags::PLAYER_KILLER_LITE)
    }

    /// A generation ended (log off to selection, reconnect, stop): the
    /// owners forget the server's state, the world empties and portal space
    /// resets.
    pub fn end_generation(&mut self, wall_unix_ms: i64) {
        // The server's objects are forgotten with the stay.
        self.world_tap.forget();
        self.login_commands.cancel(self.generation);
        self.options_seeder.reset_session();
        self.login_complete_seen = false;
        self.left_world(wall_unix_ms);
        self.world.reset_session();
        self.liveness.clear();
        self.transit.reset_session();
        self.held_arrival = None;
        self.destination_hold = None;
        self.destination_hold_began = false;
        self.portal_clock.reset();
        self.timed_arrival = None;
        self.login_entry = LoginEntry::Idle;
        self.login_timed = false;
        self.login_release = false;
        self.login_release_on_arrival = false;
        self.login_release_teleport = None;
        self.vital_watch = super::vital_watch::VitalWatch::default();
        self.portal_events.clear();
        self.last_tick = None;
        self.forward();
        self.position_trail
            .push(self.session_now, TrailEvent::GenerationEnded);
        self.self_cast_watch.rearm();
        self.answer_watch.answered();
    }

    /// The inventory's auto-wield follows the combat owner: a stance the
    /// player asked for stands its settlement down, and each mode change
    /// moves a wield made in combat along.
    fn follow_combat(&mut self, outbox: &mut Outbox, active: bool, clocks: Clocks) {
        let (explicit, modes) = self.gameplay.take_wield_signals();
        if explicit {
            self.inventory.notify_explicit_combat_mode_request();
        }
        if modes.is_empty() {
            return;
        }
        let mut ctx = ItemContext {
            world: &mut self.world,
            outbox,
            options: &self.options,
            active,
            now_ms: clocks.session_ms(),
            in_peace: self.gameplay.combat_mode() == CombatMode::NON_COMBAT,
            approach: None,
        };
        let mut asked_again = Vec::new();
        for mode in modes {
            asked_again.extend(self.inventory.on_combat_mode_changed(mode, &mut ctx));
        }
        for mode in asked_again {
            self.gameplay
                .note_swap_asked_again(mode, clocks.session.as_secs_f64());
        }
    }

    /// Give the gameplay owners the game tables and the account name (spell
    /// formulas are personalised per account), the player's numbers the
    /// spell table and the skill formulas, and the quest tracker the
    /// contract table.
    pub fn install_tables(&mut self, tables: Arc<GameTables>, account: &str) {
        let resolver = tables.skill_formula_resolver();
        self.world
            .install_player_rules(Arc::clone(tables.spells()), resolver);
        self.communication
            .install_contract_catalog(Arc::clone(tables.contracts()));
        self.communication
            .set_filter_language_patterns(tables.chat_taboo().patterns());
        self.communication
            .install_chat_poses(Arc::clone(tables.chat_poses()));
        self.inventory
            .install_trade_notes(Arc::clone(tables.trade_notes()));
        self.gameplay = Gameplay::new(tables, account.to_owned());
    }

    /// Give the movement owner the dats it loads collision and motion from.
    pub fn install_content(&mut self, content: Arc<crate::movement::WorldContent>) {
        self.movement.install_content(content);
    }

    /// Once per pass, before the network pass: the local player's input
    /// moves its body, its movement event and jump go out, other bodies
    /// advance, and the positions reach the world.
    pub fn advance_movement(&mut self, outbox: &mut Outbox, in_world: bool, clocks: Clocks) {
        self.wall_unix_ms = clocks.wall_unix_ms;
        self.session_now = clocks.session;
        if in_world {
            // A walk moves the body through the scripted moves the input
            // source reads next.
            let Self {
                world,
                movement,
                inventory,
                gameplay,
                transit,
                navigation,
                ..
            } = self;
            let mut cx = navigation_context(
                world, movement, inventory, gameplay, transit, outbox, in_world, clocks,
            );
            navigation.tick(&mut cx);
            self.use_doors(outbox, in_world, clocks);
            // OpenAC `RunAsDefaultMovementSource`: the live ToggleRun option.
            self.movement
                .set_run_as_default(self.options.get(option_id::TOGGLE_RUN));
            self.movement
                .advance_before_network(&mut self.world, outbox, clocks.session);
            self.drive_approaches(outbox, in_world, clocks);
            self.enforce_vendor_range(outbox, in_world, clocks);
            self.enforce_house_purchase_range();
            self.enforce_open_container_object(outbox, in_world, clocks);
        }
        self.forward();
    }

    /// After the character's step: the walks to objects that ended send or
    /// release what was armed for them (OpenAC drives this from the same
    /// per-frame step on every host).
    fn drive_approaches(&mut self, outbox: &mut Outbox, active: bool, clocks: Clocks) {
        let mut ctx = ItemContext {
            world: &mut self.world,
            outbox,
            options: &self.options,
            active,
            now_ms: clocks.session_ms(),
            in_peace: self.gameplay.combat_mode() == CombatMode::NON_COMBAT,
            approach: Some(&mut self.movement),
        };
        self.inventory.drive_approaches(&mut ctx);
        self.inventory.observe(&mut ctx);
    }

    /// The doors a walk asked to use are used as a player's click uses
    /// them, which walks the character into the door's use range first.
    fn use_doors(&mut self, outbox: &mut Outbox, active: bool, clocks: Clocks) {
        for door in self.navigation.take_door_uses() {
            let mut ctx = ItemContext {
                world: &mut self.world,
                outbox,
                options: &self.options,
                active,
                now_ms: clocks.session_ms(),
                in_peace: self.gameplay.combat_mode() == CombatMode::NON_COMBAT,
                approach: Some(&mut self.movement),
            };
            self.inventory.execute(
                &crate::inventory::ItemCommand::Use(crate::inventory::ObjectRef::Guid(door)),
                &mut ctx,
            );
        }
    }

    /// A typed line the runtime's own verbs (`/nav`, `/motor`) or a plugin's
    /// verb answer, after the client's command catalog and before the rest
    /// of the chat route.
    fn runtime_verb(
        &mut self,
        line: &str,
        outbox: &mut Outbox,
        active: bool,
        clocks: Clocks,
    ) -> bool {
        // `/remoteac` is the host's, before the plugins' interceptors see
        // the line: it may carry the relay token.
        if let Some(request) = crate::communication::remote_command::parse(line) {
            match request {
                Ok(command) => self.host_events.push(HostEvent::RemoteCommand(command)),
                Err(answer) => self.communication.show_text(
                    clocks.wall_unix_ms,
                    &answer,
                    ac_core::chat::LogTextType::Default,
                ),
            }
            return true;
        }
        // `/agent` is the player's switch over a program that reads and
        // writes chat: no plugin hears it first or types it for them.
        if let Some(request) = crate::communication::agent_command::parse(line) {
            let typed = !self.plugin_lines.is_by_program();
            let answer = self.plugin_services.agent.command(request, typed);
            if self.plugin_services.agent.take_let_go() {
                self.end_the_agents_doings(outbox, active, clocks);
            }
            self.communication.show_text(
                clocks.wall_unix_ms,
                answer,
                ac_core::chat::LogTextType::Default,
            );
            return true;
        }
        if crate::communication::is_client_command(line) {
            return false;
        }
        if self.plugin_lines.claim(line) {
            return true;
        }
        if is_status_verb(line) {
            let text = self.status_text();
            self.communication.show_text(
                clocks.wall_unix_ms,
                &text,
                ac_core::chat::LogTextType::Default,
            );
            return true;
        }
        let in_world = active && self.world.player_guid().is_some();
        let Self {
            world,
            movement,
            inventory,
            gameplay,
            transit,
            navigation,
            ..
        } = self;
        let mut cx = navigation_context(
            world, movement, inventory, gameplay, transit, outbox, in_world, clocks,
        );
        navigation.chat_command(line, &mut cx)
    }

    /// What the agent began ends: its attack, its walk or follow, and a use
    /// the server still works on, for which it may be walking the character
    /// to something far off. What a plugin or the player does goes on.
    pub(crate) fn end_the_agents_doings(
        &mut self,
        outbox: &mut Outbox,
        active: bool,
        clocks: Clocks,
    ) {
        use crate::gameplay::{CombatAttackCommand, InputActivation};
        if std::mem::take(&mut self.plugin_services.agent.attacking) {
            self.plugin_services.armed_attack_target = 0;
            let abort = GameplayCommand::AttackInput(
                CombatAttackCommand::AbortForMovement,
                InputActivation::Press,
            );
            self.command(SessionCommand::Gameplay(abort), outbox, active, clocks);
        }
        let agent = crate::agent::AGENT_OWNER;
        let anothers_walk = self
            .navigation
            .walk_owner()
            .is_some_and(|owner| owner != agent);
        self.navigation.release_owner(agent);
        if let Some(object) = self.plugin_services.agent.using.take()
            && !anothers_walk
            && self.server_works_on(object)
        {
            let stop = SessionCommand::Movement(MovementCommand::Stop);
            self.command(stop, outbox, active, clocks);
        }
    }

    /// Whether the last use of `object`, or the request to pick it up, still
    /// waits for the server's answer.
    fn server_works_on(&self, object: u32) -> bool {
        let (used, _, awaited) = self.inventory.interaction().last_use();
        let request = self.inventory.transactions().pending();
        (awaited && used == object) || request.is_some_and(|r| r.item_id == object)
    }

    /// Runs `act` over navigation's walks and moves as `owner` (a plugin's
    /// id) asks for them.
    pub(crate) fn navigate<R>(
        &mut self,
        owner: &str,
        outbox: &mut Outbox,
        active: bool,
        clocks: Clocks,
        act: impl FnOnce(&mut crate::navigation::RuntimeSurface<'_, '_>) -> R,
    ) -> R {
        self.session_now = clocks.session;
        let in_world = active && self.world.player_guid().is_some();
        let Self {
            world,
            movement,
            inventory,
            gameplay,
            transit,
            navigation,
            ..
        } = self;
        let mut cx = navigation_context(
            world, movement, inventory, gameplay, transit, outbox, in_world, clocks,
        );
        navigation.as_owner(owner, &mut cx, act)
    }

    /// Once per pass: the chat-display options are read as they stand, and
    /// the options block saves itself when its time is due.
    pub fn tick(&mut self, outbox: &mut Outbox, in_world: bool, clocks: Clocks) {
        self.wall_unix_ms = clocks.wall_unix_ms;
        self.session_now = clocks.session;
        let elapsed = self
            .last_tick
            .map_or(Duration::ZERO, |last| clocks.session.saturating_sub(last));
        self.last_tick = Some(clocks.session);
        self.frame_clock.advance(
            elapsed.as_secs_f64(),
            self.transit.is_world_simulation_available(),
        );
        // A held portal completion is retried once a pass (OpenAC
        // `PumpPortalCompletion`), then the portal space it waits for runs
        // on.
        self.advance_portal_completion(outbox);
        self.advance_portal_clock(outbox);
        if in_world {
            self.movement.after_network(&self.world, outbox);
        }
        let selected = self.gameplay.selected_presence(&self.world);
        if in_world {
            self.expire_out_of_range();
        }
        self.communication
            .set_display_timestamps(self.options.get(option_id::DISPLAY_TIME_STAMPS));
        self.communication
            .set_filter_language(self.options.get(option_id::FILTER_LANGUAGE));
        self.communication.tick(clocks.session.as_secs_f64());
        if self.transit.advance_logout_hold(elapsed.as_secs_f64()) {
            // The hold ended (the server's log-out motion has played): a
            // window warps the world away into portal space.
            self.portal_events.push(PortalSpaceEvent::LogoutStarted);
        }
        if in_world {
            self.echo_spellbook();
            self.options.try_flush_if_auto_save_due(clocks.wall(), |o| {
                outbox.send_action(|seq| o.build_block(seq));
            });
        }
        let teleporting =
            self.transit.is_teleport_active() || self.transit.has_pending_teleport_start();
        let mut ctx = GameplayContext {
            world: &mut self.world,
            outbox,
            options: &self.options,
            active: in_world,
            clocks,
            body: Some(&mut self.movement),
            teleporting,
            opened_corpses: Some(self.inventory.external_containers()),
        };
        // An object forgotten out of range leaves the selection too.
        self.gameplay.follow_selected_object(selected, &mut ctx);
        self.gameplay.tick(&mut ctx);
        self.follow_combat(outbox, in_world, clocks);
        let health = self.own_vital(ac_core::player::VitalKind::Health);
        if let Some(line) = self.vital_watch.tick(clocks.session, health) {
            self.host_events.push(HostEvent::Diagnostic(line));
        }
        self.forward();
    }

    /// Objects out of range for 25 seconds are forgotten, as the server
    /// forgets them (checked once a second on the world's simulation clock,
    /// which stands still while no world is up, as OpenAC's liveness).
    fn expire_out_of_range(&mut self) {
        let mark = self.world.change_count();
        let trade = self.inventory.trade();
        let kept = crate::world::liveness::KeptPlaces {
            ground_container: self.inventory.external_containers().current_container_id(),
            trade_partner: if trade.open { trade.partner_guid } else { 0 },
            partner_items: &trade.partner_items,
        };
        let removed = self.liveness.pass(
            self.frame_clock.simulation_seconds(),
            &mut self.world,
            self.movement.indoor_cell(),
            kept,
        );
        if removed.is_empty() {
            return;
        }
        for candidate in removed {
            self.gameplay
                .forget_expired(candidate.guid, candidate.generation);
        }
        self.movement.observe_expiry(&mut self.world, mark);
    }

    /// The destruction queue follows what the owners did since the last
    /// call (its deadlines count from the last pass).
    fn follow_destruction_queue(&mut self) {
        let trade = self.inventory.trade();
        let kept = crate::world::liveness::KeptPlaces {
            ground_container: self.inventory.external_containers().current_container_id(),
            trade_partner: if trade.open { trade.partner_guid } else { 0 },
            partner_items: &trade.partner_items,
        };
        self.liveness.follow(&mut self.world, kept);
    }

    /// The session time of the last pass, seconds (0 before the first).
    #[must_use]
    pub fn session_seconds(&self) -> f64 {
        self.last_tick.unwrap_or_default().as_secs_f64()
    }

    /// What an attached window shows of the player: vitals, selection and
    /// the options the always-shown panels read.
    #[must_use]
    pub fn player_view(&self) -> PlayerView {
        PlayerView {
            coordinates_on_radar: self.options.get(option_id::COORDINATES_ON_RADAR),
            ui_locked: self.options.get(option_id::LOCK_UI),
            stay_in_chat_mode: self.options.get(option_id::STAY_IN_CHAT_MODE),
            disable_most_weather_effects: self.options.get(option_id::DISABLE_MOST_WEATHER_EFFECTS),
            options1: self.options.options1(),
            options2: self.options.options2(),
            options_seeded: self.options.has_server_seed(),
            jump_charge: self
                .movement
                .controller()
                .map(|c| c.jump_charge())
                .filter(|j| j.is_charging)
                .map(|j| j.power),
            combat_camera_target: self
                .gameplay
                .combat_camera_target(&self.world, self.options.get(option_id::VIEW_COMBAT_TARGET)),
            attack: self.gameplay.attack_bar(
                &self.world,
                &self.options,
                Some(&self.movement),
                self.session_seconds(),
            ),
            ..self.world.player_view(self.gameplay.selection().selected())
        }
    }

    /// Send the options block if a change waits for it (before log off, or
    /// when asked).
    pub fn save_options(&mut self, outbox: &mut Outbox) {
        self.echo_spellbook();
        self.options.try_flush(|o| {
            outbox.send_action(|seq| o.build_block(seq));
        });
    }

    /// A block about to go out repeats the live spellbook's bars, desired
    /// components and filter.
    fn echo_spellbook(&mut self) {
        if !self.options.is_dirty() {
            return;
        }
        if let Some(book) = self.world.spellbook() {
            self.options.echo_spellbook(book);
        }
        self.options.echo_shortcuts(self.inventory.shortcuts());
    }

    /// The character left the world: the journal is saved, every piece of
    /// server-owned state is forgotten and the plugins' labels and markers
    /// over objects come down (what they draw at fixed positions stays).
    pub fn left_world(&mut self, wall_unix_ms: i64) {
        self.wall_unix_ms = wall_unix_ms;
        self.unanswered_spend = None;
        self.plugin_ui.clear_labels();
        self.plugin_ui.clear_object_markers();
        self.communication.left_world(wall_unix_ms);
        self.options.reset_session();
        self.inventory.reset_session(&mut self.world);
        self.gameplay.left_world(&mut self.world);
        self.movement.left_world();
        self.navigation.left_world();
        self.world.take_table_events();
        self.forward();
    }

    /// Run a host command that a state owner answers; any other command
    /// (attach, detach, shutdown, game time) comes back for the caller.
    pub fn command(
        &mut self,
        command: SessionCommand,
        outbox: &mut Outbox,
        active: bool,
        clocks: Clocks,
    ) -> Option<SessionCommand> {
        let wall = clocks.wall_unix_ms;
        self.wall_unix_ms = wall;
        self.session_now = clocks.session;
        if let SessionCommand::Movement(movement) = &command
            && moves_the_character(movement)
        {
            self.plugin_services.agent.using = None;
        }
        match command {
            SessionCommand::Item(ItemCommand::GiveSelectedToPrevious { amount }) => {
                self.give_selection_to_previous(amount, outbox, active, clocks);
            }
            SessionCommand::Item(ItemCommand::DropSelected { amount }) => {
                self.drop_selection(amount, outbox, active, clocks);
            }
            SessionCommand::Item(item) => {
                self.item_command(item, outbox, active, clocks);
                return None;
            }
            SessionCommand::Gameplay(GameplayCommand::Escape) => {
                return self.escape(outbox, active, clocks);
            }
            // The self key while a use or examine mode waits for a target
            // offers the character to the mode.
            SessionCommand::Gameplay(GameplayCommand::SelectSelf)
                if self.inventory.interaction_mode() != crate::inventory::InteractionMode::None
                    && let Some(player) = self.world.player_guid() =>
            {
                let offer = ItemCommand::OfferTarget(crate::inventory::ObjectRef::Guid(player));
                return self.command(SessionCommand::Item(offer), outbox, active, clocks);
            }
            // The use-corpse keys select a corpse, then use what is selected.
            SessionCommand::Gameplay(GameplayCommand::UseUnopenedCorpse(direction)) => {
                let cycle = GameplayCommand::CycleSelection {
                    kind: crate::gameplay::selection_cycle::SelectionCycleKind::UnopenedCorpse,
                    direction,
                };
                self.command(SessionCommand::Gameplay(cycle), outbox, active, clocks);
                if self.gameplay.selection().selected().is_some() {
                    let item = SessionCommand::Item(ItemCommand::UseSelected);
                    return self.command(item, outbox, active, clocks);
                }
            }
            SessionCommand::Gameplay(command) => {
                let teleporting =
                    self.transit.is_teleport_active() || self.transit.has_pending_teleport_start();
                let mut ctx = GameplayContext {
                    world: &mut self.world,
                    outbox,
                    options: &self.options,
                    active,
                    clocks,
                    body: Some(&mut self.movement),
                    teleporting,
                    opened_corpses: Some(self.inventory.external_containers()),
                };
                self.gameplay.execute(command, &mut ctx);
                for _ in 0..self.gameplay.take_busy() {
                    self.inventory.increment_cast_busy();
                }
                self.follow_combat(outbox, active, clocks);
            }
            SessionCommand::Movement(command) => {
                self.movement.command(command, &self.world, outbox);
            }
            SessionCommand::WorldTap(command) => {
                use super::world_tap::WorldTapCommand;
                match command {
                    WorldTapCommand::Keep(keeping) => self.world_tap.keep(keeping),
                    WorldTapCommand::Listen(listener) => {
                        let player = self.world.player_guid().unwrap_or(0);
                        let world = &self.world;
                        self.world_tap
                            .listen(listener, player, |guid| world.object(guid).is_some());
                    }
                }
            }
            // The runner attaches it. What it replaces is not at the
            // movement keys any more.
            attach @ (SessionCommand::Attach(_) | SessionCommand::AttachRemote(_)) => {
                if self.window_attached {
                    self.movement.release_keys();
                }
                return Some(attach);
            }
            SessionCommand::Character(request) => {
                if active {
                    outbox.send_action(|seq| request.build(seq));
                } else {
                    self.host_events
                        .push(HostEvent::CommandRefused("Not in the world.".to_owned()));
                }
            }
            SessionCommand::Advance(request) => {
                let planned = if active {
                    self.plan_advance(|facts| {
                        crate::character::advancement::plan_command(facts, &request)
                    })
                } else {
                    Err(crate::character::advancement::Refusal::NotInWorld)
                };
                match planned {
                    Ok(planned) => {
                        outbox.send_action(|seq| planned.command.build(seq));
                        self.spend_sent(&planned);
                        self.host_events
                            .push(HostEvent::Advanced(planned.describe()));
                    }
                    Err(refusal) => self
                        .host_events
                        .push(HostEvent::CommandRefused(refusal.to_string())),
                }
            }
            SessionCommand::Ping => {
                if active {
                    self.ping.requested(clocks.session);
                    outbox.send_action(ac_proto::social::build_ping_request);
                } else {
                    self.host_events
                        .push(HostEvent::CommandRefused("Not in the world.".to_owned()));
                }
            }
            // The connection's numbers are the runner's.
            SessionCommand::ShowLinkStatus => return Some(SessionCommand::ShowLinkStatus),
            SessionCommand::Detach => {
                self.movement.release_keys();
                // The next window says again whether it draws the world (a
                // window attaching may say so before its attach arrives).
                self.window_presents_world = false;
                return Some(SessionCommand::Detach);
            }
            SessionCommand::ListInventory => {
                let mut view = inventory_view(&self.world);
                let ground = self.inventory.external_containers().current_container_id();
                if ground != 0 {
                    view.ground = crate::inventory::ground_view(&self.world, ground);
                }
                self.host_events.push(HostEvent::Inventory(view));
            }
            SessionCommand::ShowCharacterOptions => {
                let values = OPTIONS
                    .iter()
                    .map(|entry| (entry.name, self.options.get(entry.id)))
                    .collect();
                self.host_events.push(HostEvent::CharacterOptions(values));
            }
            SessionCommand::SaveCharacterOptions => self.save_options(outbox),
            SessionCommand::PluginUi(input) => self.plugin_ui.input(input),
            SessionCommand::DestinationShown(shown) => self.destination_shown(shown, outbox),
            SessionCommand::LoginShown(readiness) => self.login_shown(readiness),
            SessionCommand::RevealWaited { generation, waited } => {
                self.reveal_waited(generation, waited);
            }
            SessionCommand::ShowInterfaceText(text) => {
                self.communication.show_interface_text(wall, &text);
            }
            SessionCommand::ShowText {
                text,
                log_text_type,
            } => self.communication.show_text(wall, &text, log_text_type),
            SessionCommand::WindowMinimized(minimized) => {
                self.plugin_services.window_minimized = minimized;
                // A minimized window draws nothing: what it held completes
                // as it does without a window (OpenAC's update loop runs
                // the presentation on while minimized and completes it).
                if minimized {
                    self.release_holds(outbox);
                }
            }
            SessionCommand::PresentsWorld(presents) => self.set_window_presents_world(presents),
            SessionCommand::ChatLinkClicked {
                east_west,
                north_south,
                text,
            } => self
                .plugin_services
                .chat
                .link_clicked(east_west, north_south, text),
            SessionCommand::ListObjects => {
                self.host_events
                    .push(HostEvent::Objects(list_objects(&self.world)));
            }
            SessionCommand::ListContracts => {
                self.host_events.push(HostEvent::Contracts(
                    self.communication.contract_summaries(wall),
                ));
            }
            SessionCommand::ShowJournal => {
                let journal = self.communication.journal();
                self.host_events.push(HostEvent::Journal {
                    pages: journal.pages().to_vec(),
                    current_page: journal.current_page(),
                });
            }
            SessionCommand::Journal(change) => self.communication.journal_command(&change, wall),
            SessionCommand::ChatEntry(command) => {
                self.chat_entry_command(command, outbox, active, clocks);
            }
            SessionCommand::DismissGhost(guid) => {
                if !self.dismiss_ghost(guid, outbox, active, clocks) {
                    self.host_events.push(HostEvent::CommandRefused(format!(
                        "0x{guid:08X} is not an object that can be let go of."
                    )));
                }
            }
            SessionCommand::ListCorpses(maximum_distance) => {
                self.host_events
                    .push(HostEvent::Corpses(crate::gameplay::corpses(
                        &self.world,
                        self.inventory.external_containers(),
                        maximum_distance,
                    )));
            }
            SessionCommand::Chat(line) if self.runtime_verb(&line, outbox, active, clocks) => {}
            SessionCommand::ChatInput {
                text,
                channel,
                tell_target,
                tell_target_guid,
            } if {
                // A line the plugins' interceptors send on keeps the
                // entry's talk focus.
                self.plugin_lines
                    .set_origin(crate::plugins::LineOrigin::Entry {
                        channel,
                        tell_target: tell_target.clone(),
                        tell_target_guid,
                    });
                let taken = self.runtime_verb(&text, outbox, active, clocks);
                self.plugin_lines
                    .set_origin(crate::plugins::LineOrigin::Chat);
                taken
            } => {}
            other => {
                let rest = self.communication_command(other, outbox, active, wall);
                self.run_local_requests(outbox, active, clocks);
                return rest;
            }
        }
        self.forward();
        None
    }

    /// [`Self::command`] for one item request, with its answer.
    pub(crate) fn item_command(
        &mut self,
        item: ItemCommand,
        outbox: &mut Outbox,
        active: bool,
        clocks: Clocks,
    ) -> ItemAnswer {
        self.wall_unix_ms = clocks.wall_unix_ms;
        self.session_now = clocks.session;
        let item = self.with_selection(item);
        // The agent notes its own use after its request ran, so whatever
        // comes through here is someone else's, or a later one.
        if begins_a_use(&item) {
            self.plugin_services.agent.using = None;
        }
        let answer = self.run_item(&item, outbox, active, clocks);
        self.forward();
        answer
    }

    /// Let go of an object the client still believes in although the
    /// server stopped talking about it: it leaves exactly as a server
    /// delete of its current incarnation would take it (never the
    /// character). True when the client no longer knows it.
    pub fn dismiss_ghost(
        &mut self,
        guid: u32,
        outbox: &mut Outbox,
        active: bool,
        clocks: Clocks,
    ) -> bool {
        if guid == 0 || self.world.player_guid() == Some(guid) {
            return false;
        }
        let Some(incarnation) = self.world.object(guid).map(|o| o.key().incarnation) else {
            return false;
        };
        let delete = Inbound::DeleteObject(ac_proto::DeleteObject {
            guid,
            instance_sequence: incarnation,
        });
        self.apply(&delete, outbox, active, clocks);
        self.world.object(guid).is_none()
    }

    /// The Escape key (OpenAC `GameplayInputActionRouter`'s escape
    /// movement, `SelectionInteractionController` and
    /// `GameplayInputCommandController.HandleEscape`, in the order the
    /// router asks them): a jump being charged ends; else a moving body or
    /// a repeating attack stops completely (the attack's repeat ends);
    /// else a use or examine mode is left; else the selection is cleared;
    /// else the window opens the options window's gameplay page.
    fn escape(
        &mut self,
        outbox: &mut Outbox,
        active: bool,
        clocks: Clocks,
    ) -> Option<SessionCommand> {
        use crate::gameplay::{CombatAttackCommand, InputActivation};
        if self.movement.jump_charging() {
            self.movement.finish_jump();
            return None;
        }
        let repeating = self.gameplay.attack().repeat_attack_in_progress();
        if !self.movement.is_standing_still() || repeating {
            self.movement.stop_completely(&self.world);
            if repeating {
                let abort = GameplayCommand::AttackInput(
                    CombatAttackCommand::AbortForMovement,
                    InputActivation::Press,
                );
                return self.command(SessionCommand::Gameplay(abort), outbox, active, clocks);
            }
            return None;
        }
        if self.inventory.interaction_mode() != crate::inventory::InteractionMode::None {
            let cancel = SessionCommand::Item(ItemCommand::CancelTargetMode);
            return self.command(cancel, outbox, active, clocks);
        }
        if self.gameplay.selection().selected().is_some() {
            let clear = SessionCommand::Gameplay(GameplayCommand::ClearSelection);
            return self.command(clear, outbox, active, clocks);
        }
        self.communication
            .request_window(crate::communication::WindowRequest::GameplayOptionsPage);
        None
    }

    /// The Use, Examine, Pick-up and place-in-pack keys act on the
    /// selection: the item request for the selected object, or (nothing
    /// selected) the mode that waits for one. What may not be picked up (a
    /// creature, something stuck or another's) is refused by the pickup
    /// itself, in the game's words; the Pick-up key asks before a pack is
    /// chosen.
    fn with_selection(&self, item: ItemCommand) -> ItemCommand {
        use crate::inventory::ObjectRef;
        let selected = self.gameplay.selection().selected();
        match (item, selected) {
            (ItemCommand::UseSelected, Some(guid)) => ItemCommand::Use(ObjectRef::Guid(guid)),
            (ItemCommand::ExamineSelected, Some(guid)) => {
                ItemCommand::Appraise(ObjectRef::Guid(guid))
            }
            (ItemCommand::PickUpSelected, Some(guid)) => ItemCommand::PickUp(ObjectRef::Guid(guid)),
            (ItemCommand::PlaceSelectedInPack, Some(guid)) => {
                ItemCommand::PlaceInPack(ObjectRef::Guid(guid))
            }
            (ItemCommand::PickUpSelectedToMainPack, Some(guid)) => {
                ItemCommand::PickUpToMainPack(ObjectRef::Guid(guid))
            }
            (other, _) => other,
        }
    }

    /// The give key: the selection goes to the object selected before it,
    /// as a drop on it would, when that is a creature other than the
    /// selection itself (else the player is told to pick one); once placed,
    /// that creature is selected.
    fn give_selection_to_previous(
        &mut self,
        amount: u32,
        outbox: &mut Outbox,
        active: bool,
        clocks: Clocks,
    ) {
        use crate::inventory::{ObjectRef, pickup};
        let selection = self.gameplay.selection();
        let (selected, previous) = (selection.selected(), selection.previous());
        let pair = selected
            .zip(previous)
            .filter(|(s, t)| s != t && pickup::is_creature(&self.world, *t));
        let Some((selected, target)) = pair else {
            self.communication
                .show_interface_text(clocks.wall_unix_ms, pickup::GIVE_NEEDS_A_CREATURE);
            return;
        };
        let place = ItemCommand::Place {
            item: ObjectRef::Guid(selected),
            target: Some(ObjectRef::Guid(target)),
            amount,
        };
        if self.run_item(&place, outbox, active, clocks).taken {
            let select = GameplayCommand::Select(ObjectRef::Guid(target));
            self.command(SessionCommand::Gameplay(select), outbox, active, clocks);
        }
    }

    /// The drop key: the selection goes to the ground when the player
    /// carries it (else the player is told to pick it up first); nothing
    /// with nothing selected.
    fn drop_selection(&mut self, amount: u32, outbox: &mut Outbox, active: bool, clocks: Clocks) {
        use crate::inventory::{ObjectRef, pickup};
        let Some(selected) = self.gameplay.selection().selected() else {
            return;
        };
        let player = self.world.player_guid().unwrap_or(0);
        if !self.world.items().is_owned_by_object(selected, player) {
            self.communication
                .show_interface_text(clocks.wall_unix_ms, pickup::DROP_NEEDS_IT_CARRIED);
            return;
        }
        let place = ItemCommand::Place {
            item: ObjectRef::Guid(selected),
            target: None,
            amount,
        };
        self.run_item(&place, outbox, active, clocks);
    }

    /// Run one item request as a host command does.
    fn run_item(
        &mut self,
        item: &ItemCommand,
        outbox: &mut Outbox,
        active: bool,
        clocks: Clocks,
    ) -> ItemAnswer {
        let mut ctx = ItemContext {
            world: &mut self.world,
            outbox,
            options: &self.options,
            active,
            now_ms: clocks.session_ms(),
            in_peace: self.gameplay.combat_mode() == CombatMode::NON_COMBAT,
            approach: Some(&mut self.movement),
        };
        let answer = self.inventory.execute(item, &mut ctx);
        self.inventory.observe(&mut ctx);
        self.begin_games(outbox, active, clocks);
        self.select_merged_stacks(outbox, active, clocks);
        answer
    }

    /// Each merge sent selects the stack it joins (a pickup that joins a
    /// carried stack shows that stack and its count, not the one picked
    /// up), here so a session with no window follows it as one with a
    /// window does.
    fn select_merged_stacks(&mut self, outbox: &mut Outbox, active: bool, clocks: Clocks) {
        use crate::inventory::ObjectRef;
        for target in self.inventory.take_merged_into() {
            let select = GameplayCommand::Select(ObjectRef::Guid(target));
            self.command(SessionCommand::Gameplay(select), outbox, active, clocks);
        }
    }

    /// The game boards the item owner was asked to use begin their games
    /// here, so a session with no window joins as one with a window does;
    /// a window then shows the game.
    fn begin_games(&mut self, outbox: &mut Outbox, active: bool, clocks: Clocks) {
        for board in self.inventory.take_begun_games() {
            let teleporting =
                self.transit.is_teleport_active() || self.transit.has_pending_teleport_start();
            let mut ctx = GameplayContext {
                world: &mut self.world,
                outbox: &mut *outbox,
                options: &self.options,
                active,
                clocks,
                body: Some(&mut self.movement),
                teleporting,
                opened_corpses: Some(self.inventory.external_containers()),
            };
            self.gameplay.begin_game(board, &mut ctx);
            self.host_events.push(HostEvent::BeginGame(board));
        }
    }

    /// `/status`: the session's generation, where it is in its life, and
    /// where the character stands.
    #[must_use]
    pub fn status_text(&self) -> String {
        let position = self.movement.controller().map_or_else(
            || "unknown".to_owned(),
            |controller| {
                let at = crate::movement::cell_position_of(controller);
                let o = at.frame.origin;
                format!(
                    "cell=0x{:08X} local=({:.2},{:.2},{:.2})",
                    at.obj_cell_id, o.x, o.y, o.z
                )
            },
        );
        format!(
            "generation={} state={:?} position={position}",
            self.generation.0, self.lifecycle_state
        )
    }

    /// Price and check a spend on the player's numbers as they are now
    /// (`plan` gets the facts it reads); refused outside the world, before
    /// the player's description arrived, or while the server has not
    /// answered the last spend.
    pub(crate) fn plan_advance<T>(
        &self,
        plan: impl FnOnce(
            &crate::character::advancement::AdvanceFacts<'_>,
        ) -> Result<T, crate::character::advancement::Refusal>,
    ) -> Result<T, crate::character::advancement::Refusal> {
        use crate::character::advancement::Refusal;
        let facts = self.advance_facts().ok_or(Refusal::NotInWorld)?;
        if let Some(spend) = &self.unanswered_spend {
            return Err(Refusal::AwaitingAnswer {
                last: spend.name().to_owned(),
            });
        }
        plan(&facts)
    }

    /// `planned` went to the server: no other spend is planned until it is
    /// answered.
    pub(crate) fn spend_sent(&mut self, planned: &crate::character::advancement::Planned) {
        self.unanswered_spend = self
            .advance_facts()
            .map(|facts| crate::character::advancement::UnansweredSpend::new(planned, &facts));
    }

    /// The message just applied may have answered the last spend.
    fn follow_unanswered_spend(&mut self) {
        if let Some(mut spend) = self.unanswered_spend.take()
            && !self
                .advance_facts()
                .is_some_and(|facts| spend.follow(&facts))
        {
            self.unanswered_spend = Some(spend);
        }
    }

    /// The player's numbers and the tables a spend is priced on (`None`
    /// outside the world or before the player's description arrived).
    fn advance_facts(&self) -> Option<crate::character::advancement::AdvanceFacts<'_>> {
        use ac_core::properties::{PropertyInt, PropertyInt64};
        let player = self.world.player()?;
        let guid = self.world.player_guid()?;
        let properties = self.world.item(guid).map(|item| &item.properties);
        let tables = self.gameplay.tables();
        Some(crate::character::advancement::AdvanceFacts {
            player: player.numbers(),
            skill_credits: properties.map_or(0, |p| {
                i64::from(p.get_int(PropertyInt::AVAILABLE_SKILL_CREDITS.0, 0))
            }),
            unassigned_xp: properties.map_or(0, |p| {
                p.int64s
                    .get(&PropertyInt64::AVAILABLE_EXPERIENCE.0)
                    .copied()
                    .unwrap_or(0)
                    .max(0)
                    .cast_unsigned()
            }),
            skills: tables.skills(),
            curves: tables.experience_curves(),
        })
    }

    /// What client commands read about the player now.
    fn player_facts_now(&self) -> PlayerFacts {
        let mut player = player_facts(
            &self.world,
            &self.options,
            self.inventory.vendor().vendor_id() != 0,
            self.window_attached,
        );
        // `/loc` reads the body where the movement owner has it.
        player.current_position = self.movement.controller().map(|controller| {
            let at = crate::movement::cell_position_of(controller);
            let (origin, q) = (at.frame.origin, at.frame.orientation);
            (
                at.obj_cell_id,
                [origin.x, origin.y, origin.z],
                [q.w, q.x, q.y, q.z],
            )
        });
        player
    }

    /// Speak `text` to one object by its id for a plugin: the message and
    /// the path a line to a listener picked in the chat window takes, the
    /// text as it is (no verb read from it, no interceptor asked). Whether
    /// it was sent.
    pub(crate) fn tell_object(
        &mut self,
        guid: u32,
        text: &str,
        outbox: &mut Outbox,
        active: bool,
        wall: i64,
    ) -> bool {
        let player = self.player_facts_now();
        let mut out = Outbound {
            outbox,
            player,
            now_unix_ms: wall,
            active,
            options: &mut self.options,
        };
        let sent = self.communication.tell_object(guid, text, &mut out);
        self.forward();
        sent
    }

    /// Tell the player `name` something, as a typed tell goes, but with the
    /// name and the text as they are: no verb is read from either. Whether
    /// it was sent.
    pub(crate) fn tell_player(
        &mut self,
        name: &str,
        text: &str,
        outbox: &mut Outbox,
        active: bool,
        wall: i64,
    ) -> bool {
        let player = self.player_facts_now();
        let mut out = Outbound {
            outbox,
            player,
            now_unix_ms: wall,
            active,
            options: &mut self.options,
        };
        let sent = self.communication.tell_player(name, text, &mut out);
        self.forward();
        sent
    }

    /// Type one line into the chat box (the chat entry's, or a login
    /// command): the runtime's own verbs first, then the chat box's
    /// routing. A line the plugins' interceptors hold is sent on later with
    /// `origin`'s talk focus. How it was routed.
    fn submit_chat_line(
        &mut self,
        line: &str,
        defaults: Defaults<'_>,
        origin: crate::plugins::LineOrigin,
        outbox: &mut Outbox,
        active: bool,
        clocks: Clocks,
    ) -> crate::communication::SubmitOutcome {
        self.plugin_lines.set_origin(origin);
        let taken = self.runtime_verb(line, outbox, active, clocks);
        self.plugin_lines
            .set_origin(crate::plugins::LineOrigin::Chat);
        if taken {
            self.forward();
            return crate::communication::SubmitOutcome::ClientHandled;
        }
        let player = self.player_facts_now();
        let mut out = Outbound {
            outbox,
            player,
            now_unix_ms: clocks.wall_unix_ms,
            active,
            options: &mut self.options,
        };
        let outcome = self.communication.submit(line, defaults, &mut out);
        self.run_local_requests(outbox, active, clocks);
        self.forward();
        outcome
    }

    /// The chat entry every front end types into: a line sent goes with
    /// the entry's talk focus, is remembered, and clears the draft.
    fn chat_entry_command(
        &mut self,
        command: crate::communication::ChatEntryCommand,
        outbox: &mut Outbox,
        active: bool,
        clocks: Clocks,
    ) {
        use crate::communication::ChatEntryCommand as C;
        let mut entry = std::mem::take(self.communication.chat_entry_mut());
        match command {
            C::Submit(text) => {
                entry.submit(text.as_deref(), |line, defaults| {
                    // The line keeps the entry's talk focus through the
                    // plugins' interceptors (a tell stays a tell).
                    let origin = crate::plugins::LineOrigin::Entry {
                        channel: defaults.channel,
                        tell_target: defaults.tell_target.map(str::to_owned),
                        tell_target_guid: defaults.tell_target_guid,
                    };
                    self.submit_chat_line(line, defaults, origin, outbox, active, clocks)
                });
            }
            C::SetDraft(text) => entry.type_draft(&text),
            C::Compose(text) => {
                entry.compose(&text);
            }
            C::SetChannel(channel) => entry.set_channel(channel),
            C::SetTellTarget { name, guid } => entry.set_tell_target(&name, guid),
            C::RecallPrevious => {
                entry.recall_previous();
            }
            C::RecallNext => {
                entry.recall_next();
            }
            C::ResetRecall => entry.reset_recall(),
            C::Clear => entry.clear(),
        }
        *self.communication.chat_entry_mut() = entry;
    }

    /// The session document's login commands and declared character
    /// options (none by default).
    pub fn install_login_automation(
        &mut self,
        declared_options: &[(u32, bool)],
        login_commands: Vec<String>,
        login_command_delay: Duration,
    ) {
        self.options_seeder = crate::character::OptionsSeeder::new(declared_options);
        self.login_commands =
            crate::communication::LoginCommandSequence::new(login_commands, login_command_delay);
    }

    /// Once a pass: the declared options go onto the character once login
    /// complete is out, and the login commands run once the world is
    /// entered, the server is listening (`listening`: login complete sent
    /// in this generation) and the session's plugins, if it has any, have
    /// heard the arrival and been ticked since (`plugins_arrived`).
    pub fn follow_login(
        &mut self,
        outbox: &mut Outbox,
        in_world: bool,
        listening: bool,
        plugins_arrived: bool,
        clocks: Clocks,
    ) {
        let generation = self.generation;
        if listening && !self.login_complete_seen {
            self.login_complete_seen = true;
            let steps = self.options_seeder.note_login_complete_sent(&self.options);
            self.seed_options(&steps, outbox, in_world, clocks);
        }
        let start = in_world && self.login_commands_started != Some(generation);
        if start {
            self.login_commands_started = Some(generation);
        }
        let commands_heard = listening && plugins_arrived;
        let mut sequence = std::mem::take(&mut self.login_commands);
        let mut failures = Vec::new();
        {
            let now = clocks.session;
            let mut submit = |line: &str| {
                self.submit_chat_line(
                    line,
                    Defaults::default(),
                    crate::plugins::LineOrigin::Chat,
                    outbox,
                    in_world,
                    clocks,
                )
            };
            if start {
                sequence.entered_world(
                    generation,
                    commands_heard,
                    &mut || now,
                    &mut submit,
                    &mut failures,
                );
            } else {
                sequence.tick(
                    generation,
                    commands_heard,
                    &mut || now,
                    &mut submit,
                    &mut failures,
                );
            }
        }
        self.login_commands = sequence;
        for failure in failures {
            self.host_events
                .push(HostEvent::LoginCommandFailed(failure));
        }
    }

    /// Carry out the seeder's steps as the options panel would.
    fn seed_options(
        &mut self,
        steps: &[crate::character::SeedStep],
        outbox: &mut Outbox,
        active: bool,
        clocks: Clocks,
    ) {
        for step in steps {
            match *step {
                crate::character::SeedStep::Set { option, value } => {
                    self.command(
                        SessionCommand::SetCharacterOption { option, value },
                        outbox,
                        active,
                        clocks,
                    );
                }
                crate::character::SeedStep::Save => self.save_options(outbox),
            }
        }
    }

    fn communication_command(
        &mut self,
        command: SessionCommand,
        outbox: &mut Outbox,
        active: bool,
        wall: i64,
    ) -> Option<SessionCommand> {
        let player = self.player_facts_now();
        let mut out = Outbound {
            outbox,
            player,
            now_unix_ms: wall,
            active,
            options: &mut self.options,
        };
        let communication = &mut self.communication;
        let chat = |channel, target_name: Option<String>, text: String| SendChat {
            channel,
            target_name,
            text,
            target_guid: 0,
        };
        match command {
            SessionCommand::Chat(line) => {
                communication.submit(&line, Defaults::default(), &mut out);
            }
            SessionCommand::ChatInput {
                text,
                channel,
                tell_target,
                tell_target_guid,
            } => {
                let defaults = Defaults {
                    channel,
                    tell_target: tell_target.as_deref(),
                    tell_target_guid,
                };
                communication.submit(&text, defaults, &mut out);
            }
            SessionCommand::Say(text) => {
                communication.send_chat(chat(ChatChannelKind::Say, None, text), &mut out);
            }
            SessionCommand::Tell { target, text } => {
                communication.send_chat(chat(ChatChannelKind::Tell, Some(target), text), &mut out);
            }
            SessionCommand::Reply(text) => {
                communication.submit(&format!("/r {text}"), Defaults::default(), &mut out);
            }
            SessionCommand::Emote(text) => {
                communication.execute(ClientCommandId::Emote, &text, &mut out);
            }
            SessionCommand::Recall(recall) => {
                let id = match recall {
                    Recall::Lifestone => ClientCommandId::LifestoneRecall,
                    Recall::Marketplace => ClientCommandId::MarketplaceRecall,
                    Recall::House => ClientCommandId::HouseRecall,
                    Recall::Mansion => ClientCommandId::MansionRecall,
                    Recall::AllegianceHometown => ClientCommandId::AllegianceHometown,
                };
                communication.execute(id, "", &mut out);
            }
            SessionCommand::Channel { channel, text } => {
                communication.send_chat(chat(channel, None, text), &mut out);
            }
            SessionCommand::AddFriend(name) => {
                communication.execute(ClientCommandId::FriendsAdd, &name, &mut out);
            }
            SessionCommand::RemoveFriend(name) => {
                communication.execute(ClientCommandId::FriendsRemove, &name, &mut out);
            }
            SessionCommand::Squelch { add, name, account } => {
                let id = if add {
                    ClientCommandId::Squelch
                } else {
                    ClientCommandId::Unsquelch
                };
                let arguments = if account {
                    format!("-account {name}")
                } else {
                    name
                };
                communication.execute(id, &arguments, &mut out);
            }
            SessionCommand::AbandonContract(id) => communication.abandon_contract(id, &mut out),
            SessionCommand::SetCharacterOption { option, value } => {
                communication.set_character_option(option, value, &mut out);
            }
            SessionCommand::AnswerConfirmation {
                confirmation,
                accepted,
            } => communication.answer_confirmation(confirmation, accepted, &mut out),
            SessionCommand::AnswerOpenConfirmation { accepted } => {
                if let Some(confirmation) = communication.open_confirmation() {
                    communication.answer_confirmation(confirmation, accepted, &mut out);
                }
            }
            other => return Some(other),
        }
        self.forward();
        None
    }

    /// Carry out the work client commands handed to other owners
    /// (`/fillcomps`).
    fn run_local_requests(&mut self, outbox: &mut Outbox, active: bool, clocks: Clocks) {
        for request in self.communication.take_local_requests() {
            match request {
                LocalRequest::ConfirmedUse(object) => {
                    let mut ctx = ItemContext {
                        world: &mut self.world,
                        outbox,
                        options: &self.options,
                        active,
                        now_ms: clocks.session_ms(),
                        in_peace: self.gameplay.combat_mode() == CombatMode::NON_COMBAT,
                        approach: None,
                    };
                    self.inventory.execute_confirmed_use(object, &mut ctx);
                }
                LocalRequest::ConfirmedManaStoneDrain { stone, target } => {
                    let mut ctx = ItemContext {
                        world: &mut self.world,
                        outbox,
                        options: &self.options,
                        active,
                        now_ms: clocks.session_ms(),
                        in_peace: self.gameplay.combat_mode() == CombatMode::NON_COMBAT,
                        approach: None,
                    };
                    self.inventory
                        .execute_confirmed_mana_stone_drain(stone, target, &mut ctx);
                }
                LocalRequest::ClearDesiredComponents => {
                    let teleporting = self.transit.is_teleport_active()
                        || self.transit.has_pending_teleport_start();
                    let mut ctx = GameplayContext {
                        world: &mut self.world,
                        outbox,
                        options: &self.options,
                        active,
                        clocks,
                        body: Some(&mut self.movement),
                        teleporting,
                        opened_corpses: Some(self.inventory.external_containers()),
                    };
                    self.gameplay
                        .execute(GameplayCommand::ClearDesiredComponents, &mut ctx);
                }
                LocalRequest::FillComponents {
                    category,
                    maximum_price,
                } => {
                    let tables = Arc::clone(self.gameplay.tables());
                    let mut ctx = ItemContext {
                        world: &mut self.world,
                        outbox,
                        options: &self.options,
                        active,
                        now_ms: clocks.session_ms(),
                        in_peace: self.gameplay.combat_mode() == CombatMode::NON_COMBAT,
                        approach: None,
                    };
                    self.inventory.fill_components(
                        category,
                        maximum_price,
                        |wcid| tables.component_description(wcid),
                        &mut ctx,
                    );
                }
            }
        }
        self.forward();
    }

    /// The character stands on the ground (`Some(false)`: in the air);
    /// `None` without a moving character (OpenAC's `IsGrounded` binding:
    /// not in player mode).
    #[must_use]
    pub fn player_grounded(&self) -> Option<bool> {
        self.movement.controller().map(|c| !c.is_airborne())
    }

    /// Whether the player is within use range of `guid` (the open outside
    /// container's window closes when not): both bodies measured as upright
    /// cylinders against the object's use radius. Without a place for
    /// either, or an object that named no use radius, the server decides
    /// (in range).
    #[must_use]
    pub fn within_use_range(&self, guid: u32) -> bool {
        use crate::inventory::shop::global_position;
        use ac_physics::object_range::{RangeBody, objects_in_range};
        let radius = self.inventory.use_radius(guid);
        if radius <= 0.0 {
            return true;
        }
        let body = |guid: u32| {
            let position = self.world.object(guid)?.position()?;
            // A shape not to hand measures as a point.
            let (radius, height) = self
                .movement
                .body_shape(&self.world, guid)
                .unwrap_or((0.0, 0.0));
            Some(RangeBody {
                position: global_position(position),
                radius,
                height,
            })
        };
        let (Some(player), Some(target)) = (self.world.player_guid().and_then(body), body(guid))
        else {
            return true;
        };
        objects_in_range(player, target, f64::from(radius), true, false)
    }

    /// Once a frame: the open vendor's window closes when the player is out
    /// of its use range (or the vendor left the world).
    fn enforce_vendor_range(&mut self, outbox: &mut Outbox, active: bool, clocks: Clocks) {
        use crate::inventory::shop::{global_position, vendor_stays_open};
        use ac_physics::object_range::RangeBody;
        let vendor = self.inventory.vendor().vendor_id();
        if vendor == 0 {
            return;
        }
        let body = |guid: u32| {
            let position = self.world.object(guid)?.position()?;
            // A shape not to hand measures as a point.
            let (radius, height) = self
                .movement
                .body_shape(&self.world, guid)
                .unwrap_or((0.0, 0.0));
            Some(RangeBody {
                position: global_position(position),
                radius,
                height,
            })
        };
        let player = self.world.player_guid().and_then(body);
        if vendor_stays_open(player, body(vendor), self.inventory.vendor_use_radius()) {
            return;
        }
        let mut ctx = ItemContext {
            world: &mut self.world,
            outbox,
            options: &self.options,
            active,
            now_ms: clocks.session_ms(),
            in_peace: self.gameplay.combat_mode() == CombatMode::NON_COMBAT,
            approach: None,
        };
        self.inventory.close_vendor(&mut ctx);
    }

    /// Once a frame: the open outside container (a corpse, a chest) closes
    /// when its object is not in the world.
    fn enforce_open_container_object(&mut self, outbox: &mut Outbox, active: bool, clocks: Clocks) {
        if self.inventory.external_containers().current_container_id() == 0 {
            return;
        }
        let mut ctx = ItemContext {
            world: &mut self.world,
            outbox,
            options: &self.options,
            active,
            now_ms: clocks.session_ms(),
            in_peace: self.gameplay.combat_mode() == CombatMode::NON_COMBAT,
            approach: None,
        };
        self.inventory
            .close_external_container_without_object(&mut ctx);
    }

    /// Once a frame: the slumlord window closes when the player is more
    /// than its fixed reach from the slumlord (measured as the vendor's
    /// is), or the slumlord left the world.
    fn enforce_house_purchase_range(&mut self) {
        use crate::inventory::house_purchase::stays_open;
        use crate::inventory::shop::global_position;
        use ac_physics::object_range::RangeBody;
        let slumlord = self.inventory.house_purchase().slumlord();
        if slumlord == 0 {
            return;
        }
        let body = |guid: u32| {
            let position = self.world.object(guid)?.position()?;
            // A shape not to hand measures as a point.
            let (radius, height) = self
                .movement
                .body_shape(&self.world, guid)
                .unwrap_or((0.0, 0.0));
            Some(RangeBody {
                position: global_position(position),
                radius,
                height,
            })
        };
        let player = self.world.player_guid().and_then(body);
        if !stays_open(player, body(slumlord)) {
            self.inventory.close_house_purchase();
        }
    }

    /// Move what the owners produced into the host events: chat lines and
    /// overlay text from communication, the inventory's notices (worded by
    /// communication, as the client routes them) and its events.
    /// The portal snapshot, when it changed since it was last told.
    fn publish_portal(&mut self) {
        let portal = self.transit.snapshot();
        if portal != self.last_portal {
            self.last_portal = portal;
            self.host_events.push(HostEvent::Portal(portal));
        }
    }

    fn forward(&mut self) {
        self.follow_sent_positions();
        self.follow_destruction_queue();
        // A pose in speech plays on the body; a refusal is silent.
        for motion in self.communication.take_pose_motions() {
            self.movement.execute_motion(motion, &self.world);
        }
        self.publish_portal();
        let logout = self.transit.logout_stage();
        if logout != self.last_logout {
            self.last_logout = logout;
            self.host_events.push(HostEvent::Logout(logout));
        }
        let now = self.wall_unix_ms;
        for text in self.movement.drain_interface_text() {
            self.communication.show_interface_text(now, &text);
        }
        for line in self.movement.take_own_notes() {
            self.host_events.push(HostEvent::Diagnostic(line));
        }
        for notice in self.inventory.drain_notices() {
            match notice {
                Notice::Interface(text) => self.communication.show_interface_text(now, &text),
                Notice::WeenieError(code) => self.communication.show_weenie_error_code(now, code),
                Notice::Text(text, class) => self.communication.show_text(now, &text, class),
                Notice::Confirm(question) => self.communication.ask(question),
            }
        }
        for notice in self.gameplay.drain_notices() {
            match notice {
                GameplayNotice::Text(text, class) => {
                    self.communication.show_text(now, &text, class)
                }
                GameplayNotice::WeenieError(code) => {
                    self.communication.show_weenie_error_code(now, code);
                }
                GameplayNotice::Combat(combat) => {
                    self.communication.show_combat_notice(now, &combat)
                }
                GameplayNotice::CombatLine(text, kind) => {
                    self.communication.show_combat_line(now, &text, kind);
                }
            }
        }
        for event in self.inventory.drain_events() {
            self.host_events.push(match event {
                InventoryEvent::Appraisal(view) => HostEvent::Appraisal(view),
                InventoryEvent::Vendor(view) => HostEvent::Vendor(view),
                InventoryEvent::Trade(view) => HostEvent::Trade(view),
                InventoryEvent::Refused(text) => HostEvent::CommandRefused(text),
                InventoryEvent::ItemMana(change) => HostEvent::ItemMana(change),
                InventoryEvent::OpenSalvage(tool) => HostEvent::OpenSalvage(tool),
                InventoryEvent::OpenContainedContainer(pack) => {
                    HostEvent::OpenContainedContainer(pack)
                }
            });
        }
        for event in self.movement.drain_events() {
            self.host_events.push(HostEvent::Movement(event));
        }
        for line in self.navigation.drain_replies() {
            // Chat rather than an on-screen notice, so a walk report and its
            // narration can be read back and copied.
            self.communication
                .show_text(now, &line, ac_core::chat::LogTextType::Default);
        }
        for event in self.communication.drain_events() {
            self.host_events.push(match event {
                CommunicationEvent::Line(line) => HostEvent::Chat(line),
                CommunicationEvent::InterfaceText(text) => HostEvent::InterfaceText(text),
                CommunicationEvent::StatusNotice { sequence, text } => {
                    HostEvent::StatusNotice { sequence, text }
                }
                CommunicationEvent::Confirmation(question) => HostEvent::Confirmation(question),
            });
        }
        for event in self.navigation.drain_events() {
            self.host_events.push(HostEvent::Navigation(event));
        }
        for event in self.gameplay.drain_events() {
            self.host_events.push(match event {
                GameplayEvent::Refused(text) => HostEvent::CommandRefused(text),
                other => HostEvent::Gameplay(Box::new(other)),
            });
        }
    }
}

/// Whether `item` uses something or picks it up: the use that was under way
/// is no longer what moves the character.
fn begins_a_use(item: &ItemCommand) -> bool {
    use ItemCommand as I;
    matches!(
        item,
        I::Use(_)
            | I::UseWorldObject(_)
            | I::UseOn { .. }
            | I::UseSelected
            | I::OfferTarget(_)
            | I::PickUp(_)
            | I::PickUpSelected
            | I::PlaceInPack(_)
            | I::PlaceSelectedInPack
            | I::PickUpToMainPack(_)
            | I::DropInto { pickup: true, .. }
    )
}

/// Whether `movement` moves the character, or stops it.
fn moves_the_character(movement: &MovementCommand) -> bool {
    match movement {
        // A window says so as well when none is held.
        MovementCommand::Keys(keys) => {
            let pace = crate::movement::MovementKeys {
                walk: keys.walk,
                ..crate::movement::MovementKeys::default()
            };
            *keys != pace
        }
        MovementCommand::Stop
        | MovementCommand::StopMoves
        | MovementCommand::ToggleRunLock
        | MovementCommand::Posture(_)
        | MovementCommand::Move(_)
        | MovementCommand::Jump { .. }
        | MovementCommand::TurnToHeading(_) => true,
        _ => false,
    }
}

/// `/status` or `@status` (any case, arguments ignored): the client's own
/// verb, answered on every host.
fn is_status_verb(line: &str) -> bool {
    let line = line.trim();
    let Some(rest) = line.strip_prefix('/').or_else(|| line.strip_prefix('@')) else {
        return false;
    };
    let verb = rest.split([' ', '\t']).next().unwrap_or("");
    verb.eq_ignore_ascii_case("status")
}

/// What navigation reads and moves for one call.
#[allow(clippy::too_many_arguments)]
fn navigation_context<'a>(
    world: &'a World,
    movement: &'a mut Movement,
    inventory: &'a mut Inventory,
    gameplay: &Gameplay,
    transit: &WorldTransit,
    outbox: &'a mut Outbox,
    in_world: bool,
    clocks: Clocks,
) -> NavigationContext<'a> {
    let portal = transit.snapshot();
    let attack = gameplay.attack();
    NavigationContext {
        world,
        movement,
        inventory,
        outbox,
        in_world,
        in_portal_space: portal.kind != crate::world::transit::PortalKind::None
            && !portal.completed
            && !portal.cancelled,
        attacking: attack.attack_request_in_progress()
            || attack.attack_server_response_pending()
            || attack.repeat_attack_in_progress(),
        selected: gameplay.selection().selected(),
        now: clocks.session,
        wall_unix_ms: clocks.wall_unix_ms,
    }
}

/// What the communication owner reads about the player: from the world,
/// and the chat-room membership from the live option words.
fn player_facts(
    world: &World,
    options: &CharacterOptions,
    has_open_vendor: bool,
    has_window: bool,
) -> PlayerFacts {
    let guid = world.player_guid().unwrap_or(0);
    let item = world.item(guid);
    let heritage = world
        .player()
        .map(|p| p.numbers().int_property(PropertyInt::HERITAGE_GROUP));
    PlayerFacts {
        guid,
        public_weenie_bitfield: item
            .and_then(|i| i.public_weenie_bitfield)
            .map(|flags| flags.bits()),
        is_away: item.is_some_and(|i| i.properties.get_bool(PropertyBool::AFK.0, false)),
        membership: Membership {
            options1: options.options1(),
            options2: options.options2(),
            // Heritage groups 12 and 13 are the Olthoi.
            is_olthoi: matches!(heritage, Some(12 | 13)),
        },
        last_outside_corpse_cell: crate::gameplay::last_outside_corpse_cell(world),
        has_open_vendor,
        current_position: None,
        // Gender 1 is male.
        male: world
            .player()
            .is_some_and(|p| p.numbers().int_property(PropertyInt::GENDER) == 1),
        has_window,
    }
}

/// Every known object with its place and distance from the player, nearest
/// first; objects not placed in the world come last.
fn list_objects(world: &World) -> Vec<ObjectSummary> {
    let player = world
        .player_guid()
        .and_then(|guid| world.object(guid))
        .and_then(|o| o.position().copied());
    let mut list: Vec<ObjectSummary> = world
        .objects()
        .map(|o| {
            let position = o.position();
            ObjectSummary {
                guid: o.guid(),
                local_id: o.key().local_id,
                name: world.name(o.guid()).map(str::to_owned),
                cell_id: position.map(|p| p.cell_id),
                origin: position.map(|p| [p.origin.x, p.origin.y, p.origin.z]),
                distance: position.zip(player).map(|(p, me)| distance(p, &me)),
                parent: o.parent().map(|p| p.guid),
                monarch: world
                    .item(o.guid())
                    .and_then(ac_core::items::ClientObject::monarch_id),
            }
        })
        .collect();
    list.sort_by(|a, b| {
        a.distance
            .unwrap_or(f32::INFINITY)
            .total_cmp(&b.distance.unwrap_or(f32::INFINITY))
            .then(a.guid.cmp(&b.guid))
    });
    list
}

#[cfg(test)]
mod tests {
    //! The owners wired together: a command reaches its owner and what it
    //! produces comes back as host events. Option behaviour follows OpenAC
    //! `RuntimeClientCommandBindings` (local write, then the single-option
    //! request) and `GameRuntime.FlushCharacterOptions`.

    use super::*;
    use crate::inventory::{ItemCommand, ObjectRef};
    use ac_proto::social::build_set_single_character_option;

    const CLOCKS: Clocks = Clocks {
        wall_unix_ms: 1_790_000_000_000,
        session: Duration::from_secs(30),
    };

    fn state() -> (SessionState, Outbox) {
        (
            SessionState::new(CommunicationPaths::default()),
            Outbox::new(),
        )
    }

    fn bodies(outbox: &mut Outbox) -> Vec<Vec<u8>> {
        outbox.drain().map(|o| o.body).collect()
    }

    #[test]
    fn closing_a_container_is_a_plain_use_of_it_and_an_unknown_one_is_in_range() {
        // OpenAC `ExternalContainerController.RequestClose` (its `sendUse`)
        // and `WorldSelectionQuery.IsWithinExternalContainerUseRange` (no
        // use radius or place: the server decides).
        let (mut state, mut outbox) = state();
        assert!(state.within_use_range(0x7000_0001));
        state.command(
            SessionCommand::Item(ItemCommand::CloseContainer(ObjectRef::Guid(0x7000_0001))),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::inventory::build_use(1, 0x7000_0001)]
        );
        let facts = crate::session::interface::InterfaceState::of(&state, true);
        assert_eq!(facts.external_container, 0);
        assert!(facts.external_container_in_range);
    }

    #[test]
    fn the_frame_closes_an_open_container_that_has_no_object() {
        // The session's once-a-frame step runs the check on every host,
        // with or without a window: a container opened by a contents list
        // that arrived after its object left closes, and nothing is sent.
        const CORPSE: u32 = 0x8000_D171;
        let (mut state, mut outbox) = state();
        let external = state.inventory.external_containers_mut();
        external.request_open(CORPSE, true);
        assert!(external.apply_view_contents(CORPSE).is_some());
        state.advance_movement(&mut outbox, true, CLOCKS);
        assert_eq!(
            state.inventory.external_containers().current_container_id(),
            0
        );
        assert!(bodies(&mut outbox).is_empty());
    }

    #[test]
    fn leave_turns_a_listen_option_off_and_saves_it_at_once() {
        let (mut state, mut outbox) = state();
        assert!(state.options.get(option_id::LISTEN_TO_GENERAL_CHAT));
        let rest = state.command(
            SessionCommand::Chat("/leave general".into()),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(rest.is_none());
        assert!(!state.options.get(option_id::LISTEN_TO_GENERAL_CHAT));
        assert_eq!(
            bodies(&mut outbox),
            [build_set_single_character_option(
                1,
                option_id::LISTEN_TO_GENERAL_CHAT,
                false
            )]
        );
    }

    #[test]
    fn a_batched_option_waits_for_the_seed_and_the_save() {
        let (mut state, mut outbox) = state();
        state.command(
            SessionCommand::SetCharacterOption {
                option: option_id::DISPLAY_TIME_STAMPS,
                value: true,
            },
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(state.options.is_dirty());
        // Not seeded by a description yet: nothing goes out.
        state.command(
            SessionCommand::SaveCharacterOptions,
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(outbox.is_empty());
        let seeded = (state.options.options1(), state.options.options2());
        state.options.replace(seeded.0, seeded.1, true);
        state.command(
            SessionCommand::SetCharacterOption {
                option: option_id::DISPLAY_TIME_STAMPS,
                value: false,
            },
            &mut outbox,
            true,
            CLOCKS,
        );
        state.command(
            SessionCommand::SaveCharacterOptions,
            &mut outbox,
            true,
            CLOCKS,
        );
        assert_eq!(bodies(&mut outbox), [state.options.build_block(1)]);
        assert!(!state.options.is_dirty());
    }

    #[test]
    fn declared_options_go_on_once_login_complete_is_out_and_the_options_are_in() {
        // OpenAC RuntimeCharacterOptionsSeeder wired as HeadlessSessionHost
        // does (NoteLoginCompleteSent, NoteOptionsSeeded from the
        // description), the steps through the options commands
        // (HeadlessCharacterOptionsSeederWiringTests).
        let (mut state, mut outbox) = state();
        state.install_login_automation(
            &[
                (option_id::IGNORE_TRADE_REQUESTS, true),
                (option_id::AUTO_REPEAT_ATTACK, false),
            ],
            Vec::new(),
            Duration::ZERO,
        );
        // Login complete before the server's options: nothing yet.
        state.follow_login(&mut outbox, true, true, true, CLOCKS);
        assert!(outbox.is_empty());
        // The description says auto-repeat is on and trades are allowed.
        let mut description = crate::world::tests::empty_description();
        description.options1 = crate::character::option(option_id::AUTO_REPEAT_ATTACK)
            .unwrap()
            .mask;
        // Applied as `SessionState::apply` applies the parsed description.
        state.world.apply_player_description(&description);
        state.options.apply_player_description(&description);
        let steps = state.options_seeder.note_options_seeded(&state.options);
        state.seed_options(&steps, &mut outbox, true, CLOCKS);
        let sent = bodies(&mut outbox);
        assert_eq!(
            sent[0],
            build_set_single_character_option(1, option_id::AUTO_REPEAT_ATTACK, false)
        );
        assert_eq!(sent[1], state.options.build_block(2));
        assert_eq!(sent.len(), 2);
        assert!(state.options.get(option_id::IGNORE_TRADE_REQUESTS));
        // A second notice finds nothing to change.
        let steps = state.options_seeder.note_options_seeded(&state.options);
        assert!(steps.is_empty());
    }

    #[test]
    fn login_commands_wait_for_the_server_then_run_a_delay_apart() {
        // OpenAC LiveSessionHost (EnteredWorld when the character enters,
        // Tick each pass, listening once login complete is out) over
        // LoginCommandSequence; a line the chat box cannot route is a
        // loginCommandFailed status, not the end of the list.
        let (mut state, mut outbox) = state();
        state.install_login_automation(
            &[],
            vec!["hello".into(), "/".into(), "/day".into()],
            Duration::from_millis(500),
        );
        state.follow_login(&mut outbox, true, false, true, CLOCKS);
        assert!(outbox.is_empty());
        state.follow_login(&mut outbox, true, true, true, CLOCKS);
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::chat::build_talk(1, "hello").unwrap()]
        );
        let later = |ms| Clocks {
            session: CLOCKS.session + Duration::from_millis(ms),
            ..CLOCKS
        };
        state.follow_login(&mut outbox, true, true, true, later(499));
        assert!(
            !state
                .drain_host_events()
                .iter()
                .any(|e| matches!(e, HostEvent::LoginCommandFailed(_)))
        );
        state.follow_login(&mut outbox, true, true, true, later(500));
        let events = state.drain_host_events();
        assert!(events.iter().any(|e| matches!(
            e,
            HostEvent::LoginCommandFailed(f) if f.command_index == 1 && f.command == "/"
        )));
        state.follow_login(&mut outbox, true, true, true, later(1000));
        assert!(state.options.get(option_id::PERSISTENT_AT_DAY));
        // A new generation runs the list again.
        state.end_generation(CLOCKS.wall_unix_ms);
        state.generation = state.generation.next();
        state.follow_login(&mut outbox, true, true, true, later(2000));
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::chat::build_talk(2, "hello").unwrap()]
        );
    }

    #[test]
    fn login_commands_wait_for_the_plugins_first_tick_in_the_world() {
        // The plugins arrive when the server listens, so
        // the commands also wait until they heard the arrival and were
        // ticked once (OpenAC's arrive a round trip before the commands).
        // The first command then goes at once, the next a delay after it.
        let (mut state, mut outbox) = state();
        state.install_login_automation(
            &[],
            vec!["hello".into(), "again".into()],
            Duration::from_millis(500),
        );
        state.follow_login(&mut outbox, true, true, false, CLOCKS);
        assert!(outbox.is_empty());
        let later = |ms| Clocks {
            session: CLOCKS.session + Duration::from_millis(ms),
            ..CLOCKS
        };
        state.follow_login(&mut outbox, true, true, false, later(600));
        assert!(outbox.is_empty());
        state.follow_login(&mut outbox, true, true, true, later(616));
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::chat::build_talk(1, "hello").unwrap()]
        );
        state.follow_login(&mut outbox, true, true, true, later(1115));
        assert!(outbox.is_empty());
        state.follow_login(&mut outbox, true, true, true, later(1116));
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::chat::build_talk(2, "again").unwrap()]
        );
    }

    #[test]
    fn a_line_typed_into_the_chat_entry_goes_where_the_entry_is_aimed() {
        // OpenAC HeadlessConsoleTests.APlainLineGoesToTheChannelTheChatEntryIsAimedAt,
        // APlainLineGoesToTheListenerTheChatEntryIsAimedAt,
        // ALineTypedAtTheConsoleIsRememberedForRecall and
        // ANullLineSendsTheDraftAPluginStaged, over RuntimeChatEntryOwner.
        use crate::communication::ChatEntryCommand as E;
        let (mut state, mut outbox) = state();
        let entry = |state: &mut SessionState, outbox: &mut Outbox, command| {
            state.command(SessionCommand::ChatEntry(command), outbox, true, CLOCKS);
        };
        entry(&mut state, &mut outbox, E::Submit(Some("hello".into())));
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::chat::build_talk(1, "hello").unwrap()]
        );
        entry(
            &mut state,
            &mut outbox,
            E::SetTellTarget {
                name: "Bob".into(),
                guid: 0,
            },
        );
        entry(&mut state, &mut outbox, E::Submit(Some("meet me".into())));
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::chat::build_tell(2, "Bob", "meet me").unwrap()]
        );
        // Remembered for recall, newest first.
        entry(&mut state, &mut outbox, E::RecallPrevious);
        assert_eq!(state.communication.chat_entry().draft(), "meet me");
        entry(&mut state, &mut outbox, E::Clear);
        // A staged draft goes out on an empty Enter.
        entry(&mut state, &mut outbox, E::SetChannel(ChatChannelKind::Say));
        entry(&mut state, &mut outbox, E::Compose("staged".into()));
        entry(&mut state, &mut outbox, E::Submit(None));
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::chat::build_talk(3, "staged").unwrap()]
        );
        assert_eq!(state.communication.chat_entry().draft(), "");
    }

    #[test]
    fn the_status_box_stays_bounded_with_nothing_draining_it() {
        // As in OpenAC: with no console or window the status box
        // still keeps at most four lines, a repeat folded into the newest.
        let (mut state, mut outbox) = state();
        for index in 0..50 {
            state.command(
                SessionCommand::ShowInterfaceText(format!("notice {index}")),
                &mut outbox,
                true,
                CLOCKS,
            );
            state.command(
                SessionCommand::ShowInterfaceText(format!("notice {index}")),
                &mut outbox,
                true,
                CLOCKS,
            );
            state.tick(&mut outbox, true, CLOCKS);
        }
        let shown = state.communication.spew_box().visible();
        assert_eq!(
            shown.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
            ["notice 49", "notice 48", "notice 47", "notice 46"]
        );
    }

    #[test]
    fn a_windows_interface_text_goes_where_its_text_class_goes() {
        // OpenAC `InteractionRetainedUiComposition`: the options window's
        // `DisplaySystemMessage` is `Communication.AddText(text,
        // ClientLocal)` (the status box), its mouse-turning macro lines
        // `AddText(text, Magic)` (the chat log, where plugins hear them).
        use ac_core::chat::LogTextType;
        let (mut state, mut outbox) = state();
        state.command(
            SessionCommand::ShowText {
                text: "Screenshot saved to here".into(),
                log_text_type: LogTextType::ClientLocal,
            },
            &mut outbox,
            true,
            CLOCKS,
        );
        state.command(
            SessionCommand::ShowText {
                text: "Mouse turning is on.".into(),
                log_text_type: LogTextType::Magic,
            },
            &mut outbox,
            true,
            CLOCKS,
        );
        state.tick(&mut outbox, true, CLOCKS);
        let shown = state.communication.spew_box().visible();
        assert_eq!(
            shown.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
            ["Screenshot saved to here"]
        );
        let lines = state.communication.transcript_lines();
        assert!(
            lines.iter().any(|l| l.text == "Mouse turning is on."
                && l.log_text_type == LogTextType::Magic.as_u32()),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|l| l.text == "Screenshot saved to here"));
    }

    #[test]
    fn status_names_the_generation_the_life_and_the_place() {
        // OpenAC RuntimeStatusCommandTests: /status is the client's own verb
        // on every host, answered in the chat with RuntimeSessionStatusText.
        let (mut state, mut outbox) = state();
        for (line, seconds) in [("/status", 0), ("@STATUS now", 2)] {
            // Two seconds apart: the chat folds a repeated system line.
            let clocks = Clocks {
                wall_unix_ms: CLOCKS.wall_unix_ms + seconds * 1000,
                ..CLOCKS
            };
            state.command(SessionCommand::Chat(line.into()), &mut outbox, true, clocks);
        }
        let lines: Vec<String> = state
            .drain_host_events()
            .into_iter()
            .filter_map(|e| match e {
                HostEvent::Chat(line) => Some(line.text),
                _ => None,
            })
            .collect();
        assert_eq!(
            lines,
            [
                "generation=0 state=Stopped position=unknown",
                "generation=0 state=Stopped position=unknown"
            ]
        );
        assert!(outbox.is_empty());
        assert!(!is_status_verb("/statusx"));
        assert!(!is_status_verb("status"));
    }

    #[test]
    fn remoteac_goes_to_the_host_and_never_to_the_server_the_chat_or_the_history() {
        use crate::communication::ChatEntryCommand;
        use crate::communication::remote_command::RemoteCommand;
        let (mut state, mut outbox) = state();
        let typed =
            |line: &str| SessionCommand::ChatEntry(ChatEntryCommand::Submit(Some(line.to_owned())));
        state.command(typed("/remoteac status"), &mut outbox, true, CLOCKS);
        state.command(typed("/remoteac secret hunter2"), &mut outbox, true, CLOCKS);
        state.command(
            SessionCommand::Chat("@remoteac url \"wss://relay.example/ws\"".into()),
            &mut outbox,
            true,
            CLOCKS,
        );
        state.command(typed("/remoteac hunter2"), &mut outbox, true, CLOCKS);
        assert!(outbox.is_empty(), "nothing goes to the server");
        let events = state.drain_host_events();
        let requests: Vec<&RemoteCommand> = events
            .iter()
            .filter_map(|e| match e {
                HostEvent::RemoteCommand(c) => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(requests.len(), 3, "{events:?}");
        assert_eq!(requests[0], &RemoteCommand::Status);
        assert!(matches!(requests[1], RemoteCommand::Secret(s) if s.reveal() == "hunter2"));
        assert_eq!(
            requests[2],
            &RemoteCommand::Url("wss://relay.example/ws".into())
        );
        // The mistyped line is answered with the help, which repeats nothing
        // of it; no event shows the token, not even in its debug form.
        let shown = format!("{events:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("/remoteac status"), "{shown}");
        let entry = state.communication.chat_entry_mut();
        assert_eq!(entry.count(), 1, "only /remoteac status is recalled");
        assert_eq!(entry.recall_previous().as_deref(), Some("/remoteac status"));
    }

    #[test]
    fn the_timestamp_option_reaches_the_chat_lines() {
        let (mut state, mut outbox) = state();
        state
            .communication
            .set_time_zone(crate::local_time::LocalZone::fixed(0));
        state.options.set_bit(option_id::DISPLAY_TIME_STAMPS, true);
        state.tick(&mut outbox, true, CLOCKS);
        state.command(
            SessionCommand::Chat("/day".into()),
            &mut outbox,
            true,
            CLOCKS,
        );
        let lines: Vec<String> = state
            .drain_host_events()
            .into_iter()
            .filter_map(|e| match e {
                HostEvent::Chat(line) => Some(line.text),
                _ => None,
            })
            .collect();
        let prefix = ac_core::chat::format_timestamp_prefix(CLOCKS.wall_unix_ms, 0);
        assert_eq!(lines, [format!("{prefix}Let there be light!")]);
    }

    #[test]
    fn the_language_filter_option_censors_with_the_tables_patterns() {
        // OpenAC ChatLog.FilterLanguageSource (the FilterLanguage option)
        // and FilterLanguagePatterns (the taboo table's chat audience,
        // InteractionRetainedUiComposition.LoadFilterLanguagePatterns).
        use crate::gameplay::{ChatTaboo, GameTables};
        let (mut state, mut outbox) = state();
        state.install_tables(
            Arc::new(
                GameTables::empty().with_chat_taboo(ChatTaboo::Patterns(vec!["zork*".to_owned()])),
            ),
            "testaccount",
        );
        let speech = |text: &str| {
            Inbound::HearSpeech(ac_proto::chat::HearSpeech {
                text: text.to_owned(),
                sender_name: "Alice".to_owned(),
                sender_guid: 0x5000_00AA,
                range: None,
                chat_type: 2,
            })
        };
        let heard = |state: &mut SessionState| -> Vec<String> {
            state
                .drain_host_events()
                .into_iter()
                .filter_map(|e| match e {
                    HostEvent::Chat(line) => Some(line.text),
                    _ => None,
                })
                .collect()
        };
        state.apply(&speech("a zorky b"), &mut outbox, true, CLOCKS);
        assert!(heard(&mut state)[0].contains("a zorky b"));
        state.options.set_bit(option_id::FILTER_LANGUAGE, true);
        state.tick(&mut outbox, true, CLOCKS);
        state.apply(&speech("a zorky b"), &mut outbox, true, CLOCKS);
        let lines = heard(&mut state);
        assert!(lines[0].contains("a **** b"), "{lines:?}");
    }

    #[test]
    fn a_pose_in_speech_reaches_the_body_and_the_transcript() {
        // OpenAC `RuntimeChatCommandBindings`: the tables' poses resolve the
        // word, the motion goes to the movement owner (no body here, so it
        // is refused silently) and the speaker's line is printed.
        use crate::communication::{ChatPose, ChatPoseCatalog};
        use crate::gameplay::GameTables;
        let (mut state, mut outbox) = state();
        let poses = ChatPoseCatalog::of([(
            "wave".to_owned(),
            ChatPose {
                motion_command: ac_motion::motion_command::WAVE,
                self_text: "wave.".to_owned(),
                others_text: "waves %p hand.".to_owned(),
            },
        )]);
        state.install_tables(
            Arc::new(GameTables::empty().with_chat_poses(poses)),
            "testaccount",
        );
        state.command(
            SessionCommand::Say("hello *wave*".to_owned()),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(state.communication.take_pose_motions().is_empty());
        let lines: Vec<String> = state
            .drain_host_events()
            .into_iter()
            .filter_map(|e| match e {
                HostEvent::Chat(line) => Some(line.text),
                _ => None,
            })
            .collect();
        assert!(lines.iter().any(|l| l.contains("You wave.")), "{lines:?}");
    }

    #[test]
    fn item_commands_answer_through_host_events() {
        let (mut state, mut outbox) = state();
        state.command(
            SessionCommand::Item(ItemCommand::Use(ObjectRef::Name("nobody".into()))),
            &mut outbox,
            true,
            CLOCKS,
        );
        state.command(SessionCommand::ListInventory, &mut outbox, true, CLOCKS);
        state.command(
            SessionCommand::ShowCharacterOptions,
            &mut outbox,
            true,
            CLOCKS,
        );
        let events = state.drain_host_events();
        assert!(events.contains(&HostEvent::CommandRefused(
            "Nothing called \"nobody\" is known.".into()
        )));
        assert!(events.contains(&HostEvent::Inventory(
            crate::inventory::InventoryView::default()
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            HostEvent::CharacterOptions(values) if values.len() == 53
        )));
    }

    #[test]
    fn a_block_save_repeats_the_favorites_the_player_set() {
        // OpenAC `CharacterOptionsBlobSource.Capture`: the block echoes the
        // live spellbook's favorite bars.
        use crate::gameplay::GameplayCommand;
        let (mut state, mut outbox) = state();
        state.world.set_player(0x5000_000B);
        let mut description = crate::world::tests::empty_description();
        description.spells.insert(2, 0.0);
        state.world.apply_player_description(&description);
        state.options.replace(0, 0, true);
        state.command(
            SessionCommand::Gameplay(GameplayCommand::AddFavorite {
                tab: 0,
                position: 0,
                spell: "2".into(),
            }),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::magic::build_add_spell_favorite(1, 2, 0, 0)]
        );
        state.options.set_bit(option_id::DISPLAY_TIME_STAMPS, true);
        state.options.mark_dirty(CLOCKS.session);
        state.save_options(&mut outbox);
        let mut expected = CharacterOptions::new();
        expected.replace(state.options.options1(), state.options.options2(), true);
        expected.echo_spellbook(state.world.spellbook().unwrap());
        assert_eq!(bodies(&mut outbox), [expected.build_block(2)]);
        assert_eq!(state.world.spellbook().unwrap().get_favorites(0), [2]);
    }

    fn teleported(guid: u32, sequence: u16, cell: u32) -> Inbound<'static> {
        Inbound::UpdatePosition(ac_proto::UpdatePosition {
            guid,
            flags: 0,
            position: crate::world::tests::position(cell, 5.0),
            velocity: None,
            placement_id: None,
            instance_sequence: 1,
            // Each teleport's position is the next one.
            position_sequence: 1 + sequence,
            teleport_sequence: sequence,
            force_position_sequence: 0,
        })
    }

    /// The session's passes, 60 a second, from `CLOCKS` (when the tests'
    /// teleports start) until something is sent: how long after the start
    /// that was. Panics when ten seconds pass without.
    fn pass_until_sent(state: &mut SessionState, outbox: &mut Outbox) -> Duration {
        let step = Duration::from_secs(1) / 60;
        let mut at = CLOCKS.session;
        while outbox.is_empty() {
            at += step;
            assert!(
                at < CLOCKS.session + Duration::from_secs(10),
                "nothing sent in ten seconds"
            );
            let clocks = Clocks {
                session: at,
                ..CLOCKS
            };
            state.tick(outbox, true, clocks);
        }
        at - CLOCKS.session
    }

    /// The session's passes, 60 a second, from `CLOCKS` until its portal
    /// clock has run out: the session time of the last pass.
    fn play_out(state: &mut SessionState, outbox: &mut Outbox) -> Duration {
        let step = Duration::from_secs(1) / 60;
        let mut at = CLOCKS.session;
        while state.portal_clock.is_active() {
            at += step;
            assert!(
                at < CLOCKS.session + Duration::from_secs(10),
                "portal space ran for ten seconds"
            );
            let clocks = Clocks {
                session: at,
                ..CLOCKS
            };
            state.tick(outbox, true, clocks);
        }
        at
    }

    /// When a window ready at once ends portal space: the tunnel plays on
    /// for two seconds, waits for the exit window on the animation's next
    /// loop, warps away and the destination warps in.
    const ARRIVAL_READY_AT_ONCE: std::ops::RangeInclusive<f32> = 6.6..=6.75;

    #[test]
    fn a_teleport_ends_portal_space_with_login_complete() {
        // OpenAC RuntimeLiveEntitySessionController.TryCompletePortal, the
        // host without a window: the start activates at once and the
        // accepted destination begins the reveal; it completes and login
        // complete goes out when a window's portal space would have ended.
        const PLAYER: u32 = 0x5000_000A;
        let (mut state, mut outbox) = state();
        state.world.set_player(PLAYER);
        let at = crate::world::tests::position(0xA9B4_0031, 1.0);
        state.apply(
            &crate::world::tests::create(PLAYER, crate::world::tests::stamps(1, 1), Some(at)),
            &mut outbox,
            true,
            CLOCKS,
        );
        let start = Inbound::PlayerTeleport(ac_proto::PlayerTeleport {
            teleport_sequence: 1,
        });
        state.apply(&start, &mut outbox, true, CLOCKS);
        assert!(state.transit.is_teleport_active());
        assert!(outbox.is_empty());
        // A window shows the tunnel from the start; one attaching now joins
        // it.
        let entered = PortalSpaceEvent::Entered {
            teleport_sequence: 1,
        };
        assert_eq!(state.take_portal_events(), [entered]);
        assert_eq!(state.portal_space_now(), [entered]);
        // The same start again is no new portal space.
        state.apply(&start, &mut outbox, true, CLOCKS);
        assert!(state.take_portal_events().is_empty());
        state.apply(
            &teleported(PLAYER, 1, 0x7D64_0020),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(outbox.is_empty(), "portal space runs on");
        assert!(state.take_portal_events().is_empty());
        assert!(state.transit.is_teleport_active());
        let arrived = pass_until_sent(&mut state, &mut outbox).as_secs_f32();
        assert!(ARRIVAL_READY_AT_ONCE.contains(&arrived), "{arrived}");
        assert_eq!(bodies(&mut outbox), [build_login_complete()]);
        assert_eq!(
            state.take_portal_events(),
            [PortalSpaceEvent::Arrived {
                teleport_sequence: 1,
                destination_cell: 0x7D64_0020,
            }]
        );
        assert!(state.portal_space_now().is_empty());
        assert!(!state.transit.is_teleport_active());
        let portal = state.transit.snapshot();
        assert_eq!(portal.kind, crate::world::transit::PortalKind::Portal);
        assert!(portal.completed && portal.destination_cell() == 0x7D64_0020);
        assert!(
            state
                .drain_host_events()
                .contains(&HostEvent::Portal(portal))
        );
        // An ordinary move afterwards is no teleport.
        state.apply(
            &teleported(PLAYER, 1, 0x7D64_0021),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(outbox.is_empty());
    }

    const TRAVELLER: u32 = 0x5000_000A;
    const DESTINATION: u32 = 0x7D64_0020;

    /// A player in the world, in portal space for teleport `sequence`.
    fn in_portal_space(window: bool, sequence: u16) -> (SessionState, Outbox) {
        let (mut state, mut outbox) = state();
        state.set_window_attached(window, &mut outbox);
        state.world.set_player(TRAVELLER);
        let at = crate::world::tests::position(0xA9B4_0031, 1.0);
        state.apply(
            &crate::world::tests::create(TRAVELLER, crate::world::tests::stamps(1, 1), Some(at)),
            &mut outbox,
            true,
            CLOCKS,
        );
        start_teleport(&mut state, &mut outbox, sequence);
        (state, outbox)
    }

    fn start_teleport(state: &mut SessionState, outbox: &mut Outbox, sequence: u16) {
        let start = Inbound::PlayerTeleport(ac_proto::PlayerTeleport {
            teleport_sequence: sequence,
        });
        state.apply(&start, outbox, true, CLOCKS);
    }

    fn arrive_at(state: &mut SessionState, outbox: &mut Outbox, sequence: u16, cell: u32) {
        state.apply(&teleported(TRAVELLER, sequence, cell), outbox, true, CLOCKS);
    }

    /// The host hears the begun reveal and then its completion, with or
    /// without a window: a session without one completes the arrival on
    /// its own portal clock, and the begun reveal is told first (the
    /// host-parity scenario `going_through_a_portal_tells_a_plugin_on_both_clients`,
    /// OpenAC `WorldInteractionEventParityTests`: leaving, then arriving).
    #[test]
    fn the_begun_reveal_is_told_before_its_arrival_with_or_without_a_window() {
        for window in [false, true] {
            let (mut state, mut outbox) = in_portal_space(window, 1);
            state.drain_host_events();
            arrive_at(&mut state, &mut outbox, 1, DESTINATION);
            if window {
                let generation = state.transit.snapshot().generation;
                state.command(shown(generation, 1, DESTINATION), &mut outbox, true, CLOCKS);
            } else {
                pass_until_sent(&mut state, &mut outbox);
            }
            let portals: Vec<(bool, u32)> = state
                .drain_host_events()
                .into_iter()
                .filter_map(|e| match e {
                    HostEvent::Portal(p) => Some((p.completed, p.readiness.destination_cell)),
                    _ => None,
                })
                .collect();
            assert_eq!(portals.len(), 2, "window {window}: {portals:?}");
            assert!(!portals[0].0, "window {window}: begun first");
            assert!(portals[1].0, "window {window}: then completed");
        }
    }

    /// The window's answer: shown, with the destination loaded.
    fn shown(generation: u64, sequence: u16, cell: u32) -> SessionCommand {
        SessionCommand::DestinationShown(DestinationShown {
            teleport_sequence: sequence,
            readiness: DestinationReadiness::immediate(generation, cell),
        })
    }

    /// OpenAC `LoginComplete_EntersWorldThenSendsThenCompletesAndResets` and
    /// `ExitSound_HidesTunnelBeforeReleasingDestinationAndKeepsProtocolActive`
    /// (`LocalPlayerTeleportControllerTests`): with a window attached the
    /// destination is accepted but the server hears login complete only when
    /// the window has shown it; then the reveal completes and the teleport
    /// is over.
    /// OpenAC `FrameClockParityTests.TheWorldClockStandsStillWhileThereIsNoWorldOnBothClients`:
    /// the session's simulation time stands still from giving up the world
    /// to the next one standing up, and carries on from where it stopped.
    #[test]
    fn the_world_clock_stands_still_while_there_is_no_world() {
        let at = |s: u64| Clocks {
            session: CLOCKS.session + Duration::from_secs(s),
            ..CLOCKS
        };
        // With a window the destination's reveal waits for it: the world
        // the character left is given up and the next is not yet up.
        let (mut state, mut outbox) = in_portal_space(true, 1);
        state.tick(&mut outbox, true, at(0));
        state.tick(&mut outbox, true, at(1));
        let before = state.frame_clock.simulation_seconds();
        assert_eq!(before, 1.0);
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        assert!(!state.transit.is_world_simulation_available());
        state.tick(&mut outbox, true, at(2));
        state.tick(&mut outbox, true, at(3));
        assert_eq!(state.frame_clock.simulation_seconds(), before, "held");
        assert_eq!(state.frame_clock.frame_number(), 4, "the passes count");
        let generation = state.transit.snapshot().generation;
        state.command(shown(generation, 1, DESTINATION), &mut outbox, true, at(3));
        assert!(state.transit.is_world_simulation_available());
        state.tick(&mut outbox, true, at(4));
        assert_eq!(state.frame_clock.simulation_seconds(), before + 1.0);
    }

    #[test]
    fn a_window_holds_the_arrival_until_it_has_shown_the_destination() {
        let (mut state, mut outbox) = in_portal_space(true, 1);
        drop(state.take_portal_events());
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        assert!(outbox.is_empty(), "no login complete while held");
        let portal = state.transit.snapshot();
        let held = PortalSpaceEvent::Destination {
            generation: portal.generation,
            teleport_sequence: 1,
            destination_cell: DESTINATION,
        };
        assert_eq!(state.take_portal_events(), [held]);
        assert_eq!(state.held_arrival(), Some(held));
        assert!(state.transit.is_teleport_active());
        assert!(!portal.completed && !portal.materialized);
        // A window attaching now joins the tunnel with the destination.
        assert_eq!(
            state.portal_space_now(),
            [
                PortalSpaceEvent::Entered {
                    teleport_sequence: 1
                },
                held
            ]
        );
        // A log out waits for the teleport, as it does in OpenAC.
        assert!(!state.transit.try_begin_logout_request(false));
        // An answer for another reveal changes nothing.
        for stale in [
            shown(portal.generation + 1, 1, DESTINATION),
            shown(portal.generation, 2, DESTINATION),
            shown(portal.generation, 1, DESTINATION + 1),
        ] {
            assert!(state.command(stale, &mut outbox, true, CLOCKS).is_none());
        }
        assert!(outbox.is_empty());
        assert!(state.held_arrival().is_some());

        state.command(
            shown(portal.generation, 1, DESTINATION),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert_eq!(bodies(&mut outbox), [build_login_complete()]);
        assert_eq!(
            state.take_portal_events(),
            [PortalSpaceEvent::Arrived {
                teleport_sequence: 1,
                destination_cell: DESTINATION,
            }]
        );
        let portal = state.transit.snapshot();
        assert!(portal.completed && portal.materialized && !portal.cancelled);
        assert_eq!(portal.invariant_failure_count, 0);
        assert!(!state.transit.is_teleport_active());
        assert!(state.held_arrival().is_none());
        // A second answer sends nothing more.
        state.command(
            shown(portal.generation, 1, DESTINATION),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(outbox.is_empty());
    }

    /// An arrival the reveal's checks refuse leaves the server in portal
    /// space (no login complete); the log says so, naming the step, so a
    /// character left stuck that way can be told apart from one the server
    /// never moved.
    #[test]
    fn a_refused_arrival_is_reported_and_tells_the_server_nothing() {
        let (mut state, mut outbox) = in_portal_space(true, 1);
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        state.drain_host_events();
        let generation = state.transit.snapshot().generation;
        // An outdoor destination with no render radius fails the readiness
        // check.
        let readiness = DestinationReadiness {
            required_render_radius: 0,
            ..DestinationReadiness::immediate(generation, DESTINATION)
        };
        state.command(
            SessionCommand::DestinationShown(DestinationShown {
                teleport_sequence: 1,
                readiness,
            }),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(outbox.is_empty(), "no login complete");
        assert!(state.transit.snapshot().cancelled);
        assert!(!state.transit.is_teleport_active());
        let refusals: Vec<String> = state
            .drain_host_events()
            .into_iter()
            .filter_map(|e| match e {
                HostEvent::Movement(crate::movement::MovementEvent::Refused(text)) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        assert!(
            refusals[0].contains("refused at its readiness")
                && refusals[0].contains("the server is not told the teleport ended"),
            "{}",
            refusals[0]
        );
    }

    /// A window that goes away mid-hold releases the arrival to the
    /// session's own portal clock: it completes when the portal space the
    /// window was showing would have ended, as it does without a window.
    #[test]
    fn a_window_detaching_mid_hold_releases_the_arrival() {
        let (mut state, mut outbox) = in_portal_space(true, 1);
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        assert!(outbox.is_empty());
        state.set_window_attached(false, &mut outbox);
        assert!(outbox.is_empty(), "portal space runs on without the window");
        assert!(state.held_arrival().is_none());
        let arrived = pass_until_sent(&mut state, &mut outbox).as_secs_f32();
        assert!(ARRIVAL_READY_AT_ONCE.contains(&arrived), "{arrived}");
        assert_eq!(bodies(&mut outbox), [build_login_complete()]);
        assert!(state.transit.snapshot().completed);
        assert!(!state.transit.is_teleport_active());
        assert!(
            state
                .drain_host_events()
                .contains(&HostEvent::Portal(state.transit.snapshot()))
        );
        // Detaching again (or a late answer from the window) sends nothing.
        state.set_window_attached(false, &mut outbox);
        let generation = state.transit.snapshot().generation;
        state.command(shown(generation, 1, DESTINATION), &mut outbox, true, CLOCKS);
        assert!(outbox.is_empty());
    }

    /// A window still holding the arrival after the portal space it shows
    /// would have ended (it has not loaded the destination yet) releases
    /// it at once when it goes.
    #[test]
    fn a_window_detaching_after_its_portal_space_would_have_ended_releases_at_once() {
        let (mut state, mut outbox) = in_portal_space(true, 1);
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        for second in 1..=8 {
            let clocks = Clocks {
                session: CLOCKS.session + Duration::from_secs(second),
                ..CLOCKS
            };
            state.tick(&mut outbox, true, clocks);
        }
        assert!(outbox.is_empty(), "the window holds it");
        state.set_window_attached(false, &mut outbox);
        assert_eq!(bodies(&mut outbox), [build_login_complete()]);
        assert!(state.transit.snapshot().completed);
    }

    /// The hold is armed by the window attached when the destination
    /// arrives: one that left before it does not hold (the arrival is
    /// timed), one that came back before it does.
    #[test]
    fn the_hold_follows_the_window_attached_when_the_destination_arrives() {
        let (mut state, mut outbox) = in_portal_space(true, 1);
        state.set_window_attached(false, &mut outbox);
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        assert!(outbox.is_empty());
        assert!(state.held_arrival().is_none());
        pass_until_sent(&mut state, &mut outbox);
        assert_eq!(bodies(&mut outbox), [build_login_complete()]);

        let (mut state, mut outbox) = in_portal_space(false, 1);
        state.set_window_attached(true, &mut outbox);
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        assert!(outbox.is_empty());
        assert!(state.held_arrival().is_some());
    }

    /// A remote presentation never holds an arrival: its link may stall,
    /// and the character must not wait in portal space for it longer than
    /// a window shows it (the session's own portal clock times it).
    #[test]
    fn a_remote_presentation_holds_no_arrival() {
        let (mut state, mut outbox) = in_portal_space(true, 1);
        state.set_window_remote(true);
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        assert!(state.held_arrival().is_none());
        let arrived = pass_until_sent(&mut state, &mut outbox).as_secs_f32();
        assert!(ARRIVAL_READY_AT_ONCE.contains(&arrived), "{arrived}");
        assert_eq!(bodies(&mut outbox), [build_login_complete()]);
        assert!(state.held_arrival().is_none());
        assert!(state.transit.snapshot().completed);
    }

    /// Nor the login, even when it says it draws the world.
    #[test]
    fn a_remote_presentation_does_not_hold_the_login() {
        let (mut state, _) = entering(true);
        assert!(state.window_holds_login());
        state.set_window_remote(true);
        assert!(!state.window_holds_login());
    }

    fn forward_held() -> crate::movement::MovementKeys {
        crate::movement::MovementKeys {
            forward: true,
            ..Default::default()
        }
    }

    /// A window that goes away without detaching (its receiver dropped)
    /// lets go of the movement keys it held, as a detach does: the
    /// character must not run on with nobody at the keys.
    #[test]
    fn a_window_that_goes_away_releases_its_held_keys() {
        let (mut state, mut outbox) = state();
        state.set_window_attached(true, &mut outbox);
        let keys = crate::movement::MovementCommand::Keys(forward_held());
        state.command(SessionCommand::Movement(keys), &mut outbox, true, CLOCKS);
        assert_eq!(state.movement.held_keys(), forward_held());
        state.set_window_attached(false, &mut outbox);
        assert_eq!(
            state.movement.held_keys(),
            crate::movement::MovementKeys::default()
        );
    }

    /// A presentation that attaches in place of another does not inherit
    /// the keys the other held: a remote that only watches would never let
    /// go of them.
    #[test]
    fn attaching_in_place_of_a_window_releases_the_keys_it_held() {
        let (mut state, mut outbox) = state();
        state.set_window_attached(true, &mut outbox);
        let keys = crate::movement::MovementCommand::Keys(forward_held());
        state.command(SessionCommand::Movement(keys), &mut outbox, true, CLOCKS);
        let (to_remote, _remote) = std::sync::mpsc::channel();
        let passed = state.command(
            SessionCommand::AttachRemote(to_remote),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(matches!(passed, Some(SessionCommand::AttachRemote(_))));
        assert_eq!(
            state.movement.held_keys(),
            crate::movement::MovementKeys::default()
        );
    }

    /// The controller of a presentation lets go without detaching (a remote
    /// whose input stopped arriving): the held keys are released.
    #[test]
    fn release_keys_lets_go_of_the_held_keys() {
        let (mut state, mut outbox) = state();
        state.set_window_attached(true, &mut outbox);
        let keys = crate::movement::MovementCommand::Keys(forward_held());
        state.command(SessionCommand::Movement(keys), &mut outbox, true, CLOCKS);
        let release = crate::movement::MovementCommand::ReleaseKeys;
        state.command(SessionCommand::Movement(release), &mut outbox, true, CLOCKS);
        assert_eq!(
            state.movement.held_keys(),
            crate::movement::MovementKeys::default()
        );
    }

    /// OpenAC `NewerStart_ReplacesOldDestinationWithoutReusingIt`: a newer
    /// start abandons the held arrival without telling the server, and the
    /// newer destination is held and answered on its own.
    #[test]
    fn a_newer_start_abandons_the_held_arrival() {
        let (mut state, mut outbox) = in_portal_space(true, 1);
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        let old = state.transit.snapshot().generation;
        start_teleport(&mut state, &mut outbox, 2);
        assert!(outbox.is_empty());
        assert!(state.held_arrival().is_none());
        assert!(state.transit.snapshot().cancelled);
        assert_eq!(state.transit.active_teleport_sequence(), 2);
        state.command(shown(old, 1, DESTINATION), &mut outbox, true, CLOCKS);
        assert!(outbox.is_empty(), "the old answer is stale");

        arrive_at(&mut state, &mut outbox, 2, DESTINATION + 1);
        let new = state.transit.snapshot().generation;
        assert!(new > old);
        assert!(outbox.is_empty());
        state.command(shown(new, 2, DESTINATION + 1), &mut outbox, true, CLOCKS);
        assert_eq!(bodies(&mut outbox), [build_login_complete()]);
    }

    /// Without a window, a newer start replaces an arrival waiting for the
    /// portal clock as it replaces one a window holds: the old one is
    /// abandoned unannounced, and the newer one's portal space runs from
    /// its own start.
    #[test]
    fn a_newer_start_replaces_an_arrival_waiting_for_the_portal_clock() {
        let at = |seconds: f32| Clocks {
            session: CLOCKS.session + Duration::from_secs_f32(seconds),
            ..CLOCKS
        };
        let (mut state, mut outbox) = in_portal_space(false, 1);
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        let old = state.transit.snapshot().generation;
        let mut now = 0.0;
        while now < 4.0 {
            now += 1.0 / 60.0;
            state.tick(&mut outbox, true, at(now));
        }
        state.apply(
            &Inbound::PlayerTeleport(ac_proto::PlayerTeleport {
                teleport_sequence: 2,
            }),
            &mut outbox,
            true,
            at(now),
        );
        assert!(state.transit.snapshot().cancelled);
        assert_eq!(state.transit.active_teleport_sequence(), 2);
        let restarted = now;
        state.apply(
            &teleported(TRAVELLER, 2, DESTINATION + 1),
            &mut outbox,
            true,
            at(now),
        );
        assert!(state.transit.snapshot().generation > old);
        while outbox.is_empty() {
            now += 1.0 / 60.0;
            assert!(now < 20.0, "no arrival");
            state.tick(&mut outbox, true, at(now));
        }
        assert_eq!(bodies(&mut outbox), [build_login_complete()], "once");
        let arrived = now - restarted;
        assert!(ARRIVAL_READY_AT_ONCE.contains(&arrived), "{arrived}");
        assert_eq!(
            state.take_portal_events().last(),
            Some(&PortalSpaceEvent::Arrived {
                teleport_sequence: 2,
                destination_cell: DESTINATION + 1,
            })
        );
    }

    /// A death's respawn is a teleport like any other: without a window
    /// its arrival waits for the portal space a window would show.
    #[test]
    fn a_death_respawn_without_a_window_holds_as_a_portal_does() {
        let (mut state, mut outbox) = in_portal_space(false, 1);
        describe_health(&mut state, 147);
        state.apply(&health_current(10, 0), &mut outbox, true, CLOCKS);
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        assert!(outbox.is_empty());
        assert_eq!(state.portal_wait(), Some(PortalWait::Teleport));
        let arrived = pass_until_sent(&mut state, &mut outbox).as_secs_f32();
        assert!(ARRIVAL_READY_AT_ONCE.contains(&arrived), "{arrived}");
        assert_eq!(bodies(&mut outbox), [build_login_complete()]);
    }

    /// OpenAC `SessionReset_ClearsTransitAndLetsRecenterConvergeAcrossLaterFrames`:
    /// the end of a generation forgets the held arrival.
    #[test]
    fn the_end_of_a_generation_forgets_the_held_arrival() {
        let (mut state, mut outbox) = in_portal_space(true, 1);
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        state.end_generation(CLOCKS.wall_unix_ms);
        assert!(state.held_arrival().is_none());
        assert_eq!(state.transit.snapshot(), PortalSnapshot::IDLE);
        state.set_window_attached(false, &mut outbox);
        assert!(outbox.is_empty());
    }

    /// The plugins outlive the stay, but their world labels end with it, so
    /// a label on a lasting id (the character, a carried item) does not
    /// come back on the next stay.
    #[test]
    fn leaving_the_world_takes_the_plugins_labels_down() {
        let (mut state, _outbox) = state();
        let label = ac_plugin_ui::WorldLabel {
            object_id: 0x5000_0001,
            text: "me".into(),
            color: [1.0; 4],
            height_offset: 0.0,
            line: 0,
            max_range: 60.0,
            outline: true,
        };
        assert!(state.plugin_ui.show_labels("edwards.tank", vec![label]));
        state.end_generation(0);
        assert!(state.plugin_ui.merged_labels().is_empty());
    }

    /// Markers over objects end with the stay too, those at fixed positions
    /// stay, and the plugin's layer stays usable for the next one.
    #[test]
    fn leaving_the_world_takes_the_plugins_markers_over_objects_down() {
        let (mut state, _outbox) = state();
        let icon = ac_plugin_ui::WorldIcon {
            anchor: ac_plugin_ui::MarkerAnchor::Object(0x5000_0001),
            image: 1,
            size: 24.0,
            tint_rgba: 0xFFFF_FFFF,
            border_rgba: None,
            max_range: 60.0,
            hidden_by_world: false,
        };
        let here = ac_plugin_ui::MarkerAnchor::Position {
            point: ac_plugin_ui::MapPoint {
                east_west: 40.0,
                north_south: 12.5,
                elevation: 0.3,
            },
            is_outdoor: true,
        };
        let waypoint = ac_plugin_ui::WorldIcon {
            anchor: here,
            ..icon
        };
        let layer = state.plugin_ui.create_marker_layer("edwards.tank");
        assert!(
            state
                .plugin_ui
                .set_icons("edwards.tank", layer, vec![icon, waypoint])
        );
        state.end_generation(0);
        let left = state.plugin_ui.merged_icons();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].icon.anchor, here);
        assert!(state.plugin_ui.set_icons("edwards.tank", layer, vec![icon]));
    }

    #[test]
    fn the_logout_hold_runs_on_the_session_clock() {
        let (mut state, mut outbox) = state();
        assert!(state.transit.try_begin_logout_request(false));
        state.tick(&mut outbox, true, CLOCKS);
        let later = Clocks {
            session: CLOCKS.session + Duration::from_secs(3),
            ..CLOCKS
        };
        state.tick(&mut outbox, true, later);
        assert_eq!(
            state.transit.logout_stage(),
            LogoutStage::PresentationActive
        );
        let events = state.drain_host_events();
        assert!(events.contains(&HostEvent::Logout(LogoutStage::PresentationActive)));
        state.end_generation(0);
        assert_eq!(state.transit.logout_stage(), LogoutStage::None);
        assert_eq!(state.world.object_count(), 0);
    }

    /// OpenAC `LogoutRequest_SendsWireThenHoldsThreeSeconds_ThenBeginsWormhole`
    /// and `LogoutRequest_UsesThePlayerKillerHold`: the window hears the
    /// log-out portal space when the hold ends (3 s, 23 s for a player
    /// killer), not before; a window attaching then joins it.
    #[test]
    fn the_logout_portal_space_starts_when_the_hold_ends() {
        let at = |s: f64| Clocks {
            session: CLOCKS.session + Duration::from_secs_f64(s),
            ..CLOCKS
        };
        for (player_killer, hold) in [(false, 3.0), (true, 23.0)] {
            let (mut state, mut outbox) = state();
            state.set_window_attached(true, &mut outbox);
            assert!(state.transit.try_begin_logout_request(player_killer));
            state.tick(&mut outbox, true, at(0.0));
            state.tick(&mut outbox, true, at(hold - 0.05));
            assert!(state.take_portal_events().is_empty(), "the hold runs");
            assert!(state.portal_space_now().is_empty());
            state.tick(&mut outbox, true, at(hold + 0.05));
            assert_eq!(
                state.take_portal_events(),
                [PortalSpaceEvent::LogoutStarted]
            );
            assert_eq!(state.portal_space_now(), [PortalSpaceEvent::LogoutStarted]);
            state.tick(&mut outbox, true, at(hold + 1.0));
            assert!(state.take_portal_events().is_empty(), "once");
            // The confirmation ends the generation; nothing is left.
            state.end_generation(0);
            assert!(state.portal_space_now().is_empty());
        }
    }

    // This client's own rule (the limit on portal space): a teleport and
    // the character's entry are waits, to their end. The log out's portal
    // space (the test after this one) is not.
    #[test]
    fn a_teleport_and_an_entry_are_portal_waits_to_their_end() {
        let (mut state, mut outbox) = in_portal_space(true, 1);
        assert_eq!(state.portal_wait(), Some(PortalWait::Teleport));
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        assert_eq!(
            state.portal_wait(),
            Some(PortalWait::Teleport),
            "the arrival waits for the window"
        );
        let world = state.portal_world_state();
        assert!(world.window_attached && world.held_for_window);
        assert!(!world.held_for_collision);
        assert_eq!(world.teleport_sequence, 1);
        assert_eq!(world.reveal.destination_cell(), DESTINATION);
        assert_eq!(world.player_guid, Some(TRAVELLER));
        assert!(world.player_object);
        state.set_window_attached(false, &mut outbox);
        assert_eq!(
            state.portal_wait(),
            Some(PortalWait::Teleport),
            "the session's own portal space runs on"
        );
        play_out(&mut state, &mut outbox);
        assert_eq!(state.portal_wait(), None, "the arrival completed");

        let (mut entry, _outbox) = entering(true);
        assert_eq!(entry.portal_wait(), Some(PortalWait::Login));
        assert!(!entry.portal_world_state().player_object);
        assert!(entry.hold_login(LOGIN_CELL));
        assert_eq!(entry.portal_wait(), Some(PortalWait::Login));
        assert!(entry.portal_world_state().held_for_window);
        entry.follow_entry(false);
        assert_eq!(entry.portal_wait(), None, "login complete went");
    }

    #[test]
    fn the_log_outs_portal_space_is_not_a_portal_wait() {
        let (mut state, mut outbox) = state();
        state.set_window_attached(true, &mut outbox);
        assert!(state.transit.try_begin_logout_request(false));
        let later = Clocks {
            session: CLOCKS.session + Duration::from_secs(4),
            ..CLOCKS
        };
        state.tick(&mut outbox, true, CLOCKS);
        state.tick(&mut outbox, true, later);
        assert_eq!(state.portal_space_now(), [PortalSpaceEvent::LogoutStarted]);
        assert_eq!(state.portal_wait(), None);
    }

    const ENTERING: u32 = 0x5000_000C;
    const LOGIN_CELL: u32 = 0xA9B4_0031;

    /// A session at the enter request with a window that draws the world.
    fn entering(window: bool) -> (SessionState, Outbox) {
        let (mut state, mut outbox) = state();
        state.set_window_attached(window, &mut outbox);
        state.command(
            SessionCommand::PresentsWorld(true),
            &mut outbox,
            false,
            CLOCKS,
        );
        state.world.set_player(ENTERING);
        // The enter request goes at `CLOCKS` (the login's portal clock
        // starts then).
        state.session_now = CLOCKS.session;
        state.follow_entry(true);
        (state, outbox)
    }

    /// The game action a message sent is (0 for anything else).
    fn action_of(body: &[u8]) -> u32 {
        let word = |at: usize| {
            body.get(at..at + 4)
                .map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
        };
        if word(0) == 0xF7B1 { word(8) } else { 0 }
    }

    const HOUSE_QUERY: u32 = 0x021E;

    /// A teleport that starts while a login no window presents waits for
    /// its timed portal space replaces that presentation: login complete
    /// goes once, at the teleport's arrival (the login's own, released by
    /// it), and the house query that went at the entry is not sent again.
    #[test]
    fn a_teleport_during_a_timed_login_sends_login_complete_once_at_its_arrival() {
        let (mut state, mut outbox) = entering(false);
        let at = crate::world::tests::position(LOGIN_CELL, 1.0);
        state.apply(
            &crate::world::tests::create(ENTERING, crate::world::tests::stamps(1, 1), Some(at)),
            &mut outbox,
            true,
            CLOCKS,
        );
        // The flow holds login complete and the house query for the entry;
        // the entry is done: the runner begins the timed hold and sends the
        // house query.
        let mut flow = held_login_flow();
        assert!(state.hold_login_timed(LOGIN_CELL));
        flow.send_held_house_query();
        let mut sent: Vec<u32> = flow.drain_outgoing().map(|o| action_of(&o.body)).collect();
        assert_eq!(sent, [HOUSE_QUERY]);
        assert!(state.is_login_held());

        state.apply(
            &Inbound::PlayerTeleport(ac_proto::PlayerTeleport {
                teleport_sequence: 1,
            }),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(
            state.is_login_held(),
            "login complete waits for the arrival"
        );
        state.apply(
            &teleported(ENTERING, 1, DESTINATION),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(!state.take_login_release(), "portal space runs on");
        let arrived = play_out(&mut state, &mut outbox) - CLOCKS.session;
        assert!(
            ARRIVAL_READY_AT_ONCE.contains(&arrived.as_secs_f32()),
            "{arrived:?}"
        );
        assert!(outbox.is_empty(), "not the arrival's own login complete");
        assert!(state.take_login_release(), "the login's own goes instead");
        state.send_held_login_complete(&mut flow);
        state.send_held_login_complete(&mut flow);
        sent.extend(flow.drain_outgoing().map(|o| action_of(&o.body)));
        assert_eq!(sent, [HOUSE_QUERY, 0x00A1], "one each");
        // The login's portal space ended with the teleport's.
        for second in 1..=10 {
            let clocks = Clocks {
                session: CLOCKS.session + Duration::from_secs(10 + second),
                ..CLOCKS
            };
            state.tick(&mut outbox, true, clocks);
        }
        assert!(outbox.is_empty());
        assert!(!state.take_login_release());
    }

    /// A window presenting the login that goes away (minimized or
    /// detached) while it holds login complete hands the login to the
    /// session's portal clock, which has run since the enter request:
    /// login complete goes when the login's portal space ends there, as an
    /// arrival does. With that clock no longer running it goes at once.
    #[test]
    fn a_window_going_during_a_held_login_hands_it_to_the_portal_clock() {
        for minimized in [false, true] {
            let (mut state, mut outbox) = entering(true);
            assert!(state.hold_login(LOGIN_CELL));
            if minimized {
                state.command(
                    SessionCommand::WindowMinimized(true),
                    &mut outbox,
                    true,
                    CLOCKS,
                );
            } else {
                state.set_window_attached(false, &mut outbox);
            }
            assert!(
                !state.take_login_release(),
                "minimized {minimized}: held on"
            );
            assert!(state.is_login_held());
            assert!(!state.window_holds_login(), "a new window says again");
            // Released again while it is timed changes nothing.
            state.set_window_attached(false, &mut outbox);
            assert!(!state.take_login_release());
            let step = Duration::from_secs(1) / 60;
            let mut at = CLOCKS.session;
            while !state.take_login_release() {
                at += step;
                assert!(
                    at < CLOCKS.session + Duration::from_secs(10),
                    "minimized {minimized}: never released"
                );
                let clocks = Clocks {
                    session: at,
                    ..CLOCKS
                };
                state.tick(&mut outbox, true, clocks);
            }
            let waited = (at - CLOCKS.session).as_secs_f32();
            assert!(
                ARRIVAL_READY_AT_ONCE.contains(&waited),
                "minimized {minimized}: {waited}"
            );
            assert!(!state.is_login_held());
            assert!(state.transit.snapshot().completed);
        }

        // The clock no longer runs: at once.
        let (mut state, mut outbox) = entering(true);
        assert!(state.hold_login(LOGIN_CELL));
        state.portal_clock.reset();
        state.set_window_attached(false, &mut outbox);
        assert!(state.take_login_release());
        assert!(!state.is_login_held());
    }

    fn login_shown(generation: u64) -> SessionCommand {
        SessionCommand::LoginShown(DestinationReadiness::immediate(generation, LOGIN_CELL))
    }

    /// OpenAC `ArmLoginTunnel_ShowsTunnelAndPlaysCueSynchronously`,
    /// `LoginReveal_ArmsThePortalSpacePresentation_WithRetailCues` and
    /// `LoginPump_SendsLoginCompleteOnlyAtThePresentationEnd`: the entry
    /// shows portal space from the enter request; the login reveal begins
    /// at the player's cell and completes, releasing login complete, only
    /// when the window answers for it.
    #[test]
    fn a_window_holds_login_complete_until_it_has_shown_the_login_destination() {
        let (mut state, mut outbox) = entering(true);
        assert_eq!(
            state.take_portal_events(),
            [PortalSpaceEvent::LoginEntering]
        );
        assert_eq!(state.portal_space_now(), [PortalSpaceEvent::LoginEntering]);
        state.follow_entry(true);
        assert!(state.take_portal_events().is_empty(), "armed once");
        assert!(state.is_login_presenting());
        assert!(state.window_holds_login());

        assert!(state.hold_login(LOGIN_CELL));
        let portal = state.transit.snapshot();
        assert_eq!(portal.kind, crate::world::transit::PortalKind::Login);
        assert!(!portal.completed && !portal.materialized);
        assert!(!state.transit.is_world_simulation_available());
        let held = PortalSpaceEvent::LoginDestination {
            generation: portal.generation,
            destination_cell: LOGIN_CELL,
        };
        assert_eq!(state.take_portal_events(), [held]);
        assert_eq!(
            state.portal_space_now(),
            [PortalSpaceEvent::LoginEntering, held]
        );
        assert!(state.is_login_held());
        // An answer for another reveal changes nothing.
        state.command(
            login_shown(portal.generation + 1),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(!state.take_login_release());

        state.command(login_shown(portal.generation), &mut outbox, true, CLOCKS);
        assert!(state.take_login_release(), "login complete may go");
        assert!(!state.take_login_release(), "once");
        let portal = state.transit.snapshot();
        assert!(portal.completed && portal.materialized && !portal.cancelled);
        assert_eq!(portal.invariant_failure_count, 0);
        assert!(state.transit.is_world_simulation_available());
        assert!(outbox.is_empty(), "the flow sends login complete");
        assert!(!state.is_login_presenting());
        // Login complete is out: the entry is over, silently.
        state.follow_entry(false);
        assert!(state.take_portal_events().is_empty());
        assert!(state.portal_space_now().is_empty());
    }

    /// OpenAC `ArmedLoginTunnel_DisarmsWhenTheEnterFallsBackToSelection`:
    /// an entry that goes back to selection withdraws its portal space; a
    /// later enter arms afresh.
    #[test]
    fn an_entry_back_at_selection_withdraws_its_portal_space() {
        let (mut state, _) = entering(true);
        drop(state.take_portal_events());
        state.follow_entry(false);
        assert_eq!(
            state.take_portal_events(),
            [PortalSpaceEvent::LoginWithdrawn]
        );
        assert!(!state.is_login_presenting());
        state.follow_entry(true);
        assert_eq!(
            state.take_portal_events(),
            [PortalSpaceEvent::LoginEntering]
        );
    }

    /// OpenAC `RealTeleportStart_SupersedesTheLoginPresentation`: a teleport
    /// during the login presentation abandons the login reveal; login
    /// complete goes out once, when the teleport arrives.
    #[test]
    fn a_teleport_replaces_the_login_presentation() {
        let (mut state, mut outbox) = entering(true);
        let at = crate::world::tests::position(LOGIN_CELL, 1.0);
        state.apply(
            &crate::world::tests::create(ENTERING, crate::world::tests::stamps(1, 1), Some(at)),
            &mut outbox,
            true,
            CLOCKS,
        );
        state.hold_login(LOGIN_CELL);
        let login = state.transit.snapshot().generation;
        drop(state.take_portal_events());
        let start = Inbound::PlayerTeleport(ac_proto::PlayerTeleport {
            teleport_sequence: 1,
        });
        state.apply(&start, &mut outbox, true, CLOCKS);
        assert!(state.transit.snapshot().cancelled);
        assert!(!state.is_login_presenting());
        assert!(state.is_login_held(), "login complete still waits");
        // The window's late answer for the login is stale.
        state.command(login_shown(login), &mut outbox, true, CLOCKS);
        assert!(!state.take_login_release());
        state.apply(
            &teleported(ENTERING, 1, DESTINATION),
            &mut outbox,
            true,
            CLOCKS,
        );
        let generation = state.transit.snapshot().generation;
        state.command(shown(generation, 1, DESTINATION), &mut outbox, true, CLOCKS);
        assert!(outbox.is_empty(), "not the arrival's own login complete");
        assert!(state.take_login_release(), "the held one goes instead");
        assert!(!state.is_login_held());
    }

    /// Without a window the entry is not presented, but a teleport that
    /// starts before login complete is out still replaces it: the login's
    /// login complete waits for the teleport's arrival and is the only one
    /// sent. Sent earlier, it would tell the server the teleport ended
    /// while the character still stands at the spot it left.
    #[test]
    fn a_teleport_during_an_entry_no_window_presents_sends_login_complete_on_arrival() {
        let (mut state, mut outbox) = entering(false);
        let at = crate::world::tests::position(LOGIN_CELL, 1.0);
        state.apply(
            &crate::world::tests::create(ENTERING, crate::world::tests::stamps(1, 1), Some(at)),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(!state.window_holds_login(), "no window presents it");
        assert!(!state.is_login_held());
        let start = Inbound::PlayerTeleport(ac_proto::PlayerTeleport {
            teleport_sequence: 1,
        });
        state.apply(&start, &mut outbox, true, CLOCKS);
        assert!(
            state.is_login_held(),
            "login complete waits for the arrival"
        );
        assert!(!state.take_login_release());
        state.apply(
            &teleported(ENTERING, 1, DESTINATION),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(!state.take_login_release(), "portal space runs on");
        play_out(&mut state, &mut outbox);
        assert!(outbox.is_empty(), "not the arrival's own login complete");
        assert!(state.take_login_release(), "the login's one goes instead");
        assert!(!state.is_login_held());
    }

    /// A login complete that already went (no world to enter: it goes with
    /// the player's object) is not waiting: the teleport's arrival sends
    /// its own.
    #[test]
    fn a_teleport_after_login_complete_went_sends_its_own() {
        let (mut state, mut outbox) = entering(false);
        let at = crate::world::tests::position(LOGIN_CELL, 1.0);
        state.apply(
            &crate::world::tests::create(ENTERING, crate::world::tests::stamps(1, 1), Some(at)),
            &mut outbox,
            true,
            CLOCKS,
        );
        let start = Inbound::PlayerTeleport(ac_proto::PlayerTeleport {
            teleport_sequence: 1,
        });
        state.apply(&start, &mut outbox, true, CLOCKS);
        state.login_complete_not_held();
        assert!(!state.is_login_held());
        state.apply(
            &teleported(ENTERING, 1, DESTINATION),
            &mut outbox,
            true,
            CLOCKS,
        );
        let arrived = pass_until_sent(&mut state, &mut outbox).as_secs_f32();
        assert!(ARRIVAL_READY_AT_ONCE.contains(&arrived), "{arrived}");
        assert_eq!(bodies(&mut outbox), [build_login_complete()]);
        assert!(!state.take_login_release());
    }

    /// The client log's lines (diagnostics) the session queued, oldest
    /// first.
    fn diagnostics(state: &mut SessionState) -> Vec<String> {
        state
            .drain_host_events()
            .into_iter()
            .filter_map(|event| match event {
                HostEvent::Diagnostic(line) => Some(line),
                _ => None,
            })
            .collect()
    }

    /// The player's numbers, with `health` as the current health.
    fn describe_health(state: &mut SessionState, health: u32) {
        let mut description = crate::world::tests::empty_description();
        description.attributes.push(ac_proto::AttributeEntry {
            id: 7,
            ranks: 10,
            start: 190,
            xp: 0,
            current: Some(health),
        });
        state.world.apply_player_description(&description);
    }

    fn health_current(sequence: u8, current: u32) -> Inbound<'static> {
        Inbound::PrivateUpdateVitalCurrent(ac_proto::PrivateUpdateVitalCurrent {
            sequence,
            vital: 2,
            current,
        })
    }

    fn at_session(seconds: u64) -> Clocks {
        Clocks {
            session: Duration::from_secs(seconds),
            ..CLOCKS
        }
    }

    #[test]
    fn the_players_vital_updates_reach_the_client_log_while_dead_or_refused() {
        let (mut state, mut outbox) = in_portal_space(false, 1);
        describe_health(&mut state, 147);
        state.drain_host_events();
        // Alive: a taken update is no line.
        state.apply(&health_current(9, 120), &mut outbox, true, CLOCKS);
        assert!(diagnostics(&mut state).is_empty());
        state.apply(&health_current(10, 0), &mut outbox, true, CLOCKS);
        state.apply(&health_current(18, 147), &mut outbox, true, CLOCKS);
        state.apply(&health_current(17, 140), &mut outbox, true, CLOCKS);
        state.apply(&health_current(19, 150), &mut outbox, true, CLOCKS);
        assert_eq!(
            diagnostics(&mut state),
            [
                "vital: health 0 (id 2) seq 10: taken; health now 0",
                "vital: health 147 (id 2) seq 18: taken; health now 147",
                "vital: health 140 (id 2) seq 17: refused, sequence 17 vs held 18; \
                 health now 147",
            ]
        );
    }

    #[test]
    fn a_death_with_no_arrival_warns_once_on_the_session_clock() {
        let (mut state, mut outbox) = in_portal_space(false, 1);
        describe_health(&mut state, 147);
        state.apply(&health_current(10, 0), &mut outbox, true, at_session(20));
        state.drain_host_events();
        state.tick(&mut outbox, true, at_session(79));
        assert!(diagnostics(&mut state).is_empty(), "not yet 60 s");
        state.tick(&mut outbox, true, at_session(80));
        assert_eq!(
            diagnostics(&mut state),
            ["still dead 60 s after dying with no teleport arrival \
                 (last health update: s=20.000, 0, taken)"]
        );
        state.tick(&mut outbox, true, at_session(200));
        assert!(diagnostics(&mut state).is_empty(), "once");
    }

    #[test]
    fn a_vital_update_for_a_player_without_an_item_record_is_logged_as_not_in_items() {
        let (mut state, mut outbox) = state();
        state.world.set_player(TRAVELLER);
        state.apply(&health_current(5, 147), &mut outbox, true, CLOCKS);
        assert_eq!(
            diagnostics(&mut state),
            ["vital: health 147 (id 2) seq 5: refused, not in items; health now unknown"]
        );
    }

    #[test]
    fn a_death_teleport_left_at_zero_health_warns_once_on_the_session_clock() {
        let (mut state, mut outbox) = in_portal_space(false, 1);
        describe_health(&mut state, 147);
        state.apply(&health_current(10, 0), &mut outbox, true, at_session(20));
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        // A respawn's portal space runs as a portal's does.
        assert!(
            !diagnostics(&mut state)
                .contains(&"login complete sent: teleport 1 arrived at 0x7D640020".to_owned())
        );
        let arrived = play_out(&mut state, &mut outbox);
        assert!(
            diagnostics(&mut state)
                .contains(&"login complete sent: teleport 1 arrived at 0x7D640020".to_owned())
        );
        let after = |d: Duration| Clocks {
            session: arrived + d,
            ..CLOCKS
        };
        state.tick(&mut outbox, true, after(Duration::from_millis(29_900)));
        assert!(diagnostics(&mut state).is_empty(), "not yet 30 s");
        state.tick(&mut outbox, true, after(Duration::from_secs(30)));
        assert_eq!(
            diagnostics(&mut state),
            ["still dead 30 s after the death teleport 1 to 0x7D640020 \
                 (last health update: s=20.000, 0, taken)"]
        );
        state.tick(&mut outbox, true, at_session(120));
        assert!(diagnostics(&mut state).is_empty(), "once");
    }

    #[test]
    fn a_death_teleport_whose_health_came_back_says_nothing() {
        let (mut state, mut outbox) = in_portal_space(false, 1);
        describe_health(&mut state, 147);
        state.apply(&health_current(10, 0), &mut outbox, true, at_session(20));
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        state.apply(&health_current(11, 110), &mut outbox, true, at_session(33));
        state.drain_host_events();
        state.tick(&mut outbox, true, at_session(60));
        assert!(diagnostics(&mut state).is_empty());
    }

    #[test]
    fn a_login_complete_a_teleport_released_is_logged_when_it_goes() {
        let (mut state, mut outbox) = entering(false);
        let at = crate::world::tests::position(LOGIN_CELL, 1.0);
        state.apply(
            &crate::world::tests::create(ENTERING, crate::world::tests::stamps(1, 1), Some(at)),
            &mut outbox,
            true,
            CLOCKS,
        );
        let start = Inbound::PlayerTeleport(ac_proto::PlayerTeleport {
            teleport_sequence: 1,
        });
        state.apply(&start, &mut outbox, true, CLOCKS);
        state.apply(
            &teleported(ENTERING, 1, DESTINATION),
            &mut outbox,
            true,
            CLOCKS,
        );
        play_out(&mut state, &mut outbox);
        assert_eq!(
            diagnostics(&mut state),
            [
                "login complete: teleport 1 arrived at 0x7D640020 before the login's own \
                 went; that one is released and ends the teleport"
            ]
        );
        // The flow holds the login's login complete (no window: until the
        // entry is done); the runner sends it through the state.
        let mut flow = held_login_flow();
        state.send_held_login_complete(&mut flow);
        let sent: Vec<Vec<u8>> = flow.drain_outgoing().map(|o| o.body).collect();
        assert_eq!(sent.first(), Some(&build_login_complete()));
        assert_eq!(
            diagnostics(&mut state),
            ["login complete sent: the login's own, released by teleport 1 at 0x7D640020"]
        );
        state.send_held_login_complete(&mut flow);
        assert_eq!(flow.drain_outgoing().count(), 0, "sent once");
        assert!(diagnostics(&mut state).is_empty(), "logged once");
    }

    /// A flow in the world whose login complete waits for the character's
    /// entry (no window, a world to simulate).
    fn held_login_flow() -> super::super::SessionFlow {
        let words =
            |words: &[u32]| -> Vec<u8> { words.iter().flat_map(|w| w.to_le_bytes()).collect() };
        let mut list = ac_bits::Writer::new();
        list.u32(0xF658);
        list.u32(0);
        list.u32(1);
        list.u32(ENTERING);
        list.string16l("+Entering").unwrap();
        list.u32(0);
        list.u32(0);
        list.i32(11);
        list.string16l("TestAccount").unwrap();
        list.u32(1);
        list.u32(1);
        let mut flow = super::super::SessionFlow::new(Duration::ZERO);
        flow.handle_message(Duration::ZERO, &words(&[0xF7E5]));
        flow.handle_message(Duration::ZERO, &list.into_vec());
        flow.handle_message(Duration::ZERO, &words(&[0xF7EA]));
        flow.enter_world(
            Duration::ZERO,
            &super::super::CharacterSelector::FirstAvailable,
        )
        .unwrap();
        flow.handle_message(Duration::ZERO, &words(&[0xF7DF]));
        flow.set_login_awaits_entry(true);
        flow.handle_message(
            Duration::ZERO,
            &words(&[0xF745, ENTERING, 0x11, 0, 0, 0, 0, 0, 0, 0]),
        );
        flow.drain_outgoing().for_each(drop);
        assert!(flow.login_complete_held());
        flow
    }

    /// A window that does not draw the world (no dats) does not hold the
    /// login: OpenAC sends login complete at the first entry when there is
    /// no world to show.
    #[test]
    fn a_window_without_a_world_does_not_hold_the_login() {
        let (mut state, mut outbox) = entering(true);
        state.command(
            SessionCommand::PresentsWorld(false),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(!state.window_holds_login());
        let (state, _) = entering(false);
        assert!(!state.window_holds_login());
    }

    /// The launched client's order (a live dungeon login):
    /// the window says it draws the world with its attach request, the
    /// attach follows, and the player is in the world before the window
    /// has opened. The login is presented all the same, as OpenAC's
    /// graphical client always presents it (`LocalPlayerTeleportController`
    /// `ArmLoginTunnel` at the enter, login complete at `FireLoginComplete`):
    /// the window finds the entry and its destination waiting, saying it
    /// again once open changes nothing, and login complete goes when it has
    /// shown the destination.
    #[test]
    fn a_window_still_opening_presents_the_login() {
        let (mut state, mut outbox) = state();
        let presents = SessionCommand::PresentsWorld(true);
        state.command(presents, &mut outbox, false, CLOCKS);
        state.set_window_attached(true, &mut outbox);
        state.world.set_player(ENTERING);
        state.follow_entry(true);
        assert!(state.window_holds_login());
        assert!(state.hold_login(LOGIN_CELL));
        let generation = state.transit.snapshot().generation;

        let presents = SessionCommand::PresentsWorld(true);
        state.command(presents, &mut outbox, true, CLOCKS);
        let held = PortalSpaceEvent::LoginDestination {
            generation,
            destination_cell: LOGIN_CELL,
        };
        assert_eq!(
            state.take_portal_events(),
            [PortalSpaceEvent::LoginEntering, held]
        );
        assert!(state.is_login_held());
        assert!(!state.take_login_release());
        state.command(login_shown(generation), &mut outbox, true, CLOCKS);
        assert!(state.take_login_release());
    }

    /// OpenAC `ReadinessHold_NeverRevealsIncompleteWorldAndShowsWaitCueAfterFiveSeconds`:
    /// the reveal records its wait cue once the window has held it five
    /// seconds, not before, and only for the reveal under way.
    #[test]
    fn a_reveal_held_five_seconds_records_its_wait_cue() {
        let (mut state, mut outbox) = entering(true);
        state.hold_login(LOGIN_CELL);
        let generation = state.transit.snapshot().generation;
        let waited = |generation, ms| SessionCommand::RevealWaited {
            generation,
            waited: Duration::from_millis(ms),
        };
        state.command(waited(generation, 4_999), &mut outbox, true, CLOCKS);
        assert!(!state.transit.snapshot().wait_cue_shown);
        state.command(waited(generation + 1, 5_000), &mut outbox, true, CLOCKS);
        assert!(!state.transit.snapshot().wait_cue_shown);
        state.command(waited(generation, 5_000), &mut outbox, true, CLOCKS);
        assert!(state.transit.snapshot().wait_cue_shown);
        assert!(
            state
                .drain_host_events()
                .contains(&HostEvent::Portal(state.transit.snapshot()))
        );
    }

    /// OpenAC keeps updating a minimized window, so its portal presentation
    /// runs on and the arrival completes: a minimized window holds nothing,
    /// and minimizing mid-hold hands the arrival to the session's own
    /// portal clock, which runs on as the window's presentation would.
    #[test]
    fn a_minimized_window_does_not_hold_the_arrival() {
        let (mut state, mut outbox) = in_portal_space(true, 1);
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        assert!(outbox.is_empty());
        state.command(
            SessionCommand::WindowMinimized(true),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(state.held_arrival().is_none());
        let arrived = pass_until_sent(&mut state, &mut outbox).as_secs_f32();
        assert!(ARRIVAL_READY_AT_ONCE.contains(&arrived), "{arrived}");
        assert_eq!(bodies(&mut outbox), [build_login_complete()]);
        assert!(state.transit.snapshot().completed);

        // Minimized before the destination: it is not held.
        let (mut state, mut outbox) = in_portal_space(true, 1);
        state.command(
            SessionCommand::WindowMinimized(true),
            &mut outbox,
            true,
            CLOCKS,
        );
        state.set_window_attached(true, &mut outbox);
        arrive_at(&mut state, &mut outbox, 1, DESTINATION);
        assert!(state.held_arrival().is_none());
        pass_until_sent(&mut state, &mut outbox);
        assert_eq!(bodies(&mut outbox), [build_login_complete()]);
        // Restored, the next arrival is held again.
        state.command(
            SessionCommand::WindowMinimized(false),
            &mut outbox,
            true,
            CLOCKS,
        );
        start_teleport(&mut state, &mut outbox, 2);
        arrive_at(&mut state, &mut outbox, 2, DESTINATION + 1);
        assert!(outbox.is_empty());
        assert!(state.held_arrival().is_some());
    }

    /// What one command sends and shows, from a fresh state.
    fn outcome(command: SessionCommand) -> (Vec<Vec<u8>>, Vec<HostEvent>) {
        let (mut state, mut outbox) = state();
        state.world.set_player(0x5000_000B);
        state.command(command, &mut outbox, true, CLOCKS);
        (bodies(&mut outbox), state.drain_host_events())
    }

    #[test]
    fn a_chat_window_line_goes_to_its_talk_focus() {
        // OpenAC `ChatWindowController` hands the router the window's
        // default channel and tell target with the typed line: a plain line on a tell focus is a tell to that target, on
        // the Say focus it is speech, and a verb still wins over the focus.
        let typed = |text: &str, channel, target: Option<&str>| SessionCommand::ChatInput {
            text: text.into(),
            channel,
            tell_target: target.map(str::to_owned),
            tell_target_guid: 0,
        };
        assert_eq!(
            outcome(typed("hello", ChatChannelKind::Tell, Some("Bob"))),
            outcome(SessionCommand::Tell {
                target: "Bob".into(),
                text: "hello".into()
            })
        );
        assert_eq!(
            outcome(typed("hello", ChatChannelKind::Say, None)),
            outcome(SessionCommand::Chat("hello".into()))
        );
        let (sent, _) = outcome(typed("hello", ChatChannelKind::Say, None));
        assert!(!sent.is_empty(), "speech goes out");
        assert_eq!(
            outcome(typed("/day", ChatChannelKind::Tell, Some("Bob"))),
            outcome(SessionCommand::Chat("/day".into()))
        );
    }

    #[test]
    fn the_player_view_reads_vitals_selection_and_panel_options() {
        let (mut state, _) = state();
        state
            .options
            .set_bit(option_id::COORDINATES_ON_RADAR, false);
        state.options.set_bit(option_id::LOCK_UI, false);
        let empty = state.player_view();
        assert_eq!(empty.health, crate::world::VitalReading::default());
        assert!(!empty.coordinates_on_radar && !empty.ui_locked);
        assert_eq!(empty.selected, None);

        state.world.set_player(0x5000_000B);
        let mut description = crate::world::tests::empty_description();
        for (id, current) in [(7, 40), (8, 50), (9, 60)] {
            description.attributes.push(ac_proto::AttributeEntry {
                id,
                ranks: 10,
                start: 90,
                xp: 0,
                current: Some(current),
            });
        }
        state.world.apply_player_description(&description);
        state.options.set_bit(option_id::COORDINATES_ON_RADAR, true);
        state.options.set_bit(option_id::LOCK_UI, true);
        let view = state.player_view();
        let numbers = state.world.player().unwrap().numbers();
        assert_eq!((view.health, view.stamina, view.mana), {
            let v = PlayerView::default().with_vitals(numbers);
            (v.health, v.stamina, v.mana)
        });
        assert_eq!(
            [view.health.current, view.stamina.current, view.mana.current],
            [Some(40), Some(50), Some(60)]
        );
        assert!(view.health.percent.is_some() && view.health.max.is_some());
        assert!(view.coordinates_on_radar && view.ui_locked);
    }

    #[test]
    fn die_asks_the_player_and_only_a_yes_sends_the_suicide() {
        // OpenAC RuntimeClientCommandDispatcherTests.Die_RequiresRetailConfirmationBeforeSuicide,
        // with the dialog's answer coming back as a command.
        use crate::communication::ClientConfirmation;
        let (mut state, mut outbox) = state();
        let answer = |accepted| SessionCommand::AnswerConfirmation {
            confirmation: ClientConfirmation::Suicide,
            accepted,
        };
        // No question asked: an answer does nothing.
        state.command(answer(true), &mut outbox, true, CLOCKS);
        assert!(bodies(&mut outbox).is_empty());
        state.command(
            SessionCommand::Chat("/die".into()),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(
            state
                .drain_host_events()
                .contains(&HostEvent::Confirmation(ClientConfirmation::Suicide))
        );
        assert!(bodies(&mut outbox).is_empty());
        state.command(answer(false), &mut outbox, true, CLOCKS);
        assert!(bodies(&mut outbox).is_empty());
        state.command(
            SessionCommand::Chat("/die".into()),
            &mut outbox,
            true,
            CLOCKS,
        );
        state.command(answer(true), &mut outbox, true, CLOCKS);
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::client_commands::build_suicide(1)]
        );
        // Answered once; a second yes sends nothing.
        state.command(answer(true), &mut outbox, true, CLOCKS);
        assert!(bodies(&mut outbox).is_empty());
    }

    #[test]
    fn the_clients_questions_wait_their_turn_and_a_follow_up_opens_first() {
        // OpenAC `RetailDialogFactory.MakeDialog`: each question the client
        // asks (`RetailItemConfirmationController`, `ShowConfirmation`) goes
        // into the dialog queue, oldest first, one dialog shown; a dialog
        // made from an answer (the house's second question) is shown before
        // those waiting.
        use crate::communication::ClientConfirmation;
        let (mut state, mut outbox) = state();
        state.world.set_player(0x5000_000A);
        let chat = |state: &mut SessionState, outbox: &mut Outbox, text: &str| {
            state.command(SessionCommand::Chat(text.into()), outbox, true, CLOCKS);
            state.drain_host_events()
        };
        let asked = |events: &[HostEvent]| {
            events
                .iter()
                .filter_map(|e| match e {
                    HostEvent::Confirmation(c) => Some(c.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            asked(&chat(&mut state, &mut outbox, "/house abandon")),
            [ClientConfirmation::AbandonHouse]
        );
        // Asked while the first is open: it waits, nothing is shown yet.
        assert!(asked(&chat(&mut state, &mut outbox, "/die")).is_empty());
        assert_eq!(
            state.communication.pending_confirmation(),
            Some(ClientConfirmation::AbandonHouse)
        );
        // A yes to the first: its follow-up opens before the one waiting.
        let answer = |accepted| SessionCommand::AnswerOpenConfirmation { accepted };
        state.command(answer(true), &mut outbox, true, CLOCKS);
        assert_eq!(
            asked(&state.drain_host_events()),
            [ClientConfirmation::AbandonHouseCertain]
        );
        // A no to that: the waiting question opens.
        state.command(answer(false), &mut outbox, true, CLOCKS);
        assert_eq!(
            asked(&state.drain_host_events()),
            [ClientConfirmation::Suicide]
        );
        assert!(bodies(&mut outbox).is_empty());
        state.command(answer(true), &mut outbox, true, CLOCKS);
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::client_commands::build_suicide(1)]
        );
        assert!(state.communication.open_confirmation().is_none());
    }

    #[test]
    fn fillcomps_clear_empties_the_component_book_and_tells_the_server() {
        // FillComponents_ClearWorksWithoutVendorAndBuyingRequiresOne, carried
        // out by the magic owner.
        let (mut state, mut outbox) = state();
        state.world.set_player(0x5000_000A);
        state
            .world
            .apply_player_description(&crate::world::tests::empty_description());
        state
            .world
            .update_spellbook(|book| book.set_desired_component(691, 5));
        state.command(
            SessionCommand::Chat("/fillcomps clear".into()),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::magic::build_clear_desired_components(1)]
        );
        assert!(
            state
                .world
                .spellbook()
                .unwrap()
                .desired_components()
                .is_empty()
        );
    }

    #[test]
    fn raise_and_train_requests_go_out_in_the_world_only() {
        // OpenAC `CharacterSheetProvider.HandleRaiseRequest` through
        // `WorldSession.SendRaiseAttribute` and friends (the experience
        // field is the low 32 bits, `CharacterActions.BuildAttrOrVital`).
        use crate::character::CharacterCommand as C;
        use ac_proto::character::{build_raise_attribute, build_train_skill};
        let (mut state, mut outbox) = state();
        let raise = C::RaiseAttribute {
            attribute: 1,
            xp: 0x1_0000_0010,
        };
        state.command(SessionCommand::Character(raise), &mut outbox, true, CLOCKS);
        state.command(
            SessionCommand::Character(C::TrainSkill {
                skill: 33,
                credits: 4,
            }),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert_eq!(
            bodies(&mut outbox),
            [
                build_raise_attribute(1, 1, 0x10),
                build_train_skill(2, 33, 4)
            ]
        );
        state.command(SessionCommand::Character(raise), &mut outbox, false, CLOCKS);
        assert!(outbox.is_empty());
        assert!(
            state
                .drain_host_events()
                .iter()
                .any(|e| matches!(e, HostEvent::CommandRefused(_)))
        );
    }

    #[test]
    fn a_ping_goes_out_in_the_world_and_its_answer_times_the_round_trip() {
        // OpenAC WorldSessionLinkStatusTests.RequestAndEmptyPingResponse_*:
        // WorldSession.RequestLinkStatusPing sends the 12-byte ping and the
        // empty PingResponse records the round trip.
        let (mut state, mut outbox) = state();
        state.command(SessionCommand::Ping, &mut outbox, false, CLOCKS);
        assert!(outbox.is_empty());
        state.drain_host_events();
        state.command(SessionCommand::Ping, &mut outbox, true, CLOCKS);
        let sent = bodies(&mut outbox);
        assert_eq!(sent, [ac_proto::social::build_ping_request(1)]);
        assert_eq!(sent[0].len(), 12);
        let response = crate::world::tests::game_event(GameEventType::PING_RESPONSE, &[]);
        let later = Clocks {
            session: CLOCKS.session + Duration::from_millis(125),
            ..CLOCKS
        };
        state.apply(
            &Inbound::parse(&response).unwrap(),
            &mut outbox,
            true,
            later,
        );
        assert_eq!(state.ping.round_trip_seconds(), Some(0.125));
        // The connection's numbers are the runner's to add.
        assert!(matches!(
            state.command(SessionCommand::ShowLinkStatus, &mut outbox, true, CLOCKS),
            Some(SessionCommand::ShowLinkStatus)
        ));
    }

    #[test]
    fn the_servers_question_is_held_until_answered_or_withdrawn() {
        // OpenAC `GameplayConfirmationController`: one server question at a
        // time, a done closes only the matching one, an answer echoes the
        // kind and context; the question reaches the host as a
        // confirmation like the client's own.
        use crate::communication::ClientConfirmation;
        let (mut state, mut outbox) = state();
        state.world.set_player(0x5000_000A);
        let ask = |state: &mut SessionState, outbox: &mut Outbox, kind, context| {
            let body = crate::world::tests::game_event(
                GameEventType::CHARACTER_CONFIRMATION_REQUEST,
                &[kind, context, 0],
            );
            state.apply(&Inbound::parse(&body).unwrap(), outbox, true, CLOCKS);
        };
        ask(&mut state, &mut outbox, 4, 77);
        ask(&mut state, &mut outbox, 1, 78);
        let question = ClientConfirmation::Server {
            confirmation_type: 4,
            context_id: 77,
            message: String::new(),
        };
        assert_eq!(state.communication.server_confirmation(), Some(&question));
        assert!(
            state
                .drain_host_events()
                .contains(&HostEvent::Confirmation(question.clone()))
        );
        let done =
            crate::world::tests::game_event(GameEventType::CHARACTER_CONFIRMATION_DONE, &[1, 77]);
        state.apply(&Inbound::parse(&done).unwrap(), &mut outbox, true, CLOCKS);
        assert!(state.communication.server_confirmation().is_some());
        state.command(
            SessionCommand::AnswerConfirmation {
                confirmation: question.clone(),
                accepted: false,
            },
            &mut outbox,
            true,
            CLOCKS,
        );
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::social::build_confirmation_response(
                1, 4, 77, false
            )]
        );
        assert!(state.communication.server_confirmation().is_none());
        // Answered already: nothing more goes out.
        state.command(
            SessionCommand::AnswerConfirmation {
                confirmation: question,
                accepted: true,
            },
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(outbox.is_empty());
    }

    #[test]
    fn a_question_the_server_withdraws_is_answered_no() {
        // The game's confirmation dialog, closed by the server's done,
        // answers with its result (no): the server keeps a withdrawn
        // question of a kind until that answer comes, and asks no other of
        // that kind meanwhile. Without it a character that missed one
        // yes/no question never saw another until it logged in again.
        use crate::communication::ClientConfirmation;
        let (mut state, mut outbox) = state();
        state.world.set_player(0x5000_000A);
        let request = crate::world::tests::game_event(
            GameEventType::CHARACTER_CONFIRMATION_REQUEST,
            &[7, 41, 0],
        );
        state.apply(
            &Inbound::parse(&request).unwrap(),
            &mut outbox,
            true,
            CLOCKS,
        );
        let question = ClientConfirmation::Server {
            confirmation_type: 7,
            context_id: 41,
            message: String::new(),
        };
        assert_eq!(state.communication.server_confirmation(), Some(&question));
        assert!(outbox.is_empty());

        // A done for another question changes nothing and sends nothing.
        let other =
            crate::world::tests::game_event(GameEventType::CHARACTER_CONFIRMATION_DONE, &[7, 40]);
        state.apply(&Inbound::parse(&other).unwrap(), &mut outbox, true, CLOCKS);
        assert_eq!(state.communication.server_confirmation(), Some(&question));
        assert!(outbox.is_empty());

        // The open one's done closes it, answered no with its kind and id.
        let done =
            crate::world::tests::game_event(GameEventType::CHARACTER_CONFIRMATION_DONE, &[7, 41]);
        state.apply(&Inbound::parse(&done).unwrap(), &mut outbox, true, CLOCKS);
        assert!(state.communication.server_confirmation().is_none());
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::social::build_confirmation_response(
                1, 7, 41, false
            )]
        );

        // A second done, or a late answer from a plugin, sends nothing more.
        state.apply(&Inbound::parse(&done).unwrap(), &mut outbox, true, CLOCKS);
        state.command(
            SessionCommand::AnswerConfirmation {
                confirmation: question,
                accepted: true,
            },
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(outbox.is_empty());

        // The next question of the kind opens.
        let next = crate::world::tests::game_event(
            GameEventType::CHARACTER_CONFIRMATION_REQUEST,
            &[7, 42, 0],
        );
        state.apply(&Inbound::parse(&next).unwrap(), &mut outbox, true, CLOCKS);
        assert!(matches!(
            state.communication.server_confirmation(),
            Some(ClientConfirmation::Server { context_id: 42, .. })
        ));
    }

    #[test]
    fn an_item_use_question_goes_to_the_host_and_a_yes_sends_the_use() {
        // OpenAC `RetailItemConfirmationControllerTests.VolatileRareSendsUseOnlyAfterPositiveFactoryCallback`
        // and `RejectedPlayerKillerAltarDoesNotSendUse`, through the
        // session: the question reaches the host as a confirmation, and the
        // answer comes back as a command.
        use crate::communication::{ClientConfirmation, ItemUseConfirmation};
        use ac_core::items::{ItemUseable, PublicWeenieFlags};
        use ac_proto::{CreateObject, ModelData, PhysicsTimestamps, PublicWeenieDesc};
        const PLAYER: u32 = 0x5000_000A;
        const RARE: u32 = 0x6000_0010;
        let (mut state, mut outbox) = state();
        state.world.set_player(PLAYER);
        state
            .options
            .set_bit(crate::character::option_id::CONFIRM_VOLATILE_RARE_USE, true);
        for (guid, desc) in [
            (
                PLAYER,
                PublicWeenieDesc {
                    name: "Horan".into(),
                    object_description_flags: PublicWeenieFlags::PLAYER.bits(),
                    ..PublicWeenieDesc::default()
                },
            ),
            (
                RARE,
                PublicWeenieDesc {
                    name: "Rare".into(),
                    object_description_flags: PublicWeenieFlags::VOLATILE_RARE.bits(),
                    useability: Some(ItemUseable::CONTAINED.bits()),
                    container_id: Some(PLAYER),
                    ..PublicWeenieDesc::default()
                },
            ),
        ] {
            let message = Inbound::CreateObject(Box::new(CreateObject {
                guid,
                model: ModelData::default(),
                physics: crate::world::tests::physics(
                    PhysicsTimestamps {
                        instance: 1,
                        ..PhysicsTimestamps::default()
                    },
                    None,
                ),
                weenie: Some(desc),
            }));
            state.apply(&message, &mut outbox, true, CLOCKS);
        }
        state.drain_host_events();
        let question = ClientConfirmation::ItemUse {
            kind: ItemUseConfirmation::VolatileRare,
            object_id: RARE,
        };
        let use_rare = SessionCommand::Item(ItemCommand::Use(ObjectRef::Guid(RARE)));
        let answer = |accepted| SessionCommand::AnswerConfirmation {
            confirmation: question.clone(),
            accepted,
        };
        state.command(use_rare.clone(), &mut outbox, true, CLOCKS);
        assert!(bodies(&mut outbox).is_empty());
        assert!(
            state
                .drain_host_events()
                .contains(&HostEvent::Confirmation(question.clone()))
        );
        state.command(answer(false), &mut outbox, true, CLOCKS);
        assert!(bodies(&mut outbox).is_empty(), "a no sends nothing");
        // A second use inside the 200 ms pacing is swallowed; later it asks again.
        let later = Clocks {
            session: CLOCKS.session + Duration::from_secs(1),
            ..CLOCKS
        };
        state.command(use_rare, &mut outbox, true, later);
        state.command(answer(true), &mut outbox, true, later);
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::inventory::build_use(1, RARE)]
        );
    }

    #[test]
    fn a_mana_stone_drain_is_asked_and_a_yes_sends_the_targeted_use() {
        // OpenAC v0.1.25 (#217)
        // `EmptyManaStone_OnlyConfirmedValidTargetIsSent`, through the
        // session: the question reaches the host, a yes comes back as a
        // command and the targeted use goes out.
        use crate::communication::ClientConfirmation;
        use ac_core::items::{ItemType, ItemUseable, PublicWeenieFlags};
        use ac_proto::{CreateObject, ModelData, PhysicsTimestamps, PublicWeenieDesc};
        const PLAYER: u32 = 0x5000_000A;
        const RARE: u32 = 0x6000_0010;
        const STONE: u32 = 0x6000_0011;
        let (mut state, mut outbox) = state();
        state.world.set_player(PLAYER);
        for (guid, desc) in [
            (
                PLAYER,
                PublicWeenieDesc {
                    name: "Horan".into(),
                    object_description_flags: PublicWeenieFlags::PLAYER.bits(),
                    ..PublicWeenieDesc::default()
                },
            ),
            (
                RARE,
                PublicWeenieDesc {
                    name: "Rare".into(),
                    item_type: ItemType::MISC.bits(),
                    useability: Some(ItemUseable::CONTAINED.bits()),
                    container_id: Some(PLAYER),
                    ..PublicWeenieDesc::default()
                },
            ),
            (
                STONE,
                PublicWeenieDesc {
                    name: "Mana Stone".into(),
                    item_type: ItemType::MANA_STONE.bits(),
                    useability: Some(0x0008_0008),
                    target_type: Some(ItemType::MISC.bits()),
                    container_id: Some(PLAYER),
                    ..PublicWeenieDesc::default()
                },
            ),
        ] {
            let message = Inbound::CreateObject(Box::new(CreateObject {
                guid,
                model: ModelData::default(),
                physics: crate::world::tests::physics(
                    PhysicsTimestamps {
                        instance: 1,
                        ..PhysicsTimestamps::default()
                    },
                    None,
                ),
                weenie: Some(desc),
            }));
            state.apply(&message, &mut outbox, true, CLOCKS);
        }
        state.drain_host_events();
        let item = |command| SessionCommand::Item(command);
        state.command(
            item(ItemCommand::Use(ObjectRef::Guid(STONE))),
            &mut outbox,
            true,
            CLOCKS,
        );
        state.command(
            item(ItemCommand::OfferTarget(ObjectRef::Guid(RARE))),
            &mut outbox,
            true,
            CLOCKS,
        );
        assert!(bodies(&mut outbox).is_empty(), "nothing before the answer");
        let question = ClientConfirmation::ManaStoneDrain {
            stone: STONE,
            target: RARE,
            message: "Are you sure you want to attempt to destroy your Rare and drain its mana into this stone?".into(),
        };
        assert!(
            state
                .drain_host_events()
                .contains(&HostEvent::Confirmation(question.clone()))
        );
        state.command(
            SessionCommand::AnswerConfirmation {
                confirmation: question,
                accepted: true,
            },
            &mut outbox,
            true,
            CLOCKS,
        );
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::inventory::build_use_with_target(1, STONE, RARE)]
        );
    }

    #[test]
    fn an_answer_naming_no_question_goes_to_the_dialog_on_top() {
        // The console's `/confirm yes|no` names no question: it answers the
        // newer of the client's own (`/die`) and the server's (a swear, an
        // abandon), with the server's kind and context echoed.
        let (mut state, mut outbox) = state();
        state.world.set_player(0x5000_000A);
        let answer = |accepted| SessionCommand::AnswerOpenConfirmation { accepted };
        // Nothing open: nothing goes out.
        state.command(answer(true), &mut outbox, true, CLOCKS);
        assert!(bodies(&mut outbox).is_empty());
        state.command(
            SessionCommand::Chat("/die".into()),
            &mut outbox,
            true,
            CLOCKS,
        );
        let body = crate::world::tests::game_event(
            GameEventType::CHARACTER_CONFIRMATION_REQUEST,
            &[1, 91, 0],
        );
        state.apply(&Inbound::parse(&body).unwrap(), &mut outbox, true, CLOCKS);
        // The server asked last: its question is answered first.
        state.command(answer(true), &mut outbox, true, CLOCKS);
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::social::build_confirmation_response(
                1, 1, 91, true
            )]
        );
        // Then the client's own: a no sends nothing and closes it.
        state.command(answer(false), &mut outbox, true, CLOCKS);
        assert!(bodies(&mut outbox).is_empty());
        assert!(state.communication.open_confirmation().is_none());
    }

    #[test]
    fn abandoning_a_house_is_asked_twice_and_only_two_yeses_send_it() {
        // OpenAC RuntimeClientCommandDispatcher.Execute (HouseAbandon): the
        // first question, then on a yes the second, then on a yes
        // ClientCommandRequests.BuildAbandonHouse (0x021F).
        use crate::communication::ClientConfirmation;
        let (mut state, mut outbox) = state();
        state.world.set_player(0x5000_000A);
        let ask = |state: &mut SessionState, outbox: &mut Outbox| {
            state.command(
                SessionCommand::Chat("/house abandon".into()),
                outbox,
                true,
                CLOCKS,
            );
            state.drain_host_events()
        };
        let answer = |accepted| SessionCommand::AnswerOpenConfirmation { accepted };
        // A no to the first question ends it.
        assert!(
            ask(&mut state, &mut outbox)
                .contains(&HostEvent::Confirmation(ClientConfirmation::AbandonHouse))
        );
        state.command(answer(false), &mut outbox, true, CLOCKS);
        assert!(bodies(&mut outbox).is_empty());
        assert!(state.communication.open_confirmation().is_none());
        // A yes asks again; a no to that sends nothing.
        ask(&mut state, &mut outbox);
        state.command(answer(true), &mut outbox, true, CLOCKS);
        assert!(state.drain_host_events().contains(&HostEvent::Confirmation(
            ClientConfirmation::AbandonHouseCertain
        )));
        assert!(bodies(&mut outbox).is_empty());
        state.command(answer(false), &mut outbox, true, CLOCKS);
        assert!(bodies(&mut outbox).is_empty());
        // Two yeses abandon it.
        ask(&mut state, &mut outbox);
        state.command(answer(true), &mut outbox, true, CLOCKS);
        state.command(answer(true), &mut outbox, true, CLOCKS);
        assert_eq!(
            bodies(&mut outbox),
            [ac_proto::house::build_abandon_house(1)]
        );
    }

    #[test]
    fn the_description_loads_the_shortcut_bar_and_a_block_repeats_it() {
        // OpenAC `GameEventWiring` hands the description's shortcuts to the
        // store; `CharacterOptionsBlobSource.Capture` reads the live store.
        use crate::inventory::ItemCommand;
        let (mut state, mut outbox) = state();
        state.world.set_player(0x5000_000B);
        let shortcuts = [ac_proto::Shortcut {
            index: 0,
            object_id: 0x6000_0001,
            spell_id: 0,
        }];
        state.inventory.load_shortcuts(&shortcuts);
        state.options.replace(0, 0, true);
        state.command(
            SessionCommand::Item(ItemCommand::AddShortcut(ac_core::items::ShortcutEntry {
                index: 4,
                object_id: 0x6000_0002,
                spell_id: 0,
            })),
            &mut outbox,
            true,
            CLOCKS,
        );
        bodies(&mut outbox);
        state.options.set_bit(option_id::DISPLAY_TIME_STAMPS, true);
        state.options.mark_dirty(CLOCKS.session);
        state.save_options(&mut outbox);
        let mut expected = CharacterOptions::new();
        expected.replace(state.options.options1(), state.options.options2(), true);
        expected.echo_shortcuts(state.inventory.shortcuts());
        assert_eq!(state.inventory.shortcuts().count(), 2);
        assert_eq!(bodies(&mut outbox), [expected.build_block(2)]);
    }
}

#[cfg(test)]
mod list_tests {
    //! The object list (`/objects`): every object the world holds, at the
    //! place OpenAC's `RuntimeWorldObjectProjection.Project` reads (the live
    //! body when the session's physics moves it, else the server's last
    //! position), nearest to the player first.

    use super::*;
    use crate::world::tests::{create, physics, position, stamps};
    use ac_proto::{CreateObject, Inbound, ModelData, PhysicsAttachment};

    const PLAYER: u32 = 0x5000_000A;

    fn place(world: &mut World, guid: u32, cell: u32, x: f32) {
        world.apply(&create(guid, stamps(1, 1), Some(position(cell, x))));
    }

    #[test]
    fn objects_list_nearest_first_and_unplaced_last() {
        let mut world = World::new();
        world.set_player(PLAYER);
        place(&mut world, PLAYER, 0xA9B4_0001, 10.0);
        place(&mut world, 0x7000_0003, 0xA9B4_0001, 40.0); // 30 m
        place(&mut world, 0x7000_0001, 0xA9B4_0001, 15.0); // 5 m
        place(&mut world, 0x7000_0004, 0xAAB4_0001, 10.0); // next landblock east: 192 m
        place(&mut world, 0x7000_0002, 0xA9B4_0001, 5.0); // 5 m the other way
        // Held by a parent: no place, listed last with its parent.
        let mut held = physics(stamps(1, 1), None);
        held.parent = Some(PhysicsAttachment {
            guid: 0x7000_0001,
            location_id: 1,
        });
        world.apply(&Inbound::CreateObject(Box::new(CreateObject {
            guid: 0x7000_0005,
            model: ModelData::default(),
            physics: held,
            weenie: None,
        })));

        let list = list_objects(&world);
        let order: Vec<u32> = list.iter().map(|o| o.guid).collect();
        assert_eq!(
            order,
            [
                PLAYER,
                0x7000_0001,
                0x7000_0002,
                0x7000_0003,
                0x7000_0004,
                0x7000_0005
            ],
            "nearest first, equal distances by id, unplaced last"
        );
        assert_eq!(list[0].distance, Some(0.0));
        assert_eq!(list[1].distance, Some(5.0));
        assert_eq!(list[3].distance, Some(30.0));
        assert_eq!(list[4].distance, Some(192.0));
        assert_eq!(list[5].distance, None);
        assert_eq!(list[5].parent, Some(0x7000_0001));
        assert_eq!(list[5].cell_id, None);
        assert_eq!(list[1].name, None, "no description, no name");
    }

    #[test]
    fn a_simulated_body_is_listed_where_it_is_now() {
        let mut world = World::new();
        world.set_player(PLAYER);
        place(&mut world, PLAYER, 0xA9B4_0001, 10.0);
        place(&mut world, 0x7000_0001, 0xA9B4_0001, 50.0);
        // The session's physics carried the body 20 m closer since the
        // server's last word.
        world.set_live_position(0x7000_0001, position(0xA9B4_0001, 30.0));
        let list = list_objects(&world);
        let body = list.iter().find(|o| o.guid == 0x7000_0001).unwrap();
        assert_eq!(body.origin, Some([30.0, 10.0, 0.0]));
        assert_eq!(body.distance, Some(20.0));
    }

    #[test]
    fn the_session_tick_forgets_an_object_out_of_range_for_twenty_five_seconds() {
        // OpenAC HeadlessEntityLivenessTests: a host without a window
        // expires on the same schedule.
        let mut state = SessionState::new(crate::communication::CommunicationPaths::default());
        let mut outbox = crate::session::Outbox::new();
        state.world.set_player(PLAYER);
        place(&mut state.world, PLAYER, 0x3032_0001, 10.0);
        place(&mut state.world, 0x7000_0001, 0xA9B4_0001, 10.0);
        place(&mut state.world, 0x7000_0002, 0x3133_0020, 10.0);
        let tick = |state: &mut SessionState, outbox: &mut crate::session::Outbox, s: u64| {
            state.tick(
                outbox,
                true,
                Clocks {
                    wall_unix_ms: 0,
                    session: Duration::from_secs(s),
                },
            );
        };
        // The far creature is a corpse: its death leaves with it (OpenAC
        // v0.1.25 2946647f
        // `VisibilityExpiryForgetsTheDepartedCreaturesDeath`).
        let incarnation = state.world.object(0x7000_0001).unwrap().key().incarnation;
        let death = Inbound::UpdateMotion(Box::new(ac_proto::UpdateMotion {
            guid: 0x7000_0001,
            instance_sequence: incarnation,
            movement_sequence: 2,
            server_control_sequence: 0,
            is_autonomous: false,
            movement: ac_proto::MovementData {
                movement_type: 0,
                motion_flags: 0,
                current_style: 0x003D,
                movement: ac_proto::Movement::Interpreted {
                    state: ac_proto::InterpretedMotionState {
                        forward_command: Some(0x0011),
                        ..ac_proto::InterpretedMotionState::default()
                    },
                    sticky_object: None,
                },
            },
        }));
        state.apply(&death, &mut outbox, true, Clocks::default());
        assert!(state.gameplay.deaths().is_dead(0x7000_0001));
        for second in 1..=24 {
            tick(&mut state, &mut outbox, second);
        }
        assert_eq!(state.world.object_count(), 3);
        tick(&mut state, &mut outbox, 25);
        tick(&mut state, &mut outbox, 26);
        assert!(state.world.object(0x7000_0001).is_none());
        assert!(state.world.object(0x7000_0002).is_some());
        assert!(state.world.object(PLAYER).is_some());
        assert!(!state.gameplay.deaths().is_dead(0x7000_0001));
    }

    #[test]
    fn with_no_player_object_every_distance_is_unknown() {
        let mut world = World::new();
        place(&mut world, 0x7000_0002, 0xA9B4_0001, 5.0);
        place(&mut world, 0x7000_0001, 0xA9B4_0001, 50.0);
        let list = list_objects(&world);
        assert!(list.iter().all(|o| o.distance.is_none()));
        assert_eq!(
            list.iter().map(|o| o.guid).collect::<Vec<_>>(),
            [0x7000_0001, 0x7000_0002]
        );
    }

    /// The player at the origin and two monsters placed, the first selected.
    fn selected_monster() -> (SessionState, Outbox) {
        let mut state = SessionState::new(CommunicationPaths::default());
        let outbox = Outbox::new();
        state.world.set_player(PLAYER);
        place(&mut state.world, PLAYER, 0xA9B4_0001, 10.0);
        let Inbound::CreateObject(mut monster) =
            create(0x7000_0001, stamps(1, 1), Some(position(0xA9B4_0001, 15.0)))
        else {
            unreachable!()
        };
        monster.weenie = Some(ac_proto::PublicWeenieDesc {
            name: "Drudge".into(),
            item_type: ac_core::items::ItemType::CREATURE.bits(),
            ..ac_proto::PublicWeenieDesc::default()
        });
        state.world.apply(&Inbound::CreateObject(monster));
        place(&mut state.world, 0x7000_0002, 0xA9B4_0001, 20.0);
        let mut state = state;
        let mut outbox = outbox;
        state.command(
            SessionCommand::Gameplay(crate::gameplay::GameplayCommand::Select(
                crate::inventory::ObjectRef::Guid(0x7000_0001),
            )),
            &mut outbox,
            true,
            Clocks::default(),
        );
        assert_eq!(state.gameplay.selection().selected(), Some(0x7000_0001));
        // Whatever the selection sent (a health query) is not the test's.
        outbox.drain().for_each(drop);
        (state, outbox)
    }

    #[test]
    fn the_selection_keys_that_need_the_inventory_too() {
        // OpenAC `SelectionInteractionController`: the self key offers the
        // character to a mode waiting for a target (here the examine mode,
        // which appraises it) and otherwise selects it; the use-corpse key
        // selects the nearest unopened corpse and uses it.
        use crate::gameplay::GameplayCommand as G;
        use crate::gameplay::selection_cycle::SelectionCycleDirection as D;
        const CORPSE: u32 = 0x7000_00C5;
        let clocks = Clocks::default();
        let (mut state, mut outbox) = selected_monster();
        state.command(
            SessionCommand::Item(ItemCommand::EnterExamineMode),
            &mut outbox,
            true,
            clocks,
        );
        state.command(
            SessionCommand::Gameplay(G::SelectSelf),
            &mut outbox,
            true,
            clocks,
        );
        assert_eq!(state.gameplay.selection().selected(), Some(0x7000_0001));
        let sent: Vec<Vec<u8>> = outbox.drain().map(|o| o.body).collect();
        assert_eq!(sent, [ac_proto::appraise::build_appraise(1, PLAYER)]);
        state.command(
            SessionCommand::Gameplay(G::SelectSelf),
            &mut outbox,
            true,
            clocks,
        );
        assert_eq!(state.gameplay.selection().selected(), Some(PLAYER));

        let Inbound::CreateObject(mut corpse) =
            create(CORPSE, stamps(1, 1), Some(position(0xA9B4_0001, 11.0)))
        else {
            unreachable!()
        };
        corpse.weenie = Some(ac_proto::PublicWeenieDesc {
            name: "Corpse of Drudge".into(),
            item_type: ac_core::items::ItemType::CONTAINER.bits(),
            object_description_flags: (ac_core::items::PublicWeenieFlags::CORPSE
                | ac_core::items::PublicWeenieFlags::OPENABLE)
                .bits(),
            useability: Some(ac_core::items::ItemUseable::REMOTE.bits()),
            items_capacity: Some(120),
            ..ac_proto::PublicWeenieDesc::default()
        });
        state.world.apply(&Inbound::CreateObject(corpse));
        outbox.drain().for_each(drop);
        state.command(
            SessionCommand::Gameplay(G::UseUnopenedCorpse(D::Closest)),
            &mut outbox,
            true,
            clocks,
        );
        assert_eq!(state.gameplay.selection().selected(), Some(CORPSE));
        let sent: Vec<Vec<u8>> = outbox.drain().map(|o| o.body).collect();
        let used = |body: &Vec<u8>| {
            let sequence = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            *body == ac_proto::inventory::build_use(sequence, CORPSE)
        };
        assert!(sent.iter().any(used), "{sent:?}");
    }

    #[test]
    fn the_selection_lets_go_of_an_object_that_leaves_the_world() {
        // OpenAC SelectionLifetimeParityTests over RuntimeSelectionEntityFollower:
        // a delete or a hide clears it, another object's delete and a
        // fresh incarnation of the selected one leave it alone.
        use crate::gameplay::SelectionReason;
        let clocks = Clocks::default();
        let (mut state, mut outbox) = selected_monster();
        let delete = |guid| {
            Inbound::DeleteObject(ac_proto::DeleteObject {
                guid,
                instance_sequence: 1,
            })
        };
        state.apply(&delete(0x7000_0002), &mut outbox, true, clocks);
        assert_eq!(state.gameplay.selection().selected(), Some(0x7000_0001));
        // Sent again as a new incarnation: still selected.
        state.apply(
            &create(0x7000_0001, stamps(2, 1), Some(position(0xA9B4_0001, 16.0))),
            &mut outbox,
            true,
            clocks,
        );
        assert_eq!(state.gameplay.selection().selected(), Some(0x7000_0001));
        state.apply(
            &Inbound::DeleteObject(ac_proto::DeleteObject {
                guid: 0x7000_0001,
                instance_sequence: 2,
            }),
            &mut outbox,
            true,
            clocks,
        );
        assert_eq!(state.gameplay.selection().selected(), None);
        assert_eq!(state.gameplay.selection().previous(), Some(0x7000_0001));

        // Hidden by its physics state.
        let (mut state, mut outbox) = selected_monster();
        state.apply(
            &Inbound::SetState(ac_proto::SetState {
                guid: 0x7000_0001,
                physics_state: ac_core::physics::PhysicsState::HIDDEN.bits(),
                instance_sequence: 1,
                state_sequence: 2,
            }),
            &mut outbox,
            true,
            clocks,
        );
        assert_eq!(state.gameplay.selection().selected(), None);
        let _ = SelectionReason::Cleared;

        // Picked up out of the world.
        let (mut state, mut outbox) = selected_monster();
        state.apply(
            &Inbound::PickupEvent(ac_proto::PickupEvent {
                guid: 0x7000_0001,
                instance_sequence: 1,
                position_sequence: 2,
            }),
            &mut outbox,
            true,
            clocks,
        );
        assert_eq!(state.gameplay.selection().selected(), None);
    }

    #[test]
    fn the_use_examine_and_pickup_keys_act_on_the_selection() {
        // OpenAC RuntimeItemInteraction.UseSelectedOrEnterMode,
        // ExamineSelectedOrEnterMode and DirectGameRuntimeCommandAdapter.PickUpSelected
        // (a creature is refused).
        use crate::inventory::InteractionMode;
        let clocks = Clocks::default();
        let mut state = SessionState::new(CommunicationPaths::default());
        let mut outbox = Outbox::new();
        // Nothing selected: the modes wait for a click.
        state.command(
            SessionCommand::Item(ItemCommand::UseSelected),
            &mut outbox,
            true,
            clocks,
        );
        assert_eq!(state.inventory.interaction_mode(), InteractionMode::Use);
        state.command(
            SessionCommand::Item(ItemCommand::ExamineSelected),
            &mut outbox,
            true,
            clocks,
        );
        assert_eq!(state.inventory.interaction_mode(), InteractionMode::Examine);
        // The pick-up key with nothing selected says so
        // (`SelectionInteractionController.HandleInputAction`); the
        // place-in-inventory key does nothing.
        state.command(
            SessionCommand::Item(ItemCommand::PickUpSelected),
            &mut outbox,
            true,
            clocks,
        );
        state.command(
            SessionCommand::Item(ItemCommand::PlaceSelectedInPack),
            &mut outbox,
            true,
            clocks,
        );
        assert!(outbox.is_empty());
        assert_eq!(
            status_lines(&mut state),
            [crate::inventory::pickup::NOTHING_SELECTED]
        );
        // A creature selected is never picked up, in the game's words
        // (`SelectionInteractionController.ValidatePickupTarget`); examining
        // it appraises it.
        let (mut state, mut outbox) = selected_monster();
        state.command(
            SessionCommand::Item(ItemCommand::PickUpSelected),
            &mut outbox,
            true,
            clocks,
        );
        assert!(outbox.is_empty());
        assert_eq!(
            status_lines(&mut state),
            [crate::inventory::pickup::CANNOT_PICK_UP_CREATURES]
        );
        state.command(
            SessionCommand::Item(ItemCommand::ExamineSelected),
            &mut outbox,
            true,
            clocks,
        );
        assert_eq!(
            outbox.drain().map(|o| o.body).collect::<Vec<_>>(),
            [ac_proto::appraise::build_appraise(1, 0x7000_0001)]
        );
    }

    /// The status box's lines, newest first (a tick shows what waits).
    fn status_lines(state: &mut SessionState) -> Vec<String> {
        state.tick(&mut Outbox::new(), true, Clocks::default());
        state
            .communication
            .spew_box()
            .visible()
            .iter()
            .map(|e| e.text.clone())
            .collect()
    }

    /// [`selected_monster`] with a gem in the player's main pack.
    const GEM: u32 = 0x6000_0001;
    fn monster_and_gem() -> (SessionState, Outbox) {
        let (mut state, outbox) = selected_monster();
        let Inbound::CreateObject(mut gem) = create(GEM, stamps(1, 1), None) else {
            unreachable!()
        };
        gem.weenie = Some(ac_proto::PublicWeenieDesc {
            name: "Gem".into(),
            item_type: ac_core::items::ItemType::GEM.bits(),
            container_id: Some(PLAYER),
            stack_size: Some(5),
            max_stack_size: Some(100),
            ..ac_proto::PublicWeenieDesc::default()
        });
        state.world.apply(&Inbound::CreateObject(gem));
        (state, outbox)
    }

    fn key(state: &mut SessionState, outbox: &mut Outbox, item: ItemCommand) {
        state.command(SessionCommand::Item(item), outbox, true, Clocks::default());
    }

    fn select(state: &mut SessionState, outbox: &mut Outbox, guid: u32) {
        let select = GameplayCommand::Select(crate::inventory::ObjectRef::Guid(guid));
        state.command(
            SessionCommand::Gameplay(select),
            outbox,
            true,
            Clocks::default(),
        );
        outbox.drain().for_each(drop);
    }

    #[test]
    fn the_give_key_gives_the_selection_to_the_creature_selected_before_it() {
        // OpenAC `SelectionInteractionController.GiveSelectionToPreviousTarget`
        // (`SelectionGiveToTarget`): the selection is placed on the previous
        // selection as a drag onto it would be (`PlaceSelectedIn3D`, a gift
        // of the split amount), and the creature becomes the selection.
        let (mut state, mut outbox) = monster_and_gem();
        select(&mut state, &mut outbox, GEM);
        assert_eq!(state.gameplay.selection().previous(), Some(0x7000_0001));
        key(
            &mut state,
            &mut outbox,
            ItemCommand::GiveSelectedToPrevious { amount: 2 },
        );
        assert_eq!(
            outbox.drain().map(|o| o.body).collect::<Vec<_>>(),
            [ac_proto::inventory::build_give_object(
                1,
                0x7000_0001,
                GEM,
                2
            )]
        );
        assert_eq!(state.gameplay.selection().selected(), Some(0x7000_0001));
        assert!(status_lines(&mut state).is_empty());
    }

    #[test]
    fn a_pickup_that_joins_a_carried_stack_selects_that_stack() {
        // OpenAC `InventoryController.OnMergeAttempted` (every merge the
        // runtime sends selects the stack it joins), from the game's merge
        // attempt, which selects the target after sending the merge. The
        // loose gem picked up leaves the world; the joined stack stays the
        // selection and its new size is what the selection shows.
        const LOOSE: u32 = 0x6000_0002;
        let (mut state, mut outbox) = monster_and_gem();
        let Inbound::CreateObject(mut loose) =
            create(LOOSE, stamps(1, 1), Some(position(0xA9B4_0001, 11.0)))
        else {
            unreachable!()
        };
        loose.weenie = Some(ac_proto::PublicWeenieDesc {
            name: "Gem".into(),
            item_type: ac_core::items::ItemType::GEM.bits(),
            stack_size: Some(1),
            max_stack_size: Some(100),
            ..ac_proto::PublicWeenieDesc::default()
        });
        state.world.apply(&Inbound::CreateObject(loose));
        select(&mut state, &mut outbox, LOOSE);
        key(&mut state, &mut outbox, ItemCommand::PickUpSelected);
        assert_eq!(
            outbox.drain().map(|o| o.body).collect::<Vec<_>>(),
            [ac_proto::inventory::build_stackable_merge(1, LOOSE, GEM, 1)]
        );
        assert_eq!(state.gameplay.selection().selected(), Some(GEM));
        // The server's answer: the loose stack goes, the carried one grows.
        let clocks = Clocks::default();
        for message in [
            Inbound::InventoryRemoveObject(ac_proto::InventoryRemoveObject { guid: LOOSE }),
            Inbound::DeleteObject(ac_proto::DeleteObject {
                guid: LOOSE,
                instance_sequence: 1,
            }),
            Inbound::SetStackSize(ac_proto::SetStackSize {
                sequence: 1,
                guid: GEM,
                stack_size: 6,
                value: 60,
            }),
        ] {
            state.apply(&message, &mut outbox, true, clocks);
        }
        assert_eq!(state.gameplay.selection().selected(), Some(GEM));
        assert_eq!(state.world.item(GEM).map(|g| g.stack_size), Some(6));
    }

    #[test]
    fn the_give_key_without_a_creature_before_the_selection_says_so() {
        // OpenAC `GiveSelectionToPreviousTarget`: nothing selected, nothing
        // before it, the same object, or something that is not a creature
        // (here the gem itself, and an unnamed object) is refused with the
        // retail line (sent with its newline, which the status box drops);
        // nothing is sent.
        assert_eq!(
            crate::inventory::pickup::GIVE_NEEDS_A_CREATURE,
            "You must select a creature or a character to give that to.\n"
        );
        let said = "You must select a creature or a character to give that to.";
        // Nothing selected.
        let (mut state, mut outbox) = monster_and_gem();
        state.command(
            SessionCommand::Gameplay(GameplayCommand::ClearSelection),
            &mut outbox,
            true,
            Clocks::default(),
        );
        key(
            &mut state,
            &mut outbox,
            ItemCommand::GiveSelectedToPrevious { amount: 0 },
        );
        assert!(outbox.is_empty());
        assert_eq!(status_lines(&mut state), [said]);
        // The object before it is no creature.
        let (mut state, mut outbox) = monster_and_gem();
        select(&mut state, &mut outbox, 0x7000_0002);
        select(&mut state, &mut outbox, GEM);
        key(
            &mut state,
            &mut outbox,
            ItemCommand::GiveSelectedToPrevious { amount: 0 },
        );
        assert!(outbox.is_empty());
        assert_eq!(status_lines(&mut state), [said]);
        assert_eq!(state.gameplay.selection().selected(), Some(GEM));
    }

    #[test]
    fn the_drop_key_drops_what_the_player_carries_and_refuses_the_rest() {
        // OpenAC `SelectionInteractionController.DropSelection`
        // (`SelectionDrop`): nothing selected does nothing; what the player
        // does not carry is refused with the retail line; what it carries
        // is placed on the ground (`PlaceSelectedIn3D` with no target).
        let (mut state, mut outbox) = monster_and_gem();
        key(
            &mut state,
            &mut outbox,
            ItemCommand::DropSelected { amount: 0 },
        );
        assert!(outbox.is_empty());
        assert_eq!(status_lines(&mut state), ["You must pick that up first"]);

        let (mut state, mut outbox) = monster_and_gem();
        state.command(
            SessionCommand::Gameplay(GameplayCommand::ClearSelection),
            &mut outbox,
            true,
            Clocks::default(),
        );
        key(
            &mut state,
            &mut outbox,
            ItemCommand::DropSelected { amount: 0 },
        );
        assert!(outbox.is_empty());
        assert!(status_lines(&mut state).is_empty());

        let (mut state, mut outbox) = monster_and_gem();
        select(&mut state, &mut outbox, GEM);
        key(
            &mut state,
            &mut outbox,
            ItemCommand::DropSelected { amount: 0 },
        );
        assert_eq!(
            outbox.drain().map(|o| o.body).collect::<Vec<_>>(),
            [ac_proto::inventory::build_drop_item(1, GEM)]
        );
        assert!(status_lines(&mut state).is_empty());
    }

    #[test]
    fn escape_cancels_the_target_mode_then_the_selection_then_opens_gameplay_options() {
        // OpenAC GameplayInputCommandControllerTests
        // .Escape_PreservesRetailTargetThenGameplayOptionsPriority, with the
        // selection controller's deselect between them
        // (SelectionInteractionController.HandleInputAction). No body: it
        // stands still and charges no jump.
        use crate::communication::WindowRequest;
        use crate::inventory::InteractionMode;
        let clocks = Clocks::default();
        let escape = SessionCommand::Gameplay(GameplayCommand::Escape);
        let (mut state, mut outbox) = selected_monster();
        state.command(
            SessionCommand::Item(ItemCommand::EnterExamineMode),
            &mut outbox,
            true,
            clocks,
        );
        assert_eq!(state.inventory.interaction_mode(), InteractionMode::Examine);
        // The target mode goes first; the selection stays.
        state.command(escape.clone(), &mut outbox, true, clocks);
        assert_eq!(state.inventory.interaction_mode(), InteractionMode::None);
        assert!(state.gameplay.selection().selected().is_some());
        assert!(state.communication.take_window_requests().is_empty());
        // Then the selection.
        state.command(escape.clone(), &mut outbox, true, clocks);
        assert_eq!(state.gameplay.selection().selected(), None);
        assert!(state.communication.take_window_requests().is_empty());
        // Then the options window's gameplay page.
        state.command(escape, &mut outbox, true, clocks);
        assert_eq!(
            state.communication.take_window_requests(),
            [WindowRequest::GameplayOptionsPage]
        );
    }

    #[test]
    fn every_owner_forgets_the_session_when_its_generation_ends() {
        // OpenAC RuntimeGameplayOwnershipTests: populated owners converge to
        // empty when the session's life ends (here: the generation's end,
        // which leaves the world and empties it).
        let words = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        let event = |kind: GameEventType, payload: &[u8]| {
            let mut body = words(&[ac_proto::Opcode::GameEvent.value(), PLAYER, 1, kind.0]);
            body.extend_from_slice(payload);
            body
        };
        let clocks = Clocks::default();
        let (mut state, mut outbox) = selected_monster();
        for body in [
            event(GameEventType::CHARACTER_TITLE, &words(&[1, 13, 1, 13])),
            event(
                GameEventType::QUERY_ITEM_MANA_RESPONSE,
                &words(&[0x7000_0002, 0.5f32.to_bits(), 1]),
            ),
        ] {
            state.apply(&Inbound::parse(&body).unwrap(), &mut outbox, true, clocks);
        }
        state.command(
            SessionCommand::Item(ItemCommand::AddShortcut(ac_core::items::ShortcutEntry {
                index: 0,
                object_id: 0x7000_0002,
                spell_id: 0,
            })),
            &mut outbox,
            true,
            clocks,
        );
        state.options.set_bit(option_id::AUTO_TARGET, false);
        assert_eq!(state.gameplay.titles().count(), 1);
        assert_eq!(state.inventory.item_mana().count(), 1);
        assert_eq!(state.inventory.shortcuts().count(), 1);
        assert!(state.gameplay.selection().selected().is_some());
        assert!(state.world.object_count() > 0);

        state.end_generation(0);

        assert_eq!(state.gameplay.titles().count(), 0);
        assert_eq!(state.inventory.item_mana().count(), 0);
        assert_eq!(state.inventory.shortcuts().count(), 0);
        assert_eq!(state.gameplay.selection().selected(), None);
        assert_eq!(state.gameplay.selection().previous(), None);
        assert!(!state.gameplay.fellowship().is_in_fellowship());
        assert_eq!(state.world.object_count(), 0);
        assert_eq!(state.options.options1(), crate::character::DEFAULT_OPTIONS1);
        assert!(!state.options.has_server_seed());
        assert_eq!(state.communication.contracts().len(), 0);
    }

    #[test]
    fn a_selected_items_mana_query_goes_out_and_its_answers_reach_the_window() {
        // OpenAC `SelectedObjectController` over `WorldSession.SendQueryItemMana`
        // (`SocialActions.BuildQueryItemMana`) and `ItemManaState`: the strip's
        // query is sent; each answer is told to it (`ItemManaChanged`) and its
        // fill reads the selection's known mana (`GetManaPercent`).
        use crate::inventory::ObjectRef;
        use crate::session::interface::{InterfaceEvent, InterfaceFeed, SelectedMana};
        const WAND: u32 = 0x7000_0002;
        let words = |w: &[u32]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        let answer = |valid: u32, fraction: f32| {
            let mut body = words(&[
                ac_proto::Opcode::GameEvent.value(),
                PLAYER,
                1,
                GameEventType::QUERY_ITEM_MANA_RESPONSE.0,
            ]);
            body.extend(words(&[WAND, fraction.to_bits(), valid]));
            body
        };
        let clocks = Clocks::default();
        let (mut state, mut outbox) = selected_monster();
        state.command(
            SessionCommand::Gameplay(crate::gameplay::GameplayCommand::Select(ObjectRef::Guid(
                WAND,
            ))),
            &mut outbox,
            true,
            clocks,
        );
        outbox.drain().for_each(drop);
        let mut feed = InterfaceFeed::default();
        feed.snapshot(&state, true);

        state.command(
            SessionCommand::Item(ItemCommand::QueryMana(ObjectRef::Guid(WAND))),
            &mut outbox,
            true,
            clocks,
        );
        let sent: Vec<Vec<u8>> = outbox.drain().map(|o| o.body).collect();
        let sequence = u32::from_le_bytes(sent[0][4..8].try_into().unwrap());
        assert_eq!(
            sent,
            [ac_proto::magic::build_query_item_mana(sequence, WAND)]
        );

        let body = answer(1, 0.75);
        state.apply(&Inbound::parse(&body).unwrap(), &mut outbox, true, clocks);
        let events = state.drain_host_events();
        let told = feed.follow(&state, true, &events);
        let change = ac_core::items::ItemManaChange {
            item_id: WAND,
            fraction: 0.75,
            valid: true,
        };
        assert!(told.contains(&InterfaceEvent::ItemMana(change)), "{told:?}");
        assert!(
            told.iter().any(|e| matches!(e, InterfaceEvent::State(s)
                if s.selected_mana == Some(SelectedMana { object_id: WAND, fraction: 0.75 }))),
            "{told:?}"
        );

        // An invalid answer is told too, and the selection's mana is gone.
        let body = answer(0, 0.0);
        state.apply(&Inbound::parse(&body).unwrap(), &mut outbox, true, clocks);
        let events = state.drain_host_events();
        let told = feed.follow(&state, true, &events);
        assert!(
            told.iter()
                .any(|e| matches!(e, InterfaceEvent::ItemMana(c) if !c.valid)),
            "{told:?}"
        );
        assert!(
            told.iter()
                .any(|e| matches!(e, InterfaceEvent::State(s) if s.selected_mana.is_none())),
            "{told:?}"
        );
    }

    #[test]
    fn a_dismissed_ghost_leaves_alone_and_only_once() {
        // OpenAC GhostDismissalParityTests.DismissingAGhostAnswersTheSameAndDropsTheSameObject
        // over RuntimeGhostDismissal.Dismiss: the object goes as a server
        // delete would take it, another stays, a second dismissal and the
        // character are refused, nothing goes to the server.
        const MONSTER: u32 = 0x7000_0001;
        const SECOND: u32 = 0x7000_0002;
        let mut state = SessionState::new(CommunicationPaths::default());
        let mut outbox = Outbox::new();
        state.world.set_player(PLAYER);
        place(&mut state.world, PLAYER, 0xA9B4_0001, 10.0);
        place(&mut state.world, MONSTER, 0xA9B4_0001, 15.0);
        place(&mut state.world, SECOND, 0xA9B4_0001, 20.0);
        let clocks = Clocks::default();
        assert!(state.dismiss_ghost(MONSTER, &mut outbox, true, clocks));
        assert!(state.world.object(MONSTER).is_none());
        assert!(state.world.object(SECOND).is_some());
        assert!(!state.dismiss_ghost(MONSTER, &mut outbox, true, clocks));
        assert!(!state.dismiss_ghost(PLAYER, &mut outbox, true, clocks));
        assert!(state.world.object(PLAYER).is_some());
        assert!(!state.dismiss_ghost(0, &mut outbox, true, clocks));
        assert!(outbox.is_empty());
        state.command(
            SessionCommand::DismissGhost(MONSTER),
            &mut outbox,
            true,
            clocks,
        );
        assert!(
            state
                .drain_host_events()
                .iter()
                .any(|e| matches!(e, HostEvent::CommandRefused(_)))
        );
    }
}

#[cfg(test)]
mod player_not_found_tests {
    //! The position trail wired to the session: what the server sent for
    //! the player, and the self cast's refusal that reports it.

    use super::*;
    use crate::session::{TARGET_NOT_ACQUIRED, TrailEvent, TrailMessage};
    use crate::world::tests::{create, empty_description, game_event, position, stamps};
    use ac_core::spells::{SpellFlags, SpellMetadata, SpellTable};

    const PLAYER: u32 = 0x5000_000C;
    const CELL: u32 = 0xA9B4_0031;

    fn clocks(seconds: u64) -> Clocks {
        Clocks {
            wall_unix_ms: 1_790_000_000_000,
            session: Duration::from_secs(seconds),
        }
    }

    fn moved(position_sequence: u16, x: f32) -> Inbound<'static> {
        Inbound::UpdatePosition(ac_proto::UpdatePosition {
            guid: PLAYER,
            flags: 0,
            position: position(CELL, x),
            velocity: None,
            placement_id: None,
            instance_sequence: 1,
            position_sequence,
            teleport_sequence: 0,
            force_position_sequence: 0,
        })
    }

    /// A player in the world who knows one self spell and needs no
    /// components for it.
    fn caster() -> (SessionState, Outbox) {
        let mut state = SessionState::new(CommunicationPaths::default());
        let mut outbox = Outbox::new();
        enter(&mut state, &mut outbox, 10);
        (state, outbox)
    }

    /// The player enters the world at `at` seconds, knowing one self spell
    /// and needing no components for it.
    fn enter(state: &mut SessionState, outbox: &mut Outbox, at: u64) {
        let spell = SpellMetadata {
            flags: SpellFlags::SELF_TARGETED,
            ..SpellMetadata::new(2, "Strength Self I", 1)
        };
        state
            .world
            .install_player_rules(Arc::new(SpellTable::create([spell]).unwrap()), None);
        state.world.set_player(PLAYER);
        state.apply(
            &create(PLAYER, stamps(1, 1), Some(position(CELL, 1.0))),
            outbox,
            true,
            clocks(at),
        );
        let mut description = empty_description();
        description.spells.insert(2, 0.0);
        state.world.apply_player_description(&description);
        crate::gameplay::magic::apply_description(&mut state.world, &description, 0.0);
        state.apply(
            &Inbound::PrivateUpdatePropertyBool(ac_proto::PrivateUpdatePropertyBool {
                sequence: 1,
                property: PropertyBool::SPELL_COMPONENTS_REQUIRED.0,
                value: false,
            }),
            outbox,
            true,
            clocks(at),
        );
    }

    /// The self spell cast at `at` seconds and answered with `error`: the
    /// report it brought, if any.
    fn cast_answered(
        state: &mut SessionState,
        outbox: &mut Outbox,
        error: u32,
        at: u64,
    ) -> Option<PlayerNotFound> {
        state.command(
            SessionCommand::Gameplay(GameplayCommand::Cast {
                spell: "2".into(),
                target: None,
            }),
            outbox,
            true,
            clocks(at),
        );
        let body = game_event(GameEventType::USE_DONE, &[error]);
        state.apply(&Inbound::parse(&body).unwrap(), outbox, true, clocks(at));
        state
            .drain_host_events()
            .into_iter()
            .find_map(|event| match event {
                HostEvent::PlayerNotFound(lost) => Some(*lost),
                _ => None,
            })
    }

    #[test]
    fn the_first_refused_self_cast_reports_the_positions_the_server_sent() {
        let (mut state, mut outbox) = caster();
        state.apply(&moved(2, 3.0), &mut outbox, true, clocks(20));
        // An older position the world refuses.
        state.apply(&moved(1, 9.0), &mut outbox, true, clocks(21));
        assert!(cast_answered(&mut state, &mut outbox, 0, 22).is_none());
        let lost = cast_answered(&mut state, &mut outbox, TARGET_NOT_ACQUIRED, 23)
            .expect("the first refusal reports");
        assert_eq!(
            (lost.at, lost.cause),
            (
                Duration::from_secs(23),
                NotFoundCause::SelfCastRefused {
                    spell_id: 2,
                    target: PLAYER,
                    weenie_error: TARGET_NOT_ACQUIRED
                }
            )
        );
        let received: Vec<_> = lost
            .trail
            .iter()
            .filter_map(|entry| match entry.event {
                TrailEvent::Received {
                    message,
                    position,
                    stamps,
                    acceptance,
                } => Some((
                    entry.at.as_secs(),
                    message,
                    position.cell_id,
                    position.origin[0],
                    stamps.position,
                    acceptance,
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            received,
            [
                (
                    10,
                    TrailMessage::CreateObject,
                    CELL,
                    1.0,
                    Some(1),
                    Acceptance::Taken
                ),
                (
                    20,
                    TrailMessage::UpdatePosition,
                    CELL,
                    3.0,
                    Some(2),
                    Acceptance::Taken
                ),
                (
                    21,
                    TrailMessage::UpdatePosition,
                    CELL,
                    9.0,
                    Some(1),
                    Acceptance::Refused
                ),
            ]
        );
        // Once per episode, until a self cast goes through again.
        assert!(cast_answered(&mut state, &mut outbox, TARGET_NOT_ACQUIRED, 24).is_none());
        assert!(cast_answered(&mut state, &mut outbox, 0, 25).is_none());
        // After the report interval, the next episode is reported again.
        assert!(cast_answered(&mut state, &mut outbox, TARGET_NOT_ACQUIRED, 623).is_some());
    }

    #[test]
    fn a_new_generation_reports_the_next_refusal_again() {
        let (mut state, mut outbox) = caster();
        assert!(cast_answered(&mut state, &mut outbox, TARGET_NOT_ACQUIRED, 20).is_some());
        assert!(cast_answered(&mut state, &mut outbox, TARGET_NOT_ACQUIRED, 21).is_none());
        state.apply(&moved(3, 4.0), &mut outbox, true, clocks(590));
        state.end_generation(0);
        enter(&mut state, &mut outbox, 600);
        let lost = cast_answered(&mut state, &mut outbox, TARGET_NOT_ACQUIRED, 640)
            .expect("a new generation re-arms the report");
        assert!(
            lost.trail
                .iter()
                .any(|entry| entry.event == TrailEvent::GenerationEnded),
            "the trail marks where the generation ended"
        );
    }

    /// Positions sent once a second from `from` to `to` seconds (both
    /// included): the position reports they brought.
    fn sending(state: &mut SessionState, from: u64, to: u64) -> Vec<PlayerNotFound> {
        let mut reports = Vec::new();
        for at in from..=to {
            state.session_now = Duration::from_secs(at);
            state
                .movement
                .note_sent_position_for_tests(position(CELL, at as f32));
            state.forward();
            reports.extend(
                state
                    .drain_host_events()
                    .into_iter()
                    .filter_map(|event| match event {
                        HostEvent::PlayerNotFound(lost) => Some(*lost),
                        _ => None,
                    }),
            );
        }
        reports
    }

    fn unanswered_since(lost: &PlayerNotFound) -> Option<u64> {
        match lost.cause {
            NotFoundCause::PositionsUnanswered { since } => Some(since.as_secs()),
            NotFoundCause::SelfCastRefused { .. } => None,
        }
    }

    #[test]
    fn positions_the_server_does_not_answer_for_thirty_seconds_report_the_trail() {
        let (mut state, _outbox) = caster();
        assert!(sending(&mut state, 20, 49).is_empty());
        let lost = sending(&mut state, 50, 50);
        assert_eq!(lost.len(), 1, "the first position 30 s on reports");
        assert_eq!(
            (lost[0].at, lost[0].cause),
            (
                Duration::from_secs(50),
                NotFoundCause::PositionsUnanswered {
                    since: Duration::from_secs(20)
                }
            )
        );
        let sent: Vec<_> = lost[0]
            .trail
            .iter()
            .filter(|entry| matches!(entry.event, TrailEvent::Sent { .. }))
            .map(|entry| entry.at.as_secs())
            .collect();
        assert_eq!(
            sent,
            (20..=50).collect::<Vec<_>>(),
            "the trail holds the unanswered positions"
        );
        assert!(sending(&mut state, 51, 120).is_empty(), "once per episode");
    }

    #[test]
    fn a_position_from_the_server_starts_the_wait_over() {
        let (mut state, mut outbox) = caster();
        assert!(sending(&mut state, 20, 40).is_empty());
        state.apply(&moved(2, 3.0), &mut outbox, true, clocks(40));
        assert!(
            sending(&mut state, 41, 70).is_empty(),
            "the wait starts over at the first position after the answer"
        );
        let lost = sending(&mut state, 71, 71);
        assert_eq!(
            lost.iter().map(unanswered_since).collect::<Vec<_>>(),
            [Some(41)]
        );
    }

    #[test]
    fn another_objects_position_does_not_answer_the_players() {
        let (mut state, mut outbox) = caster();
        assert!(sending(&mut state, 20, 40).is_empty());
        let other = Inbound::UpdatePosition(ac_proto::UpdatePosition {
            guid: 0x8000_0123,
            flags: 0,
            position: position(CELL, 5.0),
            velocity: None,
            placement_id: None,
            instance_sequence: 1,
            position_sequence: 2,
            teleport_sequence: 0,
            force_position_sequence: 0,
        });
        state.apply(&other, &mut outbox, true, clocks(40));
        let lost = sending(&mut state, 41, 50);
        assert_eq!(
            lost.iter().map(unanswered_since).collect::<Vec<_>>(),
            [Some(20)]
        );
    }

    #[test]
    fn a_teleport_or_a_new_generation_starts_the_wait_over() {
        let (mut state, mut outbox) = caster();
        assert!(sending(&mut state, 20, 40).is_empty());
        let teleport = Inbound::PlayerTeleport(ac_proto::PlayerTeleport {
            teleport_sequence: 1,
        });
        state.apply(&teleport, &mut outbox, true, clocks(40));
        assert!(
            sending(&mut state, 41, 60).is_empty(),
            "the teleport answered"
        );
        state.end_generation(0);
        assert!(
            sending(&mut state, 61, 90).is_empty(),
            "the new generation started the wait over"
        );
        assert_eq!(
            sending(&mut state, 91, 91)
                .iter()
                .map(unanswered_since)
                .collect::<Vec<_>>(),
            [Some(61)]
        );
    }
}
