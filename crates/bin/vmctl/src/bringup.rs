use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use berth_host::ctl::blocking::{CtlClient, Happening};
use berth_hostfx::{Paths, current_launch};
use berth_privd_proto::{LaunchResource, LaunchResourceKind, VolumeFormat};
use berth_types::{DeviceSlot, GiB, Millis, VmId};
use berth_vmm_proto::{Ack, BackendError, ClientRole, ErrorKind, VmmCommand};

use crate::{
    account,
    vmm::{GLANCE, Process},
};

/// When this fails, systemd ends the VMM and the start has failed.
pub fn run(paths: &Paths, vm: VmId) -> anyhow::Result<()> {
    let launch = current_launch(paths, &vm)?.with_context(|| format!("VM {vm} is not defined"))?;
    let vmm = Process::from_systemd()?.context(ENDED)?;
    account::enter(paths, &vm)?;
    let mut client =
        CtlClient::connect(paths, vm, ClientRole::Vmctl).context("connecting to the proxy")?;
    let mut ask = |command, timeout| ask(&mut client, &vmm, command, timeout);
    let grown_by = Instant::now() + GROWTH;
    for (disk, size) in grown_by_vmm(&launch.resources) {
        let what = format!("{disk} does not get its {size} GiB");
        let left = grown_by.saturating_duration_since(Instant::now());
        if left.is_zero() {
            eprintln!("<4>{what}: the disks before it took too long");
            continue;
        }
        let left = Millis(left.as_millis().try_into()?);
        match ask(VmmCommand::GrowDisk { disk, size }, left)? {
            // Nobody lets such a disk grow where the VMM cannot follow.
            Err(error) if matches!(error.kind, ErrorKind::Unsupported(_)) => {}
            // The guest has all of its data, and a VM that could never start again would be worse.
            Err(error) => eprintln!("<4>{what}: {error}"),
            Ok(_) => {}
        }
    }
    ask(VmmCommand::Bringup, launch.bringup_timeout)?.context("bringing up the guest")?;
    Ok(())
}

/// For the disks of a VM together, and for a VMM that is slow to answer at all. systemd waits only
/// 30 s longer than for the bringup alone.
const GROWTH: Duration = Duration::from_secs(20);
const ENDED: &str = "the VMM has ended";

fn ask(
    client: &mut CtlClient,
    vmm: &Process,
    command: VmmCommand,
    timeout: Millis,
) -> anyhow::Result<Result<Ack, BackendError>> {
    client.send(command, timeout);
    loop {
        if let Some(Happening::Reply(reply)) = client.wait(GLANCE) {
            return Ok(reply);
        }
        // The proxy would go on trying to reach it.
        ensure!(!vmm.is_gone(), ENDED);
    }
}

/// The disks whose files say themselves how large they are. After such a disk grew, only its VMM may
/// write that down.
fn grown_by_vmm(resources: &[LaunchResource]) -> impl Iterator<Item = (DeviceSlot, GiB)> {
    resources
        .iter()
        .filter_map(|resource| match &resource.kind {
            LaunchResourceKind::Volume {
                disk,
                writable: true,
                format: VolumeFormat::Overlay { size, .. },
                ..
            } => Some((disk.clone(), *size)),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use berth_types::{Sha256, UnixMillis, VolumeId};

    use super::*;

    #[test]
    fn only_a_vmm_that_may_write_an_overlay_makes_it_larger() {
        let base = Sha256::of(b"image");
        let overlay = VolumeFormat::Overlay { base, size: GiB(9) };
        let disks = [
            ("disk-root", true, overlay),
            ("disk-shown", false, overlay),
            ("disk-blank", true, VolumeFormat::Raw),
        ];
        let resources = disks.map(|(disk, writable, format)| LaunchResource {
            slot: disk.parse().unwrap(),
            kind: LaunchResourceKind::Volume {
                volume: VolumeId::new(UnixMillis(1), [1; 10]),
                disk: disk.parse().unwrap(),
                writable,
                format,
            },
        });
        let grown: Vec<_> = grown_by_vmm(&resources).collect();
        assert_eq!(grown, [("disk-root".parse().unwrap(), GiB(9))]);
    }
}
