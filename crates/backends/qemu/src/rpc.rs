use std::collections::BTreeMap;

use roost_lower::{Arg, RuntimeView, SocketFile};
use roost_translate::{
    ChannelId, Completion, Condition, Correlation, EventSource, Rpc, Signal, StreamRecipe,
};
use roost_types::{DeviceSlot, MachineType, Millis, SemVer};
use roost_vmm_proto::{
    Ack, BackendError, Hint, NativeError, Observed, PauseReason, RunState, StopMode, StreamKind,
    VmStats, VmmCommand,
};
use serde_json::{Value, json};

use crate::{QemuArgv, QemuLower, QmpCodec, QmpIn, QmpOut};

/// How long QEMU may take to flush its disks after `quit`.
const QUIT_TIME: Millis = Millis(10_000);
/// Where QEMU keeps the devices that have a name.
const PERIPHERAL: &str = "/machine/peripheral";

pub struct QemuRpc {
    runtime: RuntimeView,
    disks: BTreeMap<String, DeviceSlot>,
    /// `system_reset` was accepted and `cont` has not been sent yet.
    resetting: bool,
    /// The next reply to [`VmmCommand::GrowDisk`] says how large the disks are.
    measuring: bool,
}

impl QemuRpc {
    pub const fn runtime(&self) -> &RuntimeView {
        &self.runtime
    }

    /// The disk whose last request failed. QEMU does not say it in its state.
    fn failed_disk(&self, blocks: &Value) -> Option<DeviceSlot> {
        let failed = |block: &&Value| {
            let status = block["io-status"].as_str();
            status.is_some_and(|status| status != "ok")
        };
        let block = blocks.as_array()?.iter().find(failed)?;
        let node = block["inserted"]["node-name"].as_str()?;
        self.disks.get(node).cloned()
    }

    /// Fails for a disk that the VM does not have.
    fn node(&self, disk: &DeviceSlot) -> Result<&str, BackendError> {
        let mut nodes = self.disks.iter();
        let node = nodes.find_map(|(node, slot)| (slot == disk).then_some(node.as_str()));
        node.ok_or_else(|| BackendError::refused(format!("this VM runs without {disk}")))
    }

    fn run(&self, status: &str, blocks: &Value) -> RunState {
        let paused = |reason| RunState::Paused { reason };
        match status {
            "prelaunch" => RunState::Created,
            // After the last two, QEMU ends by itself, as `-action` tells it to.
            "running" | "guest-panicked" | "shutdown" => RunState::Running,
            "paused" => paused(PauseReason::User),
            "io-error" => paused(
                self.failed_disk(blocks)
                    .map_or(PauseReason::Unknown, PauseReason::IoError),
            ),
            "suspended" => paused(PauseReason::GuestSuspended),
            "watchdog" => paused(PauseReason::Watchdog),
            "internal-error" => paused(PauseReason::NeedsReset),
            _ => RunState::Unknown,
        }
    }
}

fn value(reply: Option<&QmpIn>) -> Result<&Value, BackendError> {
    match reply {
        Some(QmpIn::Return { value, .. }) => Ok(value),
        Some(QmpIn::Error {
            class, description, ..
        }) => Err(BackendError::native(NativeError {
            system: "qmp".into(),
            class: class.clone(),
            description: description.clone(),
        })),
        _ => Err(BackendError::protocol("not a reply")),
    }
}

/// What the guest sees, in bytes.
fn disk_size(blocks: &Value, node: &str) -> Result<u64, BackendError> {
    let disks = blocks.as_array().into_iter().flatten();
    let mut disks = disks.map(|block| &block["inserted"]);
    let disk = disks.find(|disk| disk["node-name"] == node);
    disk.and_then(|disk| disk["image"]["virtual-size"].as_u64())
        .ok_or_else(|| BackendError::protocol("not the size of a disk"))
}

fn disks(args: &[Arg]) -> BTreeMap<String, DeviceSlot> {
    let devices = args.iter().filter_map(|arg| match arg {
        Arg::Lit(text) => serde_json::from_str::<Value>(text).ok(),
        _ => None,
    });
    devices
        .filter_map(|device| {
            let slot = device["id"].as_str()?.parse().ok()?;
            Some((device["drive"].as_str()?.to_owned(), slot))
        })
        .collect()
}

fn version(reply: &Value) -> Option<SemVer> {
    let part = |name: &str| reply["qemu"][name].as_u64()?.try_into().ok();
    Some(SemVer::new(part("major")?, part("minor")?, part("micro")?))
}

/// Disks and network interfaces, without what the backend adds for itself.
fn devices(reply: &Value) -> Vec<DeviceSlot> {
    let names = reply.as_array().into_iter().flatten();
    let mut devices: Vec<_> = names
        .filter_map(|device| device["name"].as_str())
        .filter(|name| name.starts_with("disk-") || name.starts_with("nic-"))
        .filter_map(|name| name.parse().ok())
        .collect();
    devices.sort_unstable();
    devices
}

fn stats(reply: &Value) -> VmStats {
    let blocks = reply.as_array().into_iter().flatten().filter(|block| {
        let device = block["qdev"].as_str();
        device.is_some_and(|device| device.starts_with(PERIPHERAL))
    });
    blocks.fold(VmStats::default(), |sum, block| {
        let count = |name: &str| block["stats"][name].as_u64().unwrap_or(0);
        VmStats {
            block_read_bytes: sum.block_read_bytes.saturating_add(count("rd_bytes")),
            block_written_bytes: sum.block_written_bytes.saturating_add(count("wr_bytes")),
        }
    })
}

impl Rpc for QemuRpc {
    type L = QemuLower;
    type Codec = QmpCodec;
    const EVENTS: EventSource = EventSource::Channel(ChannelId::Events);

    fn attach(plan: &QemuArgv, runtime: &RuntimeView) -> Self {
        Self {
            runtime: *runtime,
            disks: disks(&plan.args),
            resetting: false,
            measuring: false,
        }
    }

    fn correlate(msg: &QmpIn) -> Correlation {
        match msg {
            QmpIn::Greeting { .. } => Correlation::Greeting,
            QmpIn::Return { id, .. } | QmpIn::Error { id, .. } => Correlation::Reply(*id),
            QmpIn::Event { .. } => Correlation::Event,
        }
    }

    fn stamp(request: &mut QmpOut, serial: u64) {
        request.id = serial;
    }

    fn handshake(&self) -> Vec<QmpOut> {
        vec![QmpOut::new("qmp_capabilities")]
    }

    fn observe(&self) -> Vec<QmpOut> {
        vec![
            QmpOut::new("query-status"),
            QmpOut::new("query-block"),
            QmpOut::new("query-version"),
            QmpOut::with("qom-get", json!({ "path": "/machine", "property": "type" })),
            QmpOut::with("qom-list", json!({ "path": PERIPHERAL })),
        ]
    }

    fn fold_observed(&self, replies: &[QmpIn]) -> Result<Observed, BackendError> {
        let reply = |index: usize| value(replies.get(index));
        let status = reply(0)?["status"]
            .as_str()
            .ok_or_else(|| BackendError::protocol("not a status"))?;
        let machine: Option<MachineType> = reply(3)?
            .as_str()
            .and_then(|name| name.strip_suffix("-machine")?.parse().ok());
        Ok(Observed {
            vmm_version: version(reply(2)?),
            machine,
            devices: devices(reply(4)?),
            ..Observed::new(self.run(status, reply(1)?), self.runtime.incarnation)
        })
    }

    fn command(&mut self, cmd: &VmmCommand) -> Result<Vec<QmpOut>, BackendError> {
        // Commands that change nothing may come while QEMU still answers a reset.
        if *cmd == VmmCommand::Reset {
            self.resetting = true;
        }
        if let VmmCommand::GrowDisk { disk, .. } = cmd {
            self.node(disk)?;
            self.measuring = true;
        }
        let request = match cmd {
            VmmCommand::Bringup | VmmCommand::Resume => "cont",
            VmmCommand::Pause => "stop",
            VmmCommand::Reset => "system_reset",
            VmmCommand::Stop(StopMode::Acpi) => "system_powerdown",
            VmmCommand::Stop(StopMode::Quit) => "quit",
            VmmCommand::QueryStats => "query-blockstats",
            VmmCommand::GrowDisk { .. } => "query-block",
            other => return Err(BackendError::bug(format!("no request for {other:?}"))),
        };
        Ok(vec![QmpOut::new(request)])
    }

    fn complete(
        &mut self,
        cmd: &VmmCommand,
        replies: &[QmpIn],
    ) -> Result<Completion<Self>, BackendError> {
        let reply = value(replies.first())?;
        Ok(match cmd {
            VmmCommand::Bringup => Completion::Done(Ack::BroughtUp),
            // QEMU resets once it has answered, and refuses to continue a dead guest before that.
            VmmCommand::Reset if std::mem::take(&mut self.resetting) => {
                Completion::Then(vec![QmpOut::new("cont")])
            }
            VmmCommand::Stop(StopMode::Quit) => Completion::Await {
                until: Condition::ControlClosed,
                within: QUIT_TIME,
                then: Ack::Done,
            },
            VmmCommand::QueryStats => Completion::Done(Ack::Stats(stats(reply))),
            // QEMU would also make a disk smaller, and cut off what is on it.
            VmmCommand::GrowDisk { disk, size } if std::mem::take(&mut self.measuring) => {
                let node = self.node(disk)?;
                let size = size
                    .checked_bytes()
                    .ok_or_else(|| BackendError::refused("no disk can be so large"))?;
                if disk_size(reply, node)? >= size {
                    return Ok(Completion::Done(Ack::NoChange));
                }
                let resize = json!({ "node-name": node, "size": size });
                Completion::Then(vec![QmpOut::with("block_resize", resize)])
            }
            _ => Completion::Done(Ack::Done),
        })
    }

    fn stream(&self, kind: &StreamKind) -> Result<StreamRecipe, BackendError> {
        match kind {
            StreamKind::Serial { .. } => Ok(StreamRecipe::Connect {
                socket: SocketFile::Serial,
            }),
            StreamKind::Vsock { port } => Ok(StreamRecipe::HybridVsock {
                socket: SocketFile::VsockBase,
                port: *port,
            }),
            _ => Err(BackendError::bug("not a stream of the VMM")),
        }
    }

    fn event(&mut self, msg: &QmpIn) -> Option<Signal> {
        let QmpIn::Event { name, data } = msg else {
            return None;
        };
        let guest_initiated = data["guest"] == true;
        let hint = match name.as_str() {
            "STOP" | "RESUME" | "SUSPEND" | "WAKEUP" => return Some(Signal::StateChanged),
            // It came after the panic, which says more.
            "SHUTDOWN" if data["reason"] == "guest-panic" => return None,
            "SHUTDOWN" => Hint::GuestShutdown {
                guest_initiated,
                reason: data["reason"].as_str().map(str::to_owned),
            },
            "RESET" => Hint::Reset { guest_initiated },
            "GUEST_PANICKED" => Hint::GuestPanicked {
                info: data.get("info").map(Value::to_string),
            },
            "WATCHDOG" => Hint::Watchdog,
            "BLOCK_IO_ERROR" if data["action"] == "stop" => Hint::BlockIoError {
                slot: self.disks.get(data["node-name"].as_str()?)?.clone(),
                no_space: data["nospace"] == true,
            },
            _ => return None,
        };
        Some(Signal::Hint(hint))
    }
}
