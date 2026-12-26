use berth_api::{
    ListQuery, NoBody, NoPath, PoolPath, ProjectQuery, PutRequest, StoragePool, StoragePoolSpec,
    StoragePoolStatus, ops,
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
        /// A directory under one of the `storageRoots` in the `node.toml` of the node.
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
        let is_known = self.status.problem.is_none();
        let size = |bytes| output::maybe(is_known.then(|| output::bytes(bytes)).as_ref());
        vec![
            self.metadata.name.to_string(),
            size(self.status.free),
            size(self.status.used),
            size(self.status.total),
            output::maybe(self.spec.path.as_ref()),
            self.status.node.to_string(),
        ]
    }
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    match command {
        Command::List => {
            let client = app.client().await?;
            let pools = client.call(&POOLS.list, NoPath {}, ListQuery::default(), NoBody);
            let pools = pools.await?;
            output::list(&pools, app.format())?;
            for pool in &pools.items {
                if let Some(problem) = &pool.status.problem {
                    let name = &pool.metadata.name;
                    output::warn(format!(
                        "nobody can use the storage pool {name} now: {problem}"
                    ));
                }
            }
            Ok(())
        }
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
