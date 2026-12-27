//! The recovery key. Roost shows it once to whoever makes it, and keeps nothing but the public half.

use std::{
    fmt::Write as _,
    fs,
    io::{self, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, bail};
use roost_age::{Key, SECRET_PREFIX};
use roost_fleet_core::Roster;
use roost_types::{Name, Sha256};
use zeroize::Zeroizing;

use crate::{app::App, exit::usage, output, parse, terminal};

/// No sheet is larger.
const MAX_FILE: u64 = 64 << 10;
const ASKED_FOR: usize = 8;
const ATTEMPTS: usize = 3;

const WARNING: &str = "\nThis key is the only thing that opens the backups. Roost does not keep it, \
                       and no node ever gets it.\n\n  Lose it, and every backup is lost. Nobody can \
                       bring one back without the key.\n  Whoever finds it can read all of them.\n\n\
                       Put it somewhere safe now: on paper in a drawer or in a password manager, best \
                       in two places, and neither of them a node of the fleet.\n";

#[derive(Debug, clap::Args)]
pub struct KeyOption {
    /// The file with the recovery key, or `-` for standard input. Without it you are asked for the
    /// key.
    #[arg(long, value_name = "FILE")]
    key: Option<PathBuf>,
}

impl KeyOption {
    pub fn is_given(&self) -> bool {
        self.key.is_some()
    }

    pub fn read(&self) -> anyhow::Result<Key> {
        let text = match &self.key {
            Some(path) => Zeroizing::new(parse::read(path, MAX_FILE)?),
            None if terminal::is_interactive() => terminal::ask_secret("The recovery key: ")?,
            None => return Err(usage("say with --key FILE where the recovery key is")),
        };
        parse_key(&text)
    }
}

/// Finds the key in what `roost backup init` wrote, in a file of `age-keygen -pq`, or alone.
fn parse_key(text: &str) -> anyhow::Result<Key> {
    let lines = text.lines().map(|line| line.trim().to_ascii_uppercase());
    let mut lines = lines.map(Zeroizing::new);
    let line = lines.find(|line| line.starts_with(SECRET_PREFIX));
    let line = line.with_context(|| format!("no line begins with {SECRET_PREFIX}"))?;
    Ok(Key::parse(&line)?)
}

/// Where the sheet with a new key goes.
#[derive(Debug, clap::Args)]
pub struct NewKey {
    /// Write the sheet with the key to this file, such as one on a USB stick, and not to the
    /// terminal. If there is a key in it already, that one is used.
    #[arg(long, value_name = "FILE")]
    file: Option<PathBuf>,
}

/// What is on the sheet besides the key.
pub struct Sheet<'a> {
    /// What the fleet calls the key.
    pub name: Option<&'a Name>,
    pub project: Option<&'a Name>,
    pub roster: Option<&'a Roster>,
}

impl NewKey {
    /// Does not return a key before somebody has shown that it is written down.
    pub fn make(&self, app: &App, sheet: &Sheet<'_>) -> anyhow::Result<Key> {
        let there = self.file.as_deref().filter(|file| file.exists());
        let key = match (there, &self.file) {
            (Some(file), _) => parse_key(&Zeroizing::new(parse::read(file, MAX_FILE)?))?,
            (None, Some(file)) => {
                let key = Key::generate();
                let text = sheet.text(Some(&key));
                write_new(file, text.as_bytes())
                    .with_context(|| format!("writing {}", file.display()))?;
                key
            }
            (None, None) if app.is_json() => {
                return Err(usage("say with --file where the sheet with the key goes"));
            }
            (None, None) => {
                let key = Key::generate();
                output::raw(sheet.text(Some(&key)).as_bytes())?;
                key
            }
        };
        output::explain(WARNING);
        if let Some(file) = &self.file {
            output::note(format!("The key is in {}.", file.display()));
        }
        confirm(&key, &mut io::stdin().lock())?;
        Ok(key)
    }
}

/// Asks for something that only a copy of the key can answer.
fn confirm(key: &Key, answers: &mut impl io::BufRead) -> anyhow::Result<()> {
    let secret = key.secret();
    let end = &secret[secret.len() - ASKED_FOR..];
    for _ in 0..ATTEMPTS {
        eprint!("Then type its last {ASKED_FOR} characters, from where you put it: ");
        io::stderr().flush()?;
        let mut answer = Zeroizing::new(String::new());
        if answers.read_line(&mut answer)? == 0 {
            eprintln!();
            break;
        }
        if answer.trim().eq_ignore_ascii_case(end) {
            return Ok(());
        }
        output::note("That is not the end of this key.");
    }
    bail!("nobody confirmed that the key is safe, so nothing uses it")
}

fn write_new(file: &Path, content: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    let mut open = options
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(file)?;
    open.write_all(content)?;
    open.sync_all()
}

impl Sheet<'_> {
    pub fn text(&self, key: Option<&Key>) -> Zeroizing<String> {
        // Room for all of it, so that no copy of the key stays behind when it grows.
        let nodes = self.roster.map_or(0, |roster| roster.nodes().count());
        let mut text = Zeroizing::new(String::with_capacity(4_096 + 256 * nodes));
        self.write(&mut text, key).unwrap_or_default();
        text
    }

    fn write(&self, text: &mut String, key: Option<&Key>) -> std::fmt::Result {
        writeln!(text, "RECOVERY SHEET FOR BACKUPS MADE BY ROOST\n")?;
        match key {
            Some(key) => writeln!(
                text,
                "    {}\n\nThis key opens the backups. Without it nobody can read or restore them, \
                 and\nwhoever has it can read them all. Keep it where it outlives your machines.\n",
                *key.secret()
            )?,
            None => writeln!(
                text,
                "The key is not here, because Roost does not have it. Keep this page with the\n\
                 sheet that has it.\n"
            )?,
        }
        if let Some(name) = self.name {
            writeln!(text, "Key      {name}")?;
        }
        if let Some(project) = self.project {
            writeln!(text, "Opens    only the backups of the project {project}")?;
        }
        if let Some(roster) = self.roster {
            writeln!(text, "Fleet    {}", roster.fleet_id())?;
        }
        writeln!(text, "Printed  {}", output::time(parse::now()))?;
        if let Some(roster) = self.roster {
            writeln!(
                text,
                "\nEvery node signs its backups. These are the nodes and the keys that prove it:\n"
            )?;
            for node in roster.nodes() {
                writeln!(
                    text,
                    "    {}  {}\n        {}",
                    node.name, node.id, node.sign_key
                )?;
            }
        }
        let digest = Sha256::of(roost_backup_core::SCRIPT.as_bytes());
        writeln!(
            text,
            "\nWith the fleet:                roost vm restore VM --as NEW-NAME\n\
             With the backups alone:        roost backup open DIRECTORY\n\n\
             Save the helper from this client with this sheet, away from the backups.\n\
             In a new private directory, run\n    roost backup helper > restore.sh\n\n\
             Without Roost, check the saved copy with sha256sum restore.sh first.\n\
             Compare all 64 digits with this SHA-256 on your trusted sheet.\n    {digest}\n\
             Stop if they differ. Never run a script from the backup directory.\n\
             After a match, run sh ./restore.sh for instructions. Use the node's\n\
             public key from the sheet for the node that made the backup."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_found_on_its_sheet() {
        let key = Key::generate();
        let sheet = Sheet {
            name: None,
            project: None,
            roster: None,
        };
        let text = sheet.text(Some(&key));
        assert_eq!(parse_key(&text).unwrap().recipient(), key.recipient());
        let typed = key.secret().to_lowercase();
        assert_eq!(parse_key(&typed).unwrap().recipient(), key.recipient());
        assert!(parse_key(&sheet.text(None)).is_err());
        assert!(parse_key(&key.recipient()).is_err());
    }

    #[test]
    fn a_key_that_nobody_wrote_down_is_not_used() {
        let key = Key::generate();
        let secret = key.secret();
        let end = secret[secret.len() - ASKED_FOR..].to_lowercase();
        assert!(confirm(&key, &mut format!("x\n{end}\n").as_bytes()).is_ok());
        for answers in ["", "\n\n\n\n", "yes\nyes\nyes\n", "a\nb\nc\nd\n"] {
            assert!(confirm(&key, &mut answers.as_bytes()).is_err(), "{answers}");
        }
        assert!(confirm(&key, &mut format!("a\nb\nc\n{end}").as_bytes()).is_err());
    }
}
