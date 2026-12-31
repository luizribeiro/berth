use std::{collections::BTreeMap, net::SocketAddrV4};

use roost_api::{
    Condition, DesiredPower, LockInfo, OpKind, OpState, Operation, Problem, ProblemCode,
    StopReason, StopRecord,
};
use roost_auth::{OwnerChain, RequestTarget, Signed, Target};
use roost_caps::{Cap, Granted, Needs};
use roost_fleet_core::{CallerEvidence, Capacity, VmRecord, requirements};
use roost_node_core::{Demand, ForwardName, Holding, HostPort, PortDemand, StoppedCounter};
use roost_ops::{Define, OwnVolume, StepRecord, StepState, VmOp, may_have_worked};
use roost_privd_proto::UnitState;
use roost_service::{KeptVolume, VolumeBase};
use roost_spec::{
    AbiPin, CompleteSpec, Completed, DiskSource, DiskSpec, GuestIdentity, ImageRef, Lifetime,
    PortForward, Share, built_in, spec_hash,
};
use roost_store::{Record, Tx};
use roost_types::{
    Autostart, Blake3, Generation, GiB, HowTaken, ImageFormat, Incarnation, Labels, LoginName,
    Manager, MiB, Millis, Name, NodeId, OperationId, Origins, RuntimeId, Sha256, UniqueName,
    UnixMillis, VmId, VolumeId, time_text,
};
use serde::{Deserialize, Serialize};

use crate::{
    limits::{PartOf, share_of},
    operations::Change,
    origin,
};

/// For a VM that a grant allowed, once its time is over.
const LAST_CHANCE: Millis = Millis(60_000);
/// In seconds. A VM that goes sooner than that leaves nobody who has just changed it the time to think
/// again.
const TIME_TO_THINK: u64 = 3_600;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VmRow {
    pub id: VmId,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub snapshots: BTreeMap<Name, crate::snapshots::Snapshot>,
    pub name: Name,
    pub project: UniqueName,
    pub labels: Labels,
    /// Who may change the VM without being asked twice, such as `nix`.
    pub manager: Option<Manager>,
    pub definition: Definition,
    /// The highest number that a launch file of the VM may have, also one that failed half-way.
    #[serde(default)]
    pub launches: u64,
    /// What the VM runs with, while that is not its definition.
    pub running: Option<RunningAs>,
    pub desired_power: DesiredPower,
    pub created_at: UnixMillis,
    pub chain: OwnerChain,
    /// What other nodes and clients may see as proof that the VM is here.
    pub signed: Signed<VmRecord>,
    /// Who asked for the VM, and the digest of the request.
    pub asked_by: String,
    pub body: Blake3,
    /// Of this VM alone, and never leaves the node.
    pub digest_key: [u8; 32],
    /// Absent for a clone, which only its own node decides about.
    pub evidence: Option<CallerEvidence>,
    /// Volumes that the definition does not have any more and that hold nothing of the guest: seeds,
    /// and disks that it has never seen. They go with the VM.
    pub unused: Vec<OwnVolume>,
    /// Volumes to give up as soon as the VM is down: of others, or never used.
    pub drop: Vec<OwnVolume>,
    /// The latest start that this node saw.
    pub last_run: Option<Incarnation>,
    /// What the guest had in that run.
    #[serde(default)]
    pub ran: Option<Ran>,
    pub last_stop: Option<StopRecord>,
    /// The run that ended or is to end because nobody used the VM. The guest was asked to shut down,
    /// and says in its own time whether it does. Whoever wants the VM to run takes this away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idled: Option<Incarnation>,
    #[serde(default)]
    pub inherited: Option<Inherited>,
    /// Whether an agent answered in an earlier run. Not known before one took long enough to tell.
    pub had_agent: Option<bool>,
    /// Who logs in according to the agent that answered last, for as long as the next one starts.
    pub agent_user: Option<LoginName>,
    /// Whether others may have the CPUs and the memory of the definition, so that the VM has to claim
    /// them before it starts with it: it was down after its time was over or because nobody used it,
    /// or a change that failed put back a definition that needs more. Written down, or a clock that
    /// is set back would let two VMs run with the same memory.
    pub must_claim: bool,
    /// Why the last operation failed.
    pub failure: Option<Condition>,
    pub lock: Option<LockInfo>,
}

/// How the disks were left that a VM got from a backup or from another VM. Its own runs say nothing
/// about them until there is a later one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Inherited {
    pub how: HowTaken,
    /// The latest run before the VM had them.
    pub after: Option<Incarnation>,
}

/// What everybody who may read a VM gets in place of its user data, which often is a short password.
pub fn user_data_digest(key: &[u8; 32], spec: &CompleteSpec) -> Option<Blake3> {
    let data = spec.cloud_init.as_ref()?.user_data.as_ref()?;
    Some(Blake3::keyed(key, data.as_bytes()))
}

/// The digest of a spec for the record of its VM.
pub fn recorded_hash(key: &[u8; 32], spec: &CompleteSpec) -> Blake3 {
    let mut spec = spec.clone();
    let digest = user_data_digest(key, &spec);
    if let Some(cloud_init) = spec.cloud_init_mut() {
        cloud_init.user_data = digest.map(|digest| digest.to_string());
    }
    spec_hash(&spec)
}

/// What a VM is from its next start on. A change that fails puts the earlier one back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Definition {
    /// Rises with every change of the spec.
    pub generation: Generation,
    /// Which launch file of the host this is. It also rises when only the runtime or a port changes,
    /// and no number is used twice, because an attempt that failed may have reached the host.
    pub launch: Generation,
    pub spec: CompleteSpec,
    /// Where the values of the spec came from that nobody chose for this VM.
    pub origins: Origins,
    pub identity: GuestIdentity,
    /// What the VM has of its backend, also what it only wished for. It never loses any of it without
    /// a refusal, even if a later release makes a wish of what is a need today.
    pub has: Granted,
    pub nvram: VolumeId,
    /// The volume that the NVRAM of a clone was copied from.
    pub nvram_from: Option<VolumeId>,
    pub seed: Option<VolumeId>,
    pub agent: AgentSetup,
    pub disks: BTreeMap<Name, DiskRow>,
    /// Where the forwards of the spec listen, in its order.
    pub forwards: Vec<SocketAddrV4>,
    /// The content of every image that the spec names.
    pub pins: BTreeMap<Name, Sha256>,
    /// The virtual hardware that the guest sees.
    pub abi: Option<AbiPin>,
    /// The last definition that a guest may have seen, while this one waits for a host that can run
    /// the VM. [`Self::abi`] is still the one of that.
    pub unchecked: Option<Box<RunningAs>>,
    pub runtime: RuntimeId,
    /// Whether the host has it for sure.
    pub applied: bool,
}

/// What was done about the guest agent when the VM was made. That is never made up for, because
/// cloud-init sets a guest up again that finds its disk later.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentSetup {
    /// It is on the seed, and the guest installs it from there.
    OnSeed,
    /// Nobody wanted it.
    Off,
    /// There may be only an installer to boot from, and that gets no seed that nobody asked for.
    NoSystem,
    /// The system may have run before, and nobody asked for it to be set up as a new one.
    OldSystem,
    /// The backend has no way to talk to it.
    NoChannel,
    /// This node had none to give.
    NoPackages,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskRow {
    pub volume: VolumeId,
    pub made: Made,
    /// Not known until the image is here, if the spec does not say it.
    pub size: Option<GiB>,
    pub base: Option<Base>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Made {
    ForTheVm,
    /// Only until the first launch definition is applied. A retry must use the same source.
    Materialize(Sha256),
    /// It existed before, and outlives the VM.
    Attached,
    CopiedFrom(VolumeId),
}

/// The image under a disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Base {
    pub digest: Sha256,
    /// Not known until the image is here.
    pub format: Option<ImageFormat>,
}

/// What a system knows of the VM that it ran in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ran {
    /// The volume that the VM booted from, as long as the VM has it.
    pub system: Option<VolumeId>,
    /// Whether the system on it knows the network cards of the VM since.
    pub knows_cards: bool,
    /// Disks of the VM's own from which it has booted, also in earlier runs, and what the system on
    /// each knows.
    pub own_systems: BTreeMap<VolumeId, GuestIdentity>,
    pub identity: GuestIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningAs {
    pub generation: Generation,
    pub launch: Generation,
    pub spec: CompleteSpec,
    pub has: Granted,
    pub disks: BTreeMap<Name, DiskRow>,
    pub identity: GuestIdentity,
}

impl RunningAs {
    pub fn of(definition: &Definition) -> Self {
        Self {
            generation: definition.generation,
            launch: definition.launch,
            spec: definition.spec.clone(),
            has: definition.has.clone(),
            disks: definition.disks.clone(),
            identity: definition.identity.clone(),
        }
    }

    pub fn has_disk(&self, disk: &DiskRow) -> bool {
        self.disks.values().any(|had| had.volume == disk.volume)
    }

    /// The disk that the guest still has, if it is the one that `spec` describes, or that one made
    /// larger. One that comes back before the VM has restarted is the same as before, and has become a
    /// volume by then.
    pub fn disk(&self, name: &Name, spec: &DiskSpec) -> Option<DiskRow> {
        let (had, row) = (self.spec.disks.get(name)?, self.disks.get(name)?);
        let is_larger = spec.size.is_some() && row.size.is_some() && spec.size >= row.size;
        let is_same = (&had.source, &had.storage) == (&spec.source, &spec.storage)
            && (spec.size == had.size || is_larger)
            && !matches!(spec.source, DiskSource::Volume(_));
        is_same.then(|| DiskRow {
            made: Made::Attached,
            size: row.size.max(spec.size),
            ..row.clone()
        })
    }
}

impl DiskRow {
    pub fn image_digest(&self) -> Option<Sha256> {
        match self.made {
            Made::Materialize(digest) => Some(digest),
            _ => self.base.map(|base| base.digest),
        }
    }

    pub fn own(&self) -> OwnVolume {
        OwnVolume {
            id: self.volume,
            keep: self.made == Made::Attached,
        }
    }
}

/// The disks that became larger, and how large they are now. The spec does not say it of a volume.
pub fn grown(from: &BTreeMap<Name, DiskRow>, to: &BTreeMap<Name, DiskRow>) -> BTreeMap<Name, GiB> {
    let grown = to.iter().filter_map(|(name, now)| {
        let before = from
            .get(name)
            .filter(|before| before.volume == now.volume)?;
        let size = now
            .size
            .filter(|size| before.size.is_some_and(|before| *size > before))?;
        Some((name.clone(), size))
    });
    grown.collect()
}

/// What a VM with this spec on these volumes asks for. Only the node that has a volume knows that it
/// lies on an image.
pub fn needs(spec: &CompleteSpec, disks: &BTreeMap<Name, DiskRow>) -> Needs {
    let mut needs = spec.needs_with_volumes();
    for (name, row) in disks {
        if matches!(row.made, Made::Materialize(_)) {
            needs.ask(Cap::DiskMaterialize, format!("disks.{name}.source"));
        }
        if row.base.is_some() {
            needs.ask(Cap::DiskOverlay, format!("disks.{name}.source"));
        }
    }
    needs
}

impl Definition {
    /// What the spec asks for, and what the VM has already.
    pub fn needs(&self) -> Needs {
        let mut needs = needs(&self.spec, &self.disks);
        needs.keep_all(&self.has);
        needs
    }

    pub fn completed(&self) -> Completed {
        Completed {
            spec: self.spec.clone(),
            origins: self.origins.clone(),
        }
    }

    /// The host makes a new disk with the definition, which waits if the host cannot run the VM.
    fn was_made(&self, disk: &DiskRow) -> bool {
        let unchecked = self.unchecked.as_deref();
        unchecked.is_none_or(|seen| seen.has_disk(disk))
    }

    /// These disks are volumes of their own now, which the VM may use and not delete.
    pub fn hand_over(&mut self, volumes: &[VolumeId]) {
        for disk in self.disks.values_mut() {
            if volumes.contains(&disk.volume) {
                disk.made = Made::Attached;
            }
        }
    }

    pub fn pin(&self, image: &ImageRef) -> Option<Sha256> {
        match image {
            ImageRef::Name(name) => self.pins.get(name).copied(),
            ImageRef::Digest(digest) => Some(*digest),
        }
    }

    /// The disk with the system of the VM.
    pub fn system(&self) -> Option<&DiskRow> {
        self.disks.get(self.identity.system_disk(&self.spec)?)
    }

    fn when_run(&self, earlier: Option<&Ran>) -> Ran {
        let mut own_systems = earlier.map_or_else(BTreeMap::new, |ran| ran.own_systems.clone());
        own_systems.retain(|volume, _| self.has_volume(volume));
        let (disk, has_cards) = (self.system(), !self.identity.macs.is_empty());
        let system = disk.map(|disk| disk.volume);
        let is_own = disk.is_some_and(|disk| {
            disk.made != Made::Attached || own_systems.contains_key(&disk.volume)
        });
        if let Some(own) = system.filter(|_| is_own) {
            let known = own_systems
                .entry(own)
                .or_insert_with(|| self.identity.clone());
            // A system does not forget its cards in a run without any.
            if has_cards {
                known.clone_from(&self.identity);
            }
        }
        // The VM keeps the cards that a system of its own knows, and only cloud-init tells another
        // one about them, also once the VM has lost its own.
        let was_told = earlier.is_none_or(|ran| {
            ran.knows_cards || ran.system != system || ran.identity.macs != self.identity.macs
        });
        let is_told = is_own || self.seed.is_some() || (own_systems.is_empty() && was_told);
        let knows_cards = is_told && has_cards;
        Ran {
            system,
            knows_cards,
            own_systems,
            identity: self.identity.clone(),
        }
    }

    pub fn has_volume(&self, volume: &VolumeId) -> bool {
        self.disks.values().any(|disk| disk.volume == *volume)
    }

    /// Every volume that it uses.
    pub fn volumes(&self) -> Vec<OwnVolume> {
        let nvram =
            (self.spec.firmware.kind == roost_spec::FirmwareKind::Uefi).then_some(self.nvram);
        let made = [nvram, self.seed].into_iter().flatten();
        made.map(|id| OwnVolume { id, keep: false })
            .chain(self.disks.values().map(DiskRow::own))
            .collect()
    }

    /// The volumes with a record of their own and how large they are, once the host has made them so.
    pub fn attached(&self) -> impl Iterator<Item = (VolumeId, GiB)> {
        let disks = self.disks.values().filter(|_| self.applied);
        let attached = disks.filter(|disk| disk.made == Made::Attached);
        attached.filter_map(|disk| Some((disk.volume, disk.size?)))
    }

    pub fn ports(&self) -> Vec<HostPort> {
        self.forwarded().map(|(_, _, port)| port).collect()
    }

    fn chosen_ports(&self) -> Vec<(ForwardName, HostPort)> {
        let chosen = (self.forwarded()).filter(|(_, forward, _)| forward.host_port.is_none());
        chosen.map(|(name, _, port)| (name, port)).collect()
    }

    fn forwarded(&self) -> impl Iterator<Item = (ForwardName, &PortForward, HostPort)> {
        let ports = self.spec.forwards().zip(&self.forwards);
        ports.map(|((nic, name, forward), host)| {
            let port = HostPort {
                protocol: forward.protocol,
                address: *host.ip(),
                port: host.port(),
            };
            ((nic.clone(), name.clone()), forward, port)
        })
    }
}

impl Record for VmRow {
    const KIND: &'static str = "vm";
    const SCHEMA: u16 = 10;

    fn key(&self) -> String {
        self.id.to_string()
    }
}

impl VmRow {
    pub fn spec(&self) -> &CompleteSpec {
        &self.definition.spec
    }

    /// Everything on this node that belongs to the VM.
    pub fn volumes(&self) -> Vec<OwnVolume> {
        let mut volumes = self.definition.volumes();
        let known: Vec<_> = volumes.iter().map(|own| own.id).collect();
        let unused = self.unused.iter().chain(&self.drop);
        volumes.extend(unused.filter(|own| !known.contains(&own.id)));
        volumes
    }

    /// The disk as a volume of its own. `None` if it is one, or was never made.
    pub fn as_volume(&self, name: &Name) -> Option<KeptVolume> {
        let disk = self.definition.disks.get(name)?;
        if disk.made == Made::Attached || !self.definition.was_made(disk) {
            return None;
        }
        self.kept_volume(name, disk, &self.spec().disks.get(name)?.storage)
            .ok()
    }

    pub fn next_launch(&mut self) -> Generation {
        self.launches = self.launches.max(self.definition.launch.0) + 1;
        Generation(self.launches)
    }

    /// Prepares a start with another definition, or with one that no longer names what the VM has to
    /// give back. `is_down` says whether the VM is down for it.
    pub fn start_with(
        &mut self,
        next: Option<Definition>,
        is_down: bool,
    ) -> (Option<Define>, Option<Before>) {
        let drop = if is_down { self.to_drop() } else { Vec::new() };
        let before = Before::of(self);
        if let Some(next) = next {
            self.definition = next;
        } else if !drop.is_empty() {
            // The launch file in use may name them, so the host needs another one first.
            self.definition.launch = self.next_launch();
            self.definition.applied = false;
        } else {
            return (None, None);
        }
        let define = Define {
            undo: before.definition.applied,
            drop,
            ..self.definition.since(Some(&before.definition))
        };
        (Some(define), Some(before))
    }

    /// Takes a definition with other disks. The present ones go with the VM until somebody else has
    /// them.
    pub fn replace_disks(&mut self, mut next: Definition) {
        next.launch = self.next_launch();
        next.applied = false;
        // Another system may have it, or not.
        self.had_agent = None;
        let before = std::mem::replace(&mut self.definition, next);
        let used = self.definition.volumes();
        for own in before.volumes() {
            if used.iter().any(|used| used.id == own.id) {
                continue;
            }
            let is_disk = before.disks.values().any(|disk| disk.volume == own.id);
            let list = if is_disk {
                &mut self.unused
            } else {
                &mut self.drop
            };
            list.push(own);
        }
    }

    /// One of its disks, as a volume that stays when the VM goes.
    pub fn kept_volume(
        &self,
        name: &Name,
        disk: &DiskRow,
        storage: &Name,
    ) -> Result<KeptVolume, Problem> {
        let unmade = || {
            let detail = format!("the disk {name} was never made, so it cannot be kept");
            Problem::new(ProblemCode::Conflict, detail)
        };
        let base = disk.base.map(|base| {
            let (digest, format) = (base.digest, base.format.ok_or_else(unmade)?);
            Ok::<_, Problem>(VolumeBase { digest, format })
        });
        let own_name = format!("{}-{name}", self.name).parse();
        let known = self.has_run().map(|mut ran| {
            let own = ran.own_systems.remove(&disk.volume);
            // Where one disk has no system, the machine goes on to the next.
            own.unwrap_or(ran.identity)
        });
        Ok(KeptVolume {
            id: disk.volume,
            vm: self.id,
            project: self.project.clone(),
            name: own_name.unwrap_or_else(|_| name.clone()),
            storage: storage.clone(),
            size: disk.size.ok_or_else(unmade)?,
            base: base.transpose()?,
            identity: known,
            chain: self.chain.clone(),
        })
    }

    /// Whether the host lost the launch file that it had for sure. `on_host` is what it has now.
    pub fn misses_launch(&mut self, on_host: Option<Generation>) -> bool {
        let newest = on_host.map_or(0, |launch| launch.0);
        self.launches = self.launches.max(newest);
        self.definition.applied && on_host != Some(self.definition.launch)
    }

    /// What the host may remove or detach once the VM is down: nothing that the VM still uses.
    pub fn to_drop(&self) -> Vec<OwnVolume> {
        let used = self.definition.volumes();
        let is_used = |own: &OwnVolume| used.iter().any(|used| used.id == own.id);
        let drop = self.drop.iter().filter(|own| !is_used(own));
        drop.copied().collect()
    }

    pub fn is_named(&self, project: &UniqueName, name: &Name) -> bool {
        (&self.project, &self.name) == (project, name)
    }

    /// What the guest was started with, if this node knows.
    pub fn running_as(&self, unit: &UnitState) -> Option<RunningAs> {
        let earlier = self.running.as_ref();
        let earlier = earlier.filter(|earlier| earlier.launch == unit.generation);
        let is_this = self.definition.launch == unit.generation;
        (earlier.cloned()).or_else(|| is_this.then(|| RunningAs::of(&self.definition)))
    }

    /// Whether the guest has a network card, or may have one for all that this node knows.
    pub fn may_have_card(&self, unit: &UnitState) -> bool {
        let earlier = self.running.as_ref();
        let earlier = earlier.filter(|earlier| earlier.launch == unit.generation);
        let is_this = self.definition.launch == unit.generation;
        let spec = earlier.map(|earlier| &earlier.spec);
        let spec = spec.or_else(|| is_this.then(|| self.spec()));
        spec.is_none_or(|spec| !spec.nics().is_empty())
    }

    /// Notes which run of the VM is up. What an earlier definition needed is over with its run.
    pub fn follow(&mut self, up: Option<&UnitState>) {
        let earlier = self.running.take();
        self.running =
            earlier.filter(|earlier| up.is_some_and(|unit| unit.generation == earlier.launch));
        self.last_run = up.and_then(|unit| unit.incarnation).or(self.last_run);
        if up.is_some_and(|unit| unit.generation == self.definition.launch) {
            self.note_ran();
        }
        // The host may have started it by itself.
        self.must_claim &= up.is_none() || self.running.is_some();
    }

    /// Notes a run that is over. The host may have begun it while nobody looked.
    pub fn follow_past(&mut self, run: Incarnation) {
        if self.last_run != Some(run) && self.definition.applied {
            self.note_ran();
        }
        self.last_run = Some(run);
    }

    /// What the guest had in the latest run, also if an earlier roostd saw that and did not note it.
    pub fn has_run(&self) -> Option<Ran> {
        let was_seen = self.last_run.is_some() && self.definition.applied;
        let unnoted = || was_seen.then(|| self.definition.when_run(None));
        self.ran.clone().or_else(unnoted)
    }

    /// Notes that the guest has seen what the definition says.
    fn note_ran(&mut self) {
        self.ran = Some(self.definition.when_run(self.ran.as_ref()));
    }

    /// Whether the end of the latest run that this node saw is written down. One that has moved here
    /// has had no run on this node.
    pub fn knows_last_stop(&self) -> bool {
        let stopped = self.last_stop.as_ref().map(|stop| stop.incarnation);
        self.running.is_none() && self.last_run.is_none_or(|run| stopped == Some(run))
    }

    /// Somebody stops the VM once more that went down because nobody used it. Whoever starts such a VM
    /// again when it is needed goes by the reason.
    pub fn is_to_stay_down(&mut self) {
        let run = self.last_run;
        let is_idle = |stop: &&mut StopRecord| {
            // One that has moved here has had no run on this node.
            let is_last = run.is_none_or(|run| run == stop.incarnation);
            stop.reason == StopReason::Idle && is_last
        };
        if let Some(stop) = self.last_stop.as_mut().filter(is_idle) {
            stop.reason = StopReason::Requested;
            stop.detail = "nobody used the VM, and then somebody stopped it".into();
        }
    }

    /// Makes the record agree with what an operation left on the host.
    pub fn settle(&mut self, done: &OperationRow) {
        // A deletion that got no further than the volumes did nothing to the VM.
        if done.op.kind() == OpKind::Delete && done.reached("stop", &StepState::Intent) {
            self.desired_power = DesiredPower::Stopped;
        }
        match &done.op {
            VmOp::StopIdle { before, again, .. } if !may_have_worked(VmOp::ASK, &done.journal) => {
                self.desired_power = *before;
                self.idled = self.idled.filter(|_| *again);
            }
            VmOp::SnapshotCreate { name, .. } => {
                if done.operation.state == OpState::Succeeded {
                    if let Some(snapshot) = self.snapshots.get_mut(name) {
                        snapshot.info.ready = true;
                    }
                } else if done.volumes_are_undone() {
                    self.snapshots.remove(name);
                }
            }
            VmOp::SnapshotDelete { name, .. } if done.operation.state == OpState::Succeeded => {
                self.snapshots.remove(name);
            }
            VmOp::SnapshotRestore { .. } if done.is_done("apply") => {
                self.had_agent = None;
                self.agent_user = None;
            }
            _ => {}
        }
        let before = done.before.as_ref();
        let Some(define) = done.op.define() else {
            if let (VmOp::Autostart { .. }, Some(before)) = (&done.op, before)
                && !may_have_worked(VmOp::AUTOSTART, &done.journal)
            {
                self.go_back_to(before);
            }
            return;
        };
        match before.filter(|_| !may_have_worked("apply", &done.journal)) {
            Some(before) => {
                self.go_back_to(before);
                if !done.volumes_are_undone() {
                    self.drop.extend(&define.volumes);
                }
                // The operation lists every volume as new if nobody knew what the host had.
                self.drop = self.to_drop();
            }
            None => {
                self.definition.applied = done.reached("apply", &StepState::Done);
                if self.definition.applied {
                    for disk in self.definition.disks.values_mut() {
                        if matches!(disk.made, Made::Materialize(_)) {
                            disk.made = Made::ForTheVm;
                        }
                    }
                }
                if let (VmOp::Restore { .. } | VmOp::SnapshotRestore { .. }, Some(inherited)) =
                    (&done.op, &mut self.inherited)
                {
                    // That there was a later run may have come to light since the restore began.
                    inherited.after = self.last_run;
                }
            }
        }
        if done.reached("drop", &StepState::Done) {
            self.drop.retain(|own| !define.drop.contains(own));
        }
    }

    fn go_back_to(&mut self, before: &Before) {
        self.definition = before.definition.clone();
        self.signed = before.signed.clone();
        self.inherited = before.inherited;
        // The definition has them again.
        let used = self.definition.volumes();
        let is_free = |own: &OwnVolume| !used.iter().any(|used| used.id == own.id);
        self.unused.retain(is_free);
        self.drop.retain(is_free);
    }

    /// How the host starts the VM when it boots, which it does without asking roostd. It has no
    /// definition that roostd did not bring to it, and does not know who has the memory of the VM. In
    /// both cases roostd starts the VM.
    pub fn starts_with_host(&self) -> Option<Autostart> {
        let autostart = self.spec().autostart();
        autostart.filter(|_| self.definition.applied && !self.must_claim)
    }

    fn holding(&self) -> Holding {
        Holding {
            origin: origin(&self.asked_by, &self.body),
            capacity: self.capacity(),
            ports: self.definition.ports(),
            chosen: self.definition.chosen_ports(),
            project: self.project.name.clone(),
            share: self.share(),
        }
    }

    /// A running VM has what it was started with until it stops.
    pub fn capacity(&self) -> Capacity {
        let mut next = capacity(&self.definition.spec, &self.definition.disks);
        if self.must_claim {
            (next.vcpus, next.memory) = (0, MiB(0));
        }
        let snapshots = self
            .snapshots
            .values()
            .map(|snapshot| snapshot.default_pool);
        let snapshots = snapshots.fold(GiB(0), GiB::saturating_add);
        let Some(running) = &self.running else {
            next.disk = next.disk.saturating_add(snapshots);
            return next;
        };
        let has = capacity(&running.spec, &running.disks);
        Capacity {
            vcpus: next.vcpus.max(has.vcpus),
            memory: next.memory.max(has.memory),
            disk: next.disk.max(has.disk).saturating_add(snapshots),
        }
    }

    fn share(&self) -> Share {
        let mut share = share_of(&self.definition, self.running.as_ref());
        for snapshot in self.snapshots.values() {
            share.disk = share.disk.saturating_add(snapshot.info.size);
        }
        share
    }

    /// Without `part`, no limit of the project counts, because the VM gets nothing new.
    pub fn demand(&self, part: Option<&PartOf>) -> Demand {
        let share = self.share();
        Demand {
            capacity: self.capacity(),
            ports: wanted_ports(self.spec()),
            project: self.project.name.clone(),
            share: part.map_or(share, |part| share.or_larger(part.share)),
            most: part.map(|part| part.most).unwrap_or_default(),
        }
    }

    pub fn target(&self, node: NodeId, incarnation: Option<Incarnation>) -> Target {
        let mut target = Target::vm(self.id, node, self.project.clone(), self.chain.clone());
        target.temporary = self.spec().lifetime().is_ephemeral();
        target.incarnation = incarnation;
        target.managed_by = self.manager.clone();
        target
    }

    pub fn ttl(&self) -> Option<Millis> {
        let (seconds, _) = self.spec().lifetime().end()?;
        Some(Millis(seconds.saturating_mul(1_000)))
    }

    pub fn expires_at(&self) -> Option<UnixMillis> {
        self.ttl().map(|ttl| self.created_at.after(ttl))
    }

    pub fn is_over(&self, now: UnixMillis) -> bool {
        self.expires_at().is_some_and(|end| end <= now)
    }

    /// For how many seconds the VM is kept while it is stopped, if that is so little that whoever stops
    /// the VM has to know it.
    pub fn kept_briefly(&self) -> Option<u64> {
        let seconds = self.spec().lifetime().keep_stopped();
        seconds.filter(|seconds| *seconds < TIME_TO_THINK)
    }

    /// For how long an ephemeral VM is kept while it is stopped. Unless the node noted that the end of
    /// its last run was wanted, somebody has a week to notice it. So they have if the VM is to go
    /// sooner now than whoever ended that run could know.
    pub fn kept_for(&self, stopped: &StoppedCounter) -> Option<Millis> {
        let seconds = self.spec().lifetime().keep_stopped()?;
        let is_known = self.kept_briefly().is_none_or(|brief| {
            let expected = stopped.expected();
            expected.is_some_and(|expected| expected <= brief)
        });
        let least = if stopped.end_was_wanted() && is_known && self.last_run.is_some() {
            0
        } else {
            built_in::KEEP_STOPPED_SECONDS
        };
        Some(Millis(seconds.max(least).saturating_mul(1_000)))
    }

    /// That in words, with the reason, if the spec says less.
    pub fn kept_longer(&self, stopped: &StoppedCounter) -> Option<String> {
        let own = self.spec().lifetime().keep_stopped()?.saturating_mul(1_000);
        let least = time_text(built_in::KEEP_STOPPED_SECONDS);
        let why = if self.last_run.is_none() {
            "it has not run yet"
        } else if !stopped.end_was_wanted() {
            "somebody may still have needed it when it went down"
        } else {
            "a time below 1h holds only from its next stop on"
        };
        (self.kept_for(stopped)? > Millis(own)).then(|| format!("for {least}, because {why}"))
    }

    /// Whether others may have the CPUs and the memory of the VM while it is down.
    pub fn leaves_room(&self, now: UnixMillis) -> bool {
        let is_idle = self.idled.is_some_and(|run| self.last_run == Some(run));
        is_idle || self.is_over(now)
    }

    /// How long a guest gets to shut down that may take `wanted`. Whoever has a VM by a grant chose
    /// that time itself, and the grant says how long the VM may live.
    pub fn patience(&self, wanted: Millis, now: UnixMillis) -> Millis {
        let is_limited = self.chain.is_child() && self.spec().lifetime().is_ephemeral();
        match self.expires_at().filter(|_| is_limited) {
            Some(end) => {
                wanted.min(Millis(end.0.saturating_sub(now.0)).saturating_add(LAST_CHANCE))
            }
            None => wanted,
        }
    }

    /// For whoever wants to start it, or to change it to that.
    pub fn time_is_over(&self) -> &'static str {
        match self.spec().lifetime() {
            Lifetime::Persistent { .. } => {
                "the time of the VM is over; `roost vm set` gives it more with --stop-after, or no \
                 end with --persistent (a longer ttlSeconds, or none)"
            }
            Lifetime::Ephemeral { .. } => {
                "the time of the VM is over; `roost vm set` gives it more with --delete-after, or no \
                 end with --persistent (a longer deleteAfterSeconds, or persistent)"
            }
        }
    }

    /// The node that the request for the VM came in at.
    pub fn entry_node(&self) -> Option<NodeId> {
        let proof = self.evidence.as_ref()?.proof.peek_unverified().ok()?;
        match proof.target {
            RequestTarget::Place { via, .. } => Some(via),
            _ => None,
        }
    }
}

/// What a VM has by its record. While a change goes on, that is also what comes back if it fails: its
/// project may give nobody else room that the VM needs again.
pub fn holding_of(tx: &Tx<'_>, row: &VmRow) -> Holding {
    let mut holding = row.holding();
    let operation = row.lock.as_ref().map(|lock| lock.operation.to_string());
    // Nobody can end an operation that cannot be read, so nothing comes back.
    let operation = operation.and_then(|id| tx.get::<OperationRow>(&id).ok().flatten());
    if let Some(before) = operation.and_then(|stored| stored.record.before) {
        let mut before = share_of(&before.definition, None);
        for snapshot in row.snapshots.values() {
            before.disk = before.disk.saturating_add(snapshot.info.size);
        }
        holding.share = holding.share.or_larger(before);
    }
    holding
}

/// The disks count with their full size, although the files grow only as the guest writes. Only
/// the default pool is counted: the ledger knows the size of no other.
pub fn capacity(spec: &CompleteSpec, disks: &BTreeMap<Name, DiskRow>) -> Capacity {
    let default = Name::default_storage();
    let made = (spec.disks.iter())
        .filter(|(_, disk)| disk.storage == default)
        .filter_map(|(name, disk)| match disks.get(name) {
            Some(row) if row.made == Made::Attached => None,
            Some(row) => row.size.or(disk.size),
            None => disk.size,
        });
    Capacity {
        disk: made.fold(GiB(0), GiB::saturating_add),
        ..requirements(spec, &BTreeMap::new()).capacity
    }
}

pub fn wanted_ports(spec: &CompleteSpec) -> Vec<PortDemand> {
    let ports = spec.forwards().map(|(nic, name, forward)| PortDemand {
        forward: (nic.clone(), name.clone()),
        protocol: forward.protocol,
        address: forward.host_address,
        port: forward.host_port,
    });
    ports.collect()
}

pub fn addresses(ports: &[HostPort]) -> Vec<SocketAddrV4> {
    let address = |port: &HostPort| SocketAddrV4::new(port.address, port.port);
    ports.iter().map(address).collect()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Before {
    pub definition: Definition,
    pub signed: Signed<VmRecord>,
    #[serde(default)]
    pub inherited: Option<Inherited>,
}

impl Before {
    pub fn of(row: &VmRow) -> Self {
        Self {
            definition: row.definition.clone(),
            signed: row.signed.clone(),
            inherited: row.inherited,
        }
    }
}

/// An operation with everything that is needed to continue it after a crash.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationRow {
    pub operation: Operation,
    pub op: VmOp,
    pub journal: Vec<StepRecord>,
    /// What comes back if the new definition does not reach the host.
    pub before: Option<Box<Before>>,
    /// The VM may be gone before anybody asks how its deletion went.
    pub project: UniqueName,
    pub chain: OwnerChain,
    pub temporary: bool,
    /// Somebody asked for it, and not roostd by itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_asked_for: bool,
}

impl Record for OperationRow {
    const KIND: &'static str = "operation";
    // It goes up with the one of a VM whenever a definition has another form.
    const SCHEMA: u16 = 9;

    fn key(&self) -> String {
        self.operation.id.to_string()
    }
}

impl OperationRow {
    /// The operation holds the lock of the VM until it ends.
    pub fn new(id: OperationId, node: NodeId, row: &mut VmRow, change: Change) -> Self {
        let Change {
            op, before, is_own, ..
        } = change;
        let now = id.time();
        row.lock = Some(LockInfo {
            operation: id,
            since: now,
            reason: match op {
                VmOp::StopIdle { .. } => crate::usage::IDLE.to_owned(),
                _ => op.kind().to_string(),
            },
        });
        Self {
            operation: Operation {
                id,
                node,
                vm: Some(row.id),
                backup: op.backup(),
                kind: op.kind(),
                state: OpState::Running,
                error: None,
                steps: Vec::new(),
                created_at: now,
                finished_at: None,
            },
            op,
            journal: Vec::new(),
            before: before.map(Box::new),
            project: row.project.clone(),
            chain: row.chain.clone(),
            temporary: row.spec().lifetime().is_ephemeral(),
            is_asked_for: !is_own,
        }
    }

    /// The last run of `row`, if this has ended it for somebody.
    pub fn ended_run(&self, row: &VmRow) -> Option<Incarnation> {
        let is_done = self.operation.state == OpState::Succeeded;
        let is_stop = matches!(self.op, VmOp::Stop { .. });
        row.last_run
            .filter(|_| self.is_asked_for && is_stop && is_done)
    }

    /// Whether somebody wants the VM to go on as they did before this idle stop, because its guest was
    /// not asked to shut down or said no.
    pub fn lets_it_go_on(&self) -> bool {
        let is_to_go_on = matches!(self.op, VmOp::StopIdle { is_to_go_on, .. } if is_to_go_on);
        is_to_go_on && !may_have_worked(VmOp::ASK, &self.journal)
    }

    pub fn end(&mut self, now: UnixMillis, error: Option<Problem>) {
        self.operation.finished_at = Some(now);
        self.operation.state = match error {
            None => OpState::Succeeded,
            Some(_) => OpState::Failed,
        };
        self.operation.error = error;
    }

    /// Until when the guest may take to shut down, while the operation does nothing but wait for
    /// that.
    pub fn waits_for_guest(&self) -> Option<UnixMillis> {
        let steps = self.operation.steps.last()?;
        let is_running = |state| state == OpState::Running;
        let waits = is_running(self.operation.state) && is_running(steps.state);
        steps.gives_up_at.filter(|_| waits)
    }

    /// Whether it does nothing that a stop, restart or deletion could not do in its place.
    pub fn may_give_way(&self) -> bool {
        let is_idle_stop = self.op.is_idle_stop() && self.operation.state == OpState::Running;
        is_idle_stop || self.waits_for_guest().is_some()
    }

    pub const fn makes_vm(&self) -> bool {
        self.op.makes_vm()
    }

    /// Whether the VM is gone now that the operation ended. A failed create that could not be
    /// undone completely leaves the VM, so that deleting it can try again.
    pub fn leaves_no_vm(&self) -> bool {
        match self.operation.state {
            OpState::Succeeded => self.op.kind() == OpKind::Delete,
            OpState::Failed if self.makes_vm() => {
                !self.reached("apply", &StepState::Done) && self.volumes_are_undone()
            }
            _ => false,
        }
    }

    fn volumes_are_undone(&self) -> bool {
        !self.reached("volumes", &StepState::Intent)
            || self.reached("volumes", &StepState::RolledBack)
    }

    /// The volumes that the VM does not have any more and that are still there.
    pub fn let_go(&self) -> impl Iterator<Item = VolumeId> {
        let let_go = match &self.op {
            VmOp::Delete { volumes, .. } if self.leaves_no_vm() => Some(volumes),
            op if self.reached("drop", &StepState::Done) => op.define().map(|define| &define.drop),
            _ => None,
        };
        let let_go = let_go.into_iter().flatten();
        let_go.filter(|own| own.keep).map(|own| own.id)
    }

    pub fn target(&self) -> Target {
        let (project, chain) = (self.project.clone(), self.chain.clone());
        let mut vm = Target::vm(self.op.vm(), self.operation.node, project, chain);
        vm.temporary = self.temporary;
        Target::operation(self.operation.id, vm)
    }

    /// Whether the VM is down, if it is, because the operation stopped it. After a start of its own,
    /// it is another run that ended.
    pub fn has_stopped(&self) -> bool {
        self.reached("stop", &StepState::Intent) && !self.reached("start", &StepState::Intent)
    }

    pub fn is_done(&self, step: &str) -> bool {
        self.reached(step, &StepState::Done)
    }

    pub fn reached(&self, step: &str, wanted: &StepState) -> bool {
        self.journal
            .iter()
            .any(|record| record.step == step && record.state == *wanted)
    }
}

/// Keeps the id of a VM that is gone from being used again: grants and owner chains may still name
/// it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tombstone {
    pub vm: VmId,
    pub at: UnixMillis,
    /// Whether the grants that the VM counted against know that it is gone.
    pub released: bool,
}

impl Tombstone {
    pub const KEPT: Millis = Millis(30 * 24 * 60 * 60 * 1_000);
}

impl Record for Tombstone {
    const KIND: &'static str = "vm_tombstone";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.vm.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_rows_round_trip() {
        use crate::{moving::Incoming, stopped::VmActivity};
        roost_forms::check_rows!(VmRow, OperationRow, Tombstone, Incoming, VmActivity);
    }

    /// One that was stopped because nobody used it.
    fn idled() -> VmRow {
        let samples = include_str!("../tests/forms/rows.json");
        let samples: Vec<serde_json::Value> = serde_json::from_str(samples).unwrap();
        let mut samples = samples.into_iter();
        let is_idled =
            |sample: &serde_json::Value| sample["title"] == "vm stopped because nobody used it";
        let sample = samples.find(is_idled).unwrap();
        serde_json::from_value(sample["value"].clone()).unwrap()
    }

    /// Also of one in an operation that was under way when roostd was updated, or that another node
    /// was sending.
    #[test]
    fn a_vm_that_was_stored_before_the_timers_lives_as_long_as_it_did() {
        fn specs(stored: &serde_json::Value, found: &mut Vec<serde_json::Value>) {
            match stored {
                serde_json::Value::Object(fields) => {
                    found.extend(fields.get("spec").cloned());
                    fields.values().for_each(|field| specs(field, found));
                }
                serde_json::Value::Array(items) => {
                    items.iter().for_each(|item| specs(item, found));
                }
                _ => {}
            }
        }
        let samples = include_str!("../tests/forms/rows.json");
        let mut found = Vec::new();
        specs(&serde_json::from_str(samples).unwrap(), &mut found);
        found.retain(|spec| spec.get("persistent").is_none());
        let goes = found.iter().map(|spec| {
            let end = spec["onExpire"].as_str().unwrap();
            let spec: CompleteSpec = serde_json::from_value(spec.clone()).unwrap();
            assert_eq!(spec.lifetime().is_ephemeral(), end == "delete");
            spec.lifetime().is_ephemeral()
        });
        let goes: Vec<_> = goes.collect();
        assert!(goes.contains(&true) && goes.len() > 10, "{goes:?}");
    }

    /// The host may have started it by itself since then, and somebody may count on it.
    #[test]
    fn only_a_vm_whose_last_run_nobody_used_leaves_its_room_to_others() {
        let mut row = idled();
        assert!(row.leaves_room(UnixMillis(0)));
        row.last_run = Some(Incarnation::new(UnixMillis(1), [7; 10]));
        assert!(!row.leaves_room(UnixMillis(0)));
    }

    #[test]
    fn a_vm_that_moved_here_after_an_idle_stop_stays_down_if_somebody_wants_that() {
        let (mut moved, mut ran) = (idled(), idled());
        moved.last_run = None;
        ran.last_run = Some(Incarnation::new(UnixMillis(1), [7; 10]));
        for row in [&mut moved, &mut ran] {
            row.is_to_stay_down();
        }
        let reason = |row: &VmRow| row.last_stop.as_ref().unwrap().reason;
        // The host has never heard of its last run, so nobody need ask it.
        assert!(moved.knows_last_stop());
        assert!(!ran.knows_last_stop());
        assert_eq!(reason(&moved), StopReason::Requested);
        // How that run ended is not known yet.
        assert_eq!(reason(&ran), StopReason::Idle);
    }

    #[test]
    fn a_vm_goes_sooner_than_in_a_week_only_after_an_end_that_somebody_wanted() {
        const WEEK: u64 = 604_800;
        let mut row = idled();
        let lives = |row: &mut VmRow, persistent: bool, keep: Option<u64>| {
            let mut spec = serde_json::to_value(&row.definition.spec).unwrap();
            spec["persistent"] = persistent.into();
            spec["idleTimeoutSeconds"] = keep.map(|_| 3_600).into();
            spec["keepStoppedSeconds"] = keep.into();
            row.definition.spec = serde_json::from_value(spec).unwrap();
        };
        let ended = |is_wanted, expected| {
            StoppedCounter::resume(None, is_wanted, false, expected, Millis(0))
        };
        let wanted = ended(true, Some(0));
        let kept = |row: &VmRow, stopped: &StoppedCounter| {
            let time = row.kept_for(stopped)?;
            Some(time.0 / 1_000)
        };
        for (keep, other) in [(0, WEEK), (60, WEEK), (3_600, WEEK), (WEEK + 1, WEEK + 1)] {
            lives(&mut row, false, Some(keep));
            assert_eq!(kept(&row, &wanted), Some(keep));
            assert_eq!(kept(&row, &ended(false, Some(0))), Some(other));
            let new = VmRow {
                last_run: None,
                ..row.clone()
            };
            assert_eq!(kept(&new, &wanted), Some(other));
        }
        // From an hour on, somebody has the time to think again.
        for (keep, expected, time) in [
            (0, None, WEEK),
            (60, None, WEEK),
            (60, Some(61), WEEK),
            (60, Some(60), 60),
            (60, Some(59), 60),
            (3_599, None, WEEK),
            (3_600, None, 3_600),
        ] {
            lives(&mut row, false, Some(keep));
            assert_eq!(kept(&row, &ended(true, expected)), Some(time), "{keep}");
        }
        lives(&mut row, true, None);
        assert_eq!(kept(&row, &wanted), None);
    }
}
