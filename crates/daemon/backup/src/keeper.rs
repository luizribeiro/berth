//! The files of one store. Everything here blocks.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, TryLockError},
    io,
    path::Path,
};

use berth_backup_core::{
    BACKUP_KEY, BackupDir, DEFINITION, ENDED, FORMAT, FORMAT_FILE, MANIFEST, Manifest,
    ManifestError, PieceList, README, README_FILE, RECEIVED, Received, SCRIPT, SCRIPT_FILE,
    SIGNATURE, SeriesDir, chunk_path, list_file,
};
use berth_types::{BackupId, Sha256, UnixMillis};

use crate::tree::Tree;

#[derive(Debug, thiserror::Error)]
pub enum KeeperError {
    #[error("{what}: {source}")]
    Io { what: String, source: io::Error },
    #[error("{0}")]
    NoStore(String),
    #[error("there is no such backup")]
    Missing,
    #[error("another backup or restore of the VM is using the store")]
    Busy,
    #[error("the backup is damaged: {0}")]
    Damaged(String),
    #[error("berthd is ending")]
    Leaving,
}

/// Tells whether berthd is about to end, for work that takes long.
pub type Leaving<'a> = &'a (dyn Fn() -> bool + Sync);

pub type Result<T, E = KeeperError> = std::result::Result<T, E>;

trait Context<T> {
    fn context(self, what: &str) -> Result<T>;
}

impl<T> Context<T> for io::Result<T> {
    fn context(self, what: &str) -> Result<T> {
        self.map_err(|source| KeeperError::Io {
            what: what.to_owned(),
            source,
        })
    }
}

impl From<ManifestError> for KeeperError {
    fn from(error: ManifestError) -> Self {
        Self::Damaged(error.to_string())
    }
}

/// Until all of it was read again, a backup has a name that no list shows.
const UNFINISHED: &str = ".new-";
/// What a crash left of a backup that was being deleted.
const LEAVING: &str = ".old-";

pub struct Keeper(Tree);

/// A backup in the store, as far as it can be read.
pub struct Kept {
    pub series: SeriesDir,
    pub name: BackupDir,
    pub manifest: Result<Manifest>,
    pub digest: Option<Sha256>,
    damage: Option<KeeperError>,
    pub received: Option<Received>,
}

impl Kept {
    // A disk can be damaged while its signed identity still matters when choosing by name.
    pub fn checked(&self) -> std::result::Result<&Manifest, &KeeperError> {
        let manifest = self.manifest.as_ref()?;
        match &self.damage {
            Some(error) => Err(error),
            None => Ok(manifest),
        }
    }

    pub fn prefer(&self, other: &Self) -> Result<bool> {
        if self.checked().is_ok() && other.checked().is_ok() && other.digest != self.digest {
            return Err(KeeperError::Damaged(
                "different backups have the same id".into(),
            ));
        }
        Ok(self.checked().is_ok() && other.checked().is_err())
    }

    /// Below the directory of the store.
    fn path(&self) -> String {
        format!("{}/{}", self.series.path(), self.name.as_str())
    }
}

/// How much room backups take.
pub struct Used {
    pub vm: u64,
    pub all: u64,
}

/// The files that whoever has a recovery key opens.
pub struct Sealed {
    pub manifest: Vec<u8>,
    pub signature: Vec<u8>,
    pub key: Vec<u8>,
    pub definition: Vec<u8>,
}

impl Keeper {
    /// Whether the directory has backups. That it exists is a condition: somebody configured it.
    pub fn is_there(path: &Path) -> Result<bool> {
        let tree = Tree::open(path).context(&format!("opening {}", path.display()))?;
        tree.has(FORMAT_FILE).context("reading the form")
    }

    /// Makes a store of the directory if it is none yet. With `known` it was one before, so an empty
    /// directory means that its disk is not there.
    pub fn open(path: &Path, known: bool) -> Result<Self> {
        let tree = Tree::open(path).context(&format!("opening {}", path.display()))?;
        Self::in_directory(tree, path, known)
    }

    #[cfg(target_os = "macos")]
    pub fn on_mac(
        path: &Path,
        paths: &berth_hostfx::Paths,
        known: bool,
        create: bool,
    ) -> Result<Option<Self>> {
        let tree = Tree::on_mac(path, paths).context(&format!("opening {}", path.display()))?;
        if !create && !known && !tree.has(FORMAT_FILE).context("reading the form")? {
            return Ok(None);
        }
        Self::in_directory(tree, path, known || !create).map(Some)
    }

    fn in_directory(tree: Tree, path: &Path, known: bool) -> Result<Self> {
        match tree.read(FORMAT_FILE).context("reading the form")? {
            Some(format) if format.trim_ascii() == FORMAT.as_bytes() => {}
            Some(_) => {
                return Err(KeeperError::NoStore(format!(
                    "{} has backups in a form that this version of berth does not know",
                    path.display()
                )));
            }
            None if known => {
                return Err(KeeperError::NoStore(format!(
                    "{} has no backups any more, so its disk is probably not mounted; if it is a \
                     new one, write the line \"{FORMAT}\" to the file {FORMAT_FILE} in it",
                    path.display()
                )));
            }
            None => {
                #[cfg(target_os = "macos")]
                tree.sync()
                    .context("checking F_FULLFSYNC on the backup directory")?;
                let files = [(README_FILE, README), (SCRIPT_FILE, SCRIPT)];
                for (name, content) in files {
                    tree.write(name, content.as_bytes())
                        .context(&format!("writing to {}", path.display()))?;
                }
                tree.write(FORMAT_FILE, format!("{FORMAT}\n").as_bytes())
                    .context(&format!("writing to {}", path.display()))?;
            }
        }
        Ok(Self(tree))
    }

    /// Nobody else changes the backups of the VM until the file is closed, also no other node that
    /// has the same directory.
    pub fn change(&self, series: &SeriesDir) -> Result<Option<File>> {
        self.lock(series, File::try_lock).map(Some)
    }

    /// Nobody deletes a backup of the VM until the file is closed. On a disk that can only be read
    /// nobody could anyway.
    pub fn hold(&self, series: &SeriesDir) -> Result<Option<File>> {
        match self.lock(series, File::try_lock_shared) {
            Err(KeeperError::Io { source, .. })
                if source.kind() == io::ErrorKind::ReadOnlyFilesystem =>
            {
                Ok(None)
            }
            held => held.map(Some),
        }
    }

    fn lock(
        &self,
        series: &SeriesDir,
        lock: impl Fn(&File) -> std::result::Result<(), TryLockError>,
    ) -> Result<File> {
        let vm = parent(&series.path());
        self.0.make_directories(&vm).context("making a directory")?;
        let file = self.0.lock_file(&format!("{vm}/lock"));
        let file = file.context("opening the lock")?;
        match lock(&file) {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => Err(KeeperError::Busy),
            Err(TryLockError::Error(error)) => Err(error).context("locking"),
        }
    }

    pub fn used(&self, series: &SeriesDir, count_all: bool) -> Result<Used> {
        let size = |path: &str| self.0.size(path).context("looking how much room is used");
        let mut all = 0_u64;
        if count_all {
            let roots = self.0.names(".").context("listing the fleets")?;
            for root in roots.iter().filter(|root| root.starts_with("fleet-")) {
                all = all.saturating_add(size(root)?);
            }
        }
        Ok(Used {
            vm: size(&parent(&series.path()))?,
            all,
        })
    }

    /// The key of a series that further backups may use.
    pub fn open_series(&self, series: &SeriesDir) -> Result<Option<Sha256>> {
        let file = |name: &str| format!("{}/{name}", series.path());
        if self.0.has(&file(ENDED)).context("looking at a series")? {
            return Ok(None);
        }
        let key = self.0.read(&file(BACKUP_KEY));
        Ok(key.context("reading the key")?.map(|key| Sha256::of(&key)))
    }

    /// From now on, no further backup uses the key.
    pub fn end_series(&self, series: &SeriesDir) -> Result<()> {
        let marker = format!("{}/{ENDED}", series.path());
        let ended = self.0.write(&marker, b"").and_then(|()| self.0.sync());
        ended.context("writing that a key is not used any more")
    }

    /// Makes room for a backup. What earlier attempts left of others goes.
    pub fn begin(
        &self,
        series: &SeriesDir,
        backup: BackupId,
        new_key: Option<&[u8]>,
    ) -> Result<()> {
        let (path, making) = (series.path(), "making the directory of the backup");
        // A series that has nothing else goes with its key, which this backup may be encrypted to.
        let new = unfinished(series, backup);
        self.0.make_directories(&new).context(making)?;
        for series in self.series_of(series)? {
            let path = series.path();
            let names = self.0.names(&path).context(making)?;
            let mut left = names
                .iter()
                .filter(|name| name.starts_with(UNFINISHED) || name.starts_with(LEAVING))
                .filter(|name| format!("{path}/{name}") != new)
                .peekable();
            if left.peek().is_some() {
                for name in left {
                    self.0.remove(&format!("{path}/{name}")).context(making)?;
                }
                self.sweep(&series)?;
            }
        }
        self.0
            .make_directories(&format!("{path}/chunks"))
            .context(making)?;
        if let Some(key) = new_key {
            let written = self.0.write(&format!("{path}/{BACKUP_KEY}"), key);
            written.context("writing the key")?;
        }
        Ok(())
    }

    pub fn has_piece(&self, series: &SeriesDir, piece: &Sha256) -> bool {
        let path = format!("{}/{}", series.path(), chunk_path(piece));
        self.0.is_file(&path).unwrap_or_default()
    }

    pub fn put_piece(&self, series: &SeriesDir, content: &[u8]) -> Result<Sha256> {
        let piece = Sha256::of(content);
        let path = format!("{}/{}", series.path(), chunk_path(&piece));
        let written = match self.0.write(&path, content) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => (self.0)
                .make_directories(&parent(&path))
                .and_then(|()| self.0.write(&path, content)),
            written => written,
        };
        written.context("writing a piece")?;
        Ok(piece)
    }

    pub fn put(
        &self,
        series: &SeriesDir,
        backup: BackupId,
        name: &str,
        content: &[u8],
    ) -> Result<()> {
        let path = format!("{}/{name}", unfinished(series, backup));
        let written = self.0.write(&path, content);
        written.context(&format!("writing {name}"))
    }

    pub fn sync(&self) -> Result<()> {
        self.0.sync().context("waiting for the disk")
    }

    /// Reads all of a backup again and compares it with what the node has signed. Then it is in the
    /// lists.
    pub fn finish(
        &self,
        series: &SeriesDir,
        backup: BackupId,
        at: UnixMillis,
        stays_until: UnixMillis,
        bytes: u64,
        leaving: Leaving<'_>,
    ) -> Result<()> {
        let from = unfinished(series, backup);
        let (manifest, _) = self.manifest(&from)?;
        let name = BackupDir::new(backup, manifest.taken_at);
        manifest.check_place(series, &name)?;
        self.check_content(series, &from, &manifest, leaving)?;
        let siblings = self.of_vm(&parent(&series.path()), None)?;
        let numbers = siblings.iter().filter_map(|kept| kept.received);
        let received = Received {
            number: numbers
                .map(|received| received.number)
                .max()
                .unwrap_or(0)
                .saturating_add(1),
            at,
            stays_until,
            bytes,
        };
        let received = serde_json::to_vec(&received).map_err(io::Error::other);
        let to = format!("{}/{}", series.path(), name.as_str());
        received
            .and_then(|received| self.0.write(&format!("{from}/{RECEIVED}"), &received))
            .and_then(|()| self.0.sync())
            .and_then(|()| self.0.rename(&from, &to))
            .context("finishing the backup")
    }

    fn manifest(&self, path: &str) -> Result<(Manifest, Sha256)> {
        let bytes = self.file(path, MANIFEST)?;
        let manifest = Manifest::open(&bytes, &self.file(path, SIGNATURE)?)?;
        Ok((manifest, Sha256::of(&bytes)))
    }

    fn file(&self, path: &str, name: &str) -> Result<Vec<u8>> {
        let content = self.0.read_again(&format!("{path}/{name}"));
        let content = content.context(&format!("reading {name}"))?;
        content.ok_or_else(|| KeeperError::Damaged(format!("{name} is missing")))
    }

    fn check_content(
        &self,
        series: &SeriesDir,
        path: &str,
        manifest: &Manifest,
        leaving: Leaving<'_>,
    ) -> Result<()> {
        self.key(series, manifest)?;
        for name in manifest.files.keys() {
            if !name
                .strip_suffix(".list")
                .is_some_and(|disk| manifest.disks.contains_key(disk))
            {
                manifest.check_file(name, &self.file(path, name)?)?;
            }
        }
        #[cfg(target_os = "macos")]
        let mut chunks = BTreeSet::new();
        for list in self.lists(path, manifest)?.values() {
            for piece in list.pieces.values() {
                if leaving() {
                    return Err(KeeperError::Leaving);
                }
                self.piece(series, piece)?;
                #[cfg(target_os = "macos")]
                chunks.insert(parent(&chunk_path(piece)));
            }
        }
        // A retry can reuse a chunk after a crash between rename and the directory flush.
        #[cfg(target_os = "macos")]
        if !chunks.is_empty() {
            chunks.insert("chunks".to_owned());
            for directory in chunks.into_iter().rev() {
                self.0
                    .sync_directory(&format!("{}/{directory}", series.path()))
                    .context("finishing the backup's pieces")?;
            }
        }
        Ok(())
    }

    fn key(&self, series: &SeriesDir, manifest: &Manifest) -> Result<Vec<u8>> {
        let key = self.file(&series.path(), BACKUP_KEY)?;
        if Sha256::of(&key) != manifest.series.digest {
            return Err(ManifestError::Changed(BACKUP_KEY.to_owned()).into());
        }
        Ok(key)
    }

    fn list_of(&self, path: &str, manifest: &Manifest, disk: &str) -> Result<PieceList> {
        let file = list_file(disk);
        // A line has at most 20 digits, a space, the digest and a newline.
        let parts = PieceList::new(manifest.disks[disk].size).parts();
        let limit = 64 + parts.saturating_mul(86);
        let content = self
            .0
            .read_again_up_to(&format!("{path}/{file}"), limit)
            .context(&format!("reading {file}"))?
            .ok_or_else(|| KeeperError::Damaged(format!("{file} is missing")))?;
        Ok(manifest.list(disk, &content)?)
    }

    /// Which pieces each disk consists of.
    fn lists(&self, path: &str, manifest: &Manifest) -> Result<BTreeMap<String, PieceList>> {
        let disks = manifest
            .disks
            .keys()
            .map(|disk| Ok((disk.clone(), self.list_of(path, manifest, disk)?)));
        disks.collect()
    }

    /// The content of a piece, if it is the one of that name.
    pub fn piece(&self, series: &SeriesDir, piece: &Sha256) -> Result<Vec<u8>> {
        let content = self.file(&series.path(), &chunk_path(piece))?;
        if Sha256::of(&content) != *piece {
            let path = chunk_path(piece);
            return Err(KeeperError::Damaged(format!("{path} has other content")));
        }
        Ok(content)
    }

    /// In which series of the VM a backup is that was not finished yet.
    pub fn unfinished(&self, any: &SeriesDir, backup: BackupId) -> Result<Option<SeriesDir>> {
        for series in self.series_of(any)? {
            let found = self.0.has(&unfinished(&series, backup));
            if found.context("looking for the backup")? {
                return Ok(Some(series));
            }
        }
        Ok(None)
    }

    /// Every series of the VM that `any` is about.
    fn series_of(&self, any: &SeriesDir) -> Result<Vec<SeriesDir>> {
        let names = self.0.names(&parent(&any.path()));
        let names = names.context("looking for the backups of the VM")?;
        let series = names.iter().filter_map(|name| name.parse().ok());
        Ok(series.map(|series| SeriesDir { series, ..*any }).collect())
    }

    /// Removes what there is of a backup that will not be finished.
    pub fn give_up(&self, series: &SeriesDir, backup: BackupId) -> Result<()> {
        let removed = self.0.remove(&unfinished(series, backup));
        removed.context("removing a backup")?;
        self.sweep(series)
    }

    /// The lock that [`Self::change`] gave is held. The caller has compared the dates.
    pub fn delete(&self, kept: &Kept) -> Result<()> {
        let series = &kept.series;
        let leaving = format!("{}/{LEAVING}{}", series.path(), kept.name.backup);
        self.0
            .rename(&kept.path(), &leaving)
            .and_then(|()| self.0.remove(&leaving))
            .context("removing the backup")?;
        self.sweep(series)
    }

    /// Removes the pieces that no backup of the series has, and the series if it has no backup.
    pub fn sweep(&self, series: &SeriesDir) -> Result<()> {
        let (path, sweeping) = (series.path(), "removing pieces");
        let mut needed = BTreeSet::new();
        let mut is_empty = true;
        for name in self.0.names(&path).context(sweeping)? {
            if name.starts_with(LEAVING) {
                continue;
            }
            let directory = format!("{path}/{name}");
            if !name.starts_with(UNFINISHED) && name.parse::<BackupDir>().is_err() {
                continue;
            }
            is_empty = false;
            for file in self.0.names(&directory).context(sweeping)? {
                // macOS puts one of its own beside each file, with a dot before the name.
                if file.starts_with('.') || !file.ends_with(&list_file("")) {
                    continue;
                }
                // Whatever a damaged list needs has to stay, and nobody can say what that is.
                let list = self.file(&directory, &file)?;
                let list = str::from_utf8(&list).ok();
                let list = list.and_then(|list| PieceList::parse(list).ok());
                let Some(list) = list else {
                    return Ok(());
                };
                needed.extend(list.pieces.into_values());
            }
        }
        if is_empty {
            return self.0.remove(&path).context(sweeping);
        }
        for directory in self.0.names(&format!("{path}/chunks")).context(sweeping)? {
            let directory = format!("{path}/chunks/{directory}");
            for name in self.0.names_if_directory(&directory).context(sweeping)? {
                let piece = name.parse().ok();
                if !piece.is_some_and(|piece: Sha256| needed.contains(&piece)) {
                    self.0
                        .remove(&format!("{directory}/{name}"))
                        .context(sweeping)?;
                }
            }
        }
        Ok(())
    }

    /// Every finished backup, also the damaged ones and those of other nodes and fleets.
    pub fn list(&self) -> Result<Vec<Kept>> {
        self.copies(None)
    }

    fn copies(&self, backup: Option<BackupId>) -> Result<Vec<Kept>> {
        let names = |path: &str| {
            let names = self.0.names_if_directory(path);
            names.context("listing the backups")
        };
        let mut all = Vec::new();
        for fleet in names(".")?.iter().filter(|name| name.starts_with("fleet-")) {
            for node in names(fleet)? {
                for vm in names(&format!("{fleet}/{node}"))? {
                    all.extend(self.of_vm(&format!("{fleet}/{node}/{vm}"), backup)?);
                }
            }
        }
        Ok(all)
    }

    /// Below the directory of a VM.
    fn of_vm(&self, vm: &str, backup: Option<BackupId>) -> Result<Vec<Kept>> {
        let names = |path: &str| self.0.names(path).context("listing the backups");
        let parts: Vec<_> = vm.split('/').collect();
        let &[fleet, node, vm_name] = parts.as_slice() else {
            return Ok(Vec::new());
        };
        let mut all = Vec::new();
        let below = self.0.names_if_directory(vm);
        for series in below.context("listing the backups")? {
            let Ok(series) = SeriesDir::parse(fleet, node, vm_name, &series) else {
                continue;
            };
            for name in names(&series.path())? {
                if let Ok(name) = name.parse::<BackupDir>()
                    && backup.is_none_or(|id| id == name.backup)
                {
                    all.push(self.kept(series, name));
                }
            }
        }
        Ok(all)
    }

    fn kept(&self, series: SeriesDir, name: BackupDir) -> Kept {
        let path = format!("{}/{}", series.path(), name.as_str());
        let mut digest = None;
        let manifest = self.manifest(&path).and_then(|(manifest, signed)| {
            manifest.check_place(&series, &name)?;
            digest = Some(signed);
            Ok(manifest)
        });
        let check = |manifest: &Manifest| {
            self.key(&series, manifest)?;
            manifest.check_file(DEFINITION, &self.file(&path, DEFINITION)?)?;
            for disk in manifest.disks.keys() {
                let list = self.list_of(&path, manifest, disk)?;
                for piece in list.pieces.values() {
                    if !self.has_piece(&series, piece) {
                        return Err(KeeperError::Damaged(format!(
                            "the piece {piece} is missing"
                        )));
                    }
                }
            }
            Ok(())
        };
        let damage = manifest.as_ref().ok().and_then(|valid| check(valid).err());
        let received = self.0.read(&format!("{path}/{RECEIVED}")).ok().flatten();
        Kept {
            series,
            name,
            manifest,
            digest,
            damage,
            received: received.and_then(|received| serde_json::from_slice(&received).ok()),
        }
    }

    pub fn find(&self, backup: BackupId, digest: Option<Sha256>) -> Result<Kept> {
        let all = self.copies(Some(backup))?.into_iter();
        let matching = all.filter(|kept| digest.is_none() || kept.digest == digest);
        let mut best: Option<Kept> = None;
        for kept in matching {
            if let Some(other) = &best
                && !kept.prefer(other)?
            {
                continue;
            }
            best = Some(kept);
        }
        best.ok_or(KeeperError::Missing)
    }

    pub fn finished(
        &self,
        series: &SeriesDir,
        backup: BackupId,
        leaving: Leaving<'_>,
    ) -> Result<()> {
        let kept = self.find(backup, None)?;
        if (kept.series.fleet, kept.series.node, kept.series.vm)
            != (series.fleet, series.node, series.vm)
        {
            return Err(ManifestError::WrongPlace.into());
        }
        let manifest = kept
            .checked()
            .map_err(|error| KeeperError::Damaged(error.to_string()))?;
        self.check_content(&kept.series, &kept.path(), manifest, leaving)?;
        // A previous finish may have stopped after renaming the backup.
        #[cfg(target_os = "macos")]
        self.0
            .sync_directory(&kept.series.path())
            .context("finishing the backup")?;
        Ok(())
    }

    /// What a recovery key opens.
    pub fn sealed(&self, kept: &Kept, manifest: &Manifest) -> Result<Sealed> {
        let path = kept.path();
        let definition = self.file(&path, DEFINITION)?;
        manifest.check_file(DEFINITION, &definition)?;
        let bytes = self.file(&path, MANIFEST)?;
        if Some(Sha256::of(&bytes)) != kept.digest {
            return Err(ManifestError::Changed(MANIFEST.into()).into());
        }
        Ok(Sealed {
            manifest: bytes,
            signature: self.file(&path, SIGNATURE)?,
            key: self.key(&kept.series, manifest)?,
            definition,
        })
    }

    pub fn lists_of(
        &self,
        kept: &Kept,
        manifest: &Manifest,
    ) -> Result<BTreeMap<String, PieceList>> {
        self.lists(&kept.path(), manifest)
    }
}

fn parent(path: &str) -> String {
    path.rsplit_once('/')
        .map_or_else(String::new, |(parent, _)| parent.to_owned())
}

fn unfinished(series: &SeriesDir, backup: BackupId) -> String {
    format!("{}/{UNFINISHED}{backup}", series.path())
}

#[cfg(target_os = "macos")]
#[test]
fn a_store_retries_initialization_before_publishing_its_format() {
    let directory = tempfile::tempdir().unwrap();
    let blocker = directory.path().join(SCRIPT_FILE);
    std::fs::create_dir(&blocker).unwrap();
    assert!(Keeper::open(directory.path(), false).is_err());
    assert!(!Keeper::is_there(directory.path()).unwrap());
    std::fs::remove_dir(blocker).unwrap();
    Keeper::open(directory.path(), false).unwrap();
    Keeper::open(directory.path(), true)
        .unwrap()
        .sync()
        .unwrap();
    assert!(Keeper::is_there(directory.path()).unwrap());
}
