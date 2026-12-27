//! The one setting of the node that bounds what the executor may do.

use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::{HostError, Paths, files};

/// berthd reads and checks the rest of the file.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NodeConfig {
    #[serde(default)]
    storage_roots: Vec<PathBuf>,
}

/// The directories that the administrator allows storage pools in. Read here again, because in
/// system mode the executor does not believe berthd.
pub fn storage_roots(paths: &Paths) -> Result<Vec<PathBuf>, HostError> {
    let path = paths.node_config();
    let text = match files::read_text(&path)? {
        None if paths.requires_node_config() => {
            return Err(HostError::Invalid(format!(
                "missing required configuration {}",
                path.display()
            )));
        }
        text => text.unwrap_or_default(),
    };
    // The message of the parser would quote the file.
    let config: NodeConfig = toml::from_str(&text)
        .map_err(|_| HostError::Invalid(format!("{} is not valid", path.display())))?;
    match config.storage_roots.iter().find(|root| !is_plain(root)) {
        Some(root) => Err(HostError::Invalid(format!(
            "storage root {} is not a plain absolute path",
            root.display()
        ))),
        None => Ok(config.storage_roots),
    }
}

/// Absolute, and without `..`.
pub(crate) fn is_plain(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}
