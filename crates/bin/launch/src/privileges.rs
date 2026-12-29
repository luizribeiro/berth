use anyhow::Context;
use roost_hostfx::{Paths, vm_uid};
use roost_privd_proto::HostMode;
use roost_types::VmId;
use rustix::{
    process::{Gid, Resource, Rlimit, Uid, geteuid, setrlimit},
    thread::{
        CapabilitySet, CapabilitySets, capabilities, capability_is_in_bounding_set,
        clear_ambient_capability_set, remove_capability_from_bounding_set, set_capabilities,
        set_no_new_privs, set_thread_groups, set_thread_res_gid, set_thread_res_uid,
    },
};

use crate::refused;

/// Below are the accounts of people and services, and `nobody`.
const FIRST_VM_UID: u32 = 1 << 16;

/// From here on, this program can do no more than the VMM it is about to become. In user mode that
/// is the user's own account. There is one thread, so what applies to it applies to everything.
#[doc(alias = "isolation.account")]
pub fn drop_to_vm(paths: &Paths, vm: &VmId) -> anyhow::Result<()> {
    if paths.mode() == HostMode::System {
        let uid = vm_uid(paths, vm)?.context("the VM has no account")?;
        if uid < FIRST_VM_UID {
            return Err(refused(format!("{uid} is not the account of a VM")));
        }
        for capability in CapabilitySet::all().iter() {
            // Fails for numbers that this kernel does not know.
            if capability_is_in_bounding_set(capability).unwrap_or(false) {
                remove_capability_from_bounding_set(capability).context("limiting capabilities")?;
            }
        }
        let (user, group) = (Uid::from_raw(uid), Gid::from_raw(uid));
        set_thread_groups(&[]).context("leaving every group")?;
        set_thread_res_gid(group, group, group).context("changing the group")?;
        set_thread_res_uid(user, user, user).context("changing the account")?;
        if geteuid() != user || set_thread_res_uid(Uid::ROOT, Uid::ROOT, Uid::ROOT).is_ok() {
            return Err(refused("the account did not change for good"));
        }
    }
    clear_ambient_capability_set().context("dropping capabilities")?;
    let none = CapabilitySets {
        effective: CapabilitySet::empty(),
        permitted: CapabilitySet::empty(),
        inheritable: CapabilitySet::empty(),
    };
    set_capabilities(None, none).context("dropping capabilities")?;
    if capabilities(None).context("reading capabilities")? != none {
        return Err(refused("a capability is left"));
    }
    set_no_new_privs(true).context("giving up new privileges")?;
    // A dump would have the memory of the guest in it.
    let nothing = Rlimit {
        current: Some(0),
        maximum: Some(0),
    };
    setrlimit(Resource::Core, nothing).context("forbidding core dumps")
}
