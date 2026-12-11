// Modal Win32 dialogs continue dispatching callbacks while App processing is suspended.
// Keep events for every player instead of using one shared Option for each event kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Ready(usize),
    Ended(usize),
    Failed(usize, i32),
}

#[derive(Default)]
pub struct Queue {
    events: Vec<Event>,
}
impl Queue {
    pub const fn new() -> Self {
        Self { events: Vec::new() }
    }
    pub fn push(&mut self, event: Event) {
        // Repeated CANPLAY callbacks for one player may be coalesced; different players may not.
        if !self.events.contains(&event) {
            self.events.push(event);
        }
    }
    pub fn drain(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }
}
