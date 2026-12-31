use std::time::Duration;

use roost_api::CreateVm;
use roost_spec::{ImageRef, VmSpec};
use roost_types::{Name, OnExpire};

use crate::{
    app::App,
    parse::{self, LabelOptions},
    vm,
};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Create a VM that is deleted when its time is up.
    Run(Box<Run>),
}

#[derive(Debug, clap::Args)]
pub struct Run {
    /// Start from this image: a name, or sha256:DIGEST.
    image: ImageRef,
    /// A name is made up when you give none.
    #[arg(long)]
    name: Option<Name>,
    #[arg(long)]
    project: Option<Name>,
    /// Delete the VM with its disks this long after its creation, such as 10m. After an hour if
    /// you do not say it, or as soon as a grant asks for.
    #[arg(long, value_name = "TIME", value_parser = parse::duration)]
    delete_after: Option<Duration>,
    #[command(flatten)]
    spec: vm::SpecOptions,
    #[command(flatten)]
    labels: LabelOptions,
    /// Show where the VM would run, and why, and create nothing.
    #[arg(long)]
    dry_run: bool,
    /// Return as soon as a node has accepted the VM.
    #[arg(long)]
    no_wait: bool,
}

#[cfg(test)]
pub fn bindings() -> Vec<crate::bindings::Binding> {
    use roost_api::ops;

    use crate::bindings::bind;
    vec![
        bind("sandbox.run", &ops::VM_CREATE)
            .and(&ops::PLACEMENT_PLAN)
            .note("with `--dry-run` it only shows where the VM would run"),
    ]
}

fn short_lived(spec: &mut VmSpec, delete_after: Option<Duration>) {
    let seconds = delete_after.map(|after| after.as_secs());
    match (seconds.or(spec.delete_after_seconds)).or(spec.ttl_seconds) {
        Some(seconds) => vm::delete_after(spec, seconds),
        // Without a word about the time the server knows better: the grant of a guest may allow less.
        // This is the only way to ask for that.
        None => {
            spec.persistent = None;
            spec.on_expire = Some(OnExpire::Delete);
        }
    }
    // Nothing on its disks is worth a long wait.
    (spec.stop.graceful_timeout_seconds).get_or_insert(10);
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    let Command::Run(options) = command;
    let given = options.name;
    let name = (given.clone()).map_or_else(|| vm::made_up_name("sandbox"), Ok)?;
    let mut spec = options.spec.spec(Some(options.image))?;
    short_lived(&mut spec, options.delete_after);
    let body = CreateVm {
        id: None,
        name,
        project: options.project.unwrap_or_else(Name::default_project),
        labels: options.labels.labels(),
        spec,
        // The client fills them in from the plan that it makes before it signs the request.
        pins: [].into(),
    };
    vm::send(app, given, body, options.dry_run, !options.no_wait).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_nobody_said_is_filled_in() {
        let mut plain = VmSpec {
            persistent: Some(true),
            ..VmSpec::default()
        };
        short_lived(&mut plain, None);
        let mut expected = VmSpec {
            on_expire: Some(OnExpire::Delete),
            ..VmSpec::default()
        };
        expected.stop.graceful_timeout_seconds = Some(10);
        assert_eq!(plain, expected);

        for said in [
            VmSpec {
                ttl_seconds: Some(60),
                on_expire: Some(OnExpire::Stop),
                ..VmSpec::default()
            },
            VmSpec {
                delete_after_seconds: Some(60),
                ..VmSpec::default()
            },
        ] {
            let mut own = said;
            own.stop.graceful_timeout_seconds = Some(90);
            short_lived(&mut own, None);
            let mut expected = VmSpec {
                delete_after_seconds: Some(60),
                ..VmSpec::default()
            };
            expected.stop.graceful_timeout_seconds = Some(90);
            assert_eq!(own, expected);
            short_lived(&mut own, Some(Duration::from_secs(5)));
            assert_eq!(own.delete_after_seconds, Some(5));
        }
    }
}
