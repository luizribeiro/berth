use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    os::{
        fd::AsFd,
        unix::{net::UnixStream, process::ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command},
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::{Context, bail, ensure};
use berth_backend_qemu::{QemuTranslate, QmpCodec, QmpIn, QmpOut};
use berth_lower::SocketFile;
use berth_translate::{
    ChannelId, Codec, FdToken, Happening, StreamRecipe, Vmm, campaign::Simulation, transcript::Line,
};
use berth_types::{Millis, VmId};
use berth_vmm_proto::{
    BackendError, CloseReason, ExitInfo,
    model::{FaultClass, GuestAction},
};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    process::{Pid, Signal, kill_process},
};
use serde_json::json;

use super::{host::Host, monitor::Monitor};
use crate::{
    bench::{BOOT_TIME, Hardware, World},
    guest,
};

/// How often the VMM's process is looked at.
const GLANCE: Millis = Millis(20);

/// A program that ends with the case, however the case ends.
pub struct Running(Child);

impl Running {
    pub fn start(command: &mut Command) -> anyhow::Result<Self> {
        let program = command.get_program().to_owned();
        let child = command.spawn();
        Ok(Self(child.with_context(|| {
            format!("starting {}", program.display())
        })?))
    }

    pub fn child(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Link {
    socket: UnixStream,
    codec: QmpCodec,
}

/// A running VMM and the network next to it.
pub struct Process {
    /// First the launcher, then QEMU.
    vmm: Running,
    _net: Option<Running>,
    /// Its directories hold the sockets and disks.
    host: Rc<Host>,
    vm: VmId,
    clock: Instant,
    links: BTreeMap<ChannelId, Link>,
    happenings: VecDeque<Happening<QmpIn>>,
    ended: bool,
    streams: BTreeMap<FdToken, UnixStream>,
    transcript: Option<File>,
}

impl Process {
    /// `vmm` becomes the VMM.
    pub fn start(
        host: &Rc<Host>,
        vm: VmId,
        vmm: &mut Command,
        net: Option<Running>,
        transcript: Option<File>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            vmm: Running::start(vmm)?,
            _net: net,
            host: Rc::clone(host),
            vm,
            clock: Instant::now(),
            links: BTreeMap::new(),
            happenings: VecDeque::new(),
            ended: false,
            streams: BTreeMap::new(),
            transcript,
        })
    }

    pub fn has_ended(&mut self) -> anyhow::Result<bool> {
        Ok(self.vmm.0.try_wait()?.is_some())
    }

    fn connect(&self, socket: SocketFile) -> std::io::Result<UnixStream> {
        UnixStream::connect(self.host.paths().vm_socket(&self.vm, socket))
    }

    fn record(&self, line: &Line<QmpIn, QmpOut>) {
        if let Some(mut file) = self.transcript.as_ref()
            && let Err(error) = writeln!(file, "{}", json!(line))
        {
            eprintln!("the transcript is incomplete: {error}");
        }
    }

    fn close(&mut self, channel: ChannelId, reason: CloseReason) {
        if self.links.remove(&channel).is_some() {
            self.happenings
                .push_back(Happening::Closed(channel, reason));
        }
    }

    fn read(&mut self, channel: ChannelId) {
        let Some(link) = self.links.get_mut(&channel) else {
            return;
        };
        let mut buffer = [0; 1 << 16];
        let reason = match link.socket.read(&mut buffer) {
            Ok(0) => CloseReason::PeerClosed,
            Ok(count) => {
                let mut messages = Vec::new();
                let result = link.codec.decode(&buffer[..count], &mut messages);
                let messages = messages.into_iter();
                self.happenings
                    .extend(messages.map(|message| Happening::Message(channel, message)));
                match result {
                    Ok(()) => return,
                    Err(error) => CloseReason::Protocol(error.to_string()),
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => return,
            Err(error) => CloseReason::Io(error.to_string()),
        };
        self.close(channel, reason);
    }

    /// Reports the end of the process after everything that it said.
    fn glance(&mut self) {
        if self.ended || !self.links.is_empty() || !self.happenings.is_empty() {
            return;
        }
        if let Ok(Some(status)) = self.vmm.0.try_wait() {
            self.ended = true;
            self.happenings.push_back(Happening::Exited(ExitInfo {
                code: status.code(),
                signal: status.signal(),
                oom: false,
            }));
        }
    }

    fn tell_guest(&mut self, letter: u8) -> anyhow::Result<()> {
        if let Some(console) = self.streams.values_mut().next() {
            return Ok(console.write_all(&[letter])?);
        }
        let mut console = self.connect(SocketFile::Serial)?;
        console.set_read_timeout(Some(Duration::from_secs(1)))?;
        let start = Instant::now();
        let mut text = Vec::new();
        while !String::from_utf8_lossy(&text).contains(guest::GREETING) {
            ensure!(start.elapsed() < BOOT_TIME, "the guest does not answer");
            console.write_all(&[guest::HELLO])?;
            let mut buffer = [0; 4096];
            match console.read(&mut buffer) {
                Ok(0) => bail!("the console closed"),
                Ok(count) => text.extend(&buffer[..count]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(console.write_all(&[letter])?)
    }

    /// `path` as the VMM sees it, which may have mounts of its own.
    pub fn inside(&self, path: &Path) -> PathBuf {
        let root = PathBuf::from(format!("/proc/{}/root", self.vmm.0.id()));
        root.join(path.strip_prefix("/").unwrap_or(path))
    }

    /// `/proc/<pid>/status` of the VMM and of its sidecars.
    pub fn statuses(&self) -> anyhow::Result<Vec<String>> {
        let sidecars = self.sidecars()?;
        let sidecars = sidecars.iter().map(|pid| pid.as_raw_nonzero().get());
        let vmm = i32::try_from(self.vmm.0.id())?;
        std::iter::once(vmm)
            .chain(sidecars)
            .map(|pid| Ok(fs::read_to_string(format!("/proc/{pid}/status"))?))
            .collect()
    }

    /// Fails when nobody serves the guest's vsock ports any more. The guest has no driver for them, so
    /// whoever does serve them hangs up at once.
    pub fn dial_vsock(&self) -> anyhow::Result<()> {
        self.connect(SocketFile::VsockBase)?;
        Ok(())
    }

    pub fn kill_vsock_sidecar(&self) -> anyhow::Result<()> {
        let [sidecar] = self.sidecars()?[..] else {
            bail!("not one sidecar");
        };
        Ok(kill_process(sidecar, Signal::KILL)?)
    }

    fn sidecars(&self) -> anyhow::Result<Vec<Pid>> {
        let pid = self.vmm.0.id();
        let children = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))?;
        let numbers = children.split_whitespace();
        Ok(numbers
            .filter_map(|number| Pid::from_raw(number.parse().ok()?))
            .collect())
    }
}

impl Vmm<QemuTranslate> for Process {
    fn dial(&mut self, _now: Millis, channel: ChannelId) {
        self.record(&Line::Dialed(channel));
        self.links.remove(&channel);
        let socket = match channel {
            ChannelId::Control => SocketFile::Qmp,
            ChannelId::Events => SocketFile::Events,
        };
        let connected = self.connect(socket).and_then(|socket| {
            socket.set_nonblocking(true)?;
            Ok(socket)
        });
        self.happenings.push_back(match connected {
            Ok(socket) => {
                let codec = QmpCodec::default();
                self.links.insert(channel, Link { socket, codec });
                Happening::Connected(channel)
            }
            Err(_) => Happening::Closed(channel, CloseReason::Refused),
        });
    }

    fn receive(&mut self, _now: Millis, channel: ChannelId, msg: QmpOut) {
        if let Some(link) = self.links.get_mut(&channel) {
            let mut bytes = Vec::new();
            link.codec.encode(&msg, &mut bytes);
            if let Err(error) = link.socket.write_all(&bytes) {
                self.close(channel, CloseReason::Io(error.to_string()));
            }
        }
        self.record(&Line::Received(channel, msg));
    }

    fn poll_timeout(&self) -> Option<Millis> {
        None
    }

    fn next(&mut self, _now: Millis) -> Option<Happening<QmpIn>> {
        if self.happenings.is_empty() {
            for channel in [ChannelId::Events, ChannelId::Control] {
                self.read(channel);
            }
            self.glance();
        }
        let happening = self.happenings.pop_front()?;
        self.record(&Line::Happened(happening.clone()));
        Some(happening)
    }
}

impl Simulation<QemuTranslate> for Process {
    fn guest(&mut self, _now: Millis, action: GuestAction) {
        self.record(&Line::Provoked);
        let letter = match action {
            GuestAction::Poweroff => guest::POWER_OFF,
            GuestAction::Reboot => guest::RESET,
            GuestAction::Panic => guest::CRASH,
            GuestAction::Hang => guest::HANG,
        };
        if let Err(error) = self.tell_guest(letter) {
            // Shows up when the case waits for what the guest should have done.
            eprintln!("{action:?}: {error:#}");
        }
    }

    fn fault(&mut self, _now: Millis, fault: FaultClass) {
        self.record(&Line::Provoked);
        match fault {
            FaultClass::KillVmm => {
                let _ = self.vmm.0.kill();
            }
            FaultClass::ControlDrop => self.close(ChannelId::Control, CloseReason::PeerClosed),
            FaultClass::KillController => {}
        }
    }

    fn pass(&mut self, now: Millis, until: Millis) -> Millis {
        let time = until.0.saturating_sub(now.0).min(GLANCE.0);
        let time = Timespec {
            tv_sec: 0,
            tv_nsec: i64::try_from(time * 1_000_000).unwrap_or_default(),
        };
        let mut sockets: Vec<_> = self
            .links
            .values()
            .map(|link| PollFd::from_borrowed_fd(link.socket.as_fd(), PollFlags::IN))
            .collect();
        // Interrupted or not, the caller looks at everything again.
        let _ = poll(&mut sockets, Some(&time));
        let elapsed = u64::try_from(self.clock.elapsed().as_millis()).unwrap_or(u64::MAX);
        now.max(Millis(elapsed))
    }

    fn open(&mut self, fd: FdToken, recipe: &StreamRecipe) -> Result<(), BackendError> {
        let StreamRecipe::Connect { socket } = recipe else {
            return Err(BackendError::bug("not a socket of the VMM"));
        };
        let stream = self
            .connect(*socket)
            .map_err(|error| BackendError::protocol(error.to_string()))?;
        self.streams.insert(fd, stream);
        Ok(())
    }
}

impl World<QemuTranslate> for Process {
    fn stream(&mut self, fd: FdToken) -> Option<&mut UnixStream> {
        self.streams.get_mut(&fd)
    }

    fn close_streams(&mut self) {
        self.streams.clear();
    }

    fn garble(&mut self, _now: Millis) {
        if let Some(link) = self.links.get_mut(&ChannelId::Control) {
            let _ = link.socket.write_all(b"\xff\x00{]\n{\"execute\": 1}\n");
        }
    }

    /// Takes the control connection for a moment. The endpoint comes back by itself.
    fn hardware(&mut self) -> anyhow::Result<Hardware> {
        self.close(ChannelId::Control, CloseReason::PeerClosed);
        Monitor::attach(self.connect(SocketFile::Qmp)?)?.hardware()
    }

    fn output(&self) -> String {
        fs::read_to_string(self.host.log()).unwrap_or_default()
    }
}
