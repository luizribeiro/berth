//! What the guest's administrator lets the host do. By default that is everything that the agent
//! can do.

use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::PathBuf,
};

use berth_agent_proto::{AgentError, AgentErrorCode};
use serde::Deserialize;

use crate::wire::agent_error;

const PATH: &str = "/etc/berth/agent.toml";
const MAX_SIZE: u64 = 64 << 10;
/// `S_IWGRP | S_IWOTH`
const WRITABLE_BY_OTHERS: u32 = 0o022;

/// Read anew for every request, so that a change counts at once.
pub struct Rules {
    path: PathBuf,
    /// The only user who may write the file, besides root.
    owner: u32,
}

/// Unknown names are errors: a rule that a newer agent would follow must not be passed over.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct Text {
    exec: Exec,
    connect: Connect,
    ssh_keys: Part,
    shutdown: Part,
    report: Part,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Exec {
    enable: Option<bool>,
    users: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Connect {
    enable: Option<bool>,
    ports: Option<Vec<u16>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Part {
    enable: Option<bool>,
}

impl Rules {
    pub fn system() -> Self {
        Self {
            path: PATH.into(),
            owner: 0,
        }
    }

    pub fn exec(&self, user: &str) -> Result<(), AgentError> {
        let Exec { enable, users } = self.read()?.exec;
        self.allow(enable, "to run commands")?;
        let listed = users.is_none_or(|users| users.iter().any(|allowed| allowed == user));
        self.allow(Some(listed), &format!("to run commands as {user}"))
    }

    pub fn connect(&self, port: u16) -> Result<(), AgentError> {
        let Connect { enable, ports } = self.read()?.connect;
        self.allow(enable, "to reach its ports")?;
        let listed = ports.is_none_or(|ports| ports.contains(&port));
        self.allow(Some(listed), &format!("to reach port {port}"))
    }

    pub fn ssh_keys(&self) -> Result<(), AgentError> {
        self.allow(self.read()?.ssh_keys.enable, "to name it and set SSH keys")
    }

    pub fn shutdown(&self) -> Result<(), AgentError> {
        self.allow(self.read()?.shutdown.enable, "to shut it down")
    }

    pub fn report(&self) -> Result<(), AgentError> {
        self.allow(self.read()?.report.enable, "to ask for a report")
    }

    fn allow(&self, enable: Option<bool>, what: &str) -> Result<(), AgentError> {
        if enable.unwrap_or(true) {
            return Ok(());
        }
        let file = self.path.display();
        let message = format!("the guest does not allow the host {what} ({file})");
        Err(agent_error(AgentErrorCode::Refused, message))
    }

    fn read(&self) -> Result<Text, AgentError> {
        let text = match self.text() {
            Ok(text) => toml::from_str(&text).map_err(|error| error.message().to_owned()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Text::default()),
            Err(error) => Err(error.to_string()),
        };
        text.map_err(|error| {
            let file = self.path.display();
            let message = format!("the guest allows nothing, because {file} is unusable: {error}");
            agent_error(AgentErrorCode::Refused, message)
        })
    }

    fn text(&self) -> io::Result<String> {
        let file = File::open(&self.path)?;
        let facts = file.metadata()?;
        let is_owned = [0, self.owner].contains(&facts.uid());
        if !is_owned || facts.mode() & WRITABLE_BY_OTHERS != 0 {
            return Err(io::Error::other("others than root may write it"));
        }
        let mut text = String::new();
        if file.take(MAX_SIZE + 1).read_to_string(&mut text)? as u64 > MAX_SIZE {
            return Err(io::Error::other("it is too large"));
        }
        Ok(text)
    }
}

#[cfg(test)]
pub mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use tempfile::TempDir;

    use super::*;

    /// The rules in `text`, for as long as the directory exists.
    pub fn rules(text: &str) -> (TempDir, Rules) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("agent.toml");
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let owner = fs::metadata(&path).unwrap().uid();
        (directory, Rules { path, owner })
    }

    fn refusal(result: Result<(), AgentError>) -> String {
        let error = result.unwrap_err();
        assert_eq!(error.code, AgentErrorCode::Refused);
        error.message
    }

    fn all(rules: &Rules) -> [Result<(), AgentError>; 5] {
        [
            rules.exec("root"),
            rules.connect(22),
            rules.ssh_keys(),
            rules.shutdown(),
            rules.report(),
        ]
    }

    #[test]
    fn what_the_file_does_not_name_is_allowed() {
        let (directory, rules) = rules("");
        assert!(all(&rules).iter().all(Result::is_ok));
        drop(directory);
        assert!(all(&rules).iter().all(Result::is_ok), "without the file");
    }

    #[test]
    fn each_part_can_be_turned_off() {
        for (index, part) in ["exec", "connect", "sshKeys", "shutdown", "report"]
            .into_iter()
            .enumerate()
        {
            let (_directory, rules) = rules(&format!("[{part}]\nenable = false\n"));
            for (other, result) in all(&rules).into_iter().enumerate() {
                assert_eq!(result.is_err(), other == index, "{part}: {result:?}");
            }
        }
    }

    #[test]
    fn the_examples_in_the_packages_file_are_valid() {
        let file = include_str!("../agent.toml");
        toml::from_str::<Text>(file).unwrap();
        let examples: Vec<_> = (file.lines())
            .filter_map(|line| line.strip_prefix('#'))
            .filter(|line| line.starts_with(|c: char| c == '[' || c.is_alphanumeric()))
            .collect();
        let (_directory, rules) = rules(&examples.join("\n"));
        for result in all(&rules) {
            assert!(refusal(result).contains("does not allow"));
        }
    }

    #[test]
    fn users_and_ports_can_be_listed() {
        let (_directory, rules) = rules("[exec]\nusers = ['deploy']\n[connect]\nports = [8080]\n");
        rules.exec("deploy").unwrap();
        rules.connect(8080).unwrap();
        assert!(refusal(rules.exec("root")).contains("run commands as root"));
        assert!(refusal(rules.connect(22)).contains("reach port 22"));
    }

    #[test]
    fn a_change_counts_at_once() {
        let (directory, rules) = rules("");
        rules.exec("root").unwrap();
        let path = directory.path().join("agent.toml");
        fs::write(path, "[exec]\nenable = false\n").unwrap();
        refusal(rules.exec("root"));
    }

    #[test]
    fn an_unusable_file_allows_nothing() {
        let long = format!("# {}", "x".repeat(MAX_SIZE as usize));
        for text in ["[exec", "[exec]\nusrs = ['deploy']", "[files]", &long] {
            let (_directory, rules) = rules(text);
            for result in all(&rules) {
                assert!(refusal(result).contains("allows nothing"));
            }
        }
        let (directory, mut rules) = rules("");
        let path = directory.path().join("agent.toml");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
        refusal(rules.exec("root"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        rules.exec("root").unwrap();
        if rules.owner != 0 {
            rules.owner = 0;
            refusal(rules.exec("root"));
        }
    }
}
