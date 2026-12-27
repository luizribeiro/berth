use std::path::PathBuf;

fn var(name: &str) -> PathBuf {
    match std::env::var_os(name) {
        Some(value) => value.into(),
        None => panic!("{name} is not set; run end-to-end tests with `just e2e <file>`"),
    }
}

/// A binary of this workspace. Without `BERTH_BIN_DIR` it is the one that cargo built along with
/// the running test.
pub fn bin(name: &str) -> PathBuf {
    if let Some(directory) = std::env::var_os("BERTH_BIN_DIR") {
        return PathBuf::from(directory).join(name);
    }
    let test =
        std::env::current_exe().unwrap_or_else(|error| panic!("no path of the test: {error}"));
    // How deep cargo puts a test below the binaries depends on its version.
    let mut candidates = test.ancestors().skip(1).map(|built| built.join(name));
    match candidates.find(|bin| bin.is_file()) {
        Some(bin) => bin,
        None => panic!("{name} is not built; test the whole workspace or set BERTH_BIN_DIR"),
    }
}

pub fn bundle() -> PathBuf {
    var("BERTH_BUNDLE")
}

/// A guest image or other large input, by its file name.
pub fn fixture(name: &str) -> PathBuf {
    var("BERTH_FIXTURES").join(name)
}
