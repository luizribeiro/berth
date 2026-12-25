//! What is the same for every kind of object: list, show, change and delete.

use std::path::PathBuf;

use berth_api::MAX_JSON_BODY;
use serde::de::DeserializeOwned;

use crate::parse;

/// Where a spec comes from when it is not made of options.
#[derive(Clone, Debug, Default, clap::Args)]
pub struct SpecFile {
    /// Take the whole spec from a JSON file, or from standard input for `-`. Other options win
    /// over it.
    #[arg(long, short)]
    pub file: Option<PathBuf>,
}

impl SpecFile {
    pub fn read<S: DeserializeOwned>(&self) -> anyhow::Result<Option<S>> {
        let path = self.file.as_ref();
        path.map(|path| parse::json_file(path, MAX_JSON_BODY as u64))
            .transpose()
    }
}
