use std::{fs, path::Path};

use berth_types::LoginName;
use serde_json::Value;

use crate::accounts;

/// The configuration of cloud-init.
const CONFIG: &str = "/etc/cloud";
/// What it says of this boot.
const RUN: &str = "/run/cloud-init";
const ROOT: &str = "root";

/// Who logs in if the host names nobody. Images for clouds keep root out, and cloud-init makes
/// another user in them. `None` before it has.
pub fn default_user() -> Option<String> {
    let Some(name) = configured(Path::new(CONFIG)) else {
        return Some(ROOT.to_owned());
    };
    if accounts::find(name.as_str()).is_ok() {
        return Some(name.to_string());
    }
    is_done(Path::new(RUN)).then(|| ROOT.to_owned())
}

/// Whether cloud-init has nothing left to do in this boot.
pub fn has_set_up() -> bool {
    is_done(Path::new(RUN))
}

/// Whether cloud-init has written the files of this boot and made its users. That is what its second
/// stage does, in which it also starts whatever is installed then.
pub fn has_written_files() -> bool {
    has_ended(Path::new(RUN), "init")
}

fn has_ended(run: &Path, stage: &str) -> bool {
    let status = fs::read(run.join("status.json")).unwrap_or_default();
    let status: Value = serde_json::from_slice(&status).unwrap_or_default();
    status["v1"][stage]["finished"].is_number() || is_done(run)
}

/// The first of its stages makes one of these files, and the last one the other.
fn is_done(run: &Path) -> bool {
    !run.join("status.json").exists() || run.join("result.json").exists()
}

/// The last file wins, as for cloud-init.
fn configured(directory: &Path) -> Option<LoginName> {
    let parts = fs::read_dir(directory.join("cloud.cfg.d"));
    let parts = parts
        .into_iter()
        .flatten()
        .flatten()
        .map(|part| part.path());
    let mut files: Vec<_> = parts
        .filter(|path| path.extension().is_some_and(|end| end == "cfg"))
        .collect();
    files.sort();
    files.insert(0, directory.join("cloud.cfg"));
    let texts = files
        .iter()
        .rev()
        .filter_map(|file| fs::read_to_string(file).ok());
    texts
        .into_iter()
        .find_map(|text| named(&text))?
        .parse()
        .ok()
}

/// Of YAML this knows no more than what images write there, because the agent has no use for the
/// rest of it.
fn named(config: &str) -> Option<String> {
    let indent = |line: &str| line.len() - line.trim_start().len();
    let is_text = |line: &&str| !matches!(line.trim_start().chars().next(), None | Some('#'));
    let mut lines = config.lines().filter(is_text);
    let above = indent(lines.find(|line| line.trim() == "default_user:")?);
    let name = lines
        .take_while(|line| indent(line) > above)
        .find_map(|line| line.trim().strip_prefix("name:"))?;
    let (name, _) = name.split_once(" #").unwrap_or((name, ""));
    Some(name.trim().trim_matches(['"', '\'']).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const AMAZON: &str = "\
# when a 'default' entry is found it will reference the 'default_user'
users:
   - default
system_info:
   distro: amazon
   default_user:
     # Of the image.
     lock_passwd: True
     name: ec2-user

     gecos: EC2 Default User
   paths:
      name: no
";

    #[test]
    fn the_user_of_an_image_is_in_its_configuration() {
        for (config, expected) in [
            (AMAZON, Some("ec2-user")),
            (
                &AMAZON.replace("ec2-user", "'ec2-user' # x"),
                Some("ec2-user"),
            ),
            (&AMAZON.replace("     name: ec2-user\n", ""), None),
            ("users: []\n", None),
        ] {
            let name = named(config);
            assert_eq!(name.as_deref(), expected, "{config}");
        }
    }

    #[test]
    fn a_later_file_wins() {
        let directory = tempfile::tempdir().unwrap();
        let parts = directory.path().join("cloud.cfg.d");
        let is = |expected: Option<&str>| {
            let name = configured(directory.path());
            assert_eq!(name.as_ref().map(LoginName::as_str), expected);
        };
        is(None);
        fs::write(directory.path().join("cloud.cfg"), AMAZON).unwrap();
        is(Some("ec2-user"));
        fs::create_dir(&parts).unwrap();
        for (file, user) in [("90.cfg", "ana"), ("10.cfg", "bob"), ("99.old", "eve")] {
            let text = AMAZON.replace("ec2-user", user);
            fs::write(parts.join(file), text).unwrap();
        }
        fs::write(parts.join("95.cfg"), "users: []\n").unwrap();
        is(Some("ana"));
        fs::write(
            parts.join("95.cfg"),
            AMAZON.replace("ec2-user", "cloud_user"),
        )
        .unwrap();
        is(Some("cloud_user"));
        // Whoever cannot be named is not somebody else.
        fs::write(
            parts.join("95.cfg"),
            AMAZON.replace("ec2-user", "-oProxyCommand=x"),
        )
        .unwrap();
        is(None);
    }

    #[test]
    fn files_are_there_after_the_second_stage() {
        let run = tempfile::tempdir().unwrap();
        let has_written = || has_ended(run.path(), "init");
        assert!(has_written(), "it does not run here");
        let status = |local: &str, init: &str| {
            let local = format!(r#""init-local": {{"start": 1.5, "finished": {local}}}"#);
            let init = format!(r#""init": {{"start": null, "finished": {init}}}"#);
            let text = format!(r#"{{"v1": {{"stage": "init", {local}, {init}}}}}"#);
            fs::write(run.path().join("status.json"), text).unwrap();
        };
        status("null", "null");
        assert!(!has_written());
        status("2.5", "null");
        assert!(!has_written());
        status("2.5", "3.5");
        assert!(has_written());

        // Of a status that nobody understands, the result still says that all is over.
        fs::write(run.path().join("status.json"), "?").unwrap();
        assert!(!has_written());
        fs::write(run.path().join("result.json"), "{}").unwrap();
        assert!(has_written());
    }

    #[test]
    fn cloud_init_is_done_after_its_last_stage() {
        let run = tempfile::tempdir().unwrap();
        assert!(is_done(run.path()), "it does not run here");
        fs::write(run.path().join("status.json"), "{}").unwrap();
        assert!(!is_done(run.path()));
        fs::write(run.path().join("result.json"), "{}").unwrap();
        assert!(is_done(run.path()));
    }
}
