use std::{collections::BTreeSet, str::FromStr};

use serde::{Deserialize, Deserializer};

pub type CapSet = BTreeSet<Cap>;

/// For `#[serde(deserialize_with)]` in what others say: skips the words that only a newer release
/// knows, such as a capability.
pub fn known<'de, T, D>(deserializer: D) -> Result<BTreeSet<T>, D::Error>
where
    T: FromStr + Ord,
    D: Deserializer<'de>,
{
    let words = BTreeSet::<String>::deserialize(deserializer)?;
    Ok(words.iter().filter_map(|word| word.parse().ok()).collect())
}

/// Like [`known`], for pairs.
pub(crate) fn known_pairs<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<(Cap, Cap)>, D::Error> {
    let pairs = Vec::<(String, String)>::deserialize(deserializer)?;
    let known = pairs
        .iter()
        .filter_map(|(first, second)| Some((first.parse().ok()?, second.parse().ok()?)));
    Ok(known.collect())
}

pub struct CapMeta {
    pub requires: &'static [Cap],
    pub doc: &'static str,
    /// What a backend without it does, to follow its name.
    pub lacks: &'static str,
    /// What somebody can do who needed it.
    pub instead: Option<&'static str>,
}

/// Generates [`Cap`]. The key is the capability's wire name and the id of its conformance group.
macro_rules! caps {
    ($($variant:ident => $key:literal [$($requires:ident),*], $doc:literal,
        lacks $lacks:literal, instead $instead:expr;)*) => {
        berth_types::keyed_enum!(
            #[non_exhaustive]
            Cap {
                $(#[doc = $doc] $variant => $key,)*
            }
        );

        impl Cap {
            pub const fn meta(self) -> &'static CapMeta {
                match self {
                    $(Self::$variant => &CapMeta {
                        requires: &[$(Self::$requires),*],
                        doc: $doc,
                        lacks: $lacks,
                        instead: $instead,
                    },)*
                }
            }
        }
    };
}

impl Cap {
    /// A sentence for a person: what is missing, why, and what to do about it. `who` lacks it.
    pub fn lack(self, who: &str, why: Option<&str>) -> String {
        self.lack_or(who, why, self.meta().instead)
    }

    pub fn lack_on(self, backend: &crate::BackendId, caps: &CapSet, why: Option<&str>) -> String {
        let who = format!("the backend {backend}");
        if !caps.contains(&Self::DirectKernel) || caps.contains(&Self::BootUefi) {
            return self.lack(&who, why);
        }
        let instead = match self {
            Self::VsockChannel if caps.contains(&Self::SerialConsole) => {
                Some("use the serial console")
            }
            Self::BootUefi | Self::PersistentNvram => {
                Some("set firmware.kind to linux to boot the node's kernel")
            }
            Self::BootOrder => Some("leave out bootOrder"),
            _ => self.meta().instead,
        };
        self.lack_or(&who, why, instead)
    }

    /// The same with another way out.
    pub(crate) fn lack_or(self, who: &str, why: Option<&str>, instead: Option<&str>) -> String {
        let lacks = self.meta().lacks;
        let why = why.map_or_else(String::new, |why| format!(" on this host: {why}"));
        let instead = instead.map_or_else(String::new, |instead| format!("; {instead}"));
        format!("{who} {lacks}{why}{instead}")
    }
}

caps! {
    BootUefi => "boot.uefi" [], "The guest boots through UEFI firmware.",
        lacks "cannot boot a guest through UEFI firmware", instead None;
    PersistentNvram => "nvram.persistent" [BootUefi], "UEFI variables survive a restart.",
        lacks "forgets the UEFI variables of a guest when it stops",
        instead Some("a VM that boots only from a writable disk with an image can do without them");
    DirectKernel => "boot.direct-kernel" [], "The VMM loads a kernel without firmware.",
        lacks "cannot load a kernel without firmware", instead None;
    SerialConsole => "console.serial" [], "A serial console the host can read and write.",
        lacks "has no serial console", instead Some("log in over SSH");
    StableMac => "abi.mac" [], "The guest sees the MAC address from its identity.",
        lacks "cannot give a guest a MAC address that stays the same", instead None;
    ReachInternet => "net.reach-internet" [],
        "The guest reaches public addresses, and neither the local network nor the host.",
        lacks "cannot keep a guest away from the local network",
        instead Some("set reach to all if you trust the guest with everything that the host reaches");
    ReachLan => "net.reach-lan" [],
        "The guest reaches the local network, and not the host or what only the host reaches.",
        lacks "cannot keep a guest away from its host",
        instead Some("set reach to all if you trust the guest with everything that the host reaches");
    DiskSerial => "abi.disk-serial" [], "The guest sees the disk serial from its identity.",
        lacks "cannot give a disk the serial number that the guest knows it by", instead None;
    SmbiosIdentity => "abi.smbios" [], "The guest sees the SMBIOS UUID from its identity.",
        lacks "cannot give a guest an SMBIOS UUID that stays the same", instead None;
    VmGenId => "identity.vmgenid" [], "The guest sees a VM generation id.",
        lacks "cannot tell a guest that it is a copy (VM generation id)", instead None;
    DiskOverlay => "disk.overlay" [],
        "A disk can hold only what differs from an image (qcow2).",
        lacks "cannot give a guest a disk that starts from an image",
        instead None;
    DiskGrow => "disk.grow" [], "The VMM can make a disk larger, also while the guest runs.",
        lacks "cannot make a disk larger while the guest runs, or one that starts from an image",
        instead Some("add another disk");
    BootOrder => "boot.order" [BootUefi], "The spec says which disk the guest boots from.",
        lacks "cannot choose the disk that a guest boots from",
        instead Some("leave out bootOrder, and the VM boots from the disk that is called root");
    CpuModels => "cpu.models" [], "The guest sees the CPU model that the spec names.",
        lacks "cannot give a guest another CPU model than that of the host",
        instead Some("leave out cpu.model");
    NestedOff => "cpu.nested-off" [],
        "The guest cannot run VMs of its own, however hard it tries.",
        lacks "cannot keep a guest from running VMs of its own",
        instead Some("set cpu.nested to true if you trust the guest with that");
    Nested => "cpu.nested" [], "The guest can run VMs of its own.",
        lacks "cannot let a guest run VMs of its own", instead Some("leave out cpu.nested");
    CpuWeight => "cpu.weight" [],
        "A VM gets the part of busy CPUs that its weight gives it.",
        lacks "cannot give a VM more or less of busy CPUs than others",
        instead Some("give a VM that must not wait fewer neighbours, or a node of its own");
    AcpiShutdown => "stop.acpi" [], "The ACPI power button asks the guest to shut down.",
        lacks "cannot press the power button of a guest",
        instead Some("shut the guest down from inside, or force it, which is like pulling the plug");
    Pause => "lifecycle.pause" [], "The guest can be paused and resumed.",
        lacks "cannot pause a guest", instead None;
    Reset => "lifecycle.reset" [], "The guest can be reset without restarting the VMM.",
        lacks "cannot reset a guest", instead Some("restart the VM");
    VsockChannel => "guest-channel.vsock" [], "The host reaches vsock ports in the guest.",
        lacks "has no channel to the agent in a guest",
        instead Some("forward a port to port 22 of the guest and use ssh");
    ReadoptAfterControllerCrash => "lifecycle.readopt" [],
        "A new controller can take over a running VMM.",
        lacks "loses its VMs when berth restarts", instead None;
    GuestShutdownEvent => "stop.cause.guest" [], "A shutdown by the guest is reported as such.",
        lacks "cannot tell whether a guest shut itself down",
        instead Some("choose another runStrategy than rerunOnFailure");
    GuestPanicEvent => "stop.cause.panic" [GuestShutdownEvent],
        "A guest panic is reported as such.",
        lacks "cannot tell a crash of a guest from a shutdown",
        instead Some("only the runStrategy always starts the VM again after one");
    CloudInit => "boot.cloud-init" [], "The guest receives a read-only cloud-init seed.",
        lacks "cannot attach a cloud-init seed", instead Some("choose a backend with boot.cloud-init or omit cloudInit");
    PortForward => "net.forward" [], "The host can forward ports to the guest.",
        lacks "cannot forward ports to the guest", instead Some("choose a backend with net.forward or remove the forwards");
    DiskMaterialize => "disk.materialize" [], "The node can make an independent raw disk from a verified image.",
        lacks "cannot make an independent disk from an image",
        instead Some("choose a node with disk.materialize or attach an existing raw volume");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_unique() {
        let keys: BTreeSet<_> = Cap::ALL.iter().map(|cap| cap.key()).collect();
        assert_eq!(keys.len(), Cap::ALL.len());
    }

    #[test]
    fn caps_of_a_newer_release_are_skipped() {
        let mut json = serde_json::Deserializer::from_str(r#"["snapshot.memory","stop.acpi"]"#);
        assert_eq!(known(&mut json).unwrap(), CapSet::from([Cap::AcpiShutdown]));
    }

    #[test]
    fn requirements_never_form_a_cycle() {
        fn depth(cap: Cap, budget: usize) -> usize {
            assert!(budget > 0, "{cap} requires itself");
            cap.meta()
                .requires
                .iter()
                .map(|&next| 1 + depth(next, budget - 1))
                .max()
                .unwrap_or(0)
        }
        for &cap in Cap::ALL {
            depth(cap, Cap::ALL.len());
        }
    }
}
