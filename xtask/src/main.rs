mod deps;

use std::path::Path;

use anyhow::Context as _;
use clap::Parser;

#[derive(Parser)]
enum Task {
    /// Check which crates may depend on which.
    Deps,
    /// Build the portable crates for WebAssembly, where there is no OS to depend on.
    Wasm,
}

fn main() -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("xtask is outside the workspace")?;
    match Task::parse() {
        Task::Deps => deps::check(root),
        Task::Wasm => deps::wasm(root),
    }
}
