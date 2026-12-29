use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use tokio::sync::Notify;

use super::CtlEvent;

const MAX_EVENTS: usize = 256;
const MAX_BYTES: usize = 4 << 20;

/// Events on their way to a consumer that may be slow, from a proxy that may never stop sending.
pub(super) fn queue() -> (EventQueue, CtlEvents) {
    let shared = Arc::<Shared>::default();
    (EventQueue(Arc::clone(&shared)), CtlEvents(shared))
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Notify,
}

#[derive(Default)]
struct State {
    /// With the size of the frame that each came in.
    events: VecDeque<(CtlEvent, usize)>,
    bytes: usize,
    /// One of the two ends is gone.
    closed: bool,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn close(&self) {
        self.state().closed = true;
        self.changed.notify_one();
    }
}

pub(super) struct EventQueue(Arc<Shared>);

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Overflow;

impl EventQueue {
    pub fn push(&self, event: CtlEvent, size: usize) -> Result<(), Overflow> {
        let mut state = self.0.state();
        if state.closed {
            return Ok(());
        }
        if state.events.len() >= MAX_EVENTS || state.bytes + size > MAX_BYTES {
            // Whoever is so far behind needs the current state, which comes with the next connection.
            state.events.clear();
            state.bytes = 0;
            return Err(Overflow);
        }
        state.bytes += size;
        state.events.push_back((event, size));
        drop(state);
        self.0.changed.notify_one();
        Ok(())
    }

    /// Always finds room, also after an overflow.
    pub fn lost(&self) {
        let mut state = self.0.state();
        // A connection that came and went before anybody looked never mattered.
        while matches!(state.events.back(), Some((CtlEvent::Back(_), _))) {
            state.events.pop_back();
        }
        if !state.closed && !matches!(state.events.back(), Some((CtlEvent::Lost, _))) {
            state.events.push_back((CtlEvent::Lost, 0));
        }
        drop(state);
        self.0.changed.notify_one();
    }
}

impl Drop for EventQueue {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// What a proxy says without being asked. Reading it slowly loses the connection, never memory.
pub struct CtlEvents(Arc<Shared>);

impl CtlEvents {
    /// `None` once every [`super::CtlClient`] is dropped, or the proxy came back with another version
    /// of the protocol. Cancel safe.
    pub async fn next(&mut self) -> Option<CtlEvent> {
        loop {
            {
                let mut state = self.0.state();
                if let Some((event, size)) = state.events.pop_front() {
                    state.bytes -= size;
                    return Some(event);
                }
                if state.closed {
                    return None;
                }
            }
            self.0.changed.notified().await;
        }
    }
}

impl Drop for CtlEvents {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.closed = true;
        state.events.clear();
    }
}

#[cfg(test)]
mod tests {
    use roost_vmm_proto::{RunState, VmmEvent};

    use super::*;

    fn event() -> CtlEvent {
        CtlEvent::Event(VmmEvent::State(RunState::Running))
    }

    fn drain(events: &mut CtlEvents) -> Vec<CtlEvent> {
        let mut state = events.0.state();
        state.bytes = 0;
        state.events.drain(..).map(|(event, _)| event).collect()
    }

    #[test]
    fn a_slow_consumer_costs_a_fixed_amount_of_memory() {
        for (size, fits) in [(1, MAX_EVENTS), (1 << 20, 4)] {
            let (queue, mut events) = queue();
            for _ in 0..fits {
                queue.push(event(), size).unwrap();
            }
            assert_eq!(queue.push(event(), size), Err(Overflow));
            queue.lost();
            assert!(matches!(drain(&mut events)[..], [CtlEvent::Lost]));
            queue.push(event(), size).unwrap();
        }
    }

    #[tokio::test]
    async fn events_come_in_order_and_end_with_the_client() {
        let (queue, mut events) = queue();
        queue.push(event(), 1).unwrap();
        queue.lost();
        queue.lost();
        drop(queue);
        assert!(matches!(events.next().await, Some(CtlEvent::Event(_))));
        assert!(matches!(events.next().await, Some(CtlEvent::Lost)));
        assert!(events.next().await.is_none());
    }

    #[test]
    fn nothing_piles_up_when_nobody_listens() {
        let (queue, events) = queue();
        drop(events);
        for _ in 0..2 * MAX_EVENTS {
            queue.push(event(), 1).unwrap();
            queue.lost();
        }
        assert!(queue.0.state().events.is_empty());
    }
}
