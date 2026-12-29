use std::{path::PathBuf, time::Duration};

use roost_api::{
    CapacityOverride, ImageSettings, ListQuery, NoBody, NoPath, Node, NodePath, NodeSettings,
    NodeSpec, NodeStatus, PortRange, ops,
};
use roost_auth::NodeRef;
use roost_caps::{Cap, CommonCpu, CpuLabel, Limits, Offer};
use roost_client::Client;
use roost_fleet_core::Machine;
use roost_types::{Arch, GiB, MiB, Name, NodeId, Overcommit};

use crate::{
    app::App,
    exit::not_found,
    keys::AuthorityOption,
    object::{DeleteOptions, Kind, SpecFile, Write},
    output::{self, Format, Row},
    parse::{self, Maybe},
    settings::{DefaultOptions, Settings, is_given},
    system,
};

const NODES: Kind<Node> = Kind::new("node");

const SETTINGS: Settings<NodePath, NodeSettings> = Settings {
    kind: "settings of node",
    get: ops::NODE_SETTINGS_GET,
    put: ops::NODE_SETTINGS_PUT,
};

/// What the VMs of a node may have together. No VM stops because of a lower number.
#[derive(Clone, Debug, Default, PartialEq, clap::Args)]
#[command(next_help_heading = "What the node offers, or `none` for what Roost offers by itself")]
pub struct CapacityOptions {
    /// Offer at most this many virtual CPUs.
    #[arg(long, value_name = "COUNT", value_parser = parse::or_none(parse::number::<u32>))]
    vcpus: Option<Maybe<u32>>,
    /// Offer this many virtual CPUs for each CPU thread of the node, from 1 to 16. 4 if nobody says
    /// it.
    #[arg(long, value_name = "NUMBER", value_parser = parse::or_none(parse::number::<Overcommit>))]
    cpu_overcommit: Option<Maybe<Overcommit>>,
    /// Offer at most this much memory, such as 64G.
    #[arg(long, value_name = "SIZE", value_parser = parse::or_none(parse::memory))]
    memory: Option<Maybe<MiB>>,
    /// Give out the memory for VMs this many times, from 1 to 2. 1 if nobody says it. With more, a VM
    /// can lose its power at any moment, because the memory can run out.
    #[arg(long, value_name = "NUMBER", value_parser = parse::or_none(parse::number::<Overcommit>))]
    memory_overcommit: Option<Maybe<Overcommit>>,
    /// Keep this much memory for the node itself, such as 2G. If nobody says it, that is a sixteenth
    /// of its memory, from 256M to 4G. VMs that were promised more than the rest keep it, but they can
    /// lose their power when they use it.
    #[arg(long, value_name = "SIZE", value_parser = parse::or_none(parse::memory))]
    host_reserve: Option<Maybe<MiB>>,
    /// Offer at most this much disk, such as 500G.
    #[arg(long, value_name = "SIZE", value_parser = parse::or_none(parse::disk))]
    disk: Option<Maybe<GiB>>,
}

impl CapacityOptions {
    fn change(&self, capacity: &mut CapacityOverride) {
        fn set<T: Copy>(field: &mut Option<T>, option: Option<Maybe<T>>) {
            *field = option.map_or(*field, |Maybe(given)| given);
        }
        set(&mut capacity.vcpus, self.vcpus);
        set(&mut capacity.cpu_overcommit, self.cpu_overcommit);
        set(&mut capacity.memory, self.memory);
        set(&mut capacity.memory_overcommit, self.memory_overcommit);
        set(&mut capacity.host_reserve_mib, self.host_reserve);
        set(&mut capacity.disk, self.disk);
    }
}

#[derive(Clone, Debug, Default, PartialEq, clap::Args)]
#[command(next_help_heading = "Images of the node, or `none` for what Roost does by itself")]
pub struct ImageOptions {
    /// Take no image that is larger on disk than this, such as 128G. 64G if nobody says it.
    #[arg(long, value_name = "SIZE", value_parser = parse::or_none(parse::disk))]
    image_max_size: Option<Maybe<GiB>>,
    /// Keep an image that has no name any more for this long after its last use, such as 48h. 24h if
    /// nobody says it.
    #[arg(long, value_name = "TIME", value_parser = parse::or_none(hours))]
    keep_unused_images: Option<Maybe<u32>>,
    /// Let everybody who may add images load them from this host in the networks of the node, such as
    /// images.lan. They can make the node ask that host on any port for any path.
    #[arg(long, value_name = "HOST")]
    private_image_host: Vec<String>,
    /// Take back a host.
    #[arg(long, value_name = "HOST")]
    no_private_image_host: Vec<String>,
}

fn hours(text: &str) -> Result<u32, String> {
    let seconds = parse::duration(text)?.as_secs();
    let hours = (seconds % 3600 == 0).then_some(seconds / 3600);
    let hours = hours.and_then(|hours| u32::try_from(hours).ok());
    hours.ok_or_else(|| "expected whole hours, such as 48h or 7d".to_owned())
}

impl ImageOptions {
    fn change(self, images: &mut ImageSettings) {
        if let Some(Maybe(most)) = self.image_max_size {
            images.max_size_gib = most;
        }
        if let Some(Maybe(hours)) = self.keep_unused_images {
            images.keep_unused_hours = hours;
        }
        let hosts = &mut images.private_hosts;
        hosts.extend(self.private_image_host);
        hosts.retain(|host| !self.no_private_image_host.contains(host));
    }
}

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// List the nodes of the fleet.
    List {
        /// Compare their processors, for a VM that needs a special one.
        #[arg(long)]
        cpu: bool,
    },
    /// Compare the guest architectures, limits and capabilities reported by each backend.
    Capabilities,
    /// Show one node.
    Show { node: NodeRef },
    /// Change what the fleet says about a node: its labels, its pools, and whether placement may
    /// choose it.
    Set {
        node: NodeRef,
        /// Put the node into a pool.
        #[arg(long)]
        pool: Vec<Name>,
        /// Take the node out of a pool.
        #[arg(long, value_name = "POOL")]
        no_pool: Vec<Name>,
        /// Whether only VMs that name the node may run on it.
        #[arg(long, value_name = "true|false")]
        explicit_only: Option<bool>,
        #[command(flatten)]
        file: SpecFile,
        #[command(flatten)]
        write: Write,
    },
    /// Show what a node decides about itself, or change it.
    Settings {
        node: NodeRef,
        #[command(flatten)]
        capacity: CapacityOptions,
        /// Whether guests may talk to the API at all.
        #[arg(long, value_name = "true|false")]
        guest_api: Option<bool>,
        /// How long all VMs together may take to shut down when the node does, such as 5m. At most
        /// 25m.
        #[arg(long, value_parser = parse::duration)]
        shutdown_timeout: Option<Duration>,
        /// Choose the host port of a forward from these, such as 40000-40999, or `none` for
        /// 30000-32767. A VM keeps a port that it has.
        #[arg(long, value_name = "FIRST-LAST", value_parser = parse::or_none(parse::number::<PortRange>))]
        forward_ports: Option<Maybe<PortRange>>,
        #[command(flatten)]
        images: ImageOptions,
        #[command(flatten)]
        defaults: DefaultOptions,
        /// All of the settings from a JSON file, such as a relay for this node to run, or `-`.
        #[arg(long, short)]
        file: Option<PathBuf>,
        #[command(flatten)]
        write: Write,
    },
    /// Give an appliance another version of its system. It restarts, and with it all of its VMs. If
    /// the new version does not work there, the old one comes back by itself.
    Update {
        node: NodeRef,
        /// What `nix build .#appliance-update` made.
        #[arg(value_name = "DIRECTORY")]
        system: PathBuf,
        /// Also a version that is made of older parts than the one that runs, which may bring closed
        /// holes back. Your signature lets only this node take it.
        #[arg(long)]
        older: bool,
        #[command(flatten)]
        authority: AuthorityOption,
        /// Return as soon as the node has begun.
        #[arg(long)]
        no_wait: bool,
    },
    /// Let an appliance run the version of its system from before the last update. It restarts, and
    /// with it all of its VMs.
    Rollback {
        node: NodeRef,
        /// Return as soon as the node has begun.
        #[arg(long)]
        no_wait: bool,
    },
    /// Remove a node from the fleet. If the home node is gone, use `roost fleet revoke`.
    Remove {
        node: NodeRef,
        #[command(flatten)]
        options: DeleteOptions,
    },
}

#[cfg(test)]
pub fn bindings() -> [crate::bindings::Binding; 8] {
    use crate::bindings::bind;
    let [list, show, set, delete] = NODES.bindings();
    [
        list,
        show,
        set,
        delete.named("remove").needs(&ops::VM_LIST),
        bind("capabilities", &ops::NODE_LIST),
        bind("settings", &ops::NODE_SETTINGS_PUT).and(&ops::NODE_SETTINGS_GET),
        bind("update", &ops::NODE_SYSTEM)
            .needs(&ops::IMAGE_IMPORT)
            .needs(&ops::NODE_LIST)
            .needs(&ops::ROSTER_GET)
            .needs(&ops::IMAGE_GET),
        bind("rollback", &ops::NODE_SYSTEM).needs(&ops::NODE_LIST),
    ]
}

impl Row for Node {
    const HEADER: &'static [&'static str] = &[
        "NAME", "ONLINE", "HOME", "HOST OS", "ARCH", "BACKENDS", "VCPUS", "MEMORY", "DISK",
        "POOLS", "PATH", "VERSION",
    ];

    fn cells(&self) -> Vec<String> {
        let (free, all) = (&self.status.free, &self.status.capacity);
        vec![
            self.metadata.name.to_string(),
            output::yes(self.status.online),
            output::yes(self.status.home),
            output::maybe(self.status.host_os.as_ref()),
            self.status.arch.to_string(),
            output::joined(self.status.offers.iter().map(|offer| {
                if offer.blocked.is_empty() {
                    offer.backend.to_string()
                } else {
                    format!("{} (blocked)", offer.backend)
                }
            })),
            format!("{}/{}", free.vcpus, all.vcpus),
            format!("{}/{} MiB", free.memory, all.memory),
            format!("{}/{} GiB", free.disk, all.disk),
            output::joined(&self.spec.pools),
            output::maybe(self.status.path.as_ref()),
            self.status.version.clone(),
        ]
    }
}

/// Nobody guesses that encryption in a VM is several times slower without AES.
fn processor(cpu: &CpuLabel) -> String {
    let aes = if cpu.aes { "" } else { ", no AES" };
    format!("{}{aes}", cpu.name)
}

pub fn describe(cpu: &CpuLabel) -> String {
    let highest = cpu.common_types.last();
    let highest = highest.map(|common| format!(", {common}"));
    format!("{}{}", processor(cpu), highest.unwrap_or_default())
}

fn current(status: &NodeStatus) -> bool {
    status.online && status.problem.is_none()
}

/// Whether a VM can run VMs there, and if not, why. `None` if nobody knows.
fn nesting(status: &NodeStatus) -> Option<Result<(), String>> {
    if !current(status) {
        return None;
    }
    let offers = status.offers.iter().map(|o| o.has(Cap::Nested));
    offers.reduce(Result::or)
}

fn show(app: &App, node: &Node) -> anyhow::Result<()> {
    if app.format() == Format::Json {
        return output::json(node);
    }
    let mut lines = output::everything(node)?;
    let described = [
        "status.cpu.",
        "status.machine",
        "status.virtualMachine",
        "status.offers.",
        "status.lastSeen",
    ];
    lines.retain(|(name, _)| !described.iter().any(|field| name.starts_with(field)));
    let mut add = |name: &str, value: String| lines.push((name.to_owned(), value));
    let status = &node.status;
    if let Some(seen) = status.last_seen {
        add("last seen", output::time(seen));
    }
    if let Some(cpu) = &status.cpu {
        add("cpu", describe(cpu));
    }
    if let Some(Machine {
        cpu_threads,
        memory,
    }) = status.machine
    {
        let threads = if cpu_threads == 1 {
            "thread"
        } else {
            "threads"
        };
        let vcpus = status.capacity.vcpus;
        let given = format!("{cpu_threads} {threads}, given to VMs as {vcpus} vCPUs");
        add("cpu threads", given);
        let given = status.capacity.memory;
        add(
            "memory",
            format!("{memory} MiB, given to VMs as {given} MiB"),
        );
    }
    if status.virtual_machine == Some(true) {
        add("is a VM", "yes, so VMs on it are slower".to_owned());
    }
    for offer in &status.offers {
        let Limits {
            max_vcpus,
            max_memory,
            max_disks,
            max_nics,
        } = offer.limits;
        let count = |number: u16, what| match number {
            1 => format!("1 {what}"),
            _ => format!("{number} {what}s"),
        };
        let limits = format!(
            "{}, for each VM at most {}, {max_memory} MiB of memory, {} and {}",
            offer.backend,
            count(max_vcpus, "vCPU"),
            count(max_disks, "disk"),
            count(max_nics, "network interface"),
        );
        add("backend", limits);
        add("guest arch", offer.arch.to_string());
        let inside = if !current(status) {
            "unknown".to_owned()
        } else {
            match offer.has(Cap::Nested) {
                Ok(()) => "possible".to_owned(),
                Err(why) => format!("impossible: {why}"),
            }
        };
        add("VMs inside", inside);
        if let Some(accel) = &offer.accelerator {
            add("accelerator", accel.clone());
        }
        if let Some(version) = &offer.vmm_version {
            add("VMM version", version.clone());
        }
        if !offer.cpu_models.is_empty() {
            add("cpu types", output::joined(&offer.cpu_models));
        }
        if !current(status) {
            continue;
        }
        for why in &offer.blocked {
            add("no VMs", why.clone());
        }
        // One reason is enough when there are no VMs at all, and nesting has a line above.
        let others = Cap::ALL.iter().filter(|cap| **cap != Cap::Nested);
        let others = others.filter(|_| offer.blocked.is_empty());
        for why in others.filter_map(|cap| offer.has(*cap).err()) {
            add("without", why);
        }
    }
    output::fields(&lines)
}

fn capability_table(nodes: &[Node]) -> String {
    let mut columns = vec!["FEATURE".to_owned()];
    let mut cells = Vec::new();
    for node in nodes {
        let name = &node.metadata.name;
        let status = &node.status;
        if status.offers.is_empty() {
            columns.push(name.to_string());
            cells.push((status, None));
        }
        for offer in &status.offers {
            columns.push(format!("{name}/{}", offer.backend));
            cells.push((status, Some(offer)));
        }
    }
    let mut rows = Vec::new();
    let mut row = |label: &str, values: Vec<String>| {
        let mut fields = vec![label.to_owned()];
        fields.extend(values);
        rows.push(fields);
    };
    row(
        "host OS",
        cells
            .iter()
            .map(|(s, _)| s.host_os.clone().unwrap_or_else(|| "?".into()))
            .collect(),
    );
    row(
        "host arch",
        cells.iter().map(|(s, _)| s.arch.to_string()).collect(),
    );
    let state = |(status, offer): &(&NodeStatus, Option<&Offer>)| {
        if !status.online {
            "offline"
        } else if status.problem.is_some() {
            "stale"
        } else if let Some(offer) = offer {
            if offer.blocked.is_empty() {
                "reported"
            } else {
                "blocked"
            }
        } else {
            "unknown"
        }
    };
    row(
        "state",
        cells.iter().map(|cell| state(cell).to_owned()).collect(),
    );
    let mut property = |label: &str, get: fn(&Offer) -> String| {
        row(
            label,
            cells
                .iter()
                .map(|(_, offer)| offer.map_or_else(|| "?".into(), get))
                .collect(),
        );
    };
    property("guest arch", |o| o.arch.to_string());
    property("accelerator", |o| {
        o.accelerator.clone().unwrap_or_else(|| "-".into())
    });
    property("VMM version", |o| {
        o.vmm_version.clone().unwrap_or_else(|| "-".into())
    });
    property("max vCPUs", |o| o.limits.max_vcpus.to_string());
    property("max memory (MiB)", |o| o.limits.max_memory.to_string());
    property("max disks", |o| o.limits.max_disks.to_string());
    property("max NICs", |o| o.limits.max_nics.to_string());
    for cap in Cap::ALL {
        let answers = cells.iter().map(|cell| match cell.1 {
            Some(offer) if state(cell) == "reported" => output::yes(offer.has(*cap).is_ok()),
            _ => "?".into(),
        });
        row(cap.key(), answers.collect());
    }
    let header: Vec<_> = columns.iter().map(String::as_str).collect();
    let mut table = output::table(&header, rows);
    for (name, (status, offer)) in columns.iter().skip(1).zip(cells) {
        let problems = status
            .problem
            .iter()
            .chain(offer.into_iter().flat_map(|o| o.blocked.iter()));
        for why in problems {
            table.push_str(&format!("{name}  {}\n", output::one_line(why)));
        }
    }
    table
}

async fn compare(app: &App, capabilities: bool) -> anyhow::Result<()> {
    let client = app.client().await?;
    let nodes = (client.call(&ops::NODE_LIST, NoPath {}, ListQuery::default(), NoBody)).await?;
    output::unreachable(&nodes.unreachable);
    if app.format() == Format::Json {
        return output::json(&nodes);
    }
    if capabilities {
        return output::raw(capability_table(&nodes.items).as_bytes());
    }
    let rows = nodes.items.iter().map(|node| {
        let status = &node.status;
        let cpu = status.cpu.as_ref();
        vec![
            node.metadata.name.to_string(),
            status.arch.to_string(),
            cpu.map(processor).unwrap_or_default(),
            output::maybe(cpu.and_then(|cpu| cpu.common_types.last())),
            match nesting(status) {
                Some(Ok(())) => "possible",
                Some(Err(_)) => "impossible",
                None => "",
            }
            .to_owned(),
        ]
    });
    let header = ["NAME", "ARCH", "CPU", "COMMON", "VMS INSIDE"];
    output::raw(output::table(&header, rows).as_bytes())?;
    in_common(&nodes.items).into_iter().for_each(output::note);
    Ok(())
}

/// The best common type that every x86 node has.
fn in_common(nodes: &[Node]) -> Option<String> {
    let x86 = nodes.iter().filter(|node| node.status.arch == Arch::X86_64);
    let cpus: Vec<_> = x86.map(|node| node.status.cpu.as_ref()).collect();
    let known = || cpus.iter().flatten();
    if known().count() < 2 {
        return None;
    }
    let which = if cpus.contains(&None) {
        "all x86_64 nodes that answered"
    } else {
        "all x86_64 nodes"
    };
    let has = |common: &&CommonCpu| known().all(|cpu| cpu.common_types.contains(common));
    Some(match CommonCpu::ALL.iter().rev().find(has) {
        Some(common) => format!("{which} have {common}"),
        None => format!("{which} together have no common CPU type"),
    })
}

pub(crate) async fn local_manifest(client: &Client) -> anyhow::Result<Option<PathBuf>> {
    if client.context().is_some() || client.options().node.is_some() {
        return Ok(None);
    }
    let id = roost_converge::fleet(client).await?.node;
    let node = NODES
        .get(
            client,
            NodePath {
                node: NodeRef::Id(id),
            },
            None,
        )
        .await?;
    Ok(node
        .status
        .host_config
        .and_then(|config| config.manifest)
        .map(PathBuf::from))
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    match command {
        Command::List { cpu: false } => NODES.list(app, ListQuery::default()).await,
        Command::List { cpu: true } => compare(app, false).await,
        Command::Capabilities => compare(app, true).await,
        Command::Show { node } => {
            let client = app.client().await?;
            show(app, &NODES.get(&client, NodePath { node }, None).await?)
        }
        Command::Set {
            node,
            pool,
            no_pool,
            explicit_only,
            file,
            write,
        } => {
            let file: Option<NodeSpec> = file.read()?;
            let edit = |current: Option<NodeSpec>| {
                let missing =
                    || not_found("there is no such node; add one with `roost fleet invite node`");
                let mut spec = file.unwrap_or(current.ok_or_else(missing)?);
                spec.pools.extend(pool);
                spec.pools.retain(|pool| !no_pool.contains(pool));
                spec.explicit_only = explicit_only.unwrap_or(spec.explicit_only);
                Ok(spec)
            };
            (NODES.change(app, NodePath { node }, None, &write, edit)).await
        }
        Command::Settings {
            node,
            capacity,
            guest_api,
            shutdown_timeout,
            forward_ports,
            images,
            defaults,
            file,
            write,
        } => {
            let shutdown = shutdown_timeout.map(|limit| limit.as_secs().try_into());
            let shutdown: Option<u32> = shutdown.transpose()?;
            let has_change = is_given(&(guest_api, shutdown, forward_ports))
                || is_given(&capacity)
                || is_given(&images)
                || is_given(&defaults);
            let edit = has_change.then_some(|spec: &mut NodeSettings| {
                capacity.change(&mut spec.capacity);
                spec.guest_api = guest_api.unwrap_or(spec.guest_api);
                spec.shutdown_timeout_seconds = shutdown.or(spec.shutdown_timeout_seconds);
                if let Some(Maybe(ports)) = forward_ports {
                    spec.forward_ports = ports;
                }
                images.change(&mut spec.images);
                defaults.change(&mut spec.defaults);
            });
            let whose = node.to_string();
            let change = SETTINGS.change(app, NodePath { node }, &whose, file, &write, edit);
            let times = |settings: NodeSettings| {
                let times = settings.capacity.memory_overcommit;
                times.unwrap_or(Overcommit::NONE)
            };
            let change = change.await?;
            if change.is_some_and(|(before, now)| times(now) > times(before)) {
                output::note(
                    "a VM on this node can lose its power at any moment now: when all of them use \
                     their memory, they can stand still for minutes until the kernel kills one",
                );
            }
            Ok(())
        }
        Command::Update {
            node,
            system,
            older,
            authority,
            no_wait,
        } => system::update(app, node, &system, older, &authority, !no_wait).await,
        Command::Rollback { node, no_wait } => system::rollback(app, node, !no_wait).await,
        Command::Remove { node, options } => {
            let stays = what_stays(&app.client().await?, &node).await;
            (NODES.delete(app, NodePath { node }, None, &options)).await?;
            stays.into_iter().for_each(output::warn);
            Ok(())
        }
    }
}

/// The VMs of a node that is removed go on there, and nobody else in the fleet can reach them.
async fn what_stays(client: &Client, node: &NodeRef) -> Option<String> {
    let is_there = |id: &NodeId, name: &Name| match node {
        NodeRef::Id(node) => node == id,
        NodeRef::Name(node) => node == name,
    };
    let list = client.call(&ops::VM_LIST, NoPath {}, ListQuery::default(), NoBody);
    let list = match list.await {
        Ok(list) => list,
        Err(error) => return Some(format!("cannot tell which VMs {node} has: {error}")),
    };
    let mut silent = list.unreachable.iter();
    if let Some(silent) = silent.find(|silent| is_there(&silent.id, &silent.name)) {
        let why = &silent.reason;
        return Some(format!("cannot tell which VMs {node} has: {why}"));
    }
    let vms = list.items.iter().filter(|vm| {
        let on = &vm.status.node;
        is_there(&on.id, &on.name)
    });
    let vms = output::joined(vms.map(|vm| &vm.metadata.name));
    (!vms.is_empty()).then(|| {
        format!(
            "these VMs stay on {node}, and nobody else reaches them until it joins again: {vms}"
        )
    })
}
