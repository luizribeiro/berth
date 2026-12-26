//! Which systems the appliance may start, whoever hands them over.

use anyhow::{Context as _, bail};
use berth_auth::{PublicKey, Signed, VerifyError};
use berth_fleet_core::SystemRelease;
use berth_types::UnixMillis;

pub const MAX_LEN: u64 = 16 << 10;

/// A release from the future would shut out every one that is signed until then.
const CLOCK_SKEW: u64 = 24 * 60 * 60 * 1000;

/// What this node knows already.
#[derive(Clone, Copy, Debug)]
pub struct Known<'a> {
    /// One public key in each line.
    pub keys: &'a str,
    /// When the last system that was taken was signed.
    pub newest: &'a str,
    pub arch: &'a str,
    pub now: UnixMillis,
}

pub fn verify(token: &str, known: Known<'_>) -> anyhow::Result<SystemRelease> {
    let keys: Vec<PublicKey> = (known.keys.lines())
        .map(|line| line.parse().context("the keys of this node are damaged"))
        .collect::<Result<_, _>>()?;
    if keys.is_empty() {
        bail!("this node does not know yet who may sign a system for it");
    }
    let signed: Signed<SystemRelease> = token.trim().parse()?;
    let key = keys.iter().find(|key| *key == signed.claimed_key());
    let release = signed
        .verify(key.ok_or(VerifyError::UnknownSigner)?)?
        .into_inner();
    release.build.check()?;
    if release.build.arch.as_str() != known.arch {
        bail!("the system is for {}", release.build.arch);
    }
    if release.signed_at.0 > known.now.0.saturating_add(CLOCK_SKEW) {
        return Err(VerifyError::NotYetValid.into());
    }
    // Nobody but root of this node writes the file, so damage must not open the door to old systems.
    let newest = match known.newest.trim() {
        "" => 0,
        text => text
            .parse()
            .context("the time of the last release is damaged")?,
    };
    if release.signed_at <= UnixMillis(newest) {
        bail!(
            "a system that was signed later was here before; sign this one again to go back to it"
        );
    }
    Ok(release)
}

/// One `name=value` in each line. No value has a character that means something to a shell.
pub fn for_shell(release: &SystemRelease) -> String {
    let build = &release.build;
    format!(
        "version={}\nkernel_sha256={}\nkernel_size={}\ntree_size={}\nstore_size={}\nroot_hash={}\n\
         signed_at={}\n",
        build.version,
        build.kernel_sha256,
        build.kernel_size,
        build.tree_size,
        build.store_size,
        build.root_hash,
        release.signed_at.0,
    )
}

#[cfg(test)]
mod tests {
    use berth_auth::{Signer as _, SoftwareKey};
    use berth_fleet_core::SystemBuild;
    use berth_types::{Arch, Sha256};
    use proptest::prelude::*;

    use super::*;

    fn key(secret: u8) -> SoftwareKey {
        let mut scalar = [0; 32];
        scalar[31] = secret;
        SoftwareKey::from_secret(&scalar).unwrap()
    }

    fn release(signed_at: u64) -> SystemRelease {
        SystemRelease {
            build: SystemBuild {
                version: "0.2.0".to_owned(),
                arch: Arch::X86_64,
                kernel_sha256: Sha256::of(b"kernel"),
                kernel_size: 3,
                tree_size: 4096,
                store_size: 8192,
                root_hash: Sha256::of(b"store"),
            },
            signed_at: UnixMillis(signed_at),
        }
    }

    fn sign(release: &SystemRelease, secret: u8) -> String {
        Signed::sign(release, &key(secret)).unwrap().to_token()
    }

    fn known<'a>(keys: &'a str, newest: &'a str) -> Known<'a> {
        Known {
            keys,
            newest,
            arch: "x86_64",
            now: UnixMillis(10),
        }
    }

    fn refusal(token: &str, keys: &str, newest: &str) -> String {
        let refused = verify(token, known(keys, newest)).unwrap_err();
        format!("{refused:#}")
    }

    #[test]
    fn an_authority_that_the_node_knows_decides() {
        let keys = format!("{}\n{}\n", key(1).public(), key(2).public());
        for secret in [1, 2] {
            let token = sign(&release(5), secret);
            let taken = verify(&format!("{token}\n"), known(&keys, "4\n")).unwrap();
            assert_eq!(taken, release(5));
        }
        let stranger = sign(&release(5), 3);
        assert!(refusal(&stranger, &keys, "").contains("the signer is unknown"));
        assert!(refusal(&stranger, "", "").contains("does not know yet who may sign"));
        assert!(refusal(&stranger, "nonsense\n", "").contains("damaged"));
    }

    #[test]
    fn a_system_that_was_signed_earlier_is_refused() {
        let keys = key(1).public().to_string();
        for newest in ["5", "6"] {
            let refused = refusal(&sign(&release(5), 1), &keys, newest);
            assert!(refused.contains("signed later"), "{refused}");
        }
        assert!(refusal(&sign(&release(5), 1), &keys, "x").contains("damaged"));
    }

    #[test]
    fn a_system_from_the_future_is_refused() {
        let keys = key(1).public().to_string();
        let soon = release(10 + CLOCK_SKEW);
        assert_eq!(verify(&sign(&soon, 1), known(&keys, "")).unwrap(), soon);
        let refused = refusal(&sign(&release(11 + CLOCK_SKEW), 1), &keys, "");
        assert!(refused.contains("check the clocks"), "{refused}");
    }

    #[test]
    fn a_system_for_another_machine_is_refused() {
        let keys = key(1).public().to_string();
        let other = Known {
            arch: "aarch64",
            ..known(&keys, "")
        };
        let refused = verify(&sign(&release(5), 1), other).unwrap_err();
        assert_eq!(refused.to_string(), "the system is for x86_64");
    }

    #[test]
    fn a_shell_can_read_the_answer() {
        let text = for_shell(&release(5));
        assert!(text.starts_with("version=0.2.0\nkernel_sha256="), "{text}");
        assert!(text.ends_with("\nsigned_at=5\n"), "{text}");
        let is_plain = |c: char| c.is_ascii_alphanumeric() || "._-=\n".contains(c);
        assert!(text.chars().all(is_plain), "{text}");
    }

    proptest! {
        #[test]
        fn no_changed_character_is_accepted(at: prop::sample::Index, to in "[A-Za-z0-9_-]") {
            let token = sign(&release(5), 1);
            let mut changed = token.clone();
            let at = at.index(token.len());
            changed.replace_range(at..=at, &to);
            let keys = key(1).public().to_string();
            let taken = verify(&changed, known(&keys, ""));
            prop_assert!(taken.is_err() || changed == token);
        }
    }
}
