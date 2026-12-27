//! A runtime is a bundle that some generation was rendered for. It stays, with a GC root for its
//! programs, until no generation needs it, so an upgrade of roost never changes a VM.

use std::{
    collections::BTreeSet,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
};

use roost_privd_proto::{HostMode, LaunchStop, RenderedLaunch};
use roost_types::{Generation, Millis, RuntimeId, VmId};

use crate::{Bundle, HostError, Paths, error::Context, files, read_start};

const STORE: &str = "/nix/store";

/// For a run whose files are damaged.
const USUAL_STOP: LaunchStop = LaunchStop {
    acpi: true,
    agent: true,
    graceful: Millis(90_000),
    quit_grace: Millis(5_000),
};

/// The bundle that `launch` runs with, whichever roost is installed now.
pub fn runtime(paths: &Paths, launch: &RenderedLaunch) -> Result<Bundle, HostError> {
    pinned(paths, &launch.runtime)
}

pub(crate) fn pinned(paths: &Paths, runtime: &RuntimeId) -> Result<Bundle, HostError> {
    let path = paths.runtime_file(runtime);
    let bundle = Bundle::load(&path)?;
    if bundle.id() != *runtime {
        return Err(HostError::Invalid(format!("{} is damaged", path.display())));
    }
    Ok(bundle)
}

pub fn read_launch(
    paths: &Paths,
    vm: &VmId,
    generation: Generation,
) -> Result<Option<RenderedLaunch>, HostError> {
    read_launch_at(&paths.launch_file(vm, generation))
}

/// What the VM's units start.
pub fn current_launch(paths: &Paths, vm: &VmId) -> Result<Option<RenderedLaunch>, HostError> {
    read_launch_at(&paths.current(vm).join("launch.bin"))
}

/// Zero before the first one. The link tells it even if the launch file is damaged.
pub(crate) fn current_generation(paths: &Paths, vm: &VmId) -> Result<Generation, HostError> {
    let link = paths.current(vm);
    let target = match link.read_link() {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Generation(0)),
        target => target.context("reading", link.display())?,
    };
    let name = target.file_name().and_then(|name| name.to_str());
    name.and_then(|name| name.parse().ok())
        .map(Generation)
        .ok_or_else(|| HostError::Invalid(format!("{} is damaged", link.display())))
}

/// How to stop the current run of a VM: the way it was started, and within the limits that its owner
/// has set since. It has to be possible also if nobody can read either any more.
pub fn stop_of_run(paths: &Paths, vm: &VmId) -> LaunchStop {
    let start = read_start(paths, vm).ok().flatten();
    let started = start.and_then(|start| read_launch(paths, vm, start.generation).ok().flatten());
    let started = started.map(|launch| launch.stop);
    let now = current_launch(paths, vm).ok().flatten();
    let now = now.map(|launch| launch.stop).or(started);
    let LaunchStop {
        graceful, agent, ..
    } = now.unwrap_or(USUAL_STOP);
    LaunchStop {
        graceful,
        agent,
        // What this VMM can do, whatever the next one will.
        ..started.or(now).unwrap_or(USUAL_STOP)
    }
}

fn read_launch_at(path: &Path) -> Result<Option<RenderedLaunch>, HostError> {
    let Some(bytes) = files::read(path)? else {
        return Ok(None);
    };
    Ok(Some(RenderedLaunch::from_bytes(&bytes)?))
}

pub(crate) fn pin(paths: &Paths, bundle: &Bundle) -> Result<(), HostError> {
    let id = bundle.id();
    files::make_dir(&paths.runtimes(), 0o755)?;
    if let Some(package) = store_package(bundle.source()) {
        add_gc_root(paths, &id, &package)?;
    }
    files::write_if_changed(&paths.runtime_file(&id), bundle.text().as_bytes(), 0o644)?;
    Ok(())
}

/// The output containing the bundle refers to every program in it.
fn add_gc_root(paths: &Paths, runtime: &RuntimeId, package: &Path) -> Result<(), HostError> {
    let root = paths.gc_root(runtime);
    if root.read_link().is_ok_and(|target| target.exists()) {
        return Ok(());
    }
    match paths.mode() {
        HostMode::System => {
            if let Some(directory) = root.parent() {
                std::fs::create_dir_all(directory).context("creating", directory.display())?;
            }
            files::link_atomic(package, &root)
        }
        HostMode::User => add_user_root(package, &root),
    }
}

fn store_package(path: &Path) -> Option<PathBuf> {
    let store = Path::new(STORE);
    let inside = path.strip_prefix(store).ok()?;
    Some(store.join(inside.components().next()?))
}

/// Only the Nix daemon may write to its own directory of roots, so it is asked to.
fn add_user_root(target: &Path, root: &Path) -> Result<(), HostError> {
    let output = Command::new(nix_store())
        .args(["--option", "builders", "", "--realise"])
        .arg(target)
        .arg("--add-root")
        .arg(root)
        .output()
        .context("running", "nix-store")?;
    if output.status.success() {
        return Ok(());
    }
    Err(HostError::Program {
        program: "nix-store --add-root".into(),
        detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    })
}

/// Keeps what a user's units run for as long as they are installed. Nothing else would, because
/// `nix run` leaves no trace. Programs that are not from Nix need no help.
pub fn keep_programs(paths: &Paths, bundle: &Bundle, programs: &Path) -> Result<(), HostError> {
    let directory = paths.program_roots();
    files::make_dir(&directory, 0o700)?;
    let [bundle_root, programs_root] = PROGRAM_ROOTS;
    for (name, path) in [(bundle_root, bundle.source()), (programs_root, programs)] {
        let root = directory.join(name);
        let Some(package) = store_package(path) else {
            files::remove_file(&root)?;
            continue;
        };
        if root.read_link().ok().as_ref() != Some(&package) {
            add_user_root(&package, &root)?;
        }
    }
    Ok(())
}

const PROGRAM_ROOTS: [&str; 2] = ["bundle", "programs"];

#[cfg(target_os = "macos")]
pub(crate) fn forget_programs(paths: &Paths) -> Result<(), HostError> {
    let directory = paths.program_roots();
    for name in PROGRAM_ROOTS {
        files::remove_file(&directory.join(name))?;
    }
    Ok(())
}

/// A user's service manager may have a `PATH` without Nix.
fn nix_store() -> PathBuf {
    [
        "/run/current-system/sw/bin/nix-store",
        "/nix/var/nix/profiles/default/bin/nix-store",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|path| path.exists())
    .or_else(|| in_profile_of(&std::env::home_dir()?))
    .unwrap_or_else(|| "nix-store".into())
}

/// The only place that has Nix if one user installed it alone.
fn in_profile_of(home: &Path) -> Option<PathBuf> {
    [".nix-profile/bin", ".local/state/nix/profile/bin"]
        .into_iter()
        .map(|profile| home.join(profile).join("nix-store"))
        .find(|path| path.is_absolute() && path.exists())
}

/// Drops the runtimes that no generation of any VM refers to.
pub(crate) fn unpin_unused(paths: &Paths) -> Result<(), HostError> {
    let mut used = BTreeSet::new();
    for vm in files::entries::<VmId>(&paths.vms())? {
        for generation in generations(paths, &vm)? {
            match read_launch(paths, &vm, generation) {
                Ok(launch) => used.extend(launch.map(|launch| launch.runtime)),
                // Written by a newer roost, so nobody here can tell what it needs.
                Err(_) => return Ok(()),
            }
        }
    }
    for name in files::entries::<String>(&paths.runtimes())? {
        let runtime = name
            .strip_suffix(".toml")
            .and_then(|digest| digest.parse().ok())
            .map(RuntimeId);
        if let Some(runtime) = runtime.filter(|runtime| !used.contains(runtime)) {
            files::remove_file(&paths.runtime_file(&runtime))?;
            files::remove_file(&paths.gc_root(&runtime))?;
        }
    }
    Ok(())
}

pub(crate) fn generations(paths: &Paths, vm: &VmId) -> Result<Vec<Generation>, HostError> {
    let numbers = files::entries::<u64>(&paths.generations(vm))?;
    Ok(numbers.into_iter().map(Generation).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gc_roots_name_the_store_output_containing_a_bundle() {
        let output = Path::new("/nix/store/aaaaaaaa-node");
        assert_eq!(store_package(output), Some(output.to_owned()));
        assert_eq!(
            store_package(&output.join("libexec/roost/bundle.toml")),
            Some(output.to_owned())
        );
        assert_eq!(store_package(Path::new("/nix/store")), None);
        assert_eq!(store_package(Path::new("/opt/roost/bundle.toml")), None);
    }

    #[test]
    fn nix_is_found_where_one_user_installed_it_alone() {
        for profile in [".nix-profile/bin", ".local/state/nix/profile/bin"] {
            let home = tempfile::tempdir().unwrap();
            assert_eq!(in_profile_of(home.path()), None);
            let program = home.path().join(profile).join("nix-store");
            std::fs::create_dir_all(program.parent().unwrap()).unwrap();
            std::fs::write(&program, "").unwrap();
            assert_eq!(in_profile_of(home.path()), Some(program));
        }
        assert_eq!(in_profile_of(Path::new("")), None);
    }
}
