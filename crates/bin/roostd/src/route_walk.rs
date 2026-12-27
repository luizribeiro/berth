use std::{io, path::PathBuf};

use roost_service::Deps;

use crate::{api::Api, wiring::services};

#[allow(dead_code, reason = "shared with the route integration suite")]
#[path = "../tests/route_walk/fakes.rs"]
mod fakes;
#[path = "../tests/route_walk/manifest.rs"]
mod manifest;
#[allow(dead_code, reason = "shared with the route integration suite")]
#[path = "../tests/route_walk/world.rs"]
mod world;

async fn new_api(deps: Deps) -> Api {
    let manifest = deps.config.manifest.clone().unwrap();
    Api::new(deps)
        .await
        .unwrap()
        .with_manifest_fixture(manifest.parent().unwrap())
}

fn worker_program() -> io::Result<PathBuf> {
    Err(io::Error::other("manifest route fixtures have no worker"))
}
