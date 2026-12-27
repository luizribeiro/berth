use std::collections::BTreeSet;

use roost_api::{Problem, ProblemCode};
use roost_fleet_core::ImageFacts;
use roost_ops::OwnVolume;
use roost_service::{ImageSource, KeptVolume};
use roost_spec::{DiskSource, ImageRef, mint_with_cards};
use roost_store::{Expect, StoreError, Tx};
use roost_types::{VmId, VolumeId};

use crate::{
    Node, internal,
    records::{Definition, DiskRow, Made, Ran, VmRow},
};

impl Node {
    pub fn keep_volumes(&self, tx: &mut Tx<'_>, kept: &[KeptVolume]) -> Result<(), StoreError> {
        for volume in kept {
            self.deps.late.storage()?.keep_volume(tx, volume.clone())?;
        }
        Ok(())
    }

    /// Makes volumes out of the disks that a deletion keeps, before it stops the VM.
    pub(super) async fn keep_disks(&self, vm: VmId, volumes: &[OwnVolume]) -> Result<(), Problem> {
        let row = match self.row(vm).await {
            Ok(stored) => stored.record,
            // The deletion got that far before a crash.
            Err(problem) if problem.code == ProblemCode::NotFound => return Ok(()),
            Err(problem) => return Err(problem),
        };
        let kept: BTreeSet<_> = (volumes.iter())
            .filter(|volume| volume.keep)
            .map(|volume| volume.id)
            .collect();
        let ran = row.has_run();
        let becomes_volume =
            |disk: &DiskRow| disk.made != Made::Attached && kept.contains(&disk.volume);
        let disks = row.definition.disks.iter();
        for (name, _) in disks.filter(|(_, disk)| becomes_volume(disk)) {
            let volume = row.as_volume(name).ok_or_else(|| {
                let detail = format!("the disk {name} was never made, so it cannot be kept");
                Problem::new(ProblemCode::Conflict, detail)
            })?;
            self.hand_over(vm, volume).await?;
        }
        if let Some(ran) = &ran
            && let Some(system) = ran.system.filter(|system| kept.contains(system))
        {
            self.remember(system, ran, true).await?;
        }
        Ok(())
    }

    /// Lets the next VM that boots from the volume have the network cards that the system on it knows.
    pub async fn remember(
        &self,
        volume: VolumeId,
        ran: &Ran,
        for_deletion: bool,
    ) -> Result<(), Problem> {
        let (storage, identity) = (self.deps.late.storage()?, ran.identity.clone());
        if !ran.knows_cards && storage.remembered(volume).await?.is_some() {
            return Ok(());
        }
        let written = self.deps.store.write(move |tx| {
            if for_deletion {
                tx.use_reserve();
            }
            storage.remember(tx, volume, identity)
        });
        Ok(written.await?)
    }

    /// Gives the VM the network cards that its system knows from another one. `row` is the VM as it
    /// was, if there was one.
    pub async fn keep_cards(
        &self,
        row: Option<&VmRow>,
        new: &mut Definition,
    ) -> Result<(), Problem> {
        let Some(system) = new.system() else {
            return Ok(());
        };
        let has_cards = row.is_some_and(|row| !row.definition.identity.macs.is_empty());
        let before = row.and_then(|row| row.definition.system());
        let ran = row.and_then(VmRow::has_run);
        // Nobody else remembers what the system on a disk of its own knows, and the VM may boot from
        // that again. One that the VM had lost comes back as a volume, which remembers it.
        let stayed = |own: &VolumeId| {
            new.has_volume(own) && row.is_some_and(|row| row.definition.has_volume(own))
        };
        let own = (ran.iter().flat_map(|ran| &ran.own_systems))
            .filter(|(own, _)| stayed(own))
            .max_by_key(|(own, _)| **own == system.volume);
        let former = if system.made != Made::Attached || own.is_some() {
            own.filter(|_| !has_cards).map(|(_, known)| known.clone())
        } else {
            let is_stranger = (ran.as_ref())
                .is_some_and(|ran| ran.system == Some(system.volume) && !ran.knows_cards);
            let is_same = before.is_some_and(|before| before.volume == system.volume);
            if has_cards && is_same && !is_stranger {
                return Ok(());
            }
            self.deps.late.storage()?.remembered(system.volume).await?
        };
        if let Some(former) = former {
            new.identity = mint_with_cards(&former, &new.identity, &new.spec, &mut rand::rng());
        }
        Ok(())
    }

    /// From now on no deletion may remove the disk, however this one ends.
    async fn hand_over(&self, vm: VmId, volume: KeptVolume) -> Result<(), Problem> {
        let storage = self.deps.late.storage()?;
        let write = self.deps.store.write(move |tx| {
            tx.use_reserve();
            let stored = tx.get::<VmRow>(&vm.to_string())?.ok_or(StoreError::Stale)?;
            let mut row = stored.record;
            row.definition.hand_over(&[volume.id]);
            storage.keep_volume(tx, volume)?;
            tx.put(&row, Expect::Version(stored.version))
        });
        write.await?;
        Ok(())
    }

    /// Gets an image, if necessary from the node that asked for the VM.
    pub(super) async fn ensure_image(
        &self,
        vm: VmId,
        image: &ImageRef,
    ) -> Result<ImageFacts, Problem> {
        let row = self.row(vm).await?.record;
        let pin = row.definition.pin(image).ok_or_else(|| {
            let detail = format!("the request does not say which content {image} stands for");
            Problem::new(ProblemCode::PinMismatch, detail)
        })?;
        let source = row
            .entry_node()
            .filter(|node| *node != self.deps.node.id)
            .map(ImageSource::Node);
        // Each pool has images of its own.
        let pools: BTreeSet<_> = (row.spec().disks.values())
            .filter(|disk| disk.source == DiskSource::Image(image.clone()))
            .map(|disk| &disk.storage)
            .collect();
        let storage = self.deps.late.storage()?;
        let mut found = None;
        for pool in pools {
            let facts = storage.ensure_image(image, pin, pool, source.as_slice());
            found = Some(facts.await?);
        }
        let facts = found.ok_or_else(|| internal("no disk needs the image"))?;
        if facts.digest != pin {
            let detail = format!("{image} is not the image that the request was made for");
            return Err(Problem::new(ProblemCode::PinMismatch, detail));
        }
        Ok(facts)
    }
}
