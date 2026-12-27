//! Which account owns what.

use std::{
    collections::BTreeSet,
    fs::{File, Metadata},
    io::{self, ErrorKind},
    ops::{Range, RangeInclusive},
    os::{
        fd::AsFd,
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::Arc,
};

use berth_privd_proto::{HostMode, HostRefusal, PoolId, RefusalKind};
use berth_types::{VmId, VolumeId};
use rustix::{
    fs::{CWD, Gid, Uid},
    process::{getegid, geteuid},
};

use crate::{HostError, Paths, error::Context, files, storage};

const VM_UIDS: RangeInclusive<u32> = 900_000..=965_535;
/// The kernel follows no more in one path.
const MAX_LINKS: u32 = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Owner {
    pub uid: u32,
    pub gid: u32,
}

/// The part that only root can do.
pub(crate) trait Chown: Send + Sync {
    fn set(&self, file: &File, owner: Owner) -> io::Result<()>;
    fn get(&self, metadata: &Metadata) -> Owner;
}

struct Kernel;

impl Chown for Kernel {
    fn set(&self, file: &File, owner: Owner) -> io::Result<()> {
        let (uid, gid) = (Uid::from_raw(owner.uid), Gid::from_raw(owner.gid));
        rustix::fs::fchown(file.as_fd(), Some(uid), Some(gid)).map_err(Into::into)
    }

    fn get(&self, metadata: &Metadata) -> Owner {
        Owner {
            uid: metadata.uid(),
            gid: metadata.gid(),
        }
    }
}

/// Gives files away in system mode. In user mode everything already belongs to the user.
#[derive(Clone)]
pub(crate) struct Ownership {
    mode: HostMode,
    owners: Arc<dyn Chown>,
    pub vm_uids: RangeInclusive<u32>,
    allowed_bits: u32,
    /// Where the host begins, which in a test is not `/`.
    pub top: PathBuf,
}

impl Ownership {
    pub fn new(mode: HostMode) -> Self {
        Self {
            mode,
            owners: Arc::new(Kernel),
            vm_uids: VM_UIDS,
            allowed_bits: 0o7777,
            top: PathBuf::from("/"),
        }
    }

    /// Tests of system mode run without the privilege to change owners, and the Nix sandbox also
    /// refuses the setgid bit.
    #[cfg(test)]
    pub fn pretend(mode: HostMode, owners: Arc<dyn Chown>) -> Self {
        Self {
            owners,
            allowed_bits: 0o777,
            ..Self::new(mode)
        }
    }

    pub fn give(&self, file: &File, owner: Owner, name: &Path) -> Result<(), HostError> {
        if self.mode == HostMode::User {
            return Ok(());
        }
        self.owners
            .set(file, owner)
            .context("changing the owner of", name.display())
    }

    pub fn is_owner(&self, owner: Owner, metadata: &Metadata) -> bool {
        self.mode == HostMode::User || self.owners.get(metadata) == owner
    }

    /// Creates a directory if needed. In user mode only the user may enter.
    pub fn make_dir(&self, path: &Path, mode: u32, owner: Owner) -> Result<File, HostError> {
        let (directory, _) = files::create_dir_in(CWD, path, path, self.mode_of(mode))?;
        self.settle(&directory, path, mode, owner)?;
        Ok(directory)
    }

    fn mode_of(&self, mode: u32) -> u32 {
        match self.mode {
            HostMode::User => 0o700,
            HostMode::System => mode & self.allowed_bits,
        }
    }

    /// Gives a directory this owner and exactly these permissions, whatever the umask was.
    pub fn settle(
        &self,
        directory: &File,
        path: &Path,
        mode: u32,
        owner: Owner,
    ) -> Result<(), HostError> {
        let mode = self.mode_of(mode);
        let current = directory.metadata().context("reading", path.display())?;
        // A change of owner drops the setgid bit for a moment, in which a file created by a process
        // that is already running would get the wrong group. So nothing that is right is touched.
        let to_give = self.mode == HostMode::System && self.owners.get(&current) != owner;
        if to_give {
            self.give(directory, owner, path)?;
        }
        if to_give || current.mode() & 0o7777 != mode {
            directory
                .set_permissions(std::fs::Permissions::from_mode(mode))
                .context("setting the permissions of", path.display())?;
        }
        Ok(())
    }

    /// Whether anybody else could put something else in the place of what is in a directory.
    pub fn is_ours_alone(&self, directory: &File, path: &Path) -> Result<bool, HostError> {
        let foreign_writers = match self.mode {
            HostMode::User => 0o002,
            HostMode::System => 0o022,
        };
        let metadata = directory.metadata().context("reading", path.display())?;
        Ok(self.owners.get(&metadata).uid == me().uid && metadata.mode() & foreign_writers == 0)
    }

    /// The directories that lead to a storage root, with the root. Whoever can change one of them can
    /// put something else in the place of the next. A user already trusts whoever has theirs.
    pub fn way_to(&self, root: &Path) -> Result<Vec<PathBuf>, HostError> {
        if self.mode == HostMode::User {
            return Ok(Vec::new());
        }
        let mut way = BTreeSet::new();
        let mut next = root.to_owned();
        for _ in 0..MAX_LINKS {
            // With a slash at its end, a link would already be what it leads to.
            let path: PathBuf = next.components().collect();
            let ancestors: Vec<_> = path.ancestors().collect();
            way.extend(ancestors.iter().map(|&directory| directory.to_owned()));
            // The first one on the way, because what comes after it is somewhere else.
            let mut from_the_top = ancestors.into_iter().rev();
            let Some(link) = from_the_top.find(|path| path.is_symlink()) else {
                way.retain(|directory| directory.starts_with(&self.top));
                return Ok(way.into_iter().collect());
            };
            let target = link.read_link().context("reading", link.display())?;
            let rest = path.strip_prefix(link).unwrap_or(Path::new(""));
            next = link.parent().unwrap_or(link).join(target).join(rest);
        }
        let error = io::Error::from(rustix::io::Errno::LOOP);
        Err(error).context("opening", root.display())
    }

    /// Whether berthd gets into a directory, on the way to what it stages.
    pub fn may_enter(&self, daemon: Owner, dir: &File, path: &Path) -> Result<bool, HostError> {
        let metadata = dir.metadata().context("reading", path.display())?;
        Ok(may_enter(
            daemon,
            self.owners.get(&metadata),
            metadata.mode(),
        ))
    }
}

pub(crate) fn may_enter(daemon: Owner, owner: Owner, mode: u32) -> bool {
    let bit = if daemon.uid == owner.uid {
        0o100
    } else if daemon.gid == owner.gid {
        0o010
    } else {
        0o001
    };
    mode & bit != 0
}

/// Keeps a VM and the owner of its account as they are, and a stopped VM down, also against the
/// other half of berth-privd and somebody who starts the unit by hand. What was read before may have
/// changed.
/// Only root may open the file: whoever holds this lock can keep the others waiting for ever.
pub fn lock_vm(paths: &Paths, vm: &VmId) -> Result<File, HostError> {
    lock_vm_if_known(paths, vm)?
        .ok_or_else(|| HostError::Missing(format!("VM {vm} has no account")))
}

/// `None` when the VM has no account. Nothing can start or own anything then.
pub(crate) fn lock_vm_if_known(paths: &Paths, vm: &VmId) -> Result<Option<File>, HostError> {
    let path = paths.vm_lock(vm);
    #[cfg(target_os = "macos")]
    let Some(lock) = crate::darwin::optional(crate::darwin::owned_file(&path, false))? else {
        return Ok(None);
    };
    #[cfg(not(target_os = "macos"))]
    let lock = match File::open(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        lock => lock.context("opening", path.display())?,
    };
    lock.lock().context("locking", path.display())?;
    // The other half may have forgotten the VM while this waited.
    let links = lock.metadata().context("reading", path.display())?.nlink();
    Ok((links > 0).then_some(lock))
}

pub(crate) fn me() -> Owner {
    Owner {
        uid: geteuid().as_raw(),
        gid: getegid().as_raw(),
    }
}

/// The account of berthd: whoever owns its state directory, which root creates.
pub fn daemon_uid(paths: &Paths) -> Result<u32, HostError> {
    daemon(paths).map(|owner| owner.uid)
}

pub(crate) fn daemon(paths: &Paths) -> Result<Owner, HostError> {
    if paths.mode() == HostMode::User {
        return Ok(me());
    }
    let path = paths.daemon();
    let metadata = path.metadata().context("reading", path.display())?;
    Ok(Owner {
        uid: metadata.uid(),
        gid: metadata.gid(),
    })
}

/// The account of a VM. Its group has the same number.
pub fn vm_uid(paths: &Paths, vm: &VmId) -> Result<Option<u32>, HostError> {
    read_uid(&paths.uid_file(vm))
}

fn read_uid(path: &Path) -> Result<Option<u32>, HostError> {
    files::read_text(path)?
        .map(|text| {
            text.trim_end()
                .parse()
                .map_err(|_| HostError::Invalid(format!("{} is damaged", path.display())))
        })
        .transpose()
}

pub(crate) fn vm_owner(paths: &Paths, vm: &VmId) -> Result<Owner, HostError> {
    let uid = vm_uid(paths, vm)?
        .ok_or_else(|| HostError::Missing(format!("VM {vm} has no account yet")))?;
    Ok(match paths.mode() {
        HostMode::User => me(),
        HostMode::System => Owner { uid, gid: uid },
    })
}

/// Repeating it changes nothing.
pub(crate) fn allocate(
    paths: &Paths,
    ownership: &Ownership,
    vm: &VmId,
) -> Result<Option<u32>, HostError> {
    if let Some(uid) = vm_uid(paths, vm)? {
        return Ok(Some(uid));
    }
    let uid = match paths.mode() {
        HostMode::User => me().uid,
        HostMode::System => match free_uid(paths, ownership)? {
            Some(uid) => uid,
            None => return Ok(None),
        },
    };
    for directory in [paths.vms(), paths.vm_state(vm)] {
        ownership.make_dir(&directory, 0o755, me())?;
    }
    let text = format!("{uid}\n");
    if paths.mode() == HostMode::System && read_uid(&paths.last_uid())? < Some(uid) {
        files::write_atomic(&paths.last_uid(), text.as_bytes(), 0o644)?;
    }
    files::write_atomic(&paths.vm_lock(vm), b"", 0o600)?;
    files::write_atomic(&paths.uid_file(vm), text.as_bytes(), 0o644)?;
    Ok(Some(uid))
}

/// A number is taken while a VM or any volume carries it, so a new VM never finds itself the owner
/// of an old one's disk. None is given a second time before all were used, because a volume may be on
/// a disk that is not there now or is broken.
fn free_uid(paths: &Paths, ownership: &Ownership) -> Result<Option<u32>, HostError> {
    let mut taken = BTreeSet::new();
    for vm in files::entries::<VmId>(&paths.vms())? {
        taken.extend(vm_uid(paths, &vm)?);
    }
    let mut is_known = Ok(());
    for pool in storage::pools(paths)? {
        is_known = is_known.and(add_owners(paths, ownership, &pool, &mut taken));
    }
    let used = used_ids(paths)?;
    let is_free =
        |uid: &u32| !taken.contains(uid) && !used.iter().any(|ids| ids.contains(&u64::from(*uid)));
    let mut uids = ownership.vm_uids.clone();
    let last = read_uid(&paths.last_uid())?.unwrap_or(0);
    if let Some(uid) = uids.clone().find(|uid| *uid > last && is_free(uid)) {
        return Ok(Some(uid));
    }
    storage::check_all_there(paths)?;
    is_known?;
    Ok(uids.find(is_free))
}

fn add_owners(
    paths: &Paths,
    ownership: &Ownership,
    pool: &PoolId,
    taken: &mut BTreeSet<u32>,
) -> Result<(), HostError> {
    for volume in files::entries::<VolumeId>(&paths.volumes(pool))? {
        let path = paths.volume(pool, &volume);
        match path.symlink_metadata() {
            Ok(metadata) => drop(taken.insert(ownership.owners.get(&metadata).uid)),
            // The other half of berth-privd may have removed it just now.
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("reading", path.display()),
        }
    }
    Ok(())
}

/// Fails when somebody else could be the account of a VM. The host may have got a user since the VM
/// was made.
pub(crate) fn check_alone(paths: &Paths, vm: &VmId) -> Result<(), HostRefusal> {
    let Some(uid) = vm_uid(paths, vm)?.filter(|_| paths.mode() == HostMode::System) else {
        return Ok(());
    };
    let used = used_ids(paths)?;
    if used.iter().any(|ids| ids.contains(&u64::from(uid))) {
        return Err(HostRefusal::new(
            RefusalKind::NotOwned,
            format!(
                "account {uid} of VM {vm} is also in /etc/passwd, /etc/group, /etc/subuid or \
                 /etc/subgid, so it is not safe from whoever has it there"
            ),
        ));
    }
    Ok(())
}

/// The ids of the host's own users and groups, and those that it lends its users for namespaces of
/// their own. There they could become a VM's account.
fn used_ids(paths: &Paths) -> Result<Vec<Range<u64>>, HostError> {
    let field = |line: &str, n| line.split(':').nth(n)?.trim().parse::<u64>().ok();
    let mut used = Vec::new();
    for path in paths.users_and_groups() {
        let text = files::read_text(&path)?.unwrap_or_default();
        let ids = text.lines().filter_map(|line| field(line, 2));
        used.extend(ids.map(|id| id..id.saturating_add(1)));
    }
    for path in paths.subordinate_ids() {
        let text = files::read_text(&path)?.unwrap_or_default();
        used.extend(text.lines().filter_map(|line| {
            let first = field(line, 1)?;
            Some(first..first.saturating_add(field(line, 2)?))
        }));
    }
    Ok(used)
}

/// The directories that must exist before the first request. In system mode only root could make
/// them, so there the package does.
pub fn prepare_user(paths: &Paths) -> Result<(), HostError> {
    let default_runtime = prepare_instance_runtime(paths)?;
    let state = paths.state();
    std::fs::create_dir_all(state).context("creating", state.display())?;
    if default_runtime || paths.requires_node_config() {
        paths.check_user_directories()?;
    }
    for directory in [paths.state(), paths.runtime()] {
        files::make_dir(directory, 0o700)?;
    }
    files::make_dir(&paths.daemon(), 0o700)
}

fn prepare_instance_runtime(paths: &Paths) -> Result<bool, HostError> {
    #[cfg(target_os = "macos")]
    if berth_darwin_runtime::prepare(paths.runtime())
        .context("preparing", paths.runtime().display())?
    {
        return Ok(true);
    }
    let runtime = paths.runtime();
    std::fs::create_dir_all(runtime).context("creating", runtime.display())?;
    Ok(false)
}

/// The three runtime directories of a VM. The launcher calls this at every start, because they are
/// gone after a reboot and berthd may not be running.
pub fn prepare_runtime(paths: &Paths, vm: &VmId) -> Result<(), HostError> {
    prepare_with(paths, &Ownership::new(paths.mode()), vm)
}

pub(crate) fn prepare_with(
    paths: &Paths,
    ownership: &Ownership,
    vm: &VmId,
) -> Result<(), HostError> {
    let owner = vm_owner(paths, vm)?;
    let shared = Owner {
        gid: daemon(paths)?.gid,
        ..owner
    };
    prepare_instance_runtime(paths)?;
    for directory in [paths.vm_runtimes(), paths.vm_runtime(vm)] {
        ownership.make_dir(&directory, 0o755, me())?;
    }
    ownership.make_dir(&paths.vm_record(vm), 0o755, me())?;
    ownership.make_dir(&paths.vm_private(vm), 0o700, owner)?;
    ownership.make_dir(&paths.vm_shared(vm), 0o2750, shared)?;
    Ok(())
}
