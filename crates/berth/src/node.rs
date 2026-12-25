use std::{path::PathBuf, time::Duration};

use berth_api::{
    ListQuery, MAX_JSON_BODY, NoBody, NoQuery, Node, NodePath, NodeSettings, NodeSpec, NodeStatus,
    ProjectQuery, PutRequest, ops,
};
use berth_auth::NodeRef;
use berth_types::{GiB, MiB, Name};

use crate::{
    app::App,
    exit::not_found,
    object::{self, DeleteOptions, Kind, SpecFile, Write},
    output::{self, Row},
    parse,
};

type Nodes = Kind<NodePath, ProjectQuery, NodeSpec, NodeStatus, PutRequest<NodeSpec>>;

const NODES: Nodes = Kind {
    name: "node",
    list: ops::NODE_LIST,
    get: ops::NODE_GET,
    put: ops::NODE_PUT,
    delete: ops::NODE_DELETE,
};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// List the nodes of the fleet.
    List,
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
        /// Offer at most this many virtual CPUs.
        #[arg(long)]
        vcpus: Option<u32>,
        /// Offer at most this much memory, such as 64G.
        #[arg(long, value_parser = parse::memory)]
        memory: Option<MiB>,
        /// Offer at most this much disk, such as 500G.
        #[arg(long, value_parser = parse::disk)]
        disk: Option<GiB>,
        /// Whether guests may talk to the API at all.
        #[arg(long, value_name = "true|false")]
        guest_api: Option<bool>,
        /// How long all VMs together may take to shut down when the node does, such as 5m. At most
        /// 25m.
        #[arg(long, value_parser = parse::duration)]
        shutdown_timeout: Option<Duration>,
        /// All of the settings from a JSON file, such as a relay for this node to run, or `-`.
        #[arg(long, short)]
        file: Option<PathBuf>,
        #[command(flatten)]
        write: Write,
    },
    /// Remove a node from the fleet. If the home node is gone, use `berth fleet revoke`.
    Remove {
        node: NodeRef,
        #[command(flatten)]
        options: DeleteOptions,
    },
}

impl Row for Node {
    const HEADER: &'static [&'static str] = &[
        "NAME", "ONLINE", "HOME", "ARCH", "VCPUS", "MEMORY", "DISK", "POOLS", "PATH", "VERSION",
    ];

    fn cells(&self) -> Vec<String> {
        let (free, all) = (&self.status.free, &self.status.capacity);
        vec![
            self.metadata.name.to_string(),
            output::yes(self.status.online),
            output::yes(self.status.home),
            self.status.arch.to_string(),
            format!("{}/{}", free.vcpus, all.vcpus),
            format!("{}/{} MiB", free.memory, all.memory),
            format!("{}/{} GiB", free.disk, all.disk),
            output::joined(&self.spec.pools),
            output::maybe(self.status.path.as_ref()),
            self.status.version.clone(),
        ]
    }
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    match command {
        Command::List => NODES.list(app, ListQuery::default()).await,
        Command::Show { node } => NODES.show(app, NodePath { node }, None).await,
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
                    || not_found("there is no such node; add one with `berth fleet invite node`");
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
            vcpus,
            memory,
            disk,
            guest_api,
            shutdown_timeout,
            file,
            write,
        } => {
            let client = app.client().await?;
            let path = NodePath { node: node.clone() };
            let current = client.call(&ops::NODE_SETTINGS_GET, path, NoQuery {}, NoBody);
            let current = current.await?;
            let file: Option<NodeSettings> = file
                .map(|file| parse::json_file(&file, MAX_JSON_BODY as u64))
                .transpose()?;
            let mut spec = file.unwrap_or_else(|| current.spec.clone());
            spec.capacity.vcpus = vcpus.or(spec.capacity.vcpus);
            spec.capacity.memory = memory.or(spec.capacity.memory);
            spec.capacity.disk = disk.or(spec.capacity.disk);
            spec.guest_api = guest_api.unwrap_or(spec.guest_api);
            if let Some(limit) = shutdown_timeout {
                spec.shutdown_timeout_seconds = Some(limit.as_secs().try_into()?);
            }
            let labels = write.relabel(Some(&current));
            let same = spec == current.spec && labels == current.metadata.labels;
            if same && !write.adopt {
                return output::object(&current, app.format());
            }
            let client = client.replacing(&current.metadata)?;
            let body = PutRequest { labels, spec };
            let path = NodePath { node: node.clone() };
            let query = write.query(None);
            let applied = client.call(&ops::NODE_SETTINGS_PUT, path, query, body);
            let (kind, node) = ("settings of node", node.to_string());
            let applied = applied.await?;
            object::report(app, kind, &node, Some(&current), &applied, &write)
        }
        Command::Remove { node, options } => {
            NODES.delete(app, NodePath { node }, None, &options).await
        }
    }
}
