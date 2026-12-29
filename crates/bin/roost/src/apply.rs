use std::path::PathBuf;

use roost_api::Manifest;
use roost_client::ClientError;
use roost_converge::{ApplyError, ApplyOptions, ObjectReport, Outcome};
use roost_types::Manager;

use crate::{
    app::{App, directory},
    exit::{failed, usage},
    output::{self, Row},
    parse,
};

#[derive(Debug, clap::Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct Apply {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    source: Option<Source>,
    /// Change nothing, and show what would change.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, clap::Subcommand)]
enum Command {
    /// Show how the API differs from the file.
    Diff(Source),
}

#[derive(Debug, clap::Args)]
struct Source {
    /// A JSON file that declares objects, or `-`. The Roost README has an example, and
    /// crates/portable/api/schema/manifest.json in its source names every field.
    #[arg(long, short)]
    file: PathBuf,
    /// Whose objects these are. Objects of another manager are left alone.
    #[arg(long, default_value = "cli")]
    manager: Manager,
    /// Delete objects of this manager that the file does not name, but no volume unless its last
    /// entry said `"onRemove": "deleteData"`.
    #[arg(long)]
    prune: bool,
    /// Require a local daemon configured with this manifest path before changing anything.
    #[arg(long)]
    require_node_manifest: bool,
    /// Where to remember what happens to a VM or a volume once the file no longer names it.
    #[arg(long, env = "STATE_DIRECTORY", value_name = "DIRECTORY")]
    state_dir: Option<PathBuf>,
}

#[cfg(test)]
pub fn bindings() -> [crate::bindings::Binding; 2] {
    use roost_api::{OPS, ops};

    use crate::bindings::bind;
    // A node and a device outlive their entries, and a dry run does not ask to delete a VM.
    let unused = [
        ops::NODE_DELETE.spec.id,
        ops::DEVICE_DELETE.spec.id,
        ops::VM_DELETE.spec.id,
    ];
    let declared = OPS.iter().filter(|op| op.manifest_kind().is_some());
    let declared: Vec<_> = declared
        .filter_map(|op| op.id.strip_suffix(".put"))
        .collect();
    let objects = OPS.iter().map(|op| op.id).filter(|id| {
        let (kind, action) = id.rsplit_once('.').unwrap();
        let is_used = matches!(action, "list" | "put" | "delete") && !unused.contains(id);
        is_used && declared.contains(&kind)
    });
    let (mut lists, mut writes): (Vec<_>, Vec<_>) = objects.partition(|id| id.ends_with(".list"));
    // Which module declares an operation makes no difference to the command.
    lists.sort_unstable();
    writes.sort_unstable();
    let mut diff = bind("apply.diff", &ops::KEY_REVOKE)
        .needs(&ops::FLEET_GET)
        .needs(&ops::WHOAMI_GET)
        .needs(&ops::ROSTER_GET)
        .needs(&ops::FLEET_SETTINGS_GET)
        .needs(&ops::NODE_SETTINGS_GET)
        .needs(&ops::NODE_GET)
        .needs(&ops::IMAGE_GET)
        .needs(&ops::VOLUME_GET)
        .needs(&ops::VM_GET);
    diff.operations.extend(writes);
    diff.needs.extend(lists);
    let apply = (diff.clone().named("apply"))
        .and(&ops::ROSTER_APPEND)
        .and(&ops::IMAGE_IMPORT)
        .and(&ops::VM_CREATE)
        .and(&ops::VM_RESTART)
        .and(&ops::VM_DELETE)
        .needs(&ops::OPERATION_GET);
    [apply, diff]
}

impl Row for ObjectReport {
    const HEADER: &'static [&'static str] = &["ENTRY", "PROJECT", "OUTCOME"];

    fn cells(&self) -> Vec<String> {
        vec![
            self.entry.clone(),
            output::maybe(self.project.as_ref()),
            self.outcome.to_string(),
        ]
    }
}

pub async fn run(app: &App, options: Apply) -> anyhow::Result<()> {
    let (source, dry_run) = match (options.command, options.source) {
        (Some(Command::Diff(source)), _) => (source, true),
        (None, Some(source)) => (source, options.dry_run),
        (None, None) => return Err(usage("say with --file what to apply")),
    };
    let manifest: Manifest = parse::json_file(&source.file, Manifest::MAX_LEN as u64)?;
    let client = app.client().await?.managed_by(source.manager);
    // At activation an older daemon may still be serving the instance socket.
    if source.require_node_manifest
        && crate::node::local_manifest(&client).await?.as_ref() != Some(&source.file)
    {
        anyhow::bail!(
            "the local node has not loaded this manifest, check the node configuration and retry"
        );
    }
    let state_dir = match source.state_dir {
        Some(directory) => directory,
        None => {
            // Another fleet can have a VM of the same name.
            let fleet = roost_converge::fleet(&client).await?;
            let own = directory("XDG_STATE_HOME", ".local/state")?;
            own.join("roost/apply").join(fleet.id.to_string())
        }
    };
    let options = ApplyOptions {
        prune: source.prune,
        dry_run,
        state_dir: Some(state_dir),
        timeout: app.timeout(),
    };
    let report = roost_converge::run(&client, &manifest, &options).await;
    let report = report.map_err(|error| match error {
        // The exit code depends on what the node said.
        ApplyError::Client(error) => ClientError::into(error),
        error => anyhow::Error::from(error),
    })?;
    if app.is_json() {
        output::json(&report)?;
    } else {
        if dry_run {
            output::note("nothing was changed; this is what would happen");
        }
        output::rows(&report.objects)?;
    }
    if report.failed() {
        let objects = &report.objects;
        let is_failed = |object: &&ObjectReport| matches!(object.outcome, Outcome::Failed(_));
        let count = objects.iter().filter(is_failed).count();
        output::warn(format!("{count} of {} objects failed", objects.len()));
        return Err(failed());
    }
    Ok(())
}
