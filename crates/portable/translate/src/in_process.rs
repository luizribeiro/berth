use std::collections::BTreeMap;

use berth_types::Millis;
use berth_vmm_proto::{CloseReason, ExitInfo};
use serde::{Deserialize, Serialize};

use crate::{ChannelId, CodecIn, CodecOut, Endpoint, EndpointIn, EndpointOut, NativeIn, Translate};

/// A VMM that takes messages instead of bytes, and lives by the same clock as its endpoint.
pub trait Vmm<T: Translate> {
    /// Tries to connect. The result comes from [`Self::next`].
    fn dial(&mut self, now: Millis, channel: ChannelId);
    fn receive(&mut self, now: Millis, channel: ChannelId, msg: CodecOut<T>);
    /// When [`Self::next`] will have something.
    fn poll_timeout(&self) -> Option<Millis>;
    /// The oldest thing that happened up to `now`.
    fn next(&mut self, now: Millis) -> Option<Happening<CodecIn<T>>>;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Happening<N> {
    Connected(ChannelId),
    Message(ChannelId, N),
    Closed(ChannelId, CloseReason),
    Exited(ExitInfo),
}

/// An endpoint and its VMM in one process, connected to each other.
pub struct InProcess<T: Translate, V> {
    endpoint: Endpoint<T>,
    vmm: V,
    dials: BTreeMap<ChannelId, Millis>,
}

impl<T: Translate, V: Vmm<T>> InProcess<T, V> {
    pub fn new(now: Millis, endpoint: Endpoint<T>, vmm: V) -> Self {
        Self {
            endpoint,
            vmm,
            dials: [ChannelId::Control, ChannelId::Events]
                .map(|channel| (channel, now))
                .into(),
        }
    }

    pub const fn endpoint(&self) -> &Endpoint<T> {
        &self.endpoint
    }

    pub const fn vmm_ref(&self) -> &V {
        &self.vmm
    }

    /// Call [`Self::handle`] with a `Tick` after changing it.
    pub const fn vmm(&mut self) -> &mut V {
        &mut self.vmm
    }

    pub fn poll_timeout(&self) -> Option<Millis> {
        let dials = self.dials.values().copied();
        let others = [self.endpoint.poll_timeout(), self.vmm.poll_timeout()];
        dials.chain(others.into_iter().flatten()).min()
    }

    /// Like [`Endpoint::handle`], but keeps what is for the VMM to itself.
    pub fn handle(
        &mut self,
        now: Millis,
        input: EndpointIn<'_, CodecIn<T>>,
        out: &mut Vec<EndpointOut<CodecOut<T>>>,
    ) {
        self.pass(now, input, out);
        let due: Vec<_> = self.dials.extract_if(.., |_, at| *at <= now).collect();
        for (channel, _) in due {
            self.vmm.dial(now, channel);
        }
        while let Some(happening) = self.vmm.next(now) {
            let input = match &happening {
                Happening::Connected(channel) => EndpointIn::Native(*channel, NativeIn::Connected),
                Happening::Message(channel, msg) => {
                    EndpointIn::Native(*channel, NativeIn::Msg(msg))
                }
                Happening::Closed(channel, reason) => {
                    EndpointIn::Native(*channel, NativeIn::Closed(reason.clone()))
                }
                Happening::Exited(exit) => {
                    self.dials.clear();
                    EndpointIn::Exited(*exit)
                }
            };
            self.pass(now, input, out);
        }
    }

    fn pass(
        &mut self,
        now: Millis,
        input: EndpointIn<'_, CodecIn<T>>,
        out: &mut Vec<EndpointOut<CodecOut<T>>>,
    ) {
        let mut said = Vec::new();
        self.endpoint.handle(now, input, &mut said);
        for output in said {
            match output {
                EndpointOut::Native { channel, msg } => self.vmm.receive(now, channel, msg),
                EndpointOut::Reconnect { channel, after } => {
                    self.dials.insert(channel, now.saturating_add(after));
                }
                output => out.push(output),
            }
        }
    }
}
