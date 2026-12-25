use anyhow::{Context, ensure};
use berth_host::ctl::blocking::{CtlClient, Happening};
use berth_hostfx::{Paths, current_launch};
use berth_types::VmId;
use berth_vmm_proto::{ClientRole, VmmCommand};

use crate::{
    account,
    vmm::{GLANCE, Process},
};

/// When this fails, systemd ends the VMM and the start has failed.
pub fn run(paths: &Paths, vm: VmId) -> anyhow::Result<()> {
    let launch = current_launch(paths, &vm)?.with_context(|| format!("VM {vm} is not defined"))?;
    let ended = "the VMM has ended";
    let vmm = Process::from_systemd()?.context(ended)?;
    account::enter(paths, &vm)?;
    let mut client =
        CtlClient::connect(paths, vm, ClientRole::Vmctl).context("connecting to the proxy")?;
    client.send(VmmCommand::Bringup, launch.bringup_timeout);
    loop {
        if let Some(Happening::Reply(reply)) = client.wait(GLANCE) {
            reply.context("bringing up the guest")?;
            return Ok(());
        }
        // The proxy would go on trying to reach it.
        ensure!(!vmm.is_gone(), ended);
    }
}
