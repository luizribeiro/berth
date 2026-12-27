//! What an endpoint and a VMM said to each other, so that the VMM's part can be played again without
//! one.

use std::collections::VecDeque;

use berth_types::Millis;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    ChannelId, CodecIn, CodecOut, FdToken, Happening, StreamRecipe, Translate, Vmm,
    campaign::Simulation,
};
use berth_vmm_proto::{
    BackendError,
    model::{FaultClass, GuestAction},
};

/// One step, as the VMM's side of [`Vmm`] saw it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Line<I, O> {
    Dialed(ChannelId),
    Received(ChannelId, O),
    /// Somebody made the guest do something, or broke something.
    Provoked,
    Happened(Happening<I>),
}

/// Says what the VMM said, whenever the endpoint has got as far as it had then.
///
/// # Panics
///
/// When the endpoint sends anything else than it did.
pub struct Replay<T: Translate> {
    lines: VecDeque<Line<CodecIn<T>, CodecOut<T>>>,
}

impl<T: Translate> Replay<T>
where
    CodecIn<T>: DeserializeOwned,
    CodecOut<T>: DeserializeOwned,
{
    /// Reads one line of JSON for each step.
    pub fn parse(text: &str) -> serde_json::Result<Self> {
        let lines = text.lines().map(serde_json::from_str);
        Ok(Self {
            lines: lines.collect::<Result<_, _>>()?,
        })
    }
}

impl<T: Translate> Replay<T> {
    /// Drops the next line that `expected` accepts.
    fn skip(&mut self, expected: impl Fn(&Line<CodecIn<T>, CodecOut<T>>) -> bool) {
        if let Some(index) = self.lines.iter().position(expected) {
            self.lines.remove(index);
        }
    }

    /// Nothing is left to say or to hear.
    pub fn is_over(&self) -> bool {
        self.lines.is_empty()
    }
}

impl<T: Translate> Vmm<T> for Replay<T>
where
    CodecOut<T>: PartialEq + std::fmt::Debug,
{
    fn dial(&mut self, _now: Millis, channel: ChannelId) {
        // Nobody knows how often it would have tried after the end, so more is no mistake.
        self.skip(|line| matches!(line, Line::Dialed(on) if *on == channel));
    }

    fn receive(&mut self, _now: Millis, channel: ChannelId, msg: CodecOut<T>) {
        let received = |line: &Line<_, _>| matches!(line, Line::Received(on, _) if *on == channel);
        let index = self.lines.iter().position(received);
        let Some(Line::Received(_, expected)) = index.and_then(|index| self.lines.remove(index))
        else {
            panic!("the endpoint sent more than it did: {msg:?}");
        };
        assert_eq!(msg, expected, "the endpoint sent something else");
    }

    fn poll_timeout(&self) -> Option<Millis> {
        None
    }

    fn next(&mut self, _now: Millis) -> Option<Happening<CodecIn<T>>> {
        match self.lines.pop_front()? {
            Line::Happened(happening) => Some(happening),
            line => {
                self.lines.push_front(line);
                None
            }
        }
    }
}

impl<T: Translate> Simulation<T> for Replay<T>
where
    CodecIn<T>: PartialEq,
    CodecOut<T>: PartialEq + std::fmt::Debug,
{
    fn guest(&mut self, _now: Millis, _action: GuestAction) {
        self.skip(|line| *line == Line::Provoked);
    }

    fn fault(&mut self, _now: Millis, _fault: FaultClass) {
        self.skip(|line| *line == Line::Provoked);
    }

    fn open(&mut self, _fd: FdToken, _recipe: &StreamRecipe) -> Result<(), BackendError> {
        Ok(())
    }
}
