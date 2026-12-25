//! Lets a client read the replies of a newer server. What a caller sends stays strict, because
//! there a field that nobody knows is a mistake.

use berth_auth::lenient;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::Value;

/// Reads a spec inside a reply. Specs refuse unknown fields, so the ones that this release does not
/// know are removed first.
pub(crate) fn spec<'de, S, D>(deserializer: D) -> Result<S, D::Error>
where
    S: DeserializeOwned + JsonSchema,
    D: Deserializer<'de>,
{
    let read = lenient::read(Value::deserialize(deserializer)?);
    read.map(|read| read.value)
        .map_err(serde::de::Error::custom)
}

/// Serde for enums with data in replies: a variant from a newer release reads as `Unknown`. The enum
/// derives serde with `#[serde(remote = "Self")]`.
macro_rules! open_enum {
    ($($type:ident),*) => {
        $(
            impl serde::Serialize for $type {
                fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                    // The function that the derive makes, which an inherent path prefers.
                    Self::serialize(self, s)
                }
            }

            impl<'de> serde::Deserialize<'de> for $type {
                fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                    let value = <serde_json::Value as serde::Deserialize>::deserialize(d)?;
                    Ok(Self::deserialize(value).unwrap_or(Self::Unknown))
                }
            }
        )*
    };
}
pub(crate) use open_enum;

/// Reads a set and leaves out the members that this release does not know.
pub(crate) fn set<'de, T, D>(deserializer: D) -> Result<std::collections::BTreeSet<T>, D::Error>
where
    T: DeserializeOwned + Ord,
    D: Deserializer<'de>,
{
    let items = Vec::<Value>::deserialize(deserializer)?;
    Ok(items
        .into_iter()
        .filter_map(|item| T::deserialize(item).ok())
        .collect())
}

#[cfg(test)]
mod tests {
    use berth_spec::{CpuModel, DiskSource, VmSpec};
    use serde::Serialize;
    use serde_json::json;

    use super::*;

    fn read(spec: Value) -> Result<VmSpec, serde_json::Error> {
        super::spec(spec)
    }

    #[test]
    fn fields_from_a_newer_release_are_ignored_at_every_depth() {
        let spec = read(json!({
            "numa": { "nodes": 2 },
            "cpu": { "vcpus": 4, "sockets": 2, "model": { "named": "EPYC" } },
            "disks": { "root": {
                "source": { "image": "debian-13" }, "size": 5, "cache": "none",
            } },
            "nics": { "lan": { "vlan": 7, "forwards": { "ssh": { "guestPort": 22, "note": 1 } } } },
            "cloudInit": { "user": "alice", "locale": "C" },
            "placement": { "target": { "pool": "rack-1" }, "spread": true },
        }))
        .unwrap();
        assert_eq!(spec.cpu.vcpus, Some(4));
        assert_eq!(spec.cpu.model, Some(CpuModel::Named("EPYC".into())));
        let root = &spec.disks[&"root".parse().unwrap()];
        assert!(matches!(root.source, DiskSource::Image(_)));
        assert_eq!(spec.forwards().next().unwrap().2.guest_port, 22);
        assert_eq!(
            spec.cloud_init.unwrap().user,
            Some("alice".parse().unwrap())
        );
    }

    #[test]
    fn a_wrong_value_is_still_an_error() {
        assert!(read(json!({ "cpu": { "vcpus": "four" } })).is_err());
        assert!(read(json!({ "disks": { "root": {} } })).is_err());
    }

    #[test]
    fn specs_that_callers_send_stay_strict() {
        assert!(serde_json::from_value::<VmSpec>(json!({ "numa": {} })).is_err());
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(
        rename_all = "camelCase",
        rename_all_fields = "camelCase",
        remote = "Self"
    )]
    enum State {
        Ready,
        Failed { reason: String },
        Unknown,
    }

    open_enum!(State);

    #[test]
    fn unknown_variants_with_and_without_data_read_as_unknown() {
        for state in [State::Ready, State::Failed { reason: "x".into() }] {
            let json = serde_json::to_value(&state).unwrap();
            assert_eq!(serde_json::from_value::<State>(json).unwrap(), state);
        }
        for newer in [json!("paused"), json!({ "moving": { "to": "attic" } })] {
            assert_eq!(
                serde_json::from_value::<State>(newer).unwrap(),
                State::Unknown
            );
        }
    }
}
