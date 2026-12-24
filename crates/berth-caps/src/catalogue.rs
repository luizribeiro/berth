use std::collections::BTreeSet;

use serde::{Deserialize, Deserializer};

pub type CapSet = BTreeSet<Cap>;

/// For `#[serde(deserialize_with)]` in replies: skips capabilities that only a newer release knows.
pub fn known_caps<'de, D: Deserializer<'de>>(deserializer: D) -> Result<CapSet, D::Error> {
    let keys = BTreeSet::<String>::deserialize(deserializer)?;
    Ok(keys.iter().filter_map(|key| key.parse().ok()).collect())
}

pub struct CapMeta {
    pub requires: &'static [Cap],
    pub doc: &'static str,
}

/// Generates [`Cap`]. The key is the capability's wire name and the id of its conformance group.
macro_rules! caps {
    ($($variant:ident => $key:literal [$($requires:ident),*], $doc:literal;)*) => {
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
                    },)*
                }
            }
        }
    };
}

caps! {
    BootUefi => "boot.uefi" [], "The guest boots through UEFI firmware.";
    PersistentNvram => "nvram.persistent" [BootUefi], "UEFI variables survive a restart.";
    DirectKernel => "boot.direct-kernel" [], "The VMM loads a kernel without firmware.";
    SerialConsole => "console.serial" [], "A serial console the host can read and write.";
    StableMac => "abi.mac" [], "The guest sees the MAC address from its identity.";
    DiskSerial => "abi.disk-serial" [], "The guest sees the disk serial from its identity.";
    SmbiosIdentity => "abi.smbios" [], "The guest sees the SMBIOS UUID from its identity.";
    VmGenId => "identity.vmgenid" [], "The guest sees a VM generation id.";
    AcpiShutdown => "stop.acpi" [], "The ACPI power button asks the guest to shut down.";
    Pause => "lifecycle.pause" [], "The guest can be paused and resumed.";
    Reset => "lifecycle.reset" [], "The guest can be reset without restarting the VMM.";
    VsockChannel => "guest-channel.vsock" [], "The host reaches vsock ports in the guest.";
    ReadoptAfterControllerCrash => "lifecycle.readopt" [],
        "A new controller can take over a running VMM.";
    GuestPanicEvent => "stop.cause.panic" [], "A guest panic is reported as such.";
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
        assert_eq!(known_caps(&mut json).unwrap(), [Cap::AcpiShutdown].into());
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
