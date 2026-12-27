//! What the guest's administrator lets the host do. By default that is everything that the agent
//! can do.

use std::{
    cell::Cell,
    env,
    fs::File,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::PathBuf,
};

use roost_agent_proto::{AgentError, AgentErrorCode};
use serde::Deserialize;

use crate::wire::agent_error;

const PATH: &str = "/etc/roost/agent.toml";
const MAX_SIZE: u64 = 64 << 10;
/// `S_IWGRP | S_IWOTH`
const WRITABLE_BY_OTHERS: u32 = 0o022;

/// Read anew for every request, so that a change counts at once.
pub struct Rules {
    path: PathBuf,
    /// The only user who may write the file, besides root.
    owner: u32,
    /// The agent, where it is installed.
    program: PathBuf,
    /// Whether there was a file since the agent started.
    is_limited: Cell<bool>,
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
    processes: Part,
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
            program: env::current_exe().unwrap_or_else(|_| "/proc/self/exe".into()),
            is_limited: Cell::new(false),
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

    pub fn processes(&self) -> Result<(), AgentError> {
        let rules = self.read()?;
        self.allow(rules.report.enable, "to ask for a report")?;
        self.allow(rules.processes.enable, "to inspect processes")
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
        let nothing = |why: String| {
            let message = format!("the guest allows nothing, because {why}");
            agent_error(AgentErrorCode::Refused, message)
        };
        // A removal takes the file away as well, and the agent goes on for as long as the host has
        // something open.
        if !self.program.exists() {
            return Err(nothing("roost-agent was removed".to_owned()));
        }
        let file = self.path.display();
        // A link that leads nowhere is a file that somebody expects to be there.
        if self
            .path
            .symlink_metadata()
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            return match self.is_limited.get() {
                false => Ok(Text::default()),
                true => Err(nothing(format!(
                    "{file} is gone; without it everything is allowed once roost-agent has \
                     reloaded"
                ))),
            };
        }
        self.is_limited.set(true);
        let text = self.text().map_err(|error| error.to_string());
        text.and_then(|text| toml::from_str(&text).map_err(|error| error.message().to_owned()))
            .map_err(|error| nothing(format!("{file} is unusable: {error}")))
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
        // Whoever writes into the file in place empties it first.
        if text.is_empty() {
            return Err(io::Error::other("it is empty"));
        }
        Ok(text)
    }
}

#[cfg(test)]
pub mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn process_inspection_also_honours_an_existing_report_refusal() {
        let (_dir, no_processes) = rules("[processes]\nenable = false");
        assert!(no_processes.processes().is_err());
        assert!(no_processes.report().is_ok());
        let (_dir, no_reports) = rules("[report]\nenable = false");
        assert!(no_reports.processes().is_err());
    }

    /// The rules in `text`, for as long as the directory exists.
    pub fn rules(text: &str) -> (TempDir, Rules) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("agent.toml");
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let owner = fs::metadata(&path).unwrap().uid();
        let rules = Rules {
            path,
            owner,
            ..Rules::system()
        };
        (directory, rules)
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
        let (_directory, rules) = rules("# nothing");
        assert!(all(&rules).iter().all(Result::is_ok));
    }

    /// A package manager that removes the agent takes the file away while the agent still runs.
    #[test]
    fn without_the_file_only_a_new_agent_allows_anything() {
        let (directory, limited) = rules("[exec]\nenable = false\n");
        let path = directory.path().join("agent.toml");
        refusal(limited.exec("root"));
        fs::rename(&path, directory.path().join("agent.toml.rpmsave")).unwrap();
        for result in all(&limited) {
            assert!(refusal(result).contains("is gone"));
        }
        let renewed = Rules {
            is_limited: Cell::new(false),
            ..limited
        };
        assert!(all(&renewed).iter().all(Result::is_ok));
        fs::write(&path, "[exec]\nenable = false\n").unwrap();
        assert!(refusal(renewed.exec("root")).contains("does not allow"));
    }

    #[test]
    fn a_removed_agent_does_nothing_more() {
        let (directory, rules) = rules("# nothing");
        let program = directory.path().join("roost-agent");
        fs::write(&program, "").unwrap();
        let rules = Rules { program, ..rules };
        rules.exec("root").unwrap();
        fs::remove_file(&rules.program).unwrap();
        for result in all(&rules) {
            assert!(refusal(result).contains("was removed"));
        }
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
        let (directory, rules) = rules("# nothing");
        rules.exec("root").unwrap();
        let path = directory.path().join("agent.toml");
        fs::write(path, "[exec]\nenable = false\n").unwrap();
        refusal(rules.exec("root"));
    }

    #[test]
    fn an_unusable_file_allows_nothing() {
        let long = format!("# {}", "x".repeat(MAX_SIZE as usize));
        // The empty one belongs to somebody who is writing it.
        for text in ["", "[exec", "[exec]\nusrs = ['deploy']", "[files]", &long] {
            let (_directory, rules) = rules(text);
            for result in all(&rules) {
                assert!(refusal(result).contains("allows nothing"));
            }
        }
        let (directory, mut rules) = rules("# nothing");
        let path = directory.path().join("agent.toml");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
        refusal(rules.exec("root"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        rules.exec("root").unwrap();
        if rules.owner != 0 {
            rules.owner = 0;
            refusal(rules.exec("root"));
        }
        let missing = directory.path().join("on-another-disk.toml");
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(missing, &path).unwrap();
        assert!(refusal(rules.exec("root")).contains("is unusable"));
    }
}
