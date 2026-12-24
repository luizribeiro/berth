use std::{collections::BTreeSet, fmt, str::FromStr};

use berth_types::ParseError;

pub type CapSet = BTreeSet<Cap>;

pub struct CapMeta {
    pub key: &'static str,
    pub requires: &'static [Cap],
    pub doc: &'static str,
}

/// Generates [`Cap`]. The key is the capability's wire name and the id of its conformance group.
macro_rules! caps {
    ($($variant:ident => $key:literal [$($requires:ident),*], $doc:literal;)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[non_exhaustive]
        pub enum Cap {
            $(#[doc = $doc] $variant,)*
        }

        impl Cap {
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];

            pub const fn meta(self) -> &'static CapMeta {
                match self {
                    $(Self::$variant => &CapMeta {
                        key: $key,
                        requires: &[$(Self::$requires),*],
                        doc: $doc,
                    },)*
                }
            }

            pub const fn key(self) -> &'static str {
                self.meta().key
            }
        }

        impl FromStr for Cap {
            type Err = ParseError;

            fn from_str(text: &str) -> Result<Self, ParseError> {
                match text {
                    $($key => Ok(Self::$variant),)*
                    _ => Err(ParseError::new("Cap", "unknown capability key")),
                }
            }
        }

        #[cfg(feature = "schema")]
        impl schemars::JsonSchema for Cap {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                "Cap".into()
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                schemars::json_schema!({ "type": "string", "enum": [$($key),*] })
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

impl fmt::Display for Cap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

impl serde::Serialize for Cap {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for Cap {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_unique_and_parse_back() {
        let keys: BTreeSet<_> = Cap::ALL.iter().map(|cap| cap.key()).collect();
        assert_eq!(keys.len(), Cap::ALL.len());
        for cap in Cap::ALL {
            assert_eq!(cap.key().parse(), Ok(*cap));
            assert_eq!(
                serde_json::to_value(cap).unwrap(),
                serde_json::json!(cap.key())
            );
        }
        assert!("boot.floppy".parse::<Cap>().is_err());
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
