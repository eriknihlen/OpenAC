//! Fans animation hooks out to every subsystem that wants them (sound,
//! particles, lights, combat, ...).

use std::fmt;

use ac_dat::objects::AnimationHook;
use glam::Vec3;

/// Receives the hooks objects fire.
pub trait AnimationHookSink {
    /// Object `entity_id` at `entity_world_position` fired `hook`.
    fn on_hook(&mut self, entity_id: u32, entity_world_position: Vec3, hook: &AnimationHook);
}

/// Ignores every hook.
#[derive(Debug, Clone, Copy, Default)]
pub struct NullAnimationHookSink;

impl AnimationHookSink for NullAnimationHookSink {
    fn on_hook(&mut self, _entity_id: u32, _entity_world_position: Vec3, _hook: &AnimationHook) {}
}

/// Identifies a registered sink, for unregistering it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SinkId(u64);

/// Delivers every hook to each registered sink, in registration order.
#[derive(Default)]
pub struct AnimationHookRouter {
    sinks: Vec<(SinkId, Box<dyn AnimationHookSink + Send>)>,
    next_id: u64,
}

impl fmt::Debug for AnimationHookRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnimationHookRouter")
            .field("sinks", &self.sinks.len())
            .finish()
    }
}

impl AnimationHookRouter {
    /// An empty router.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a sink; the id unregisters it.
    pub fn register(&mut self, sink: Box<dyn AnimationHookSink + Send>) -> SinkId {
        let id = SinkId(self.next_id);
        self.next_id += 1;
        self.sinks.push((id, sink));
        id
    }

    /// Remove a sink and hand it back; `None` when it is not registered.
    pub fn unregister(&mut self, id: SinkId) -> Option<Box<dyn AnimationHookSink + Send>> {
        let index = self.sinks.iter().position(|(sink_id, _)| *sink_id == id)?;
        Some(self.sinks.remove(index).1)
    }

    /// Number of registered sinks.
    #[must_use]
    pub fn sink_count(&self) -> usize {
        self.sinks.len()
    }
}

impl AnimationHookSink for AnimationHookRouter {
    fn on_hook(&mut self, entity_id: u32, entity_world_position: Vec3, hook: &AnimationHook) {
        for (_, sink) in &mut self.sinks {
            sink.on_hook(entity_id, entity_world_position, hook);
        }
    }
}
