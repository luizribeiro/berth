use std::{
    fs, io,
    path::{Path, PathBuf},
};

use berth_agent_proto::{AgentError, AgentErrorCode, GuestMetadata};
use rustix::fs::{XattrFlags, setxattr};

use crate::{
    accounts,
    login::default_user,
    wire::{agent_error, io_error},
};

/// sshd in the guest reads `<this directory>/<user>`.
const SSH_KEYS: &str = "/run/berth-guest/ssh";
const MAX_HOSTNAME: usize = 64;
const MAX_LABEL: usize = 63;

/// Exists if the guest uses SELinux.
const SELINUX: &str = "/sys/fs/selinux/enforce";
/// What sshd may read under SELinux, which are not the files of services in /run. New files in the
/// directory get the same type.
const KEYS_LABEL: &[u8] = b"system_u:object_r:ssh_home_t:s0\0";

/// Applies what the host says about the VM.
pub struct Metadata {
    ssh_keys: PathBuf,
}

impl Metadata {
    pub fn system() -> Self {
        Self {
            ssh_keys: SSH_KEYS.into(),
        }
    }

    pub fn withdraw_ssh_keys(&self) {
        if self.ssh_keys.exists()
            && let Err(error) = replace_files(&self.ssh_keys, None)
        {
            eprintln!("cannot remove the host's SSH keys: {error}");
        }
    }

    pub fn apply(&self, metadata: &GuestMetadata) -> Result<(), AgentError> {
        let user = metadata.user.as_ref().map(ToString::to_string);
        let keys = authorized_keys(&metadata.ssh_authorized_keys);
        let have_keys = keys.and_then(|keys| match user.or_else(default_user) {
            Some(user) => self.set_ssh_keys(&user, &keys),
            // The host says it again once the guest is ready, and by then the user is there.
            None => self.keep_from_everybody(&keys),
        });
        // Each is of use without the other.
        let has_name = hostname(metadata).and_then(|name| name.map_or(Ok(()), set_hostname));
        have_keys.and(has_name)
    }

    fn keep_from_everybody(&self, keys: &str) -> Result<(), AgentError> {
        replace_files(&self.ssh_keys, None)
            .map_err(|error| io_error("cannot remove the SSH keys", &error))?;
        if keys.is_empty() {
            return Ok(());
        }
        let message = "cloud-init has not made the user of the image yet";
        Err(agent_error(AgentErrorCode::NotFound, message))
    }

    /// The keys that were there before are gone afterwards, also if this fails because of the user.
    fn set_ssh_keys(&self, user: &str, keys: &str) -> Result<(), AgentError> {
        let account = accounts::find(user);
        let file = account.is_ok().then_some((user, keys));
        replace_files(&self.ssh_keys, file)
            .map_err(|error| io_error("cannot write the SSH keys", &error))?;
        account.map(drop)
    }
}

/// Leaves `directory` with this file, given by name and text, and no other.
fn replace_files(directory: &Path, file: Option<(&str, &str)>) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    // Each time, because the guest's administrator may have the labels of all files set anew.
    if Path::new(SELINUX).exists()
        && let Err(error) = setxattr(
            directory,
            "security.selinux",
            KEYS_LABEL,
            XattrFlags::empty(),
        )
    {
        eprintln!("sshd may be unable to read the host's keys: cannot label them: {error}");
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if file.is_none_or(|(name, _)| entry.file_name() != name) {
            fs::remove_file(entry.path())?;
        }
    }
    if let Some((name, text)) = file {
        // No user name begins with a dot, so nobody can log in with a half-written file.
        let new = directory.join(".new");
        fs::write(&new, text)?;
        fs::rename(&new, directory.join(name))?;
    }
    Ok(())
}

fn authorized_keys(keys: &[String]) -> Result<String, AgentError> {
    if keys.iter().any(|key| key.contains(['\n', '\r', '\0'])) {
        return Err(agent_error(
            AgentErrorCode::Invalid,
            "an SSH key must be a single line",
        ));
    }
    Ok(keys.iter().map(|key| format!("{key}\n")).collect())
}

/// `None` if the guest keeps the name that it has.
fn hostname(metadata: &GuestMetadata) -> Result<Option<&str>, AgentError> {
    let hostname = match &metadata.hostname {
        Some(hostname) => hostname,
        None if has_hostname() => return Ok(None),
        None => metadata.name.as_str(),
    };
    if !is_hostname(hostname) {
        return Err(agent_error(AgentErrorCode::Invalid, "not a valid hostname"));
    }
    Ok(Some(short_enough(hostname)))
}

/// Linux has no room for every name that DNS allows. The first label always fits.
fn short_enough(hostname: &str) -> &str {
    match hostname.split_once('.') {
        Some((label, _)) if hostname.len() > MAX_HOSTNAME => label,
        _ => hostname,
    }
}

fn set_hostname(hostname: &str) -> Result<(), AgentError> {
    rustix::system::sethostname(hostname.as_bytes())
        .map_err(|error| io_error("cannot set the hostname", &error.into()))
}

/// Whether the guest's own configuration names it.
fn has_hostname() -> bool {
    let name = fs::read_to_string("/etc/hostname").unwrap_or_default();
    !matches!(name.trim(), "" | "localhost")
}

fn is_hostname(name: &str) -> bool {
    name.split('.').all(|label| {
        (1..=MAX_LABEL).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use berth_types::{UnixMillis, VmId};
    use tempfile::TempDir;

    use super::*;

    fn metadata(user: &str, keys: &[&str]) -> GuestMetadata {
        GuestMetadata {
            vm: VmId::new(UnixMillis(1), [7; 10]),
            name: "web-1".parse().unwrap(),
            hostname: None,
            ssh_authorized_keys: keys.iter().map(ToString::to_string).collect(),
            user: Some(user.parse().unwrap()),
        }
    }

    struct Guest {
        directory: TempDir,
        metadata: Metadata,
    }

    impl Guest {
        /// Alice may log in.
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let metadata = Metadata {
                ssh_keys: directory.path().into(),
            };
            fs::write(directory.path().join("alice"), "ssh-ed25519 OLD\n").unwrap();
            Self {
                directory,
                metadata,
            }
        }

        fn users(&self) -> Vec<OsString> {
            let files = fs::read_dir(self.directory.path()).unwrap();
            files.map(|file| file.unwrap().file_name()).collect()
        }

        fn keys(&self, user: &str) -> String {
            fs::read_to_string(self.directory.path().join(user)).unwrap()
        }
    }

    #[test]
    fn keys_are_replaced_and_belong_to_one_user() {
        let guest = Guest::new();
        for keys in ["ssh-ed25519 A\nssh-ed25519 B\n", ""] {
            guest.metadata.set_ssh_keys("root", keys).unwrap();
            assert_eq!(guest.users(), ["root"]);
            assert_eq!(guest.keys("root"), keys);
        }
    }

    #[test]
    fn keys_are_withdrawn_even_if_the_new_user_is_unknown() {
        let guest = Guest::new();
        let error = guest
            .metadata
            .set_ssh_keys("no-such-user", "ssh-ed25519 A\n");
        assert_eq!(error.unwrap_err().code, AgentErrorCode::NotFound);
        assert_eq!(guest.users(), Vec::<OsString>::new());
    }

    #[test]
    fn nobody_has_the_keys_before_their_user_is_there() {
        let guest = Guest::new();
        let error = guest.metadata.keep_from_everybody("ssh-ed25519 A\n");
        assert_eq!(error.unwrap_err().code, AgentErrorCode::NotFound);
        assert_eq!(guest.users(), Vec::<OsString>::new());
        guest.metadata.keep_from_everybody("").unwrap();
    }

    #[test]
    fn a_bad_name_does_not_keep_the_keys_away() {
        let guest = Guest::new();
        for (key, users) in [("a\nssh-ed25519 EVIL", "alice"), ("ssh-ed25519 A", "root")] {
            let mut metadata = metadata("root", &[key]);
            metadata.hostname = Some("-web".into());
            let error = guest.metadata.apply(&metadata).unwrap_err();
            assert_eq!(error.code, AgentErrorCode::Invalid);
            assert_eq!(guest.users(), [users]);
        }
        assert_eq!(guest.keys("root"), "ssh-ed25519 A\n");
    }

    #[test]
    fn hostnames_are_checked() {
        for name in ["web-1", "web.example.org", "A1"] {
            assert!(is_hostname(name), "{name}");
        }
        let long = "a".repeat(64);
        for name in ["", ".", "web..org", "-web", "web-", "we b", "web\n", &long] {
            assert!(!is_hostname(name), "{name}");
        }
        let long = format!("web.{}", ["example"; 10].join("."));
        assert!(is_hostname(&long));
        assert_eq!(short_enough(&long), "web");
        assert_eq!(short_enough("web.example.org"), "web.example.org");
    }
}
