mod declared;
mod deps;
mod features;
mod options;
mod schema;

use std::path::Path;

use anyhow::Context as _;
use clap::Parser;

#[derive(Parser)]
enum Task {
    /// Inspect features and their tests, or run a selection.
    Features(features::Options),
    /// Check which crates may depend on which, and which files may name what.
    Deps,
    /// Build the portable crates for WebAssembly, where there is no OS to depend on.
    Wasm,
    /// Write the files generated from the API's types.
    Schema {
        /// Fail instead if a file is out of date.
        #[arg(long)]
        check: bool,
    },
}

fn main() -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("xtask is outside the workspace")?;
    match Task::parse() {
        Task::Features(options) => features::catalogue(root, options),
        Task::Deps => deps::check(root),
        Task::Wasm => deps::wasm(root),
        Task::Schema { check: false } => schema::write(root, &schema::generated()?),
        Task::Schema { check: true } => schema::check(root, &schema::generated()?),
    }
}
