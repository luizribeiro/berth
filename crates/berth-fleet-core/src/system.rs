use std::collections::BTreeMap;

use berth_auth::SignedPayload;
use berth_types::{Arch, NodeId, ParseError, Sha256, UnixMillis};
use serde::{Deserialize, Serialize};

/// A system for the appliance, as its build describes it. Its file holds the kernel image, the hash
/// tree and the store, each from the next multiple of [`Self::ALIGNMENT`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SystemBuild {
    pub version: String,
    pub arch: Arch,
    /// Of the unified kernel image, whose command line names `root_hash`.
    pub kernel_sha256: Sha256,
    pub kernel_size: u64,
    pub tree_size: u64,
    /// Without the zeros up to the end of its partition.
    pub store_size: u64,
    /// The top of the hash tree over the store, which is what makes the store trustworthy.
    pub root_hash: Sha256,
    /// What it was made of, and when each of that last changed. Two builds can have the same version
    /// and not the same holes.
    pub sources: Sources,
}

/// Such as `berth` and `nixpkgs`.
pub type Sources = BTreeMap<String, UnixMillis>;

const MAX_SOURCES: usize = 16;

impl SystemBuild {
    pub const ALIGNMENT: u64 = 4096;

    /// The first of the sources of another system that is older here, or that nobody can compare.
    pub fn older_source<'a>(&self, other: &'a Sources) -> Option<&'a str> {
        let is_older = |(name, at): &(&String, &UnixMillis)| {
            let own = self.sources.get(name.as_str());
            own.is_none_or(|own| own < at)
        };
        other.iter().find(is_older).map(|(name, _)| name.as_str())
    }

    /// The version ends up in file names, on consoles and in shell scripts.
    pub fn check(&self) -> Result<(), ParseError> {
        let fits = |text: &String| {
            let fits = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
            (1..=64).contains(&text.len()) && text.chars().all(fits)
        };
        if !fits(&self.version) || !self.sources.keys().all(fits) {
            return Err(ParseError::new(
                "SystemBuild",
                "the version and the names of the sources must be 1 to 64 letters, digits, dots, \
                 dashes and underscores",
            ));
        }
        if !(1..=MAX_SOURCES).contains(&self.sources.len()) {
            return Err(ParseError::new(
                "SystemBuild",
                "it must say of 1 to 16 sources how old they are",
            ));
        }
        let sizes = [self.kernel_size, self.tree_size, self.store_size];
        let whole = |size: &u64| size.is_multiple_of(Self::ALIGNMENT);
        if sizes.contains(&0) || !sizes[1..].iter().all(whole) {
            return Err(ParseError::new(
                "SystemBuild",
                "a part of it is empty or not made of whole blocks",
            ));
        }
        Ok(())
    }
}

/// An authority of the fleet lets the appliances run this system. They take the one that was signed
/// last, and none that is made of older sources than the system that runs, so nobody else can bring an
/// old system with known holes back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemRelease {
    pub build: SystemBuild,
    /// The sources may be older on this node, and no other node takes the release. Otherwise what one
    /// node was allowed to go back to would do for every node that never took an update.
    pub older_on: Option<NodeId>,
    pub signed_at: UnixMillis,
}

impl SignedPayload for SystemRelease {
    const DOMAIN: &'static str = "berth/system/v2";
    const MAX_LEN: usize = 4 << 10;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(version: &str) -> SystemBuild {
        let digest = Sha256::of(b"system");
        SystemBuild {
            version: version.to_owned(),
            arch: Arch::X86_64,
            kernel_sha256: digest,
            kernel_size: 1,
            tree_size: 4096,
            store_size: 8192,
            root_hash: digest,
            sources: sources(&[("berth", 5), ("nixpkgs", 5)]),
        }
    }

    fn sources(of: &[(&str, u64)]) -> Sources {
        let of = of.iter();
        of.map(|(name, at)| ((*name).to_owned(), UnixMillis(*at)))
            .collect()
    }

    #[test]
    fn one_older_source_makes_a_system_older() {
        for (running, older) in [
            (sources(&[("berth", 5), ("nixpkgs", 5)]), None),
            (sources(&[("berth", 4)]), None),
            (sources(&[]), None),
            (sources(&[("berth", 6), ("nixpkgs", 1)]), Some("berth")),
            (sources(&[("berth", 1), ("nixpkgs", 6)]), Some("nixpkgs")),
            (sources(&[("berth", 5), ("own", 1)]), Some("own")),
        ] {
            assert_eq!(build("0.1.0").older_source(&running), older, "{running:?}");
        }
    }

    #[test]
    fn a_build_is_safe_in_a_script() {
        for good in ["0.1.0", "0.2.0-rc.1", "2026_12"] {
            build(good).check().unwrap();
        }
        let long = "1".repeat(65);
        for bad in ["", "1/2", "1 2", "1\n", "$(id)", "1+3", &long] {
            build(bad).check().unwrap_err();
        }
        for store_size in [0, 4097] {
            let damaged = SystemBuild {
                store_size,
                ..build("0.1.0")
            };
            damaged.check().unwrap_err();
        }
        for of in [&[][..], &[("", 1)], &[("1\n", 1)]] {
            let damaged = SystemBuild {
                sources: sources(of),
                ..build("0.1.0")
            };
            damaged.check().unwrap_err();
        }
    }
}
