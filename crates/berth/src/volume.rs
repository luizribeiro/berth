use berth_api::{
    ListQuery, ProjectQuery, PutRequest, Volume, VolumePath, VolumeSpec, VolumeStatus, ops,
};
use berth_types::{GiB, Name, VolumeRef};

use crate::{
    app::App,
    exit::usage,
    object::{DeleteOptions, Kind, SpecFile, Write},
    output::{self, Row},
    parse,
};

type Volumes = Kind<VolumePath, ProjectQuery, VolumeSpec, VolumeStatus, PutRequest<VolumeSpec>>;

const VOLUMES: Volumes = Kind {
    name: "volume",
    list: ops::VOLUME_LIST,
    get: ops::VOLUME_GET,
    put: ops::VOLUME_PUT,
    delete: ops::VOLUME_DELETE,
};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// List the volumes that you may see.
    List {
        /// Only those in this project.
        #[arg(long)]
        project: Option<Name>,
    },
    /// Show one volume.
    Show(Which),
    /// Create an empty volume, or change one.
    Set {
        #[command(flatten)]
        which: Which,
        /// For example 20G. A volume that exists grows to that, also under a VM that runs. Nothing
        /// makes it smaller. A volume on an image needs a writable start if it grew while detached.
        #[arg(long, value_parser = parse::disk)]
        size: Option<GiB>,
        /// The storage pool that holds it.
        #[arg(long, value_name = "POOL")]
        storage: Option<Name>,
        #[command(flatten)]
        file: SpecFile,
        #[command(flatten)]
        write: Write,
    },
    /// Delete a volume with its content.
    Delete {
        #[command(flatten)]
        which: Which,
        #[command(flatten)]
        options: DeleteOptions,
    },
}

#[derive(Debug, clap::Args)]
pub struct Which {
    /// The name or the id of the volume.
    volume: VolumeRef,
    /// The project of a volume that is given by its name.
    #[arg(long)]
    project: Option<Name>,
}

impl Which {
    fn path(&self) -> VolumePath {
        VolumePath {
            volume: self.volume.clone(),
        }
    }
}

impl Row for Volume {
    const HEADER: &'static [&'static str] =
        &["NAME", "PROJECT", "SIZE", "USED", "STORAGE", "VM", "ID"];

    fn cells(&self) -> Vec<String> {
        vec![
            self.metadata.name.to_string(),
            output::maybe(self.metadata.project.as_ref()),
            format!("{} GiB", self.spec.size),
            output::bytes(self.status.allocated),
            self.spec.storage.to_string(),
            output::maybe(self.status.attached_to.as_ref()),
            self.status.id.to_string(),
        ]
    }
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    match command {
        Command::List { project } => {
            let query = ListQuery {
                project,
                local: false,
            };
            VOLUMES.list(app, query).await
        }
        Command::Show(which) => VOLUMES.show(app, which.path(), which.project).await,
        Command::Set {
            which,
            size,
            storage,
            file,
            write,
        } => {
            let file: Option<VolumeSpec> = file.read()?;
            let edit = |current: Option<VolumeSpec>| {
                let known = file.or(current);
                let mut spec = match (known, size) {
                    (Some(spec), _) => spec,
                    (None, Some(size)) => VolumeSpec {
                        size,
                        storage: Name::default_storage(),
                    },
                    (None, None) => return Err(usage("a new volume needs --size")),
                };
                spec.size = size.unwrap_or(spec.size);
                spec.storage = storage.unwrap_or(spec.storage);
                Ok(spec)
            };
            let (path, project) = (which.path(), which.project);
            VOLUMES.change(app, path, project, &write, edit).await
        }
        Command::Delete { which, options } => {
            VOLUMES
                .delete(app, which.path(), which.project, &options)
                .await
        }
    }
}
