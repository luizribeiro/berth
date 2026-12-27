use anyhow::{Context, ensure};
use berth_hostfx::{Paths, vm_uid};
use berth_privd_proto::HostMode;
use berth_types::VmId;
use rustix::{
    process::{Gid, Uid, geteuid, getuid},
    thread::{set_thread_groups, set_thread_res_gid, set_thread_res_uid},
};

/// Becomes the VM's account for good. A VMM that was taken over controls what its proxy says, so no
/// root process may listen to it. Must run before there is a second thread.
pub fn enter(paths: &Paths, vm: &VmId) -> anyhow::Result<()> {
    if paths.mode() == HostMode::User {
        return Ok(());
    }
    let uid = vm_uid(paths, vm)?.with_context(|| format!("VM {vm} has no account"))?;
    ensure!(uid != 0, "the account of VM {vm} is root");
    let (user, group) = (Uid::from_raw(uid), Gid::from_raw(uid));
    set_thread_groups(&[]).context("giving up all groups")?;
    set_thread_res_gid(group, group, group).context("changing the group")?;
    set_thread_res_uid(user, user, user).context("changing the user")?;
    ensure!(
        getuid() == user && geteuid() == user,
        "still running as another account"
    );
    Ok(())
}
