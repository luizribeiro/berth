use std::time::Duration;

use berth_api::{NoPath, NoQuery, PlanRequest, RunSandbox, ops, sandbox_to_create};
use berth_spec::{ImageRef, MAX_TTL_SECONDS};
use berth_types::Name;

use crate::{
    app::App,
    exit::usage,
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
    /// Delete the VM after this time, such as 10m.
    #[arg(long, value_parser = parse::duration, default_value = "1h")]
    ttl: Duration,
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

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    let Command::Run(options) = command;
    let name = options
        .name
        .map_or_else(|| vm::made_up_name("sandbox"), Ok)?;
    let ttl_seconds = options.ttl.as_secs();
    if !(1..=MAX_TTL_SECONDS).contains(&ttl_seconds) {
        return Err(usage("--ttl must be between 1s and 366d"));
    }
    let request = RunSandbox {
        id: None,
        spec: options.spec.spec(&name, Some(options.image.clone()))?,
        name,
        project: options.project.unwrap_or_else(Name::default_project),
        labels: options.labels.labels(),
        image: options.image,
        ttl_seconds,
        // The client fills them in from the plan that it makes before it signs the request.
        pins: [].into(),
    };
    let client = app.client().await?;
    if options.dry_run {
        let vm = sandbox_to_create(&request);
        let request = PlanRequest {
            project: vm.project,
            spec: vm.spec,
        };
        return vm::plan(app, &client, request).await;
    }
    let created = client.call(&ops::SANDBOX_RUN, NoPath {}, NoQuery {}, request);
    vm::created_vm(app, &client, created.await?, !options.no_wait).await
}
