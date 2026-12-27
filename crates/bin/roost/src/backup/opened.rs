use anyhow::{Context as _, bail};
use roost_age::{Key, Recipients};
use roost_api::{
    Backup, BackupAccess, BackupOrigin, BackupPath, NoBody, NoQuery, OpenedBackup, ops,
};
use roost_auth::NodeRef;
use roost_backup_core::{BackedUpVm, DEFINITION, KeyLabel, Manifest};
use roost_client::Client;
use roost_fleet_core::Roster;
use roost_types::{Bytes64, Sha256, UnixMillis};
use zeroize::Zeroizing;

/// A backup that the recovery key has opened on this machine.
pub struct Opened {
    pub backup: Backup,
    pub manifest: Manifest,
    pub vm: BackedUpVm,
    /// The key of the backup, which opens nothing but this VM.
    key: Zeroizing<Vec<u8>>,
    door: String,
    not_after: UnixMillis,
}

impl Opened {
    /// Believes the node only what is signed: it may be the one that somebody has broken into.
    pub async fn open(
        client: &Client,
        roster: &Roster,
        backup: &Backup,
        key: &Key,
    ) -> anyhow::Result<Self> {
        let path = BackupPath {
            node: NodeRef::Id(backup.node),
            backup: backup.id,
        };
        let sent = client.call(&ops::BACKUP_OPEN, path, NoQuery {}, NoBody);
        let OpenedBackup {
            backup: said,
            manifest,
            signature,
            key: sealed_key,
            definition,
            door,
        } = sent.await?;
        let manifest = Manifest::open(&manifest.0, &signature.0)?;
        let sent = (manifest.fleet, manifest.node, manifest.vm, manifest.backup);
        if sent != (backup.fleet, backup.made_by, backup.vm, backup.id) {
            bail!("the node sent another backup than {}", backup.id);
        }
        if said.node != backup.node || said.id != backup.id || manifest.taken_at != backup.taken_at
        {
            bail!("the selected backup changed while it was being opened");
        }
        let node = roster.node(&backup.node);
        let node = node.context("the node that has the backup is not in the fleet")?;
        let door = (door.verify(&node.sign_key))
            .context("the node did not sign to whom the key goes")?
            .into_inner();
        if door.backup != backup.id {
            bail!("the node asks for the key of another backup");
        }
        let (vm, key) = unseal(&manifest, &sealed_key.0, &definition.0, key)?;
        Ok(Self {
            backup: Backup {
                origin: BackupOrigin::of(roster, &manifest),
                taken_at: manifest.taken_at,
                how: manifest.how,
                disks: manifest
                    .disks
                    .iter()
                    .filter(|(name, _)| roost_backup_core::EfiStore::from_disk(name).is_none())
                    .map(|(name, disk)| Ok((name.parse()?, disk.size)))
                    .collect::<anyhow::Result<_>>()?,
                left_out: manifest.left_out.clone(),
                vm_name: Some(vm.name.clone()),
                project: Some(vm.project.clone()),
                ..backup.clone()
            },
            manifest,
            vm,
            key,
            door: door.recipient,
            not_after: door.not_after,
        })
    }

    /// What lets the node read the disks of this backup.
    pub fn access(&self, force: bool) -> anyhow::Result<BackupAccess> {
        if self.not_after <= crate::parse::now() {
            bail!("the request for the backup key expired; open the backup again");
        }
        if let Some(reason) = self.backup.origin.doubt().filter(|_| !force) {
            bail!("{reason}; check the maker on the recovery sheet before using --force");
        }
        let door = Recipients::parse([self.door.as_str()])?;
        Ok(BackupAccess {
            door: self.door.clone(),
            key: Bytes64(door.seal(&self.key)?),
            force,
        })
    }
}

/// What the VM was, and the key of its backup.
pub fn unseal(
    manifest: &Manifest,
    sealed_key: &[u8],
    definition: &[u8],
    key: &Key,
) -> anyhow::Result<(BackedUpVm, Zeroizing<Vec<u8>>)> {
    if Sha256::of(sealed_key) != manifest.series.digest {
        bail!("the key of the backup is not the one that was signed");
    }
    manifest.check_file(DEFINITION, definition)?;
    let secret = key.open(sealed_key).map_err(|error| match error {
        roost_age::KeyError::WrongKey => {
            anyhow::anyhow!(
                "this recovery key does not open the backup; another one was in use then"
            )
        }
        error => error.into(),
    })?;
    let own = std::str::from_utf8(&secret).context("the key of the backup is damaged")?;
    let label = KeyLabel::of_key(own)?;
    let json = Key::parse(own)?.open(definition)?;
    let vm = BackedUpVm::parse(&json)?;
    // Whoever signs a backup can put any file there, and would be sent what is in it.
    if label.series != manifest.series_dir()
        || (&label.project, &label.vm) != (&vm.project, &vm.name)
    {
        bail!(
            "the key in this backup of {}/{} is that of another VM, {}/{}; the node {} may have been \
             taken over",
            vm.project,
            vm.name,
            label.project,
            label.vm,
            manifest.node
        );
    }
    Ok((vm, secret))
}
