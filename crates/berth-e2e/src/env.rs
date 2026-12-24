use std::path::PathBuf;

fn var(name: &str) -> PathBuf {
    match std::env::var_os(name) {
        Some(value) => value.into(),
        None => panic!("{name} is not set; run end-to-end tests with `just e2e <file>`"),
    }
}

/// A binary of this workspace.
pub fn bin(name: &str) -> PathBuf {
    var("BERTH_BIN_DIR").join(name)
}

pub fn bundle() -> PathBuf {
    var("BERTH_BUNDLE")
}

/// A guest image or other large input, by its file name.
pub fn fixture(name: &str) -> PathBuf {
    var("BERTH_FIXTURES").join(name)
}
