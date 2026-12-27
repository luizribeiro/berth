//! Signed VZ and HVF guests on a disposable Apple Silicon login.
//! See docs/experiments/macos-lab.md for the runtime bundle and guest inputs.
#![allow(clippy::unwrap_used)]

mod alpine;
mod backup;
mod client;
mod cloud_init;
mod connect;
mod disk;
mod fleet;
#[cfg(feature = "wasmi-image-worker")]
mod image_worker;
#[cfg(not(feature = "wasmi-image-worker"))]
#[path = "image_worker_stock.rs"]
mod image_worker;
mod install;
mod lab;
#[path = "../../../lifecycle.rs"]
mod lifecycle;
mod markers;
mod moving;
mod nested;
mod node;
mod pause;
mod snapshot;
mod stop;
mod switch;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant},
};

use roost_e2e::{assert_vm_identity, bin, confirmation, fixture};
use serde_json::{Value, json};

use alpine::{alpine_boot, alpine_boot_via};
use client::{Console, ok, run, wait_for};
use disk::{digest, owned_file, read_owned, seed_efi, storage, volume_records};
use lab::Lab;
