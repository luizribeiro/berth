//! The private rendezvous path of a macOS user daemon.
#![cfg(target_os = "macos")]

use std::{
    fs::{self, File},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use roost_types::InstanceName;
use rustix::{
    fs::{CWD, Mode, OFlags, mkdirat, openat},
    io::Errno,
    process::geteuid,
};

const TEMP: &str = "/private/tmp";
const SHORT_TEMP: &str = "/tmp";

fn default_home() -> PathBuf {
    Path::new(SHORT_TEMP).join(format!("bt.{:x}", geteuid().as_raw()))
}

pub fn runtime_home(explicit: Option<&Path>) -> io::Result<PathBuf> {
    match explicit {
        Some(path) if path.is_absolute() => Ok(path.to_owned()),
        Some(path) if !path.as_os_str().is_empty() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "XDG_RUNTIME_DIR must be an absolute path",
        )),
        _ => Ok(default_home()),
    }
}

pub fn instance_runtime(home: &Path, instance: Option<&InstanceName>) -> PathBuf {
    home.join("roost")
        .join(instance.map_or("default", InstanceName::as_str))
}

pub fn api_socket(explicit: Option<&Path>, instance: Option<&InstanceName>) -> io::Result<PathBuf> {
    Ok(instance_runtime(&runtime_home(explicit)?, instance).join("api.sock"))
}

fn path_error(error: impl Into<io::Error>, path: &Path) -> io::Error {
    let error = error.into();
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn temp_root() -> io::Result<File> {
    let path = Path::new(TEMP);
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let directory = File::from(
        openat(CWD, path, flags, Mode::empty()).map_err(|error| path_error(error, path))?,
    );
    let info = directory
        .metadata()
        .map_err(|error| path_error(error, path))?;
    // Darwin's long temporary path leaves too little room in sun_path for VM sockets.
    let alias =
        fs::metadata(SHORT_TEMP).map_err(|error| path_error(error, Path::new(SHORT_TEMP)))?;
    if info.uid() != 0
        || info.mode() & 0o1000 == 0
        || (info.dev(), info.ino()) != (alias.dev(), alias.ino())
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{SHORT_TEMP} must resolve to the root-owned sticky directory {TEMP}"),
        ));
    }
    Ok(directory)
}

fn private_directory(parent: &File, path: &Path, create: bool) -> io::Result<File> {
    let name = Path::new(path.file_name().expect("runtime directory name"));
    if create {
        match mkdirat(parent, name, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(path_error(error, path)),
        }
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir = File::from(
        openat(parent, name, flags, Mode::empty()).map_err(|error| path_error(error, path))?,
    );
    let info = dir.metadata().map_err(|error| path_error(error, path))?;
    if info.uid() != geteuid().as_raw() || info.mode() & 0o7777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} must be owned by this user with mode 0700",
                path.display()
            ),
        ));
    }
    Ok(dir)
}

fn private_tree(root: &File, base: &Path, runtime: &Path, create: bool) -> io::Result<()> {
    let home = private_directory(root, base, create)?;
    let roost = private_directory(&home, &base.join("roost"), create)?;
    private_directory(&roost, runtime, create)?;
    Ok(())
}

pub fn prepare(runtime: &Path) -> io::Result<bool> {
    let base = default_home();
    if runtime.parent() != Some(base.join("roost").as_path()) {
        return Ok(false);
    }
    private_tree(&temp_root()?, &base, runtime, true)?;
    Ok(true)
}

pub fn validate_socket(socket: &Path) -> io::Result<()> {
    let base = default_home();
    if socket.file_name().is_some_and(|name| name == "api.sock")
        && let Some(runtime) = socket.parent()
        && runtime.parent() == Some(base.join("roost").as_path())
    {
        private_tree(&temp_root()?, &base, runtime, false)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    struct TestDirectory(PathBuf);

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn explicit_runtime_home_takes_priority_over_the_default() {
        let explicit = Path::new("/tmp/custom");
        assert_eq!(runtime_home(Some(explicit)).unwrap(), explicit);
        assert_eq!(runtime_home(Some(Path::new(""))).unwrap(), default_home());
        assert!(runtime_home(Some(Path::new("relative"))).is_err());
        assert_eq!(
            api_socket(Some(explicit), None).unwrap(),
            explicit.join("roost/default/api.sock")
        );
    }

    #[test]
    fn creation_and_lookup_require_private_runtime_directories() {
        let instant = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let directory = Path::new(TEMP).join(format!(
            "roost-runtime-test-{}-{}",
            std::process::id(),
            instant.as_nanos()
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let directory = TestDirectory(directory);
        let root = File::open(&directory.0).unwrap();
        let base = directory.0.join("base");
        let roost = base.join("roost");
        let runtime = roost.join("instance");

        assert!(private_tree(&root, &base, &runtime, false).is_err());
        assert!(!base.exists());

        let other = directory.0.join("other");
        fs::create_dir(&other).unwrap();
        symlink(&other, &base).unwrap();
        assert!(private_tree(&root, &base, &runtime, true).is_err());
        assert!(!other.join("roost").exists());
        fs::remove_file(&base).unwrap();

        fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
        symlink(&other, &roost).unwrap();
        assert!(private_tree(&root, &base, &runtime, true).is_err());
        assert!(private_tree(&root, &base, &runtime, false).is_err());
        assert!(!other.join("instance").exists());
        fs::remove_file(&roost).unwrap();

        private_tree(&root, &base, &runtime, true).unwrap();
        private_tree(&root, &base, &runtime, false).unwrap();

        fs::set_permissions(&roost, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(private_tree(&root, &base, &runtime, true).is_err());
        assert!(private_tree(&root, &base, &runtime, false).is_err());
        assert_eq!(roost.metadata().unwrap().mode() & 0o777, 0o777);
    }
}
