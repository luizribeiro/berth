use berth_api::{
    ListQuery, PoolPath, ProjectQuery, PutRequest, StoragePool, StoragePoolSpec, StoragePoolStatus,
    ops,
};
use berth_types::Name;

use crate::{
    app::App,
    object::{DeleteOptions, Kind, SpecFile, Write},
    output::{self, Row},
};

type Pools =
    Kind<PoolPath, ProjectQuery, StoragePoolSpec, StoragePoolStatus, PutRequest<StoragePoolSpec>>;

const POOLS: Pools = Kind {
    name: "storage pool",
    list: ops::STORAGE_LIST,
    get: ops::STORAGE_GET,
    put: ops::STORAGE_PUT,
    delete: ops::STORAGE_DELETE,
};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// List the storage pools of a node.
    List,
    /// Show one storage pool.
    Show { pool: Name },
    /// Create or change a storage pool.
    Set {
        pool: Name,
        /// A directory under one of the storage roots in the node's own configuration file.
        #[arg(long)]
        path: Option<String>,
        #[command(flatten)]
        file: SpecFile,
        #[command(flatten)]
        write: Write,
    },
    /// Delete a storage pool that nothing uses.
    Delete {
        pool: Name,
        #[command(flatten)]
        options: DeleteOptions,
    },
}

impl Row for StoragePool {
    const HEADER: &'static [&'static str] = &["NAME", "FREE", "USED", "TOTAL", "PATH", "NODE"];

    fn cells(&self) -> Vec<String> {
        vec![
            self.metadata.name.to_string(),
            output::bytes(self.status.free),
            output::bytes(self.status.used),
            output::bytes(self.status.total),
            output::maybe(self.spec.path.as_ref()),
            self.status.node.to_string(),
        ]
    }
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    match command {
        Command::List => POOLS.list(app, ListQuery::default()).await,
        Command::Show { pool } => POOLS.show(app, PoolPath { pool }, None).await,
        Command::Set {
            pool,
            path,
            file,
            write,
        } => {
            let file: Option<StoragePoolSpec> = file.read()?;
            let edit = |current: Option<StoragePoolSpec>| {
                let mut spec = file.or(current).unwrap_or_default();
                spec.path = path.or(spec.path);
                Ok(spec)
            };
            (POOLS.change(app, PoolPath { pool }, None, &write, edit)).await
        }
        Command::Delete { pool, options } => {
            POOLS.delete(app, PoolPath { pool }, None, &options).await
        }
    }
}
