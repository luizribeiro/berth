use std::{
    fs::File,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{net::UnixListener, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::Child,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, anyhow, bail};
use berth_hostfx::{
    Purpose, StartRecord, check_not_held_down, find_image, find_volume, lock_vm, write_start,
};
use berth_privd_proto::{LaunchProcess, LaunchResourceKind, SocketFile, VolumeFormat};
use berth_types::{ImageFormat, Incarnation, Sha256, UnixMillis, VolumeId};
use rustix::{
    fs::{Mode, OFlags},
    process::{Signal, set_parent_process_death_signal, umask},
    rand::{GetRandomFlags, getrandom},
};

use crate::{
    Launcher, become_program, descriptors, files, privileges,
    qcow2::{self, Expected},
    refused,
};

/// Sockets that an earlier run may have left. The network's belongs to another unit.
const STALE: [SocketFile; 5] = [
    SocketFile::Qmp,
    SocketFile::Events,
    SocketFile::Serial,
    SocketFile::Vhost,
    SocketFile::VsockBase,
];
const SIDECAR_TIMEOUT: Duration = Duration::from_secs(20);
const SIDECAR_POLL: Duration = Duration::from_millis(5);

/// One descriptor of the VMM. Those that need no privileges are made after they are gone.
enum Resource {
    Open(OwnedFd),
    Listen(PathBuf),
}

struct Opened {
    resource: Resource,
    header: Option<Expected>,
}

pub fn run(launcher: &Launcher) -> anyhow::Result<()> {
    let start = StartRecord {
        incarnation: mint()?,
        generation: launcher.launch.generation,
    };
    // Whoever gives a volume of this VM away has seen the unit, or this sees that it is gone.
    let lock = lock_vm(&launcher.paths, &launcher.vm)?;
    check_not_held_down(&launcher.paths, &launcher.vm)?;
    write_start(&launcher.paths, &launcher.vm, &start)?;
    let resources = &launcher.launch.resources;
    let opened = resources
        .iter()
        .map(|resource| {
            let slot = &resource.slot;
            launcher
                .open(&resource.kind)
                .with_context(|| format!("resource {slot}"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    drop(lock);

    privileges::drop_to_vm(&launcher.paths, &launcher.vm)?;
    own_files_only();
    for socket in STALE {
        remove_socket(&launcher.socket(socket))?;
    }
    let descriptors = opened
        .into_iter()
        .zip(resources)
        .map(|(opened, resource)| {
            let slot = &resource.slot;
            opened.finish().with_context(|| format!("resource {slot}"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    let _sidecars = launcher
        .launch
        .sidecars
        .iter()
        .map(|sidecar| launcher.sidecar(sidecar))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut command = launcher.command(launcher.launch.vmm.program)?;
    command.args(launcher.argv(&launcher.launch.vmm)?);
    descriptors::place(descriptors)?;
    become_program(command)
}

fn mint() -> anyhow::Result<Incarnation> {
    let mut random = [0; 10];
    let filled = getrandom(&mut random, GetRandomFlags::empty()).context("reading random bytes")?;
    if filled != random.len() {
        bail!("the kernel gave too few random bytes");
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let now = UnixMillis(now.as_millis().try_into()?);
    Ok(Incarnation::new(now, random))
}

/// A socket gets its mode when it is made.
pub fn own_files_only() {
    umask(Mode::XUSR | Mode::RWXG | Mode::RWXO);
}

/// A program cannot bind a socket where one is left over.
pub fn remove_socket(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

impl Launcher {
    fn socket(&self, socket: SocketFile) -> PathBuf {
        self.paths.vm_socket(&self.vm, socket)
    }

    fn argv(&self, process: &LaunchProcess) -> anyhow::Result<Vec<String>> {
        let path = |socket| self.socket(socket).to_string_lossy().into_owned();
        // They go into option lists and JSON, where other characters could mean something.
        let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+@".contains(c);
        let directory = self.paths.vm_private(&self.vm);
        if !directory.to_string_lossy().chars().all(plain) {
            return Err(refused(format!(
                "{} has characters that a VMM would not take for a path",
                directory.display()
            )));
        }
        Ok(self.launch.argv(process, &path)?)
    }

    fn open(&self, kind: &LaunchResourceKind) -> anyhow::Result<Opened> {
        let (descriptor, header) = match kind {
            LaunchResourceKind::Kvm => (kvm()?, None),
            LaunchResourceKind::FirmwareCode => {
                (files::open(self.bundle.ovmf_code(), false)?, None)
            }
            LaunchResourceKind::Nvram { volume } => {
                let path = self.volume(volume, Purpose::Nvram, VolumeFormat::Raw)?;
                (files::open(&path, true)?, None)
            }
            LaunchResourceKind::Seed { volume } => {
                let path = self.volume(volume, Purpose::Seed, VolumeFormat::Raw)?;
                (files::open(&path, false)?, None)
            }
            LaunchResourceKind::Volume {
                volume,
                writable,
                format,
                disk: _,
            } => {
                let path = self.volume(volume, Purpose::Disk, *format)?;
                let header = match *format {
                    VolumeFormat::Raw => None,
                    VolumeFormat::Overlay { base, size } => Some(Expected::Overlay { base, size }),
                };
                (files::open(&path, *writable)?, header)
            }
            LaunchResourceKind::Image { digest, format } => self.image(digest, *format)?,
            LaunchResourceKind::Listener { socket } => {
                return Ok(Opened {
                    resource: Resource::Listen(self.socket(*socket)),
                    header: None,
                });
            }
        };
        Ok(Opened {
            resource: Resource::Open(descriptor),
            header,
        })
    }

    fn image(
        &self,
        digest: &Sha256,
        format: ImageFormat,
    ) -> anyhow::Result<(OwnedFd, Option<Expected>)> {
        let (path, record) =
            find_image(&self.paths, digest)?.with_context(|| format!("no image {digest}"))?;
        if record.format != format {
            return Err(refused(format!("image {digest} has another format")));
        }
        let header = match format {
            ImageFormat::Raw => None,
            ImageFormat::Qcow2 => Some(Expected::Base),
        };
        Ok((files::open(&path, false)?, header))
    }

    fn volume(
        &self,
        id: &VolumeId,
        purpose: Purpose,
        format: VolumeFormat,
    ) -> anyhow::Result<PathBuf> {
        let Some((path, Some(record))) = find_volume(&self.paths, id)? else {
            bail!("no volume {id}");
        };
        if record.vm != Some(self.vm) {
            return Err(refused(format!("volume {id} does not belong to this VM")));
        }
        if record.purpose != purpose || !record.format.serves(format) {
            return Err(refused(format!("volume {id} was made for something else")));
        }
        Ok(path)
    }

    /// Starts a sidecar in the same cgroup and waits for its socket. It ends with the VMM.
    fn sidecar(&self, process: &LaunchProcess) -> anyhow::Result<Child> {
        let mut command = self.command(process.program)?;
        command.args(self.argv(process)?);
        // SAFETY: the closure makes one system call, which is allowed between fork and exec.
        #[allow(unsafe_code)]
        unsafe {
            command.pre_exec(|| {
                set_parent_process_death_signal(Some(Signal::KILL)).map_err(Into::into)
            });
        }
        let role = process.role;
        let mut child = command
            .spawn()
            .with_context(|| format!("starting {role:?}"))?;
        let socket = self.socket(SocketFile::Vhost);
        let deadline = Instant::now() + SIDECAR_TIMEOUT;
        while !is_listening(&socket)? {
            if let Some(status) = child.try_wait()? {
                bail!("{role:?} ended before it was ready: {status}");
            }
            if Instant::now() > deadline {
                bail!("{role:?} was not ready in time");
            }
            std::thread::sleep(SIDECAR_POLL);
        }
        Ok(child)
    }
}

fn kvm() -> anyhow::Result<OwnedFd> {
    let flags = OFlags::RDWR | OFlags::CLOEXEC;
    rustix::fs::open("/dev/kvm", flags, Mode::empty()).context("opening /dev/kvm")
}

/// Connecting would tell as well, but a sidecar serves only the first one who does.
fn is_listening(socket: &Path) -> anyhow::Result<bool> {
    const ACCEPTS: &str = "00010000";
    let table = std::fs::read("/proc/net/unix").context("listing sockets")?;
    let table = String::from_utf8_lossy(&table);
    let socket = socket
        .to_str()
        .ok_or_else(|| anyhow!("a socket's path is not text"))?;
    // Num, RefCount, Protocol, Flags, Type, St, Inode, Path
    Ok(table.lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields.nth(3) == Some(ACCEPTS) && fields.nth(3) == Some(socket)
    }))
}

impl Opened {
    fn finish(self) -> anyhow::Result<OwnedFd> {
        let descriptor = match self.resource {
            Resource::Open(descriptor) => descriptor,
            Resource::Listen(path) => UnixListener::bind(&path)
                .with_context(|| format!("binding {}", path.display()))?
                .into(),
        };
        if let Some(expected) = self.header {
            let file = File::from(descriptor.as_fd().try_clone_to_owned()?);
            qcow2::check(&file, &expected)?;
        }
        Ok(descriptor)
    }
}
