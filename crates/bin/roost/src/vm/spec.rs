//! A VM's spec from the options of the command line.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    str::FromStr,
    time::Duration,
};

use anyhow::Context as _;
use clap::ValueEnum;
use roost_caps::{BackendId, CapKey};
use roost_spec::{
    CloudInitSpec, CpuModel, CpuSpec, DiskSource, DiskSpec, ImageRef, MAX_CLOUD_INIT_TEXT,
    MemorySpec, NicSpec, PlacementTarget, PortForward, RunStrategy, VmSpec,
};
use roost_types::{AgentInstall, GiB, MiB, Name, NetworkName, OnExpire, Reach};

use crate::{
    exit::usage,
    object::SpecFile,
    parse::{self, Label},
};

#[derive(Debug, Default, clap::Args)]
pub struct SpecOptions {
    #[command(flatten)]
    compute: ComputeOptions,
    /// The size of the root disk, as 20G. Without one it is as large as its image, which often has
    /// little room left. Or another disk, as NAME=20G for a blank one, or NAME=volume:VOLUME, or
    /// NAME=image:IMAGE.
    #[arg(long, value_name = "SIZE|NAME=SOURCE")]
    disk: Vec<DiskOption>,
    #[command(flatten)]
    boot: BootOption,
    /// The file of a public key that may log in, such as ~/.ssh/id_ed25519.pub. The image needs
    /// cloud-init for that.
    #[arg(long, value_name = "FILE")]
    ssh_key: Vec<String>,
    /// The user that the image creates for you with cloud-init.
    #[arg(long)]
    user: Option<Name>,
    /// A cloud-init file that is passed on as it is.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["ssh_key", "user"])]
    user_data: Option<std::path::PathBuf>,
    /// Whether the guest gets Roost's agent when it boots first, for `vm exec` and `vm ssh`. If the
    /// image has cloud-init, it does unless you, the project, the node or the fleet say `off`. A
    /// system on a volume gets it only if you say `on`, and cloud-init then sets it up as a new one.
    #[arg(long, value_enum)]
    agent: Option<Switch>,
    /// `user` is what a VM gets unless you choose, and `--reach` says how far it gets there. `none`
    /// reaches nothing.
    #[arg(long)]
    network: Option<NetworkName>,
    /// How far the guest gets. Unless you choose, a VM with --delete-after or --keep-stopped 0 reaches
    /// `internet`, and any other `lan`.
    #[arg(long, value_parser = parse::reach())]
    reach: Option<Reach>,
    /// Make a port of the guest a port of the host, as 8080:80, or 80 for any free port. The host
    /// listens on 127.0.0.1 unless you put an address in front, as 0.0.0.0:8080:80.
    #[arg(long, value_name = "[[ADDRESS:]HOST:]GUEST")]
    forward: Vec<ForwardOption>,
    /// What happens when the VM stops by itself.
    #[arg(long, value_enum)]
    run_strategy: Option<RunStrategyOption>,
    /// Whether the VM starts with its host. This takes a host on which Roost runs for the whole system,
    /// not for one user. A VM that Roost has stopped because nobody used it stays down until somebody
    /// starts it.
    #[arg(long, value_enum)]
    autostart: Option<Switch>,
    /// How long the guest may take to shut down before its power is pulled, such as 5m. At most 1h.
    #[arg(long, value_name = "TIME", value_parser = parse::duration)]
    stop_timeout: Option<Duration>,
    /// Whether the VM is protected from being deleted. An ephemeral one cannot be, so for a new VM say
    /// --persistent as well. A persistent one is, unless you say `off`.
    #[arg(long, value_enum)]
    protected: Option<Switch>,
    #[command(flatten)]
    placement: PlacementOptions,
    #[command(flatten)]
    file: SpecFile,
}

#[derive(Debug, Default, clap::Args)]
pub struct BootOption {
    /// Boot from this disk, or from the first of several that has a system, as cd,root. Without
    /// this, a VM boots from the disk `root`.
    #[arg(long, value_name = "DISK", value_delimiter = ',')]
    boot: Vec<Name>,
}

impl BootOption {
    pub fn is_given(&self) -> bool {
        !self.boot.is_empty()
    }

    /// The boot order of each of the disks that the VM has. Nothing if nobody asked for one.
    pub fn orders<'a>(
        &self,
        disks: impl Iterator<Item = &'a Name>,
    ) -> anyhow::Result<Vec<(&'a Name, Option<u8>)>> {
        if !self.is_given() {
            return Ok(Vec::new());
        }
        let disks: BTreeSet<_> = disks.collect();
        if let Some(unknown) = self.boot.iter().find(|name| !disks.contains(name)) {
            return Err(usage(format!("--boot: the VM has no disk {unknown}")));
        }
        if self.boot.iter().collect::<BTreeSet<_>>().len() != self.boot.len() {
            return Err(usage("--boot names a disk twice"));
        }
        let place = |disk| self.boot.iter().zip(1..).find(|(name, _)| *name == disk);
        let order = |disk| (disk, place(disk).map(|(_, place)| place));
        Ok(disks.into_iter().map(order).collect())
    }
}

#[derive(Debug, Default, clap::Args)]
pub struct ComputeOptions {
    /// How many virtual CPUs the VM gets.
    #[arg(long)]
    cpus: Option<u16>,
    /// What the guest sees as its CPU. `host`, the CPU of the node, is the fastest and safest choice.
    /// A model such as EPYC-v4 hides what it lacks, and runs only on nodes that have all of it.
    #[arg(long, value_name = "TYPE")]
    cpu_type: Option<CpuModel>,
    /// Let the guest run VMs of its own. Such a guest can use much more of the host's kernel, and so of
    /// its flaws, so it takes the right vm.nest. No guest can do it unless you say this. Whoever may
    /// change the disks or the user data of the VM decides what runs in it, also without that right.
    #[arg(
        long,
        value_enum,
        value_name = "on|off",
        num_args = 0..=1,
        default_missing_value = "on",
        hide_possible_values = true
    )]
    nested: Option<Switch>,
    /// How much of the CPUs the VM gets beside others while all are busy, from 1 to 10000. One with 200
    /// gets twice as much as one with 100, which a VM has if nobody says it.
    #[arg(long, value_name = "WEIGHT")]
    cpu_weight: Option<u16>,
    /// For example 512M or 2G.
    #[arg(long, value_parser = parse::memory)]
    memory: Option<MiB>,
}

impl ComputeOptions {
    pub fn add_to(&self, cpu: &mut CpuSpec, memory: &mut MemorySpec) {
        let nested = self.nested.map(|switch| switch == Switch::On);
        cpu.vcpus = self.cpus.or(cpu.vcpus);
        cpu.nested = nested.or(cpu.nested);
        cpu.weight = self.cpu_weight.or(cpu.weight);
        if let Some(model) = &self.cpu_type {
            cpu.model = Some(model.clone());
        }
        memory.mib = self.memory.or(memory.mib);
    }
}

/// Whether the VM stays. The options take no value, or a name after one of them would be taken for it.
#[derive(Debug, Default, clap::Args)]
pub struct StayOptions {
    /// The VM stays until somebody deletes it, and is protected from that.
    #[arg(long)]
    persistent: bool,
    /// The VM is stopped when nobody has used it for a while, and deleted once it has been stopped for
    /// longer: after an hour and a week, unless somebody has set other times.
    #[arg(long, conflicts_with = "persistent")]
    ephemeral: bool,
}

impl StayOptions {
    pub fn persistent(&self) -> Option<bool> {
        self.persistent
            .then_some(true)
            .or(self.ephemeral.then_some(false))
    }
}

/// How long the VM lives.
#[derive(Debug, Default, clap::Args)]
pub struct LifetimeOptions {
    #[command(flatten)]
    stay: StayOptions,
    /// Stop the VM after nobody has used it for this long, such as 2h. At least 5m and at most 90d. It
    /// is an ephemeral one then.
    #[arg(
        long,
        value_name = "TIME",
        value_parser = parse::duration,
        conflicts_with_all = ["persistent", "stop_after"]
    )]
    idle_timeout: Option<Duration>,
    /// Delete the VM after it has been stopped for this long, such as 3d. At most 90d. With 0, stopping
    /// it deletes it. It is an ephemeral one then.
    #[arg(
        long,
        value_name = "TIME",
        value_parser = parse::duration,
        conflicts_with_all = ["persistent", "stop_after"]
    )]
    keep_stopped: Option<Duration>,
    /// Stop the VM after this time, such as 8h. It keeps its disks, and stays.
    #[arg(
        long,
        value_name = "TIME",
        value_parser = parse::duration,
        conflicts_with_all = ["ephemeral", "delete_after"]
    )]
    stop_after: Option<Duration>,
    /// Delete the VM with its disks after this time, such as 2h, whether somebody uses it or not. At
    /// most 90d.
    #[arg(
        long,
        value_name = "TIME",
        value_parser = parse::duration,
        conflicts_with = "persistent"
    )]
    delete_after: Option<Duration>,
}

impl LifetimeOptions {
    /// The end that somebody gave, and the field that says it.
    pub fn end(&self) -> Option<(&'static str, Duration)> {
        let stop = self.stop_after.map(|after| ("ttlSeconds", after));
        stop.or_else(|| Some(("deleteAfterSeconds", self.delete_after?)))
    }

    pub fn timers(&self) -> impl Iterator<Item = (&'static str, Duration)> {
        let timers = [
            ("idleTimeoutSeconds", self.idle_timeout),
            ("keepStoppedSeconds", self.keep_stopped),
        ];
        timers
            .into_iter()
            .filter_map(|(field, after)| Some((field, after?)))
    }

    /// What somebody said with `--persistent` or `--ephemeral`.
    pub fn persistent(&self) -> Option<bool> {
        self.stay.persistent()
    }

    /// Whether the VM stays, which every option for its lifetime says.
    pub fn stays(&self) -> Option<bool> {
        let goes = self.delete_after.is_some() || self.timers().next().is_some();
        self.persistent()
            .or(self.stop_after.map(|_| true))
            .or(goes.then_some(false))
    }

    /// Whether they replace the time and the kind of end that a file gives in the former words.
    /// `delete` says of an ephemeral VM what `--delete-after` does. The node refuses it, so it stays
    /// where no option says when the VM is deleted: nobody may lose his end without a word.
    pub fn replace_end(&self, on_expire: Option<OnExpire>) -> bool {
        self.stays() == Some(true)
            || self.delete_after.is_some()
            || on_expire != Some(OnExpire::Delete)
    }

    /// The options win over what a file says.
    pub fn add_to(&self, spec: &mut VmSpec) {
        let Some(stays) = self.stays() else {
            return;
        };
        spec.persistent = self.persistent();
        if self.replace_end(spec.on_expire) {
            spec.ttl_seconds = None;
            spec.on_expire = None;
        }
        if stays {
            spec.idle_timeout_seconds = None;
            spec.keep_stopped_seconds = None;
            spec.delete_after_seconds = None;
            spec.ttl_seconds = self.stop_after.map(|after| after.as_secs());
            spec.on_expire = self.stop_after.map(|_| OnExpire::Stop);
            return;
        }
        for (field, after) in [
            (&mut spec.idle_timeout_seconds, self.idle_timeout),
            (&mut spec.keep_stopped_seconds, self.keep_stopped),
            (&mut spec.delete_after_seconds, self.delete_after),
        ] {
            *field = after.map(|after| after.as_secs()).or(*field);
        }
    }
}

#[derive(Debug, Default, clap::Args)]
#[command(next_help_heading = "Placement")]
struct PlacementOptions {
    /// Require this backend, such as qemu or vz.
    #[arg(long, conflicts_with = "prefer_backend")]
    backend: Option<BackendId>,
    /// Try this backend first, then any other compatible backend.
    #[arg(long, value_name = "BACKEND")]
    prefer_backend: Option<BackendId>,
    /// Run on this node and no other.
    #[arg(long, value_name = "NODE", group = "place")]
    on: Option<Name>,
    /// Run on whichever node fits best. This is the default.
    #[arg(long, group = "place")]
    somewhere: bool,
    /// Run on a node of this pool.
    #[arg(long, group = "place")]
    pool: Option<Name>,
    /// Run only on nodes that have this label.
    #[arg(long, value_name = "KEY=VALUE", value_parser = parse::pair::<roost_types::LabelKey, roost_types::LabelValue>)]
    require: Vec<Label>,
    /// Run only where the backend has this, such as identity.vmgenid for a guest that must notice
    /// when it is a copy.
    #[arg(long, value_name = "CAPABILITY", value_parser = parse::capability())]
    require_capability: Vec<CapKey>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Switch {
    On,
    Off,
}

impl From<Switch> for AgentInstall {
    fn from(switch: Switch) -> Self {
        match switch {
            Switch::On => Self::On,
            Switch::Off => Self::Off,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum RunStrategyOption {
    Always,
    RerunOnFailure,
    Manual,
    Halted,
}

impl From<RunStrategyOption> for RunStrategy {
    fn from(option: RunStrategyOption) -> Self {
        match option {
            RunStrategyOption::Always => Self::Always,
            RunStrategyOption::RerunOnFailure => Self::RerunOnFailure,
            RunStrategyOption::Manual => Self::Manual,
            RunStrategyOption::Halted => Self::Halted,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiskOption {
    RootSize(GiB),
    Blank(Name, GiB),
    From(Name, DiskSource),
}

impl FromStr for DiskOption {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let Some((name, source)) = text.split_once('=') else {
            return parse::disk(text).map(Self::RootSize);
        };
        let name: Name = name.parse().map_err(|error| format!("{error}"))?;
        let error = |error: roost_types::ParseError| error.to_string();
        let source = match source.split_once(':') {
            Some(("volume", volume)) => DiskSource::Volume(volume.parse().map_err(error)?),
            Some(("image", image)) => DiskSource::Image(image.parse().map_err(error)?),
            _ => return parse::disk(source).map(|size| Self::Blank(name, size)),
        };
        Ok(Self::From(name, source))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardOption(pub PortForward);

impl FromStr for ForwardOption {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let port = |port: &str| port.parse::<u16>().ok().filter(|port| *port != 0);
        let expected = || "expected [[ADDRESS:]HOST:]GUEST, such as 8080:80".to_owned();
        let (host, guest) = match text.rsplit_once(':') {
            Some((host, guest)) => (Some(host), guest),
            None => (None, text),
        };
        let (address, host) = match host.and_then(|host| host.rsplit_once(':')) {
            Some((address, host)) => (Some(address), Some(host)),
            None => (None, host),
        };
        let address = address.map_or(Ok(std::net::Ipv4Addr::LOCALHOST), str::parse);
        Ok(Self(PortForward {
            protocol: roost_types::Protocol::default(),
            host_address: address.map_err(|_| expected())?,
            host_port: match host {
                Some(host) => Some(port(host).ok_or_else(expected)?),
                None => None,
            },
            guest_port: port(guest).ok_or_else(expected)?,
        }))
    }
}

impl SpecOptions {
    /// The spec that the options ask for. `image` becomes the root disk.
    pub fn spec(self, image: Option<ImageRef>) -> anyhow::Result<VmSpec> {
        let from_file = self.file.read::<VmSpec>()?;
        let plain = from_file.is_none();
        let mut spec = from_file.unwrap_or_default();
        self.compute.add_to(&mut spec.cpu, &mut spec.memory);
        spec.run_strategy = self.run_strategy.map(Into::into).or(spec.run_strategy);
        let autostart = self.autostart.map(|switch| switch == Switch::On);
        spec.autostart.enabled = autostart.or(spec.autostart.enabled);
        if let Some(time) = self.stop_timeout {
            spec.stop.graceful_timeout_seconds = Some(time.as_secs().try_into()?);
        }
        spec.agent.install = self.agent.map(Into::into).or(spec.agent.install);
        let protected = self.protected.map(|switch| switch == Switch::On);
        spec.protected = protected.or(spec.protected);
        let has_image = image.is_some();
        if let Some(image) = image {
            put_disk(&mut spec, Name::root_disk(), DiskSource::Image(image), None);
        }
        disks(&mut spec, self.disk)?;
        let names: Vec<_> = spec.disks.keys().cloned().collect();
        for (name, order) in self.boot.orders(names.iter())? {
            if let Some(disk) = spec.disks.get_mut(name) {
                disk.boot_order = order;
            }
        }
        nics(&mut spec, self.network, self.reach, self.forward)?;
        if self.user.is_some() || !self.ssh_key.is_empty() || self.user_data.is_some() {
            cloud_init(&mut spec, self.user, &self.ssh_key, self.user_data)?;
        }
        if plain && has_image && spec.has_system() {
            // An image takes the name of its VM from cloud-init, even if there is nothing else.
            spec.cloud_init.get_or_insert_default();
        }
        self.placement.apply(&mut spec);
        Ok(spec)
    }
}

impl PlacementOptions {
    fn apply(self, spec: &mut VmSpec) {
        let placement = &mut spec.placement;
        if let Some(node) = self.on {
            placement.target = PlacementTarget::Node(node);
        } else if let Some(pool) = self.pool {
            placement.target = PlacementTarget::Pool(pool);
        } else if self.somewhere {
            placement.target = PlacementTarget::Auto;
        }
        if self.backend.is_some() || self.prefer_backend.is_some() {
            placement.require.backend = self.backend;
            placement.prefer.backend = self.prefer_backend;
        }
        let require = &mut placement.require;
        require.node_labels.0.extend(self.require);
        require.capabilities.extend(self.require_capability);
    }
}

fn put_disk(spec: &mut VmSpec, name: Name, source: DiskSource, size: Option<GiB>) {
    let disk = spec
        .disks
        .entry(name)
        .or_insert_with(|| DiskSpec::new(source.clone()));
    disk.source = source;
    disk.size = size.or(disk.size);
}

fn disks(spec: &mut VmSpec, disks: Vec<DiskOption>) -> anyhow::Result<()> {
    for disk in disks {
        match disk {
            DiskOption::RootSize(size) => {
                let root = spec.disks.get_mut(&Name::root_disk());
                let missing = || usage("--disk with a size alone needs --image");
                root.ok_or_else(missing)?.size = Some(size);
            }
            DiskOption::Blank(name, size) => put_disk(spec, name, DiskSource::Blank, Some(size)),
            DiskOption::From(name, source) => put_disk(spec, name, source, None),
        }
    }
    Ok(())
}

fn nics(
    spec: &mut VmSpec,
    network: Option<NetworkName>,
    reach: Option<Reach>,
    forwards: Vec<ForwardOption>,
) -> anyhow::Result<()> {
    if network.as_ref().is_some_and(|name| name.as_str() == "none") {
        if reach.is_some() {
            return Err(usage("a VM without a network reaches nothing"));
        }
        if !forwards.is_empty() {
            return Err(usage("a VM without a network has no ports to forward"));
        }
        spec.nics = Some(BTreeMap::new());
        return Ok(());
    }
    if let Some(network) = network {
        let nic = NicSpec {
            network,
            ..NicSpec::default()
        };
        let nics = spec.nics.get_or_insert_default();
        nics.insert(Name::default_nic(), nic);
    }
    if forwards.is_empty() && reach.is_none() {
        return Ok(());
    }
    let nics = spec.nics.get_or_insert_default();
    let nic = match nics.first_entry() {
        Some(nic) => nic.into_mut(),
        None => nics.entry(Name::default_nic()).or_default(),
    };
    nic.reach = reach.or(nic.reach);
    for ForwardOption(forward) in forwards {
        let key = name(&format!("port-{}", forward.guest_port))?;
        nic.forwards.insert(key, forward);
    }
    Ok(())
}

fn name(text: &str) -> anyhow::Result<Name> {
    text.parse().context("a name that Roost chose")
}

fn cloud_init(
    spec: &mut VmSpec,
    user: Option<Name>,
    ssh_keys: &[String],
    user_data: Option<std::path::PathBuf>,
) -> anyhow::Result<()> {
    let cloud_init: &mut CloudInitSpec = spec.cloud_init.get_or_insert_default();
    cloud_init.user = user.or(cloud_init.user.take());
    for key in ssh_keys {
        let keys = public_keys(key)?;
        cloud_init.ssh_authorized_keys.extend(keys);
    }
    if let Some(path) = user_data {
        cloud_init.user_data = Some(parse::read(&path, MAX_CLOUD_INIT_TEXT as u64)?);
    }
    Ok(())
}

/// Reads public keys from a `.pub` file. No other file is opened, so a private key that is named
/// by mistake is not even read.
pub fn public_keys(path: &str) -> anyhow::Result<Vec<String>> {
    if !path.ends_with(".pub") {
        return Err(usage(format!(
            "--ssh-key takes the file of a public key, such as {path}.pub; {path} was not read"
        )));
    }
    let text = parse::read(Path::new(path), MAX_CLOUD_INIT_TEXT as u64)?;
    if text.contains("PRIVATE KEY") {
        return Err(usage(format!("{path} holds a private key")));
    }
    let keys: Vec<_> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect();
    if keys.is_empty() {
        return Err(usage(format!("{path} holds no public key")));
    }
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use roost_caps::Cap;
    use roost_spec::{Lifetime, validate};
    use serde_json::{Value, json};

    use super::*;

    #[derive(Parser)]
    struct Line {
        #[command(flatten)]
        options: SpecOptions,
    }

    fn build(image: Option<&str>, args: &[&str]) -> anyhow::Result<VmSpec> {
        let line = Line::try_parse_from([&["vm"], args].concat())?;
        let image = image.map(|image| image.parse().unwrap());
        line.options.spec(image)
    }

    fn spec(image: Option<&str>, args: &[&str]) -> VmSpec {
        let spec = build(image, args).unwrap();
        assert_eq!(validate(&spec), Ok(()));
        spec
    }

    #[test]
    fn a_vm_without_options_is_the_default() {
        assert_eq!(spec(None, &[]), VmSpec::default());
    }

    #[derive(Parser)]
    struct Life {
        #[command(flatten)]
        options: LifetimeOptions,
    }

    fn life(line: &str) -> Result<LifetimeOptions, clap::Error> {
        let args = ["vm"].into_iter().chain(line.split_whitespace());
        Ok(Life::try_parse_from(args)?.options)
    }

    /// The options win over a file, and the two together must not contradict each other.
    #[test]
    fn a_vm_lives_as_long_as_somebody_typed() {
        let stops = json!({ "ttlSeconds": 3600, "onExpire": "stop" });
        let stays_and_stops = json!({ "persistent": true, "ttlSeconds": 3600, "onExpire": "stop" });
        for (line, expected) in [
            ("--persistent", json!({ "persistent": true })),
            ("--stop-after 1h", stops),
            ("--persistent --stop-after 1h", stays_and_stops),
        ] {
            let options = life(line).unwrap();
            for file in [
                json!({}),
                json!({ "persistent": true, "ttlSeconds": 60 }),
                json!({ "onExpire": "delete", "ttlSeconds": 60 }),
                json!({ "persistent": false, "deleteAfterSeconds": 60, "idleTimeoutSeconds": 300 }),
            ] {
                assert_eq!(together(&options, &file), expected, "{line} {file}");
            }
        }
        let silent = json!({ "persistent": true, "ttlSeconds": 60 });
        assert_eq!(together(&life("").unwrap(), &silent), silent);
    }

    fn together(options: &LifetimeOptions, file: &Value) -> Value {
        let mut spec = serde_json::from_value(file.clone()).unwrap();
        options.add_to(&mut spec);
        assert_eq!(validate(&spec), Ok(()), "{file}");
        let mut said = serde_json::to_value(spec).unwrap();
        let said = said.as_object_mut().unwrap();
        said.retain(|field, _| Lifetime::has(field) || field == "onExpire");
        Value::Object(said.clone())
    }

    #[test]
    fn an_ephemeral_vm_keeps_the_timers_of_its_file_that_nobody_typed() {
        let timers =
            json!({ "persistent": false, "idleTimeoutSeconds": 300, "keepStoppedSeconds": 0 });
        for (line, file, expected) in [
            ("--ephemeral", json!({}), json!({ "persistent": false })),
            ("--ephemeral", timers.clone(), timers.clone()),
            (
                "--ephemeral",
                json!({ "persistent": true, "ttlSeconds": 60, "onExpire": "stop" }),
                json!({ "persistent": false }),
            ),
            (
                "--idle-timeout 2h",
                timers.clone(),
                json!({ "idleTimeoutSeconds": 7200, "keepStoppedSeconds": 0 }),
            ),
            (
                "--ephemeral --keep-stopped 3d --delete-after 1h",
                timers,
                json!({
                    "persistent": false, "idleTimeoutSeconds": 300, "keepStoppedSeconds": 259_200,
                    "deleteAfterSeconds": 3600,
                }),
            ),
            (
                "--delete-after 1h",
                json!({ "onExpire": "delete", "ttlSeconds": 60 }),
                json!({ "deleteAfterSeconds": 3600 }),
            ),
        ] {
            assert_eq!(together(&life(line).unwrap(), &file), expected, "{line}");
        }

        // Without a word about it, the VM would live on after the end in the file.
        let file = json!({ "onExpire": "delete", "ttlSeconds": 60 });
        let mut spec = serde_json::from_value(file).unwrap();
        life("--keep-stopped 0").unwrap().add_to(&mut spec);
        let refused = validate(&spec).unwrap_err();
        assert!(refused.iter().any(|error| error.path == "onExpire"));
    }

    #[test]
    fn a_vm_stays_or_goes_and_not_both() {
        let stay = ["--persistent", "--stop-after 1h"];
        let go = [
            "--ephemeral",
            "--idle-timeout 1h",
            "--keep-stopped 1h",
            "--delete-after 1h",
        ];
        for (stay, go) in stay.iter().flat_map(|stay| go.map(|go| (stay, go))) {
            assert!(life(&format!("{stay} {go}")).is_err(), "{stay} {go}");
        }
        for line in [stay.join(" "), go.join(" ")] {
            assert!(life(&line).is_ok(), "{line}");
        }
    }

    /// Otherwise `vm create --ephemeral web` would look for a value called `web`.
    #[test]
    fn whether_a_vm_stays_takes_no_value() {
        for option in ["--persistent", "--ephemeral"] {
            assert!(life(option).is_ok());
            assert!(life(&format!("{option}=on")).is_err());
            assert!(life(&format!("{option} on")).is_err());
        }
    }

    #[test]
    fn a_vm_with_an_image_learns_its_name_and_the_server_chooses_its_network() {
        let json = serde_json::to_value(spec(Some("debian-13"), &["--disk", "20G"])).unwrap();
        assert_eq!(
            json["disks"]["root"]["source"],
            json!({ "image": "debian-13" })
        );
        assert_eq!(json["disks"]["root"]["size"], 20);
        assert_eq!(json.get("nics"), None);
        let own = serde_json::to_value(spec(None, &["--network", "user"])).unwrap();
        assert_eq!(own["nics"]["lan"]["network"], "user");
        // A name here would stay when the VM is copied.
        assert_eq!(json["cloudInit"]["hostname"], json!(null));
        assert!(json["cloudInit"].is_object());
    }

    #[test]
    fn an_installer_gets_no_data_that_it_may_take_for_answers() {
        let args = ["--disk", "system=20G", "--boot", "root,system"];
        assert_eq!(spec(Some("debian-13-netinst"), &args).cloud_init, None);
        let args = [&args[..], &["--user", "ana"]].concat();
        let asked = spec(Some("debian-13-netinst"), &args).cloud_init;
        assert_eq!(asked.unwrap().user, Some("ana".parse().unwrap()));
    }

    #[test]
    fn whoever_says_nothing_about_the_agent_leaves_it_to_others() {
        let install = |args: &[&str]| spec(None, args).agent.install;
        assert_eq!(install(&[]), None);
        assert_eq!(install(&["--agent", "off"]), Some(AgentInstall::Off));
        assert_eq!(install(&["--agent", "on"]), Some(AgentInstall::On));
    }

    #[test]
    fn whoever_says_how_far_a_guest_gets_chooses_nothing_else() {
        let nics = |args: &[&str]| serde_json::to_value(spec(None, args)).unwrap()["nics"].clone();
        for reach in ["internet", "lan", "all"] {
            let lan = &nics(&["--reach", reach])["lan"];
            assert_eq!(
                *lan,
                json!({ "network": "user", "reach": reach, "forwards": {} })
            );
        }
        let both = nics(&["--reach", "lan", "--network", "user", "--forward", "80"]);
        assert_eq!(both["lan"]["reach"], "lan");
        assert_eq!(both["lan"]["forwards"]["port-80"]["guestPort"], 80);
        assert_eq!(nics(&["--forward", "80"])["lan"].get("reach"), None);
        assert!(build(None, &["--reach", "far"]).is_err());
        assert!(build(None, &["--reach", "lan", "--network", "none"]).is_err());
    }

    #[test]
    fn disks_come_from_nothing_from_a_volume_or_from_an_image() {
        let args = ["--disk", "data=1T", "--disk", "old=volume:backup"];
        let spec = spec(Some("debian-13"), &args);
        let disk = |name: &str| spec.disks[&name.parse::<Name>().unwrap()].clone();
        assert_eq!(disk("data").source, DiskSource::Blank);
        assert_eq!(disk("data").size, Some(GiB(1024)));
        let backup = DiskSource::Volume("backup".parse().unwrap());
        assert_eq!((disk("old").source, disk("old").size), (backup, None));
        assert!(build(None, &["--disk", "20G"]).is_err());
        assert!(build(None, &["--disk", "data=tape:x"]).is_err());
    }

    #[test]
    fn the_disks_to_boot_from_are_numbered_and_the_others_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("spec.json");
        let blank = |order| json!({ "source": "blank", "size": 1, "bootOrder": order });
        let text = json!({ "disks": { "cd": blank(9), "old": blank(1), "root": blank(2) } });
        std::fs::write(&file, text.to_string()).unwrap();
        let file = ["--file", file.to_str().unwrap()];
        let orders = |boot: &[&str]| {
            let spec = build(None, &[&file, boot].concat())?;
            anyhow::Ok(spec.disks.values().map(|disk| disk.boot_order).collect())
        };
        let same: Vec<_> = orders(&[]).unwrap();
        assert_eq!(same, [Some(9), Some(1), Some(2)]);
        let chosen: Vec<_> = orders(&["--boot", "cd,root"]).unwrap();
        assert_eq!(chosen, [Some(1), None, Some(2)]);
        for bad in ["tape", "cd,cd"] {
            assert!(orders(&["--boot", bad]).is_err(), "{bad}");
        }
    }

    #[test]
    fn ports_are_forwarded_from_the_loopback_address_unless_asked() {
        let args = ["--forward", "8080:80", "--forward", "0.0.0.0:53:53"];
        let vm = spec(
            Some("debian-13"),
            &[&args[..], &["--forward", "443"]].concat(),
        );
        let forwards: Vec<_> = vm
            .forwards()
            .map(|(_, name, f)| {
                format!(
                    "{name} {} {:?} {}",
                    f.host_address, f.host_port, f.guest_port
                )
            })
            .collect();
        assert_eq!(
            forwards,
            [
                "port-443 127.0.0.1 None 443",
                "port-53 0.0.0.0 Some(53) 53",
                "port-80 127.0.0.1 Some(8080) 80",
            ]
        );
        for bad in ["", "0", "x:80", "80:", "::1:80:80", "70000"] {
            assert!(build(None, &["--forward", bad]).is_err(), "{bad}");
        }
        let none = spec(Some("debian-13"), &["--network", "none"]).nics;
        assert_eq!(none, Some(BTreeMap::new()));
        assert!(build(None, &["--network", "none", "--forward", "80"]).is_err());
    }

    #[test]
    fn options_win_over_the_file_and_leave_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("spec.json");
        let text = json!({ "cpu": { "vcpus": 8 }, "memory": { "mib": 512 } });
        std::fs::write(&file, text.to_string()).unwrap();
        let args = ["--file", file.to_str().unwrap(), "--memory", "1G"];
        let spec = spec(None, &args);
        assert_eq!(spec.cpu.vcpus, Some(8));
        assert_eq!(spec.memory.mib, Some(MiB(1024)));
        assert_eq!(spec.nics, None);
    }

    #[test]
    fn an_option_for_the_cpu_or_the_memory_changes_one_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spec.json");
        let text = json!({
            "cpu": { "vcpus": 8, "model": "EPYC-v4", "nested": true, "weight": 50 },
            "memory": { "mib": 512 },
            "disks": {},
            "nics": {},
        });
        std::fs::write(&path, text.to_string()).unwrap();
        let file = ["--file", path.to_str().unwrap()];
        let built = |args: &[&str]| serde_json::to_value(spec(None, args)).unwrap();
        let from_file = built(&file);
        for part in ["cpu", "memory", "disks", "nics"] {
            assert_eq!(from_file[part], text[part], "{part}");
        }
        let starts: [&[&str]; 2] = [&[], &file];
        for start in starts {
            let before = built(start);
            for (option, part, key, value) in [
                (["--cpus", "4"], "cpu", "vcpus", json!(4)),
                (["--cpu-type", "host"], "cpu", "model", json!("host")),
                (["--nested", "off"], "cpu", "nested", json!(false)),
                (["--cpu-weight", "200"], "cpu", "weight", json!(200)),
                (["--memory", "1G"], "memory", "mib", json!(1024)),
            ] {
                let mut expected = before.clone();
                expected[part][key] = value;
                assert_eq!(built(&[start, &option].concat()), expected);
            }
        }
    }

    #[test]
    fn a_vm_starts_with_its_host_if_somebody_says_so() {
        let enabled = |args: &[&str]| spec(None, args).autostart.enabled;
        assert_eq!(enabled(&[]), None);
        assert_eq!(enabled(&["--autostart", "on"]), Some(true));
        assert_eq!(enabled(&["--autostart", "off"]), Some(false));
    }

    #[test]
    fn only_whoever_says_it_gets_a_vm_that_runs_vms() {
        let nested = |args: &[&str]| spec(None, args).cpu.nested;
        assert_eq!(nested(&[]), None);
        assert_eq!(nested(&["--nested"]), Some(true));
        assert_eq!(nested(&["--nested", "--memory", "1G"]), Some(true));
        assert_eq!(nested(&["--nested", "off"]), Some(false));
        assert_eq!(spec(None, &["--cpu-weight", "200"]).cpu.weight, Some(200));
        // Otherwise the name of a VM could be lost here.
        assert!(build(None, &["--nested", "web"]).is_err());
    }

    #[test]
    fn the_type_of_the_cpu_is_one_word() {
        let model = |args: &[&str]| spec(None, args).cpu.model.map(|model| model.to_string());
        assert_eq!(model(&[]), None);
        assert_eq!(model(&["--cpu-type", "host"]).as_deref(), Some("host"));
        assert_eq!(
            model(&["--cpu-type", "EPYC-v4"]).as_deref(),
            Some("EPYC-v4")
        );
        assert!(build(None, &["--cpu-type", "host,svm=on"]).is_err());
    }

    #[test]
    fn placement_has_one_target() {
        let target = |args: &[&str]| spec(None, args).placement.target;
        let name = |name: &str| name.parse::<Name>().unwrap();
        assert_eq!(
            target(&["--on", "attic"]),
            PlacementTarget::Node(name("attic"))
        );
        assert_eq!(
            target(&["--pool", "fast"]),
            PlacementTarget::Pool(name("fast"))
        );
        assert_eq!(target(&["--somewhere"]), PlacementTarget::Auto);
        assert!(build(None, &["--on", "attic", "--somewhere"]).is_err());
        let spec = spec(None, &["--require", "disk=nvme"]);
        assert_eq!(spec.placement.require.node_labels.0.len(), 1);
    }

    #[test]
    fn backend_selection_overrides_file_preferences_without_losing_other_constraints() {
        let mut vm = spec(None, &["--prefer-backend", "vz", "--on", "studio"]);
        assert_eq!(vm.placement.prefer.backend.as_ref().unwrap().as_str(), "vz");
        let options = Line::try_parse_from(["vm", "--backend", "qemu"])
            .unwrap()
            .options;
        options.placement.apply(&mut vm);
        assert_eq!(vm.placement.require.backend.unwrap().as_str(), "qemu");
        assert!(vm.placement.prefer.backend.is_none());
        assert_eq!(
            vm.placement.target,
            PlacementTarget::Node("studio".parse().unwrap())
        );
        assert!(build(None, &["--backend", "qemu", "--prefer-backend", "vz"]).is_err());
        assert!(build(None, &["--backend", "bad/name"]).is_err());
    }

    #[test]
    fn only_explicit_options_leave_out_what_another_backend_may_lack() {
        let chosen = |args: &[&str]| {
            let vm = spec(
                Some("debian-13"),
                &[&["--backend", "vz"][..], args].concat(),
            );
            (vm.agent.install, vm.nics, vm.run_strategy)
        };
        assert_eq!(chosen(&[]), (None, None, None));
        let bare = chosen(&[
            "--agent",
            "off",
            "--network",
            "none",
            "--run-strategy",
            "manual",
        ]);
        let expected = (
            Some(AgentInstall::Off),
            Some(BTreeMap::new()),
            Some(RunStrategy::Manual),
        );
        assert_eq!(bare, expected);
    }

    #[test]
    fn a_vm_can_insist_on_a_capability() {
        let args = ["--require-capability", "identity.vmgenid"];
        let require = spec(None, &args).placement.require;
        assert_eq!(require.capabilities, [Cap::VmGenId.into()].into());
        let wrong = build(None, &["--require-capability", "telepathy"]);
        let told = wrong.unwrap_err().to_string();
        assert!(told.contains("identity.vmgenid"), "{told}");
    }

    #[test]
    fn only_a_public_key_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            path.to_str().unwrap().to_owned()
        };
        let good = write("id.pub", "# mine\nssh-ed25519 AAAA me\n");
        let args = ["--ssh-key", &good, "--user", "ana"];
        let cloud_init = spec(None, &args).cloud_init.unwrap();
        assert_eq!(cloud_init.ssh_authorized_keys, ["ssh-ed25519 AAAA me"]);
        assert_eq!(cloud_init.user, Some("ana".parse().unwrap()));

        let secret = "-----BEGIN OPENSSH PRIVATE KEY-----\n";
        for path in [
            write("id", secret),
            write("fake.pub", secret),
            write("empty.pub", ""),
        ] {
            let error = build(None, &["--ssh-key", &path]).unwrap_err();
            assert!(error.is::<crate::exit::Usage>(), "{error}");
        }
        let missing = dir.path().join("never-opened");
        let error = build(None, &["--ssh-key", missing.to_str().unwrap()]).unwrap_err();
        assert!(error.to_string().contains("was not read"), "{error}");
    }
}
