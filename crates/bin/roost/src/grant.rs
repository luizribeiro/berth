//! Grants let the guest of a VM create VMs of its own, within limits.

use std::{collections::BTreeSet, time::Duration};

use roost_api::{Grant, ListQuery, NamePath, PutRequest};
use roost_auth::{Ceilings, GUEST_GRANTABLE, GrantSpec, NodeCeiling, Privilege};
use roost_types::{GiB, MiB, Name, NetworkName, Reach, USUAL_CPU_WEIGHT, VmRef};

use crate::{
    app::App,
    exit::{not_found, usage},
    object::{DeleteOptions, Kind, SpecFile, Write, WriteOptions},
    output::{self, Row},
    parse,
};

const GRANTS: Kind<Grant> = Kind::new("grant");

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Let the guests of some VMs create VMs. What you do not allow is denied.
    Create(Box<Create>),
    /// List the grants.
    List,
    /// Show one grant, and how much of it is used.
    Show { name: Name },
    /// Give an existing grant to more VMs.
    Bind(Binding),
    /// Take a grant away from VMs. The VMs that they created stay.
    Unbind(Binding),
    /// Delete a grant. The VMs that were created with it stay.
    Delete {
        name: Name,
        #[command(flatten)]
        options: DeleteOptions,
    },
}

#[derive(Debug, clap::Args)]
pub struct Binding {
    name: Name,
    /// The names or ids of the VMs.
    #[arg(required = true)]
    vm: Vec<VmRef>,
    #[command(flatten)]
    write: Write,
}

#[derive(Debug, clap::Args)]
pub struct Create {
    name: Name,
    /// The project that the new VMs are in.
    #[arg(long)]
    project: Option<Name>,
    /// Give the grant to this VM. May be repeated.
    #[arg(long, value_name = "VM")]
    bind: Vec<VmRef>,
    /// What the guest may do with the VMs that it creates, such as vm.create. Everything that a
    /// guest can ever do when absent.
    #[arg(long, value_name = "PRIVILEGE")]
    allow: Vec<Privilege>,
    /// The grant ends after this time, such as 30d.
    #[arg(long, value_parser = parse::duration)]
    expires: Option<Duration>,
    #[command(flatten)]
    limits: Limits,
    #[command(flatten)]
    file: SpecFile,
    #[command(flatten)]
    write: WriteOptions,
}

#[derive(Debug, Default, clap::Args)]
#[command(next_help_heading = "Limits")]
struct Limits {
    /// How many VMs may exist at a time.
    #[arg(long, value_name = "COUNT")]
    max_vms: Option<u32>,
    /// Virtual CPUs of one VM. 2 when absent.
    #[arg(long, value_name = "COUNT")]
    vm_vcpus: Option<u16>,
    /// The part of busy CPUs that one VM may have beside others. 100 when absent, as every VM has.
    #[arg(long, value_name = "WEIGHT")]
    vm_cpu_weight: Option<u16>,
    /// Memory of one VM. 2G when absent.
    #[arg(long, value_name = "SIZE", value_parser = parse::memory)]
    vm_memory: Option<MiB>,
    /// Disk of one VM. 20G when absent.
    #[arg(long, value_name = "SIZE", value_parser = parse::disk)]
    vm_disk: Option<GiB>,
    /// Virtual CPUs of all VMs. Enough for --max-vms of the largest when absent, as for the other
    /// totals.
    #[arg(long, value_name = "COUNT")]
    total_vcpus: Option<u32>,
    #[arg(long, value_name = "SIZE", value_parser = parse::memory)]
    total_memory: Option<MiB>,
    #[arg(long, value_name = "SIZE", value_parser = parse::disk)]
    total_disk: Option<GiB>,
    /// How long a VM may live. 1d when absent. One that does not say when it is to be deleted lives
    /// for that long, and at most 90d.
    #[arg(long, value_name = "DURATION", value_parser = parse::duration)]
    max_ttl: Option<Duration>,
    /// Allow VMs that live until somebody deletes them. Without it, a VM is deleted after --max-ttl at
    /// the latest.
    #[arg(long)]
    persistent: bool,
    /// Allow VMs that can run VMs of their own. They can use much more of the host's kernel.
    #[arg(long)]
    nested: bool,
    /// How far the new VMs may get over their networks. `internet` when absent.
    #[arg(long, value_parser = parse::reach())]
    reach: Option<Reach>,
    /// Allow this image.
    #[arg(long, value_name = "IMAGE")]
    image: Vec<Name>,
    /// Allow this network, such as `user`. Without any, the new VMs have no network.
    #[arg(long, value_name = "NETWORK")]
    network: Vec<NetworkName>,
    /// Allow this storage pool. `default` when absent.
    #[arg(long, value_name = "POOL")]
    storage: Vec<Name>,
    /// How many ports of the host's loopback address one VM may have.
    #[arg(long, value_name = "COUNT")]
    host_forwards: Option<u16>,
    /// Allow this node. Only the node of the guest itself when absent.
    #[arg(long, value_name = "NODE", conflicts_with = "any_node")]
    node: Vec<Name>,
    /// Allow every node.
    #[arg(long)]
    any_node: bool,
    /// How many generations of VMs may follow. 1 when absent, so the new VMs create none.
    #[arg(long, value_name = "COUNT")]
    max_depth: Option<u8>,
}

#[cfg(test)]
pub fn bindings() -> Vec<crate::bindings::Binding> {
    use roost_api::ops;

    use crate::bindings::bind;
    vec![
        bind("grant.show", &ops::GRANT_GET),
        bind("grant.create", &ops::GRANT_PUT),
        bind("grant.bind", &ops::GRANT_PUT),
        bind("grant.unbind", &ops::GRANT_PUT),
    ]
}

impl Limits {
    fn new_ceilings(&self) -> anyhow::Result<Ceilings> {
        let missing = || usage("say with --max-vms how many VMs the guest may create");
        let max_vms = self.max_vms.ok_or_else(missing)?;
        let vm_vcpus = self.vm_vcpus.unwrap_or(2);
        let vm_memory = self.vm_memory.unwrap_or(MiB(2048));
        let vm_disk = self.vm_disk.unwrap_or(GiB(20));
        Ok(Ceilings {
            max_vms,
            vm_vcpus,
            vm_memory,
            vm_disk,
            total_vcpus: max_vms.saturating_mul(vm_vcpus.into()),
            total_memory: MiB(vm_memory.0.saturating_mul(max_vms.into())),
            total_disk: GiB(vm_disk.0.saturating_mul(max_vms.into())),
            max_ttl_seconds: 24 * 60 * 60,
            storage: [Name::default_storage()].into(),
            max_depth: 1,
            ..Ceilings::default_deny()
        })
    }

    fn apply(self, ceilings: &mut Ceilings) {
        fn set<T>(field: &mut T, value: Option<T>) {
            if let Some(value) = value {
                *field = value;
            }
        }
        fn replace<T: Ord>(field: &mut BTreeSet<T>, values: Vec<T>) {
            if !values.is_empty() {
                *field = values.into_iter().collect();
            }
        }
        set(&mut ceilings.max_vms, self.max_vms);
        set(&mut ceilings.vm_vcpus, self.vm_vcpus);
        set(&mut ceilings.vm_cpu_weight, self.vm_cpu_weight);
        set(&mut ceilings.vm_memory, self.vm_memory);
        set(&mut ceilings.vm_disk, self.vm_disk);
        set(&mut ceilings.total_vcpus, self.total_vcpus);
        set(&mut ceilings.total_memory, self.total_memory);
        set(&mut ceilings.total_disk, self.total_disk);
        let max_ttl = self.max_ttl.map(|ttl| ttl.as_secs());
        set(&mut ceilings.max_ttl_seconds, max_ttl);
        ceilings.persistent |= self.persistent;
        ceilings.nested |= self.nested;
        set(&mut ceilings.reach, self.reach);
        replace(&mut ceilings.images, self.image);
        replace(&mut ceilings.networks, self.network);
        replace(&mut ceilings.storage, self.storage);
        set(&mut ceilings.host_forwards, self.host_forwards);
        set(&mut ceilings.max_depth, self.max_depth);
        if self.any_node {
            ceilings.nodes = NodeCeiling::Any;
        } else if !self.node.is_empty() {
            ceilings.nodes = NodeCeiling::Named(self.node.into_iter().collect());
        }
    }
}

impl Create {
    fn spec(self) -> anyhow::Result<GrantSpec> {
        let mut spec = match self.file.read::<GrantSpec>()? {
            Some(spec) => spec,
            None => GrantSpec {
                project: Name::default_project(),
                bind: BTreeSet::new(),
                privileges: GUEST_GRANTABLE.iter().copied().collect(),
                ceilings: self.limits.new_ceilings()?,
                expires_at: None,
            },
        };
        spec.project = self.project.unwrap_or(spec.project);
        spec.bind.extend(self.bind);
        if !self.allow.is_empty() {
            spec.privileges = self.allow.into_iter().collect();
        }
        spec.expires_at = self.expires.map(parse::later).or(spec.expires_at);
        self.limits.apply(&mut spec.ceilings);
        Ok(spec)
    }
}

/// What nobody would guess from the names in a grant.
fn warnings(spec: &GrantSpec) -> Vec<String> {
    let mut warnings = Vec::new();
    let (reach, networks) = (spec.ceilings.reach, &spec.ceilings.networks);
    let reached = match reach {
        Reach::Internet => None,
        _ if networks.is_empty() => {
            Some("no network is allowed, so the new VMs reach nothing, whatever `reach` says")
        }
        Reach::Lan => Some("the new VMs can reach your local network, and not only the internet"),
        Reach::All => Some(
            "the new VMs can reach the host itself and everything that it reaches, such as your \
             local network, its containers and its VPNs",
        ),
    };
    warnings.extend(reached.map(str::to_owned));
    if spec.ceilings.images.is_empty() {
        warnings.push("no image is allowed, so the new VMs start with empty disks".to_owned());
    }
    if spec.ceilings.vm_cpu_weight > USUAL_CPU_WEIGHT {
        warnings.push(
            "the new VMs can get more of busy CPUs than VMs with the usual weight of 100"
                .to_owned(),
        );
    }
    if spec.ceilings.persistent {
        warnings.push("the new VMs can live until somebody deletes them".to_owned());
    }
    if spec.ceilings.nested {
        warnings.push(
            "the new VMs can run VMs of their own, which lets them use much more of the host's \
             kernel"
                .to_owned(),
        );
    }
    warnings
}

impl Row for Grant {
    const HEADER: &'static [&'static str] = &["NAME", "PROJECT", "HELD BY", "VMS", "EXPIRES"];

    fn cells(&self) -> Vec<String> {
        let holders = self.status.bound.iter().map(|bound| match &bound.name {
            Some(name) => name.to_string(),
            None => bound.vm.to_string(),
        });
        let used = self
            .status
            .usage
            .as_ref()
            .map(|usage| usage.vms.to_string());
        let used = used.as_deref().unwrap_or("?");
        vec![
            self.metadata.name.to_string(),
            self.spec.project.to_string(),
            output::joined(holders),
            format!("{used}/{}", self.spec.ceilings.max_vms),
            self.spec.expires_at.map(output::time).unwrap_or_default(),
        ]
    }
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    match command {
        Command::Create(options) => create(app, *options).await,
        Command::List => GRANTS.list(app, ListQuery::default()).await,
        Command::Show { name } => GRANTS.show(app, NamePath { name }, None).await,
        Command::Bind(binding) => {
            let edit = |bound: &mut BTreeSet<VmRef>, vms| bound.extend(vms);
            rebind(app, binding, edit).await
        }
        Command::Unbind(binding) => {
            let client = app.client().await?;
            let path = NamePath {
                name: binding.name.clone(),
            };
            let grant = GRANTS.get(&client, path, None).await?;
            // The same VM can be asked for by its name and be bound by its id, or the reverse.
            let same = |vm: &VmRef, other: &VmRef| {
                vm == other
                    || grant.status.bound.iter().any(|bound| {
                        let is = |vm: &VmRef| match vm {
                            VmRef::Id(id) => bound.vm == *id,
                            VmRef::Name(name) => bound.name.as_ref() == Some(name),
                        };
                        is(vm) && is(other)
                    })
            };
            let edit = |bound: &mut BTreeSet<VmRef>, vms: Vec<VmRef>| {
                bound.retain(|vm| !vms.iter().any(|other| same(vm, other)));
            };
            rebind(app, binding, edit).await
        }
        Command::Delete { name, options } => {
            GRANTS.delete(app, NamePath { name }, None, &options).await
        }
    }
}

async fn create(app: &App, options: Create) -> anyhow::Result<()> {
    let write = options.write.clone();
    let name = options.name.clone();
    let spec = options.spec()?;
    let client = app.client().await?;
    let path = NamePath { name };
    GRANTS.must_be_new(&client, path.clone()).await?;
    let warnings = warnings(&spec);
    let body = PutRequest {
        labels: write.labels.labels(),
        spec,
    };
    GRANTS.create(app, path, &write, body).await?;
    for warning in warnings {
        output::note(format!("note: {warning}"));
    }
    Ok(())
}

async fn rebind(
    app: &App,
    binding: Binding,
    edit: impl FnOnce(&mut BTreeSet<VmRef>, Vec<VmRef>),
) -> anyhow::Result<()> {
    let path = NamePath { name: binding.name };
    let change = |current: Option<GrantSpec>| {
        let missing = || not_found("there is no such grant; make it with `roost grant create`");
        let mut spec = current.ok_or_else(missing)?;
        edit(&mut spec.bind, binding.vm);
        Ok(spec)
    };
    GRANTS.change(app, path, None, &binding.write, change).await
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Line {
        #[command(flatten)]
        create: Create,
    }

    fn spec(args: &[&str]) -> anyhow::Result<GrantSpec> {
        Line::try_parse_from([&["create", "lab"], args].concat())?
            .create
            .spec()
    }

    #[test]
    fn a_grant_allows_only_what_was_said() {
        assert!(spec(&[]).is_err());
        let spec = spec(&["--max-vms", "3", "--vm-memory", "1G"]).unwrap();
        let ceilings = &spec.ceilings;
        assert_eq!((ceilings.max_vms, ceilings.max_depth), (3, 1));
        assert_eq!(
            (ceilings.total_vcpus, ceilings.total_memory),
            (6, MiB(3072))
        );
        assert!(ceilings.networks.is_empty() && ceilings.images.is_empty());
        assert!(!ceilings.persistent && !ceilings.nested);
        assert_eq!(ceilings.reach, Reach::Internet);
        assert_eq!(ceilings.vm_cpu_weight, 100);
        assert_eq!(ceilings.nodes, NodeCeiling::Host);
        assert_eq!(spec.privileges.len(), GUEST_GRANTABLE.len());
        assert_eq!(spec.expires_at, None);
    }

    #[test]
    fn what_a_network_reaches_besides_the_internet_is_said() {
        let of = |args: &[&str]| warnings(&spec(args).unwrap()).join("\n");
        let plain = ["--max-vms", "1", "--image", "debian-13"];
        assert_eq!(of(&plain), "");
        let network = [&plain[..], &["--network", "user"]].concat();
        assert_eq!(of(&network), "");
        for (reach, reached) in [("lan", "local network"), ("all", "the host itself")] {
            let text = of(&[&network[..], &["--reach", reach]].concat());
            assert!(text.contains(reached), "{text}");
            let text = of(&[&plain[..], &["--reach", reach]].concat());
            assert!(text.contains("no network is allowed"), "{text}");
        }
        assert!(of(&[&plain[..], &["--nested"]].concat()).contains("kernel"));
        let weighs = |weight| of(&[&plain[..], &["--vm-cpu-weight", weight]].concat());
        assert!(weighs("101").contains("busy CPUs") && weighs("50").is_empty());
    }
}
