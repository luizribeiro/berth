//! From what somebody asked for to what the host is told.

use std::collections::{BTreeMap, BTreeSet};

use roost_api::{Problem, ProblemCode};
use roost_caps::{Cap, Granted, Rejections};
use roost_fleet_core::ImageFacts;
use roost_node_core::{HostPort, LedgerError};
use roost_ops::{Define, OwnVolume, Rendered, VmOp};
use roost_privd_proto::{PoolId, VolumeOp};
use roost_service::Backend;
use roost_spec::{
    AbiPin, CompleteSpec, Completed, CpuSpec, DiskSource, DiskSpec, FieldError, FirmwareSpec,
    ImageRef, MemorySpec, NicSpec, PortForward, ResolvedDisk, ResolvedForward, ResolvedNic,
    ResolvedVmSpec, VmSpec, code, mint,
};
use roost_store::Expect;
use roost_types::{
    Arch, DeviceSlot, Generation, GiB, GuestMetadata, ImageFormat, Millis, Name, Origins, Sha256,
    VmId, VolumeId,
};

use crate::{
    Node, internal,
    operations::no_vm,
    platform::{ForHost, IMAGE_ISOLATION_UNAVAILABLE},
    records::{
        AgentSetup, Base, Definition, DiskRow, Made, OperationRow, RunningAs, VmRow, addresses,
        needs,
    },
};

/// A volume that exists already and that a spec names.
#[derive(Clone, Copy, Debug)]
pub struct Existing {
    pub id: VolumeId,
    pub size: GiB,
    pub base: Option<Base>,
}

pub fn for_host(spec: &CompleteSpec) -> ForHost {
    ForHost {
        graceful: graceful(spec),
        cpu_weight: spec.cpu_weight(),
    }
}

pub fn graceful(spec: &CompleteSpec) -> Millis {
    Millis(u64::from(spec.graceful_timeout_seconds()) * 1_000)
}

pub fn unprocessable(path: impl Into<String>, code: &str, message: impl Into<String>) -> Problem {
    Problem::unprocessable(vec![FieldError {
        path: path.into(),
        code: code.to_owned(),
        message: message.into(),
    }])
}

/// The images that these disks start from, each once.
pub fn images(spec: &VmSpec, disks: impl Fn(&Name) -> bool) -> Vec<ImageRef> {
    let images: BTreeSet<_> = (spec.disks.iter())
        .filter(|(name, _)| disks(name))
        .filter_map(|(_, disk)| match &disk.source {
            DiskSource::Image(image) => Some(image.clone()),
            _ => None,
        })
        .collect();
    images.into_iter().collect()
}

impl Definition {
    /// What the host has to do to get from `before` to this, or to make a new VM.
    pub fn since(&self, before: Option<&Self>) -> Define {
        // Otherwise nobody knows how much of it the host has, and making it again does no harm.
        let before = before.filter(|before| before.applied);
        let known: Vec<_> = before.map_or_else(Vec::new, Self::volumes);
        let is_new = |own: &OwnVolume| !known.iter().any(|known| known.id == own.id);
        let new_disk = |name: &Name| {
            let disk = self.disks.get(name);
            // One that was restored has all of its content, and needs no image.
            disk.is_some_and(|disk| {
                is_new(&disk.own())
                    && (matches!(disk.made, Made::Materialize(_))
                        || disk.made == Made::ForTheVm && disk.base.is_some())
            })
        };
        Define {
            images: images(&self.spec, new_disk),
            volumes: self.volumes().into_iter().filter(is_new).collect(),
            autostart: self.spec.autostart(),
            ..Define::default()
        }
    }

    /// Fills in what only the images say. Fails if one of them does not fit the spec.
    fn learn(&mut self, images: &[ImageFacts], host: Arch) -> Result<(), Problem> {
        for (name, disk) in &mut self.disks {
            let Some(source) = disk.image_digest() else {
                continue;
            };
            let facts = images.iter().find(|facts| facts.digest == source);
            let Some(facts) = facts else { continue };
            if let Some(arch) = facts.arch.filter(|arch| *arch != host) {
                let message = format!("the image is for {arch}, and this host runs {host} guests");
                let field = FieldError::unsupported(format!("disks.{name}.source"), message);
                return Err(Problem::unsupported(vec![field]));
            }
            let smallest = facts.disk_size();
            let size = disk.size.unwrap_or(smallest);
            if size < smallest {
                return Err(unprocessable(
                    format!("disks.{name}.size"),
                    code::OUT_OF_RANGE,
                    format!("the image needs {smallest} GiB"),
                ));
            }
            if let Some(base) = &mut disk.base {
                base.format = Some(facts.format);
            }
            disk.size = Some(size);
        }
        Ok(())
    }

    /// What the backend gets to see. The patterns name every field, so that a new one does not compile
    /// before somebody has decided how it gets there.
    fn resolve(&self, vm: VmId, name: &Name, node: &Node) -> Result<ResolvedVmSpec, Problem> {
        let VmSpec {
            // The same as the host's: `learn` and the needs of the spec have seen to it.
            arch: _,
            // A complete spec has a value for each of these, see below.
            cpu:
                CpuSpec {
                    vcpus: _,
                    model: _,
                    nested: _,
                    // For the host, see `ForHost`.
                    weight: _,
                },
            memory: MemorySpec { mib: _ },
            nics: _,
            firmware:
                FirmwareSpec {
                    kind,
                    // Refused by `validate` so far.
                    secure_boot: _,
                },
            disks,
            // Are in the seed.
            cloud_init: _,
            agent: _,
            // The hints for whoever stops the VM.
            stop: _,
            // The host's service manager has it.
            autostart: _,
            // For roostd, which looks at them while the VM runs or before it is made.
            run_strategy: _,
            persistent: _,
            idle_timeout_seconds: _,
            keep_stopped_seconds: _,
            delete_after_seconds: _,
            ttl_seconds: _,
            on_expire: _,
            protected: _,
            placement: _,
            delegate: _,
        } = &*self.spec;
        let disks = disks.iter().map(|(name, disk)| {
            let DiskSpec {
                // In the row are the volumes that these two led to.
                source: _,
                storage: _,
                // The image may have made the disk larger.
                size: _,
                read_only,
                boot_order,
            } = disk;
            let row = self.disk(name)?;
            // Before the images are here, only the kind of the devices counts.
            let base = row
                .base
                .map(|base| (base.digest, base.format.unwrap_or(ImageFormat::Qcow2)));
            Ok(ResolvedDisk {
                slot: DeviceSlot::disk(name),
                volume: row.volume,
                format: if base.is_some() {
                    ImageFormat::Qcow2
                } else {
                    ImageFormat::Raw
                },
                base,
                size: row.size.unwrap_or(GiB(1)),
                read_only: *read_only,
                boot_order: *boot_order,
            })
        });
        let mut hosts = self.forwards.iter();
        let nics = self.spec.nics().iter().map(|(name, nic)| {
            let NicSpec {
                // There is one.
                network: _,
                // Is in the identity.
                mac: _,
                // Has a default, and is taken with it.
                reach: _,
                forwards,
            } = nic;
            let forwards = forwards.values().zip(&mut hosts);
            let forwards = forwards.map(|(forward, host)| {
                let PortForward {
                    protocol,
                    // `host` is where the ledger put these.
                    host_address: _,
                    host_port: _,
                    guest_port,
                } = forward;
                ResolvedForward {
                    protocol: *protocol,
                    host: *host,
                    guest_port: *guest_port,
                }
            });
            ResolvedNic {
                slot: DeviceSlot::nic(name),
                reach: nic.reach(),
                forwards: forwards.collect(),
            }
        });
        Ok(ResolvedVmSpec {
            vm,
            name: name.clone(),
            generation: self.launch,
            arch: node.platform.arch,
            vcpus: self.spec.vcpus(),
            cpu_model: self.spec.cpu_model().clone(),
            nested: self.spec.nested(),
            memory: self.spec.memory(),
            firmware: *kind,
            nvram: self.nvram,
            seed: self.seed,
            disks: disks.collect::<Result<_, Problem>>()?,
            nics: nics.collect(),
            has: self.has.caps.clone(),
            identity: self.identity.clone(),
        })
    }

    fn disk(&self, name: &Name) -> Result<&DiskRow, Problem> {
        let row = self.disks.get(name);
        row.ok_or_else(|| internal(format!("the disk {name} has no volume")))
    }

    /// The spec may leave the size to an image that is gone by the time the VM is copied.
    pub fn space_for_copy(&self) -> Result<BTreeMap<Name, GiB>, Problem> {
        let mut room = BTreeMap::<Name, GiB>::new();
        for (name, disk) in &self.spec.disks {
            let size = self.disk(name)?.size;
            let size = size.ok_or_else(|| internal(format!("the disk {name} has no size")))?;
            let wanted = room.entry(disk.storage.clone()).or_default();
            *wanted = wanted.saturating_add(size);
        }
        Ok(room)
    }

    /// Makes the volumes that are new, and the others as large as they have to be.
    pub fn volume_ops(&self, vm: VmId, new: &[OwnVolume]) -> Result<Vec<VolumeOp>, Problem> {
        let is_new = |id: VolumeId| new.iter().any(|own| own.id == id);
        let mut ops = Vec::new();
        if is_new(self.nvram) {
            let (id, pool) = (self.nvram, PoolId(Name::default_storage()));
            let pinned = self.abi.as_ref().and_then(|pin| pin.backend.parse().ok());
            ops.push(match (self.nvram_from, pinned) {
                (Some(from), _) => VolumeOp::Copy { from, id, vm, pool },
                (None, Some(backend)) if Backend::vz_nvram(backend) => {
                    VolumeOp::CreateVzNvram { id, vm, pool }
                }
                (None, _) => VolumeOp::CreateNvram { id, vm, pool },
            });
        }
        for (name, disk) in &self.spec.disks {
            let row = self.disk(name)?;
            let (id, pool) = (row.volume, PoolId(disk.storage.clone()));
            let grow = row.size.map(|size| VolumeOp::Grow { id, size });
            if !is_new(id) {
                ops.extend(grow);
                continue;
            }
            let size = || {
                row.size
                    .ok_or_else(|| internal(format!("the disk {name} has no size")))
            };
            ops.push(match (row.made, row.base) {
                (Made::Attached, _) => VolumeOp::Attach { id, vm },
                (Made::Materialize(base), _) => VolumeOp::Materialize {
                    id,
                    vm,
                    pool,
                    base,
                    size: size()?,
                },
                (Made::CopiedFrom(from), _) => VolumeOp::Copy { from, id, vm, pool },
                (Made::ForTheVm, Some(base)) => VolumeOp::CreateOverlay {
                    id,
                    vm,
                    pool,
                    base: base.digest,
                    size: size()?,
                },
                (Made::ForTheVm, None) => VolumeOp::CreateBlank {
                    id,
                    vm: Some(vm),
                    pool,
                    size: size()?,
                },
            });
            if matches!(row.made, Made::Attached | Made::CopiedFrom(_)) {
                // It has the size that it had elsewhere.
                ops.extend(grow);
            }
        }
        Ok(ops)
    }
}

impl Node {
    pub fn new_volume(&self) -> VolumeId {
        VolumeId::new(self.deps.clock.now(), rand::random())
    }

    /// Makes the choices that a spec leaves open, and keeps those of `before`. The ports come from
    /// the ledger later. `running` is what the VM was started with, if it is up.
    pub fn define(
        &self,
        completed: Completed,
        before: Option<&Definition>,
        running: Option<&RunningAs>,
        pins: BTreeMap<Name, Sha256>,
        volumes: &BTreeMap<Name, Existing>,
    ) -> Result<Definition, Problem> {
        let Completed { spec, origins } = completed;
        let mut disks = BTreeMap::new();
        let pin = before.and_then(|definition| definition.abi.as_ref());
        let materialize = spec.materialize_images(self.platform.offers_for(pin));
        for (name, disk) in &spec.disks {
            if let Some(row) = before.and_then(|before| before.disks.get(name)) {
                let size = match &disk.source {
                    DiskSource::Volume(volume) => {
                        let same = volumes.get(volume).filter(|same| same.id == row.volume);
                        same.map(|same| same.size)
                    }
                    _ => disk.size,
                };
                let size = row.size.max(size);
                disks.insert(
                    name.clone(),
                    DiskRow {
                        size,
                        ..row.clone()
                    },
                );
                continue;
            }
            if let Some(row) = running.and_then(|running| running.disk(name, disk)) {
                disks.insert(name.clone(), row);
                continue;
            }
            let made = DiskRow {
                volume: self.new_volume(),
                made: Made::ForTheVm,
                size: disk.size,
                base: None,
            };
            let row = match &disk.source {
                DiskSource::Blank => made,
                DiskSource::Volume(volume) => {
                    let existing = volumes
                        .get(volume)
                        .ok_or_else(|| internal(format!("nobody looked for {volume}")))?;
                    DiskRow {
                        volume: existing.id,
                        made: Made::Attached,
                        size: Some(existing.size),
                        base: existing.base,
                    }
                }
                DiskSource::Image(image) => {
                    let pin = match image {
                        ImageRef::Digest(digest) => Some(*digest),
                        ImageRef::Name(name) => pins.get(name).copied(),
                    };
                    let digest = pin.ok_or_else(|| {
                        let message = "the request does not say which content the name stands for";
                        unprocessable(format!("pins.{image}"), code::REQUIRED, message)
                    })?;
                    if !self.platform.image_isolation {
                        return Err(Problem::unsupported(vec![FieldError::unsupported(
                            format!("disks.{name}.source"),
                            IMAGE_ISOLATION_UNAVAILABLE,
                        )])
                        .with_hint(
                            "choose a node with working image isolation or use a blank volume",
                        ));
                    }
                    if materialize {
                        DiskRow {
                            made: Made::Materialize(digest),
                            ..made
                        }
                    } else {
                        let base = Some(Base {
                            digest,
                            format: None,
                        });
                        DiskRow { base, ..made }
                    }
                }
            };
            disks.insert(name.clone(), row);
        }
        // Their sources can look different: one names the volume that the other has become.
        let volumes: BTreeSet<_> = disks.values().map(|disk| disk.volume).collect();
        if volumes.len() < disks.len() {
            let message = "two disks would have the same content";
            return Err(unprocessable("disks", code::CONFLICT, message));
        }
        let mut needs = needs(&spec, &disks);
        if let Some(before) = before {
            // The guest knows nothing yet of a change that waits for a restart, or for a host that can
            // run it. One that is down may have started with its last definition otherwise, so it has
            // all of that.
            let guest = running.or(before.unchecked.as_deref());
            let guest = guest.map(|guest| (&guest.spec, &guest.has));
            let (old, has) = guest.unwrap_or((&before.spec, &before.has));
            needs.keep_all(has);
            // What the hardware of the VM lacks, it does not get by the way.
            let old = old.needs().wishes;
            needs.wishes.retain(|cap, _| !old.contains_key(cap));
        }
        let mut identity = before.map(|before| before.identity.clone());
        if let (Some(identity), Some(running)) = (&mut identity, running) {
            let is_back = |(name, disk): &(&Name, &DiskRow)| {
                (running.disks.get(*name)).is_some_and(|had| had.volume == disk.volume)
            };
            let disks = disks.iter().filter(is_back);
            let nics = spec.nics().keys().map(DeviceSlot::nic);
            for slot in disks.map(|(name, _)| DeviceSlot::disk(name)).chain(nics) {
                identity.take_back(&slot, &running.identity);
            }
        }
        let pin = before.and_then(|definition| definition.abi.as_ref());
        let mut has = match self.platform.select(&needs, pin) {
            Ok(offer) => Granted {
                caps: offer.grant(&needs),
                unknown: needs.unknown.into_keys().collect(),
            },
            // A disabled backend must not prevent its VM from being unprotected or
            // removed from autostart. Reconfiguration checks that the hardware stays put.
            Err(_) if let Some(old) = before => old.has.clone(),
            Err(rejected) => return Err(rejected.into()),
        };
        // A provisioning step cannot be a property of the virtual hardware.
        has.caps.remove(&Cap::DiskMaterialize);
        let agent = before.map_or_else(
            || self.agent_for(&spec, &origins, &has),
            |before| before.agent,
        );
        let seed = before.and_then(|before| before.seed);
        // Without either there is no seed, because a system that has run elsewhere may take one for a
        // reason to set itself up anew.
        let is_set_up = spec.cloud_init.is_some() || agent == AgentSetup::OnSeed;
        Ok(Definition {
            generation: before.map_or(Generation(1), |before| before.generation),
            launch: before.map_or(Generation(1), |before| before.launch),
            identity: mint(identity.as_ref(), &spec, &mut rand::rng()),
            has,
            nvram: before.map_or_else(|| self.new_volume(), |before| before.nvram),
            nvram_from: before.and_then(|before| before.nvram_from),
            seed: is_set_up.then(|| seed.unwrap_or_else(|| self.new_volume())),
            agent,
            disks,
            forwards: before.map_or_else(Vec::new, |before| before.forwards.clone()),
            pins,
            abi: pin.cloned(),
            unchecked: None,
            runtime: self.platform.runtime,
            applied: false,
            spec,
            origins,
        })
    }

    /// What this node does about the guest agent of a new VM.
    pub fn agent_for(&self, spec: &CompleteSpec, origins: &Origins, has: &Granted) -> AgentSetup {
        let is_default = origins.contains_key("agent.install");
        if !spec.installs_agent() {
            AgentSetup::Off
        } else if spec.cloud_init.is_none() && !spec.has_system() {
            AgentSetup::NoSystem
        } else if !has.caps.contains(&Cap::VsockChannel) {
            AgentSetup::NoChannel
        } else if self.platform.guest_agent.is_none() {
            AgentSetup::NoPackages
        } else if spec.cloud_init.is_none() && spec.has_old_system() && is_default {
            // cloud-init would give it new host keys, and write over its settings of the network.
            AgentSetup::OldSystem
        } else {
            AgentSetup::OnSeed
        }
    }

    /// What the VM needs and this host does not have.
    pub fn cannot_run(&self, definition: &Definition) -> Rejections {
        let needs = definition.needs();
        match self.platform.select(&needs, definition.abi.as_ref()) {
            Ok(offer) => offer.refuse(&needs),
            Err(rejected) => rejected,
        }
    }

    /// Whether the backend can run this on this host, and which virtual hardware the guest will see.
    /// A VM never moves to another machine type, because a guest may not boot on it.
    pub fn check_hardware(
        &self,
        vm: VmId,
        name: &Name,
        definition: &Definition,
        before: Option<&AbiPin>,
    ) -> Result<AbiPin, Problem> {
        let spec = definition.resolve(vm, name, self)?;
        let (_, pin) = self.platform.launch(
            &definition.needs(),
            definition.abi.as_ref(),
            &spec,
            for_host(&definition.spec),
        )?;
        let platform = |pin: &AbiPin| (pin.backend.clone(), pin.machine.clone(), pin.platform_rev);
        match before {
            Some(before) if platform(before) != platform(&pin) => Err(abi_changed(before, &pin)),
            _ => Ok(pin),
        }
    }

    /// Writes down what the images turned out to be, and makes the launch file and the volumes
    /// that follow from it.
    pub async fn render(
        &self,
        operation: &OperationRow,
        facts: Vec<ImageFacts>,
    ) -> Result<Rendered, Problem> {
        let op = &operation.op;
        let define = op
            .define()
            .ok_or_else(|| internal("the operation defines nothing"))?;
        let (vm, runtime) = (op.vm(), self.platform.runtime);
        let arch = self.platform.arch;
        let row = self.deps.store.write(move |tx| {
            let stored = tx.get::<VmRow>(&vm.to_string())?.ok_or_else(no_vm)?;
            let mut row = stored.record;
            row.definition.learn(&facts, arch)?;
            row.definition.runtime = runtime;
            tx.put(&row, Expect::Version(stored.version))?;
            Ok(row)
        });
        let row = row.await?;
        let now = self.deps.clock.monotonic();
        let resized = self.state().ledger.resize(&vm, &row.demand(None), now);
        resized.map_err(no_capacity)?;

        let definition = &row.definition;
        let spec = definition.resolve(vm, &row.name, self)?;
        let (launch, pin) = self.platform.launch(
            &definition.needs(),
            definition.abi.as_ref(),
            &spec,
            for_host(row.spec()),
        )?;
        if let Some(before) = definition.abi.as_ref().filter(|before| **before != pin) {
            return Err(abi_changed(before, &pin));
        }
        let mut volumes = definition.volume_ops(vm, &define.volumes)?;
        for volume in &mut volumes {
            if let VolumeOp::Materialize { base, pool, .. } = volume {
                *base = self.deps.late.storage()?.raw_image(*base, &pool.0).await?;
            }
        }
        let switching = matches!(op, VmOp::Reconfigure { .. })
            && operation
                .before
                .as_ref()
                .and_then(|before| before.definition.abi.as_ref())
                .is_some_and(|before| before.backend != pin.backend);
        if switching || matches!(op, VmOp::SnapshotRestore { .. }) {
            // The original launch must remain usable until the new one is applied.
            volumes.retain(|op| !matches!(op, VolumeOp::Grow { .. }));
        } else {
            volumes.extend(self.seed(&row).await?);
        }
        Ok(Rendered {
            volumes,
            launch: Box::new(launch),
        })
    }

    async fn seed(&self, row: &VmRow) -> Result<Option<VolumeOp>, Problem> {
        let Some(id) = row.definition.seed else {
            return Ok(None);
        };
        let cloud_init = row.spec().cloud_init.clone().unwrap_or_default();
        let agent = self.platform.guest_agent.as_deref();
        let agent = agent.filter(|_| row.definition.agent == AgentSetup::OnSeed);
        let storage = self.deps.late.storage()?;
        let iso = storage
            .build_seed(&metadata(row, row.spec()), &cloud_init, agent)
            .await?;
        Ok(Some(VolumeOp::WriteSeed {
            id,
            vm: row.id,
            pool: PoolId(Name::default_storage()),
            iso,
        }))
    }

    /// Gives every forward a port of the ledger that no other program uses. A port that somebody
    /// chose cannot be replaced.
    pub fn settle_ports(
        &self,
        vm: VmId,
        spec: &CompleteSpec,
        ports: Vec<HostPort>,
    ) -> Result<Vec<HostPort>, Problem> {
        Self::free_ports(spec, ports, |port| {
            let ledger = &mut self.state().ledger;
            self.follow_owner(ledger);
            ledger.reassign_port(&vm, port)
        })
    }

    pub fn free_ports(
        spec: &CompleteSpec,
        mut ports: Vec<HostPort>,
        mut another: impl FnMut(HostPort) -> Result<HostPort, LedgerError>,
    ) -> Result<Vec<HostPort>, Problem> {
        let first_free = first_free_port();
        for (port, (nic, name, forward)) in ports.iter_mut().zip(spec.forwards()) {
            if port.port < first_free {
                let path = format!("nics.{nic}.forwards.{name}.hostPort");
                let message = format!(
                    "{} needs privileges, which the network of a VM does not have; choose a port \
                     from {first_free} on, or lower net.ipv4.ip_unprivileged_port_start on the \
                     node",
                    port.port
                );
                return Err(unprocessable(path, code::OUT_OF_RANGE, message));
            }
            while is_taken(port) {
                if forward.host_port.is_some() {
                    let detail = format!("another program on this host uses the port {port}");
                    return Err(Problem::new(ProblemCode::Conflict, detail));
                }
                *port = another(*port).map_err(no_capacity)?;
            }
        }
        Ok(ports)
    }

    /// The definition for the next start, if the host lacks the last one or if that does not fit any
    /// more: the runtime was updated, or somebody took a port. `is_down` says that the VM holds none,
    /// and `on_host` which launch file the host could start it from.
    pub fn refreshed(
        &self,
        row: &mut VmRow,
        is_down: bool,
        on_host: Option<Generation>,
    ) -> Result<Option<Definition>, Problem> {
        let mut next = row.definition.clone();
        // Also with the same runtime: the host may have changed since the VM was made.
        let pin = self.check_hardware(row.id, &row.name, &next, next.abi.as_ref())?;
        if next.unchecked.take().is_some() {
            next.abi = Some(pin);
            next.runtime = self.platform.runtime;
        } else if next.runtime != self.platform.runtime {
            if let Some(before) = next.abi.as_ref().filter(|before| **before != pin) {
                return Err(abi_changed(before, &pin));
            }
            next.runtime = self.platform.runtime;
        }
        if is_down {
            let ports = self.settle_ports(row.id, &next.spec, row.definition.ports())?;
            next.forwards = addresses(&ports);
        }
        if !row.misses_launch(on_host) && next.applied && next == row.definition {
            return Ok(None);
        }
        next.launch = row.next_launch();
        next.applied = false;
        Ok(Some(next))
    }
}

pub fn no_capacity(error: LedgerError) -> Problem {
    let code = match error {
        LedgerError::PortTaken(_) => ProblemCode::Conflict,
        _ => ProblemCode::NoCapacity,
    };
    let problem = Problem::new(code, error.to_string());
    match error {
        LedgerError::ProjectLimit(fields) => Problem { fields, ..problem },
        _ => problem,
    }
}

/// What a guest with that spec may know about itself.
pub fn metadata(row: &VmRow, spec: &VmSpec) -> GuestMetadata {
    let cloud_init = spec.cloud_init.clone().unwrap_or_default();
    GuestMetadata {
        vm: row.id,
        name: row.name.clone(),
        // Without one, the name of the VM counts only for an image that does not name itself.
        hostname: cloud_init.hostname,
        ssh_authorized_keys: cloud_init.ssh_authorized_keys,
        user: cloud_init.user,
    }
}

fn abi_changed(before: &AbiPin, now: &AbiPin) -> Problem {
    let detail = format!(
        "the VM was made for {} {} revision {}, and this version of roost would give it other \
         virtual hardware ({} revision {})",
        before.backend, before.machine, before.platform_rev, now.machine, now.platform_rev
    );
    Problem::new(ProblemCode::AbiChanged, detail)
}

/// From here on, a port needs no privileges.
fn first_free_port() -> u16 {
    /// Of every kernel that nobody changed.
    const USUAL: u16 = 1024;
    let text = std::fs::read_to_string("/proc/sys/net/ipv4/ip_unprivileged_port_start");
    let first = text.ok().and_then(|text| text.trim().parse::<u32>().ok());
    // It can be one more than the last port.
    first.map_or(USUAL, |first| first.try_into().unwrap_or(u16::MAX))
}

/// Only another program can hold a port that the ledger gives out: VMs that are down hold none.
fn is_taken(port: &HostPort) -> bool {
    use std::net::{SocketAddrV4, TcpListener, UdpSocket};
    let address = SocketAddrV4::new(port.address, port.port);
    let bound = match port.protocol {
        roost_types::Protocol::Tcp => TcpListener::bind(address).map(drop),
        roost_types::Protocol::Udp => UdpSocket::bind(address).map(drop),
    };
    // Any other error is for the VM to run into, because it may have rights that roostd lacks.
    bound.is_err_and(|error| error.kind() == std::io::ErrorKind::AddrInUse)
}
