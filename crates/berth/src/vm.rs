use std::path::PathBuf;

use anyhow::{Context, bail};
use berth_api::{
    CreateVm, DeleteVmQuery, ListQuery, NoBody, NoPath, NoQuery, OpState, Operation, PowerQuery,
    ProjectQuery, Vm, VmPath, ops,
};
use berth_client::Client;
use berth_spec::VmSpec;
use berth_types::{Labels, MiB, Name, VmRef};

use crate::{
    PATIENCE,
    output::{self, Format},
};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Create a VM and wait until it runs.
    Create(Create),
    /// List the VMs that you may see.
    List {
        /// Only those in this project.
        #[arg(long)]
        project: Option<Name>,
    },
    /// Show one VM.
    Show(Which),
    /// Start a VM.
    Start(Which),
    /// Shut a VM down.
    Stop {
        #[command(flatten)]
        which: Which,
        /// Pull the power instead of asking the guest.
        #[arg(long)]
        force: bool,
    },
    /// Stop a VM and delete it with its disks.
    Delete {
        #[command(flatten)]
        which: Which,
        /// Pull the power instead of asking the guest.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, clap::Args)]
pub struct Which {
    /// The name or the id of the VM.
    vm: VmRef,
    /// The project of a VM that is given by its name.
    #[arg(long)]
    project: Option<Name>,
}

impl Which {
    fn path(&self) -> VmPath {
        VmPath {
            vm: self.vm.clone(),
        }
    }
}

#[derive(Debug, clap::Args)]
pub struct Create {
    name: Name,
    #[arg(long)]
    project: Option<Name>,
    /// How many virtual CPUs the VM gets.
    #[arg(long)]
    cpus: Option<u16>,
    /// For example 512M or 2G.
    #[arg(long, value_parser = memory)]
    memory: Option<MiB>,
    /// A JSON file with the spec. Other options win over it.
    #[arg(long, short)]
    file: Option<PathBuf>,
}

fn memory(text: &str) -> Result<MiB, String> {
    let (number, unit) = match text.strip_suffix('G') {
        Some(number) => (number, 1024),
        None => (text.strip_suffix('M').unwrap_or_default(), 1),
    };
    let mib = number.parse::<u64>().ok();
    mib.and_then(|number| number.checked_mul(unit))
        .map(MiB)
        .ok_or_else(|| "expected a whole number followed by M or G".to_owned())
}

pub async fn run(client: &Client, command: Command, format: Format) -> anyhow::Result<()> {
    match command {
        Command::Create(options) => create(client, options, format).await,
        Command::List { project } => {
            let query = ListQuery {
                project,
                local: false,
            };
            let list = client.call(&ops::VM_LIST, NoPath {}, query, NoBody).await?;
            if format == Format::Json {
                output::json(&list)?;
            } else {
                output::vms(&list.items);
            }
            for node in &list.unreachable {
                eprintln!(
                    "berth: the node {} did not answer: {}",
                    node.name, node.reason
                );
            }
            Ok(())
        }
        Command::Show(which) => {
            let vm = show(client, which.path(), which.project).await?;
            print(&vm, format)
        }
        Command::Start(which) => {
            let query = PowerQuery {
                project: which.project.clone(),
                ..PowerQuery::default()
            };
            let operation = client.call(&ops::VM_START, which.path(), query, NoBody);
            finish(client, operation.await?).await?;
            let vm = show(client, which.path(), which.project).await?;
            print(&vm, format)
        }
        Command::Stop { which, force } => {
            let query = PowerQuery {
                project: which.project.clone(),
                force,
                timeout_seconds: None,
            };
            let operation = client.call(&ops::VM_STOP, which.path(), query, NoBody);
            finish(client, operation.await?).await?;
            let vm = show(client, which.path(), which.project).await?;
            print(&vm, format)
        }
        Command::Delete { which, force } => {
            let query = DeleteVmQuery {
                project: which.project.clone(),
                force,
                ..DeleteVmQuery::default()
            };
            let operation = client.call(&ops::VM_DELETE, which.path(), query, NoBody);
            let operation = finish(client, operation.await?).await?;
            if format == Format::Json {
                return output::json(&operation);
            }
            println!("deleted {}", which.vm);
            Ok(())
        }
    }
}

async fn create(client: &Client, options: Create, format: Format) -> anyhow::Result<()> {
    let mut spec = match &options.file {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            serde_json::from_str::<VmSpec>(&text)
                .with_context(|| format!("reading the spec in {}", path.display()))?
        }
        None => VmSpec::default(),
    };
    spec.cpu.vcpus = options.cpus.unwrap_or(spec.cpu.vcpus);
    spec.memory.mib = options.memory.unwrap_or(spec.memory.mib);
    let body = CreateVm {
        id: None,
        name: options.name,
        project: options.project.unwrap_or_else(Name::default_project),
        labels: Labels::default(),
        spec,
        pins: [].into(),
    };
    let created = client.call(&ops::VM_CREATE, NoPath {}, NoQuery {}, body);
    let created = created.await?;
    finish(client, created.operation).await?;
    let id = created
        .vm
        .metadata
        .id
        .parse()
        .context("the id of the new VM")?;
    let path = VmPath { vm: VmRef::Id(id) };
    let vm = show(client, path, None).await?;
    print(&vm, format)
}

async fn show(client: &Client, path: VmPath, project: Option<Name>) -> anyhow::Result<Vm> {
    let query = ProjectQuery { project };
    Ok(client.call(&ops::VM_GET, path, query, NoBody).await?)
}

/// A guest may take minutes to shut down, and the server ends that wait, not this one.
async fn finish(client: &Client, operation: Operation) -> anyhow::Result<Operation> {
    let done = client.wait(&operation, PATIENCE).await?;
    if done.state == OpState::Succeeded {
        return Ok(done);
    }
    match done.error {
        Some(problem) => Err(berth_client::ClientError::from(problem).into()),
        None => bail!("the operation {} failed", done.id),
    }
}

fn print(vm: &Vm, format: Format) -> anyhow::Result<()> {
    match format {
        Format::Json => output::json(vm),
        Format::Table => {
            output::vm(vm);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_needs_a_unit() {
        assert_eq!(memory("512M"), Ok(MiB(512)));
        assert_eq!(memory("2G"), Ok(MiB(2048)));
        for text in ["", "2", "G", "-1G", "1.5G", "18446744073709551615G"] {
            assert!(memory(text).is_err(), "{text}");
        }
    }
}
