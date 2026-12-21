//! Routing of game events to handlers by event type.
//!
//! [`GameEventDispatcher`] holds at most one live handler per event type.
//! A plain registration replaces whatever was there; an owned registration
//! stacks on top of it and, when retired, gives the type back to the
//! nearest registration below it that is still live. Events with no handler
//! are counted per type.
//!
//! Handlers receive the dispatcher itself, the caller's context `C` (the
//! state they update) and the envelope. Through the dispatcher a handler
//! may retire its own registration or register others while it runs.
//!
//! [`SubscriptionSet`] collects release actions and runs them in reverse
//! order, for wiring that installs several owned registrations and must
//! take them all down together.

use std::collections::BTreeMap;

use crate::{GameEventEnvelope, GameEventType};

/// A game-event handler: gets the dispatcher, the context and the event.
pub type GameEventHandler<C> =
    Box<dyn FnMut(&mut GameEventDispatcher<C>, &mut C, &GameEventEnvelope<'_>)>;

struct Registration<C> {
    id: u64,
    /// `None` while the handler is running.
    handler: Option<GameEventHandler<C>>,
}

/// Proof of one owned registration, consumed by
/// [`GameEventDispatcher::retire`]. Dropping it without retiring leaves the
/// registration in place.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "dropping the token makes the registration permanent"]
pub struct OwnedRegistration {
    event_type: GameEventType,
    id: u64,
}

impl OwnedRegistration {
    /// The event type the registration handles.
    #[must_use]
    pub fn event_type(&self) -> GameEventType {
        self.event_type
    }
}

/// What [`GameEventDispatcher::dispatch`] did with an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// The type's handler ran.
    Handled,
    /// No handler for the type; the event was counted.
    Unhandled,
    /// The type's handler is already running further up the call stack
    /// (it dispatched an event of its own type); the event was dropped.
    HandlerBusy,
}

/// Routes game events to one handler per event type.
pub struct GameEventDispatcher<C> {
    /// Per type, registrations from oldest to newest; the last is live.
    /// A type with no registrations has no entry.
    handlers: BTreeMap<GameEventType, Vec<Registration<C>>>,
    unhandled: BTreeMap<GameEventType, u64>,
    next_id: u64,
}

impl<C> Default for GameEventDispatcher<C> {
    fn default() -> Self {
        Self {
            handlers: BTreeMap::new(),
            unhandled: BTreeMap::new(),
            next_id: 0,
        }
    }
}

impl<C> core::fmt::Debug for GameEventDispatcher<C> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GameEventDispatcher")
            .field("handled_types", &self.handlers.keys().collect::<Vec<_>>())
            .field("unhandled", &self.unhandled)
            .finish_non_exhaustive()
    }
}

impl<C> GameEventDispatcher<C> {
    /// A dispatcher with no handlers.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn registration(&mut self, handler: GameEventHandler<C>) -> Registration<C> {
        let id = self.next_id;
        self.next_id += 1;
        Registration {
            id,
            handler: Some(handler),
        }
    }

    /// Make `handler` the type's handler, dropping every registration the
    /// type had. Owned registrations dropped this way retire as no-ops.
    pub fn register(
        &mut self,
        event_type: GameEventType,
        handler: impl FnMut(&mut Self, &mut C, &GameEventEnvelope<'_>) + 'static,
    ) {
        let registration = self.registration(Box::new(handler));
        self.handlers.insert(event_type, vec![registration]);
    }

    /// Make `handler` the type's handler until the returned token is
    /// retired; then the nearest earlier registration still live takes
    /// over, or the type becomes unhandled.
    pub fn register_owned(
        &mut self,
        event_type: GameEventType,
        handler: impl FnMut(&mut Self, &mut C, &GameEventEnvelope<'_>) + 'static,
    ) -> OwnedRegistration {
        let registration = self.registration(Box::new(handler));
        let id = registration.id;
        self.handlers
            .entry(event_type)
            .or_default()
            .push(registration);
        OwnedRegistration { event_type, id }
    }

    /// Drop every registration for the type; it becomes unhandled.
    pub fn unregister(&mut self, event_type: GameEventType) {
        self.handlers.remove(&event_type);
    }

    /// Retire an owned registration. If it is the live one, the nearest
    /// earlier live registration takes over; if it is buried under a newer
    /// one it is just removed; if a plain registration or
    /// [`GameEventDispatcher::unregister`] already dropped it, nothing
    /// changes.
    pub fn retire(&mut self, registration: OwnedRegistration) {
        let Some(stack) = self.handlers.get_mut(&registration.event_type) else {
            return;
        };
        stack.retain(|r| r.id != registration.id);
        if stack.is_empty() {
            self.handlers.remove(&registration.event_type);
        }
    }

    /// Run the type's live handler, or count the event as unhandled.
    pub fn dispatch(
        &mut self,
        context: &mut C,
        envelope: &GameEventEnvelope<'_>,
    ) -> DispatchOutcome {
        let event_type = envelope.event_type;
        let Some(live) = self
            .handlers
            .get_mut(&event_type)
            .and_then(|s| s.last_mut())
        else {
            let count = self.unhandled.entry(event_type).or_insert(0);
            *count = count.saturating_add(1);
            return DispatchOutcome::Unhandled;
        };
        let id = live.id;
        let Some(mut handler) = live.handler.take() else {
            return DispatchOutcome::HandlerBusy;
        };
        handler(self, context, envelope);
        // Put the handler back unless its registration went away while it
        // ran.
        if let Some(slot) = self
            .handlers
            .get_mut(&event_type)
            .and_then(|s| s.iter_mut().find(|r| r.id == id))
        {
            slot.handler = Some(handler);
        }
        DispatchOutcome::Handled
    }

    /// How many events of the type arrived with no handler.
    #[must_use]
    pub fn unhandled_count(&self, event_type: GameEventType) -> u64 {
        self.unhandled.get(&event_type).copied().unwrap_or(0)
    }

    /// Every type seen without a handler, with its count.
    #[must_use]
    pub fn unhandled_counts(&self) -> &BTreeMap<GameEventType, u64> {
        &self.unhandled
    }

    /// Forget the unhandled counts (after a log-off, say).
    pub fn reset_unhandled_counts(&mut self) {
        self.unhandled.clear();
    }

    /// How many event types have a handler.
    #[must_use]
    pub fn registered_handler_count(&self) -> usize {
        self.handlers.len()
    }
}

/// One release action of a [`SubscriptionSet`].
type Release<T> = Box<dyn FnOnce(&mut T)>;

/// Release actions run together, newest first. Each runs exactly once:
/// [`SubscriptionSet::release`] consumes the set.
#[must_use = "dropping the set without releasing leaves every subscription in place"]
pub struct SubscriptionSet<T> {
    releases: Vec<Release<T>>,
}

impl<T> Default for SubscriptionSet<T> {
    fn default() -> Self {
        Self {
            releases: Vec::new(),
        }
    }
}

impl<T> core::fmt::Debug for SubscriptionSet<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SubscriptionSet")
            .field("len", &self.releases.len())
            .finish()
    }
}

impl<T> SubscriptionSet<T> {
    /// An empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a release action.
    pub fn add(&mut self, release: impl FnOnce(&mut T) + 'static) {
        self.releases.push(Box::new(release));
    }

    /// Number of release actions held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.releases.len()
    }

    /// True when the set holds nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.releases.is_empty()
    }

    /// Run every release action against `target`, newest first.
    pub fn release(self, target: &mut T) {
        for release in self.releases.into_iter().rev() {
            release(target);
        }
    }
}

impl<C> SubscriptionSet<GameEventDispatcher<C>> {
    /// Add an owned registration; releasing the set retires it.
    pub fn add_registration(&mut self, registration: OwnedRegistration) {
        self.add(move |dispatcher| dispatcher.retire(registration));
    }
}
