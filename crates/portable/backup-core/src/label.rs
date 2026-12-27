use std::{fmt, str::FromStr};

use roost_types::{Name, ParseError};
use zeroize::Zeroizing;

use crate::SeriesDir;

const MARK: &str = "# ";

/// Whose backups a key opens. Only the node that made the key can have written this, since the two are
/// encrypted together. Another node that has the file cannot pass it off as the key of a VM of its
/// own, and get it opened in a restore.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyLabel {
    pub series: SeriesDir,
    /// What the VM was called then.
    pub project: Name,
    pub vm: Name,
}

impl KeyLabel {
    /// What is encrypted to the recovery keys. To age the label is a comment.
    pub fn with_key(&self, secret: &str) -> Zeroizing<String> {
        Zeroizing::new(format!("{MARK}{self}\n{secret}\n"))
    }

    pub fn of_key(text: &str) -> Result<Self, ParseError> {
        let line = text.lines().next().and_then(|line| line.strip_prefix(MARK));
        line.ok_or(WRONG)?.parse()
    }
}

const WRONG: ParseError = ParseError::new("KeyLabel", "does not say whose key it is");

impl fmt::Display for KeyLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            series,
            project,
            vm,
        } = self;
        write!(f, "{} {project}/{vm}", series.path())
    }
}

impl FromStr for KeyLabel {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, ParseError> {
        let (series, named) = text.split_once(' ').ok_or(WRONG)?;
        let (project, vm) = named.split_once('/').ok_or(WRONG)?;
        let [fleet, node, own, id] = series.split('/').collect::<Vec<_>>()[..] else {
            return Err(WRONG);
        };
        Ok(Self {
            series: SeriesDir::parse(fleet, node, own, id)?,
            project: project.parse()?,
            vm: vm.parse()?,
        })
    }
}
