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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn modal_dialog_does_not_lose_multi_screen_ready_end_or_failure_events() {
        let mut queue = Queue::new();
        for event in [
            Event::Ready(1),
            Event::Ready(2),
            Event::Ready(1),
            Event::Failed(3, -1),
            Event::Ready(3),
            Event::Ended(1),
            Event::Ended(2),
        ] {
            queue.push(event);
        }
        assert_eq!(
            queue.drain(),
            [
                Event::Ready(1),
                Event::Ready(2),
                Event::Failed(3, -1),
                Event::Ready(3),
                Event::Ended(1),
                Event::Ended(2)
            ]
        );
        assert!(queue.drain().is_empty());
        queue.push(Event::Ready(4));
        assert_eq!(queue.drain(), [Event::Ready(4)]);
    }
}
