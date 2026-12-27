use berth_api::{
    ListQuery, NoBody, NoPath, PoolPath, ProjectQuery, PutRequest, StoragePool, StoragePoolSpec,
    StoragePoolStatus, ops,
};
use berth_types::{Name, StorageCapability};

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
    /// Compare what the storage pools on this node can do.
    Capabilities,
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

struct Capability([String; 4]);

impl Row for Capability {
    const HEADER: &'static [&'static str] = &["POOL", "CAPABILITY", "AVAILABLE", "WHY NOT"];

    fn cells(&self) -> Vec<String> {
        self.0.to_vec()
    }
}

fn capabilities(pool: &StoragePool) -> impl Iterator<Item = Capability> {
    let status = &pool.status;
    StorageCapability::ALL.iter().map(move |cap| {
        let problem = status
            .problem
            .as_ref()
            .or_else(|| status.lacking.get(cap.key()));
        let (available, why) = match problem {
            Some(why) => ("no", why.as_str()),
            None if status.capabilities.contains(cap) => ("yes", ""),
            None => ("unknown", "the node did not report this capability"),
        };
        Capability([
            pool.metadata.name.to_string(),
            cap.to_string(),
            available.to_owned(),
            why.to_owned(),
        ])
    })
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
        Command::List | Command::Capabilities => {
            let client = app.client().await?;
            let pools = client.call(&POOLS.list, NoPath {}, ListQuery::default(), NoBody);
            let pools = pools.await?;
            if matches!(command, Command::Capabilities) && !app.is_json() {
                output::unreachable(&pools.unreachable);
                let rows = pools
                    .items
                    .iter()
                    .flat_map(capabilities)
                    .collect::<Vec<_>>();
                return output::rows(&rows);
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_capability_is_distinct_from_an_unreported_one() {
        let mut pool: StoragePool = serde_json::from_value(serde_json::json!({
            "kind": "storagePool",
            "metadata": {
                "id": "test", "name": "test", "generation": 1, "labels": {},
                "resourceVersion": "1", "createdAt": 0
            },
            "spec": {},
            "status": {
                "node": berth_types::NodeId::new([1;16]),
                "total": 10, "used": 3, "free": 7,
                "capabilities": ["storage.raw"],
                "lacking": {"storage.overlay": "missing inspector"}
            }
        }))
        .unwrap();
        let find = |key: &str| capabilities(&pool).find(|row| row.0[1] == key).unwrap();
        assert_eq!(find("storage.raw").0[2], "yes");
        assert_eq!(find("storage.overlay").0[2..], ["no", "missing inspector"]);
        assert_eq!(find("storage.copy").0[2], "unknown");
        pool.status.problem = Some("disk offline".into());
        assert!(capabilities(&pool).all(|row| row.0[2..] == ["no", "disk offline"]));
    }
}
