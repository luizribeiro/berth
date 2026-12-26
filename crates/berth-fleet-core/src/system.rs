use berth_auth::SignedPayload;
use berth_types::{Arch, ParseError, Sha256, UnixMillis};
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
}

impl SystemBuild {
    pub const ALIGNMENT: u64 = 4096;

    /// The version ends up in file names, on consoles and in shell scripts.
    pub fn check(&self) -> Result<(), ParseError> {
        let fits = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
        if self.version.is_empty() || self.version.len() > 64 || !self.version.chars().all(fits) {
            return Err(ParseError::new(
                "SystemBuild",
                "the version must be 1 to 64 letters, digits, dots, dashes and underscores",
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

/// An authority of the fleet lets the appliances run this system. They take the newest one only, so
/// nobody else can bring an old system with known holes back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemRelease {
    pub build: SystemBuild,
    pub signed_at: UnixMillis,
}

impl SignedPayload for SystemRelease {
    const DOMAIN: &'static str = "berth/system/v1";
    const MAX_LEN: usize = 4 << 10;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_is_safe_in_a_script() {
        let digest = Sha256::of(b"system");
        let build = |version: &str| SystemBuild {
            version: version.to_owned(),
            arch: Arch::X86_64,
            kernel_sha256: digest,
            kernel_size: 1,
            tree_size: 4096,
            store_size: 8192,
            root_hash: digest,
        };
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
    }
}
