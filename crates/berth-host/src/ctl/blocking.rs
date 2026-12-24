//! [`super::CtlClient`] for programs without a runtime. For berth-vmctl, which has become the VM's
//! account and cannot reach the host's effects.

use std::time::Duration;

use berth_hostfx::Paths;
use berth_types::{Millis, VmId};
use berth_vmm_proto::{Ack, BackendError, ClientRole, EndpointHello, VmmCommand};
use tokio::{
    runtime::{Builder, Runtime},
    task::JoinSet,
    time::timeout,
};

use super::{CtlError, CtlEvent, CtlEvents, client::Target};

pub struct CtlClient {
    client: super::CtlClient,
    events: CtlEvents,
    commands: JoinSet<Result<Ack, BackendError>>,
    // Dropped last, because the others need it.
    runtime: Runtime,
}

#[derive(Debug)]
pub enum Happening {
    /// To the oldest [`CtlClient::send`] without one.
    Reply(Result<Ack, BackendError>),
    Event(CtlEvent),
}

impl CtlClient {
    pub fn connect(paths: &Paths, vm: VmId, role: ClientRole) -> Result<Self, CtlError> {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let target = Target::at(paths.clone(), vm, role);
        let (client, events) = runtime.block_on(super::CtlClient::open(target))?;
        Ok(Self {
            client,
            events,
            commands: JoinSet::new(),
            runtime,
        })
    }

    pub fn hello(&self) -> EndpointHello {
        self.client.hello()
    }

    pub fn command(&self, command: VmmCommand, timeout: Millis) -> Result<Ack, BackendError> {
        self.runtime.block_on(self.client.command(command, timeout))
    }

    /// Does not wait. [`Self::wait`] returns the answer.
    pub fn send(&mut self, command: VmmCommand, timeout: Millis) {
        let client = self.client.clone();
        let command = async move { client.command(command, timeout).await };
        self.commands.spawn_on(command, self.runtime.handle());
    }

    /// The next thing that happens, or `None` when nothing does in this time.
    pub fn wait(&mut self, within: Millis) -> Option<Happening> {
        let Self {
            events,
            commands,
            runtime,
            ..
        } = self;
        let next = async {
            tokio::select! {
                Some(event) = events.next() => Happening::Event(event),
                Some(reply) = commands.join_next() => Happening::Reply(
                    reply.unwrap_or_else(|error| Err(BackendError::bug(error.to_string()))),
                ),
                else => std::future::pending().await,
            }
        };
        let within = Duration::from_millis(within.0);
        runtime.block_on(async { timeout(within, next).await.ok() })
    }
}
