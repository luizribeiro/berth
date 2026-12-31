mod agent_keys;
mod archive;
mod compatibility;
mod connect;
mod console;
mod copy;
mod create;
mod exec;
mod lifetime;
mod log;
mod parts;
mod session;
mod set;
mod snapshot;
mod spec;
mod ssh;
mod starting;

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use roost_api::{
    AgentState, AgentStatus, CloneVm, DeleteVmQuery, LastUse, ListQuery, MoveVm, NicStatus, NoBody,
    NoPath, NoQuery, NodeRef, Op, OpKind, Operation, PatchVm, PowerQuery, ProblemCode,
    ProjectQuery, PutQuery, RenameVm, SwitchBackend, Vm, VmPath, ops,
};
use roost_caps::BackendId;
use roost_client::{Client, ClientError};
use roost_spec::{CpuModel, RunStrategy, VmSpec, write_out};
use roost_types::{
    CutBy, GiB, Name, NetworkName, Reach, SettingOrigin, UnixMillis, VmRef, VmUse, time_text,
};

use crate::{
    app::App,
    backup,
    history::print_operation,
    node,
    output::{self, Format, Row},
    parse::{self, LabelOptions},
    terminal,
};
use starting::has_code;

pub use create::created_vm;
pub use spec::Switch;

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Create a VM and wait until it runs.
    ///
    /// Roost stops a new VM once nobody has used it for a while, and deletes it later. To keep it, say
    /// --persistent, here or with `vm set`. Your project or fleet may have chosen something else.
    Create(Box<create::Create>),
    /// List the VMs that you may see.
    List {
        /// Only those in this project.
        #[arg(long)]
        project: Option<Name>,
    },
    /// Show one VM.
    Show(Which),
    /// Check backend switches and stopped moves with live dry runs.
    ///
    /// No VM state changes. Unknown results, including denied or unreachable checks,
    /// return a nonzero exit status. Portable moves and switches require fresh EFI variables.
    Compatibility(Which),
    /// Change a VM. Some changes apply when it restarts.
    Set(Box<set::Set>),
    /// Start a VM.
    Start(ActionOptions),
    /// Shut a VM down.
    Stop(StopOptions),
    /// Shut a VM down and start it with its current spec.
    Restart(Power),
    /// Reset a VM without shutting it down, as the button on a computer does.
    Reset(ActionOptions),
    /// Pause a running VM in memory. Stopping the VM discards its memory.
    Pause(ActionOptions),
    /// Continue a VM paused by a user on this run.
    Resume(ActionOptions),
    /// Stop a VM and delete it with its disks.
    ///
    /// A protected VM is not deleted, also not with --force, until `roost vm set <VM> --protected
    /// off` has taken the protection away.
    Delete {
        #[command(flatten)]
        which: Which,
        /// Pull the power instead of asking the guest, or of waiting for it any longer.
        #[arg(long)]
        force: bool,
        /// Keep the disks that were created with the VM, as volumes.
        #[arg(long)]
        keep_volumes: bool,
        /// Delete it even if something else manages it, such as a Nix configuration.
        #[arg(long)]
        override_manager: bool,
        /// Return at once.
        #[arg(long)]
        no_wait: bool,
    },
    /// Give a VM another name.
    ///
    /// Everything that refers to its id stays: rights, grants, volumes and the keys of its ssh server.
    /// A guest that has its host name from cloud-init gets the new one the next time that it boots.
    Rename {
        #[command(flatten)]
        which: Which,
        /// The new name.
        name: Name,
    },
    /// Switch a stopped ARM64 VM to another backend on the same node.
    ///
    /// The new backend must support everything that the VM was granted. Create the VM with
    /// `--agent off`, `--network none` or `--run-strategy manual` to do without what it lacks.
    ///
    /// Switching replaces the EFI variables, including custom boot entries. Check that the
    /// guest can start from EFI/BOOT/BOOTAA64.EFI before using --reset-efi.
    SwitchBackend {
        #[command(flatten)]
        which: Which,
        /// The destination backend, such as qemu or vz.
        #[arg(long, value_name = "BACKEND")]
        to: BackendId,
        /// Check compatibility without changing the VM.
        #[arg(long)]
        dry_run: bool,
        /// Allow the switch to replace the VM's EFI variables.
        #[arg(long)]
        reset_efi: bool,
    },
    /// Move a stopped VM to another node with its disks and identity.
    ///
    /// Repeat the same command to resume an interrupted move. The VM stays stopped.
    Move {
        #[command(flatten)]
        which: Which,
        /// The name or id of the destination node.
        #[arg(long)]
        to: NodeRef,
        /// Reconfigure an ARM64 guest for this backend at the destination.
        #[arg(long, conflicts_with = "cancel")]
        backend: Option<roost_caps::BackendId>,
        /// Replace EFI variables, including boot entries. Requires a working EFI fallback loader.
        #[arg(long, requires = "backend", conflicts_with = "dry_run")]
        reset_efi: bool,
        /// Show what prevents the move without reserving resources.
        #[arg(long, conflicts_with = "cancel")]
        dry_run: bool,
        /// Give up before ownership has passed to the destination.
        #[arg(long)]
        cancel: bool,
    },
    /// Copy a stopped VM under a new identity.
    ///
    /// The copy has its own addresses, serial numbers and host name. What its system wrote on its
    /// disks is the same, such as the machine id, passwords and tokens.
    ///
    /// If the VM has settings for cloud-init, as one from an image has unless you gave a file, or was
    /// made from a volume, then cloud-init runs in the copy as at the first boot. The images of most
    /// distributions make new keys for the ssh server then, but Alpine keeps those of the original.
    /// The user that you named with --user has no password again. A host name in your own user data
    /// is the same in the copy. Without cloud-init the keys stay the same, and maybe the host name.
    ///
    /// The copy lives as long as the VM would, counted from now, unless you say --persistent or
    /// --ephemeral.
    #[command(mut_arg("persistent", |arg| arg.help(
        "The copy stays until somebody deletes it, and is protected from that unless somebody has \
         chosen otherwise for the VM"
    )))]
    Clone {
        #[command(flatten)]
        which: Which,
        /// The name of the copy.
        name: Name,
        /// The project of the copy, if it is another one.
        #[arg(long)]
        to_project: Option<Name>,
        #[command(flatten)]
        stay: spec::StayOptions,
        #[command(flatten)]
        labels: LabelOptions,
        /// Return at once.
        #[arg(long)]
        no_wait: bool,
    },
    /// Manage local snapshots of a stopped VM's disks and EFI variables.
    ///
    /// Use a persistent, independent, unmanaged VM with its own disks. Disable autostart.
    /// A snapshot stays on this node. Use `roost vm backup` for encrypted backups.
    #[command(subcommand)]
    Snapshot(snapshot::Command),
    /// Back a stopped VM up into a directory of its node.
    ///
    /// The backup has all disks and everything that the VM is. It is always encrypted, and only a
    /// recovery key opens it, which `roost backup init` makes. A node keeps it for 14 days at least,
    /// unless its owner chose otherwise. Roost makes no backups by itself.
    Backup(backup::Make),
    /// Bring a VM back from a backup: beside the one that it is of, or over it.
    ///
    /// It asks for the recovery key and uses it on this machine. The node gets only the key of this
    /// one series of backups, and uses that series for no further backup.
    ///
    /// A new VM stays stopped and gets its own addresses and serial numbers. A restore grants no
    /// rights to people or to the new VM.
    Restore(Box<backup::Restore>),
    /// Release the lock of an operation that is stuck.
    Unlock(Which),
    /// Attach to the serial console. Press Ctrl-] and then a dot to leave.
    Console(console::Console),
    /// Show what the serial console has shown, also of a VM that is stopped.
    ///
    /// That is the last 1 MiB of the run that the VM is in, or of its last one. The node keeps one
    /// more run, and forgets both when it boots or the VM is deleted. Colors and everything else that
    /// is meant for a terminal are left out, but not with `--output json`.
    Log(log::Log),
    /// Log in to a VM with this device's ssh.
    Ssh(ssh::Ssh),
    /// Run a command in a VM, and exit with its exit code.
    ///
    /// As in a shell, that is 127 if the guest has no such command, and 126 if it does not allow it.
    Exec(exec::Exec),
    /// Copy files or directories into a VM or out of it.
    ///
    /// One side is VM:PATH, as in `roost vm cp site web:/srv`. A relative path starts in the home
    /// directory of the user in the guest, which is root unless you choose another. A directory is
    /// copied with everything in it, and files that are there already are replaced.
    ///
    /// This goes through Roost's agent and takes the `tar` of the guest. What comes out of a guest is
    /// only files and directories. Links are left out, because a guest could point them at your own
    /// files.
    Cp(copy::Copy),
    /// Connect to a port in a VM, whether or not it has a network.
    Connect(connect::Connect),
}

#[cfg(test)]
const COMES_BACK: &str = "starts the VM if it was stopped because nobody used it";

#[cfg(test)]
pub fn bindings() -> Vec<crate::bindings::Binding> {
    use crate::bindings::bind;
    vec![
        bind("vm.create", &ops::VM_CREATE)
            .and(&ops::PLACEMENT_PLAN)
            .note("with `--dry-run` it only shows where the VM would run"),
        bind("vm.show", &ops::VM_GET),
        bind("vm.set", &ops::VM_PATCH),
        bind("vm.switch-backend", &ops::VM_PATCH),
        bind("vm.compatibility", &ops::VM_PATCH)
            .and(&ops::VM_MOVE)
            .note("only tries what a switch or a move would do"),
        bind("vm.restore", &ops::BACKUP_RESTORE)
            .and(&ops::VM_RESTORE)
            .note("with `--as` a new VM gets the disks, and with `--over` the VM itself"),
        bind("vm.ssh", &ops::VM_CONNECT)
            .and(&ops::VM_START)
            .note(COMES_BACK),
        bind("vm.exec", &ops::VM_EXEC)
            .and(&ops::VM_START)
            .note(COMES_BACK),
        bind("vm.cp", &ops::VM_EXEC)
            .and(&ops::VM_START)
            .note(COMES_BACK),
        bind("vm.connect", &ops::VM_CONNECT)
            .and(&ops::VM_START)
            .note(COMES_BACK),
    ]
}

#[derive(Clone, Debug, clap::Args)]
pub struct Which {
    /// The name or the id of the VM.
    pub vm: VmRef,
    /// The project of a VM that is given by its name.
    #[arg(long)]
    pub project: Option<Name>,
}

impl Which {
    pub fn path(&self) -> VmPath {
        VmPath {
            vm: self.vm.clone(),
        }
    }

    pub fn query(&self) -> ProjectQuery {
        ProjectQuery {
            project: self.project.clone(),
        }
    }

    pub async fn get(&self, client: &Client) -> Result<Vm, ClientError> {
        get(client, self.path(), self.project.clone()).await
    }
}

/// What a command has to say to mean this VM. Another project can have one of the same name.
fn typed(vm: &Vm) -> String {
    let name = &vm.metadata.name;
    let project = vm.metadata.project.as_ref();
    match project.filter(|project| **project != Name::default_project()) {
        Some(project) => format!("{name} --project {project}"),
        None => name.to_string(),
    }
}

#[derive(Debug, clap::Args)]
pub struct ActionOptions {
    #[command(flatten)]
    which: Which,
    /// Return once the node accepts the operation.
    #[arg(long)]
    no_wait: bool,
}

#[derive(Debug, clap::Args)]
pub struct Power {
    #[command(flatten)]
    which: Which,
    /// Pull the power instead of asking the guest, or of waiting for it any longer.
    #[arg(long)]
    force: bool,
    /// How long the guest may take to shut down, such as 30s. At most 1h.
    #[arg(long, value_parser = parse::duration, conflicts_with = "force")]
    grace: Option<Duration>,
    /// Return at once.
    #[arg(long)]
    no_wait: bool,
}

#[derive(Debug, clap::Args)]
pub struct StopOptions {
    #[command(flatten)]
    power: Power,
    /// Do not ask before a stop after which the VM is deleted sooner than before, such as one with
    /// --keep-stopped 0.
    #[arg(long)]
    yes: bool,
}

type PowerOp = Op<VmPath, PowerQuery, NoBody, Operation>;

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    match command {
        Command::Create(options) => create::create(app, *options).await,
        Command::List { project } => {
            let query = ListQuery {
                project,
                local: false,
            };
            let client = app.client().await?;
            let list = client.call(&ops::VM_LIST, NoPath {}, query, NoBody).await?;
            output::list(&list, app.format())
        }
        Command::Show(which) => print(app, &which.get(&app.client().await?).await?),
        Command::Compatibility(which) => compatibility::run(app, which).await,
        Command::Set(options) => set::set(app, *options).await,
        Command::Start(options) => options.run(app, &ops::VM_START).await,
        Command::Stop(options) => options.run(app).await,
        Command::Restart(options) => {
            let grace = match options.no_wait {
                true => Duration::ZERO,
                false => shutdown(app, &options.which, options.grace()).await?,
            };
            options.run(app, &ops::VM_RESTART, grace).await
        }
        Command::Pause(options) => set_paused(app, options, true).await,
        Command::Resume(options) => set_paused(app, options, false).await,
        Command::Reset(options) => options.run(app, &ops::VM_RESET).await,
        Command::Delete {
            which,
            force,
            keep_volumes,
            override_manager,
            no_wait,
        } => {
            let query = DeleteVmQuery {
                project: which.project.clone(),
                force,
                keep_volumes,
                override_manager,
            };
            delete(app, &which, query, no_wait).await
        }
        Command::SwitchBackend {
            which,
            to,
            dry_run,
            reset_efi,
        } => switch_backend(app, which, to, dry_run, reset_efi).await,
        Command::Move {
            which,
            to,
            backend,
            reset_efi,
            dry_run,
            cancel,
        } => {
            if backend.is_some() && !dry_run && !reset_efi {
                return Err(crate::exit::usage(
                    "use --dry-run to check the move, then --reset-efi to confirm replacing EFI variables and boot entries",
                ));
            }
            let switch_backend = backend.map(|to| roost_api::SwitchBackend { to, reset_efi });
            move_vm(
                app,
                which,
                MoveVm {
                    to,
                    switch_backend,
                    dry_run,
                    cancel,
                },
            )
            .await
        }
        Command::Clone {
            which,
            name,
            to_project,
            stay,
            labels,
            no_wait,
        } => {
            let body = CloneVm {
                id: None,
                name,
                project: to_project,
                labels: labels.labels(),
                persistent: stay.persistent(),
            };
            let client = app.client().await?;
            let created = client.call(&ops::VM_CLONE, which.path(), which.query(), body);
            let wait = (!no_wait).then_some(Duration::ZERO);
            created_vm(app, &client, created.await?, wait).await
        }
        Command::Rename { which, name } => {
            let client = reconfiguration_client(app, &app.client().await?);
            let body = RenameVm { name };
            let vm = client.call(&ops::VM_RENAME, which.path(), which.query(), body);
            print(app, &vm.await?)
        }
        Command::Snapshot(command) => snapshot::run(app, command).await,
        Command::Backup(options) => backup::make(app, options).await,
        Command::Restore(options) => backup::restore(app, *options).await,
        Command::Unlock(which) => {
            let client = app.client().await?;
            let before = which.get(&client).await;
            let was_free = before.is_ok_and(|vm| vm.status.lock.is_none());
            let vm = client.call(&ops::VM_UNLOCK, which.path(), which.query(), NoBody);
            let vm = vm.await?;
            if was_free {
                output::note("nothing had locked it");
            }
            print(app, &vm)
        }
        Command::Console(options) => console::console(app, options).await,
        Command::Log(options) => log::log(app, options).await,
        Command::Ssh(options) => ssh::ssh(app, options).await,
        Command::Exec(options) => exec::exec(app, options).await,
        Command::Cp(options) => copy::copy(app, options).await,
        Command::Connect(options) => connect::connect(app, options).await,
    }
}

// The node can spend the full 30-second RPC default waiting for reconfiguration
// before it sends a reply with the operation still pending.
fn reconfiguration_client(app: &App, client: &Client) -> Client {
    client.within(app.patience(Duration::ZERO))
}

const EFI_WARNING: &str = "Switching with --reset-efi replaces EFI variables and boot entries. Verify the guest has a fallback bootloader at EFI/BOOT/BOOTAA64.EFI.";

async fn switch_backend(
    app: &App,
    which: Which,
    to: BackendId,
    dry_run: bool,
    reset_efi: bool,
) -> anyhow::Result<()> {
    if !dry_run && !reset_efi {
        return Err(crate::exit::usage(
            "use --dry-run to check compatibility or --reset-efi to allow replacing EFI variables and boot entries",
        ));
    }
    let client = app.client().await?;
    let current = which.get(&client).await?;
    // Consent to replace the EFI store applies only to this VM at this version.
    let writer =
        reconfiguration_client(app, &client).if_match(&current.metadata.resource_version)?;
    let path = VmPath {
        vm: VmRef::Id(current.metadata.id.parse()?),
    };
    let query = PutQuery {
        project: which.project,
        dry_run,
        ..Default::default()
    };
    let body = PatchVm {
        switch_backend: Some(SwitchBackend {
            to: to.clone(),
            reset_efi: reset_efi && !dry_run,
        }),
        ..Default::default()
    };
    let applied = writer.call(&ops::VM_PATCH, path, query, body).await?;
    let backend = applied
        .object
        .status
        .abi
        .as_ref()
        .map(|abi| abi.backend.as_str());
    if applied.object.metadata.id != current.metadata.id || backend != Some(to.as_str()) {
        anyhow::bail!("the node did not confirm backend {to} for VM {}", which.vm);
    }
    if let Some(lock) = &applied.object.status.lock {
        if app.is_json() {
            output::json(&applied)?;
        }
        anyhow::bail!(
            "the backend switch is pending for VM {}. Check operation {} before retrying",
            which.vm,
            lock.operation
        );
    }
    if dry_run && applied.changed {
        output::note(EFI_WARNING);
    }
    if app.is_json() {
        return output::json(&applied);
    }
    let action = if !applied.changed {
        "already uses"
    } else if dry_run {
        "would switch to"
    } else {
        "switched to"
    };
    output::line(format!("VM {} {action} backend {to}", which.vm))
}

async fn move_vm(app: &App, which: Which, request: MoveVm) -> anyhow::Result<()> {
    let client = app.client().await?;
    let client = match app.timeout() {
        Some(limit) => client.within(limit),
        None => client,
    };
    let (dry_run, cancel) = (request.dry_run, request.cancel);
    let switching = request.switch_backend.is_some();
    let reply = client
        .move_vm(which.path(), which.query(), request)
        .await
        .inspect_err(|error| {
            if error.leaves_outcome_open() {
                output::hint("repeat the same command to continue the move or check its outcome");
            }
        })?;
    let blocked = !reply.blockers.is_empty();
    if dry_run && switching {
        output::note(EFI_WARNING);
    }
    if app.is_json() {
        output::json(&reply)?;
    } else {
        let state = if reply.unavailable {
            "unknown"
        } else if blocked {
            "blocked"
        } else if dry_run {
            "ready to move"
        } else if cancel {
            "cancelled"
        } else if reply.complete {
            "moved"
        } else {
            "incomplete"
        };
        output::line(format!(
            "{} from {} to {}  {state}",
            reply.vm, reply.from, reply.to
        ))?;
        for reason in &reply.blockers {
            output::line(format!("  {reason}"))?;
        }
    }
    if reply.unavailable || blocked {
        return Err(crate::exit::failed());
    }
    if !dry_run && !cancel && !reply.complete {
        anyhow::bail!("the move has not finished, repeat the same command to continue");
    }
    Ok(())
}

impl ActionOptions {
    async fn run(self, app: &App, op: &PowerOp) -> anyhow::Result<()> {
        let more = (!self.no_wait).then_some(Duration::ZERO);
        power(app, op, &self.which, PowerQuery::default(), more).await
    }
}

/// How long the node may take to say what a stop does to a VM. People stop one because something hangs.
const LOOK: Duration = Duration::from_secs(3);

/// Whether the node refuses whoever got this error altogether, so that it would refuse a stop too.
async fn is_shut_out(client: &Client, error: &ClientError) -> bool {
    if !has_code(error, ProblemCode::Forbidden) {
        return has_code(error, ProblemCode::Unauthenticated);
    }
    // Whoever may stop a VM may perhaps not look at it, but everybody may ask who they are.
    let who = client.call(&ops::WHOAMI_GET, NoPath {}, NoQuery {}, NoBody);
    who.await.is_err_and(|error| {
        has_code(&error, ProblemCode::Forbidden) || has_code(&error, ProblemCode::Unauthenticated)
    })
}

impl StopOptions {
    async fn run(self, app: &App) -> anyhow::Result<()> {
        let which = &self.power.which;
        let client = app.client().await?;
        let began = Instant::now();
        let (vm, warns) = match which.get(&client.answered_within(LOOK)).await {
            Ok(vm) => {
                let warns = lifetime::warns_before_stop(&vm);
                (Some(vm), warns)
            }
            // The stop would not get there either.
            Err(error @ ClientError::Dial(_)) => return Err(error.into()),
            Err(error) if has_code(&error, ProblemCode::NotFound) => (None, false),
            Err(error) => {
                let left = LOOK.saturating_sub(began.elapsed());
                if is_shut_out(&client.answered_within(left), &error).await {
                    return Err(error.into());
                }
                output::warn(format!(
                    "could not check whether a stop deletes {}: {error}",
                    which.vm
                ));
                (None, true)
            }
        };
        // A script has nobody who could answer.
        if warns && !self.yes && terminal::can_ask() {
            let name = vm.as_ref().map(|vm| vm.metadata.name.to_string());
            if !terminal::confirmed(&name.unwrap_or_else(|| which.vm.to_string()))? {
                return Err(crate::exit::usage(
                    "nothing was changed; say --yes to stop it",
                ));
            }
        }
        let grace = self.power.grace();
        let grace = grace.unwrap_or_else(|| graceful(vm.as_ref()));
        self.power.run(app, &ops::VM_STOP, grace).await
    }
}

impl Power {
    /// What somebody has given the guest.
    fn grace(&self) -> Option<Duration> {
        self.grace.or(self.force.then_some(Duration::ZERO))
    }

    /// The guest shuts down within `grace`.
    async fn run(self, app: &App, op: &PowerOp, grace: Duration) -> anyhow::Result<()> {
        let seconds = |grace: Duration| u32::try_from(grace.as_secs());
        let query = PowerQuery {
            project: None,
            force: self.force,
            timeout_seconds: self.grace.map(seconds).transpose()?,
        };
        let more = (!self.no_wait).then_some(grace);
        power(app, op, &self.which, query, more).await
    }
}

/// How long a guest may take to shut down. Whoever deletes a VM has to ask before that.
pub async fn shutdown(
    app: &App,
    which: &Which,
    grace: Option<Duration>,
) -> anyhow::Result<Duration> {
    if let Some(grace) = grace {
        return Ok(grace);
    }
    // Whoever may stop a VM may perhaps not look at it.
    let vm = which.get(&app.client().await?).await.ok();
    Ok(graceful(vm.as_ref()))
}

fn graceful(vm: Option<&Vm>) -> Duration {
    let seconds = vm.and_then(|vm| vm.spec.stop.graceful_timeout_seconds);
    Duration::from_secs(seconds.unwrap_or_default().into())
}

async fn set_paused(app: &App, options: ActionOptions, paused: bool) -> anyhow::Result<()> {
    let client = app.client().await?;
    let (op, kind) = if paused {
        (&ops::VM_PAUSE, OpKind::Pause)
    } else {
        (&ops::VM_RESUME, OpKind::Resume)
    };
    let which = options.which;
    let path = which.path();
    let query = ProjectQuery {
        project: which.project,
    };
    let operation = client.call(op, path, query, NoBody).await?;
    if operation.kind != kind
        || operation.vm.is_none()
        || matches!(which.vm, VmRef::Id(vm) if operation.vm!=Some(vm))
    {
        anyhow::bail!("the node did not confirm {kind} for the requested VM");
    }
    report_operation(app, &client, &operation, options.no_wait).await
}

async fn report_operation(
    app: &App,
    client: &Client,
    operation: &Operation,
    no_wait: bool,
) -> anyhow::Result<()> {
    if no_wait {
        return print_operation(app, operation);
    }
    let done = app.finish_operation(client, operation).await?;
    if done.id != operation.id
        || done.node != operation.node
        || done.vm != operation.vm
        || done.kind != operation.kind
    {
        let kind = operation.kind;
        anyhow::bail!("the node returned a different operation while waiting for {kind}");
    }
    print_operation(app, &done)
}

/// `more` is how long to wait beyond what other things need. Without it nobody waits.
async fn power(
    app: &App,
    op: &PowerOp,
    which: &Which,
    query: PowerQuery,
    more: Option<Duration>,
) -> anyhow::Result<()> {
    let query = PowerQuery {
        project: which.project.clone(),
        ..query
    };
    let client = app.client().await?;
    let operation = client.call(op, which.path(), query, NoBody).await?;
    let Some(more) = more else {
        return print_operation(app, &operation);
    };
    let done = (app.finish_operation_within(&client, &operation, more)).await?;
    let mut vm = which.get(&client).await;
    let is_stop = op.spec.id == ops::VM_STOP.spec.id;
    if let (true, Ok(stopped)) = (is_stop, &vm) {
        vm = lifetime::decided(&client, which, stopped.clone()).await;
    }
    match vm {
        // Some are deleted as soon as they are stopped.
        Err(error) if is_stop && has_code(&error, ProblemCode::NotFound) => {
            print_operation(app, &done)
        }
        vm => {
            let vm = vm?;
            print(app, &vm)?;
            if is_stop {
                lifetime::tell_after_stop(&vm);
            }
            Ok(())
        }
    }
}

async fn delete(
    app: &App,
    which: &Which,
    query: DeleteVmQuery,
    no_wait: bool,
) -> anyhow::Result<()> {
    let client = app.client().await?;
    // Whoever may delete a VM may perhaps not look at it.
    let vm = which.get(&client).await.ok();
    let keeps_all = query.keep_volumes;
    let more = (!no_wait).then(|| match query.force {
        true => Duration::ZERO,
        false => graceful(vm.as_ref()),
    });
    let operation = client.call(&ops::VM_DELETE, which.path(), query, NoBody);
    let mut operation = match operation.await {
        Err(ClientError::Api(problem)) if problem.code == ProblemCode::Conflict => {
            let is_protected = |vm: Vm| vm.spec.protected == Some(true);
            let problem = if which.get(&client).await.is_ok_and(is_protected) {
                problem.with_hint(unprotect(which))
            } else {
                *problem
            };
            return Err(ClientError::from(problem).into());
        }
        operation => operation?,
    };
    if let Some(more) = more {
        let done = app.finish_operation_within(&client, &operation, more);
        operation = done.await?;
        if let Some(vm) = &operation.vm {
            ssh::forget(vm);
        }
    }
    if app.is_json() || no_wait {
        print_operation(app, &operation)?;
    } else {
        output::line(format!("deleted {}", which.vm))?;
    }
    if app.is_json() {
        return Ok(());
    }
    let disks = vm.iter().flat_map(|vm| &vm.status.disks);
    for disk in disks.filter(|disk| keeps_all || disk.volume.is_some()) {
        output::line(format!(
            "its disk {} stays as a volume, see `roost volume list`",
            disk.name
        ))?;
    }
    Ok(())
}

fn unprotect(which: &Which) -> String {
    let project = which.project.as_ref();
    let project = project.map(|project| format!(" --project {project}"));
    let project = project.unwrap_or_default();
    format!(
        "`roost vm set {}{project} --protected off` lets you delete it",
        which.vm
    )
}

pub async fn get(client: &Client, path: VmPath, project: Option<Name>) -> Result<Vm, ClientError> {
    let query = ProjectQuery { project };
    client.call(&ops::VM_GET, path, query, NoBody).await
}

impl Row for Vm {
    const HEADER: &'static [&'static str] = &[
        "NAME", "PROJECT", "PHASE", "NODE", "VCPUS", "MEMORY", "NEXT", "ID",
    ];

    fn cells(&self) -> Vec<String> {
        vec![
            self.metadata.name.to_string(),
            output::maybe(self.metadata.project.as_ref()),
            self.status.phase.to_string(),
            self.status.node.name.to_string(),
            output::maybe(self.spec.cpu.vcpus.as_ref()),
            memory(&self.spec),
            lifetime::next(self).unwrap_or_default(),
            self.metadata.id.clone(),
        ]
    }
}

/// A node always says how much it is. A spec that somebody wrote need not.
fn memory(spec: &VmSpec) -> String {
    let mib = spec.memory.mib;
    mib.map(|mib| format!("{mib} MiB")).unwrap_or_default()
}

/// With the type `host`, a guest sees the processor of its node, whichever that is.
fn cpu_type(vm: &Vm) -> Option<String> {
    let model = vm.spec.cpu.model.as_ref()?;
    Some(match (model, &vm.status.cpu) {
        (CpuModel::Host, Some(cpu)) => format!("host: {}", node::describe(cpu)),
        _ => model.to_string(),
    })
}

/// Whether the guest may run VMs of its own. The spec says what the next start gives it, and a VM that
/// runs still has what it was started with.
fn nesting(vm: &Vm) -> &'static str {
    let pending = &vm.status.pending_restart;
    let waits = pending.iter().any(|path| path == "cpu.nested");
    match (vm.spec.cpu.nested, waits) {
        (Some(true), false) => "possible",
        (Some(true), true) => "impossible until it restarts, possible then",
        (Some(false), false) => "impossible",
        (Some(false), true) => "possible until it restarts, impossible then",
        (None, _) => "the node does not say",
    }
}

const fn reaches(reach: Reach) -> &'static str {
    match reach {
        Reach::Internet => "the internet",
        Reach::Lan => "the internet and the local network",
        Reach::All => "everything that its host reaches, and the host itself",
    }
}

pub fn print(app: &App, vm: &Vm) -> anyhow::Result<()> {
    match app.format() {
        Format::Json => output::json(vm),
        Format::Table => output::fields(&lines(vm)),
    }
}

/// Says after a value whose it is, if nobody chose it for this VM.
fn with_origin(vm: &Vm, path: &str, value: String) -> String {
    let Some(origin) = vm.status.origins.get(path) else {
        return value;
    };
    let limit = match origin.cut_by {
        Some(CutBy::Grant) => "what the grant allows",
        Some(CutBy::Project) => "the limit that the fleet has for the project",
        Some(CutBy::Node) => "the limit of the node",
        Some(CutBy::Fleet) => "the limit of the fleet",
        Some(CutBy::Unknown) | None => "what is allowed",
    };
    let whose = match (origin.from, &vm.metadata.project) {
        (SettingOrigin::Project, Some(project)) => format!("default of project {project}"),
        (SettingOrigin::Project, None) => "default of its project".to_owned(),
        (SettingOrigin::Node, _) => format!("default of node {}", vm.status.node.name),
        (SettingOrigin::Fleet, _) => "default of the fleet".to_owned(),
        (SettingOrigin::BuiltIn, _) => "default of Roost".to_owned(),
        (SettingOrigin::Limit, _) => return format!("{value} ({limit})"),
        // A newer node knows more places.
        (SettingOrigin::Unknown, _) => "default".to_owned(),
    };
    if origin.cut_by.is_some() {
        format!("{value} ({whose}, cut to {limit})")
    } else {
        format!("{value} ({whose})")
    }
}

fn lines(vm: &Vm) -> Vec<(&'static str, String)> {
    let mut vm = vm.clone();
    // Whoever may not look at the VM would read that it stays where the node only leaves out how long.
    if !lifetime::is_unread(&vm) {
        // A node with an older version of Roost says it in other words.
        write_out(&mut vm.spec, &mut vm.status.origins);
    }
    let vm = &vm;
    let (metadata, spec, status) = (&vm.metadata, &vm.spec, &vm.status);
    let from = |path: &str, value: Option<String>| value.map(|value| with_origin(vm, path, value));
    let mut lines = vec![
        ("name", metadata.name.to_string()),
        ("id", metadata.id.clone()),
        ("phase", status.phase.to_string()),
        ("wanted", status.desired_power.to_string()),
        ("node", status.node.name.to_string()),
    ];
    let mut add = |name, value: Option<String>| lines.extend(value.map(|value| (name, value)));
    add(
        "backend",
        status.abi.as_ref().map(|abi| abi.backend.clone()),
    );
    let vcpus = spec.cpu.vcpus.map(|vcpus| vcpus.to_string());
    add("vcpus", from("cpu.vcpus", vcpus));
    let weight = spec.cpu.weight.map(|weight| weight.to_string());
    add("cpu weight", from("cpu.weight", weight));
    add("cpu type", from("cpu.model", cpu_type(vm)));
    add(
        "VMs inside",
        from("cpu.nested", Some(nesting(vm).to_owned())),
    );
    let memory = Some(memory(spec)).filter(|memory| !memory.is_empty());
    add("memory", from("memory.mib", memory));
    add("project", metadata.project.as_ref().map(Name::to_string));
    let labels = output::pairs(&metadata.labels.0);
    add("labels", Some(labels).filter(|labels| !labels.is_empty()));
    let manager = (metadata.managed_by.as_ref()).map(|manager| match manager.node {
        Some(node) if node == status.node.id => format!("{} on {}", manager.name, status.node.name),
        _ => manager.to_string(),
    });
    add("manager", manager);
    let creator = metadata.owner.as_ref();
    add(
        "created by",
        creator.and_then(|owner| owner.chain.last().map(|vm| format!("VM {vm}"))),
    );
    for (name, disk) in &spec.disks {
        let status_of = status.disks.iter().find(|disk| disk.name == *name);
        let size = status_of.map_or(disk.size, |status| status.size);
        let serial = status_of.map(|disk| format!(", serial {}", disk.serial));
        let disk = describe_disk(name, disk, size) + &serial.unwrap_or_default();
        add("disk", Some(disk));
    }
    for (name, nic) in spec.nics.iter().flatten() {
        let network = format!("{} ({name})", nic.network);
        add("network", from("nics", Some(network)));
        let path = format!("nics.{name}.reach");
        let reach = nic.reach.map(|reach| {
            let waits = status.pending_restart.contains(&path);
            format!(
                "{}{}",
                reaches(reach),
                if waits { ", once it restarts" } else { "" }
            )
        });
        add("reaches", from(&path, reach));
        let card = status.nics.iter().find(|card| card.name == *name);
        add(
            "MAC address",
            card.map(|card| format!("{} ({name})", card.mac)),
        );
    }
    let cloud_init = spec.cloud_init.iter();
    for key in cloud_init.flat_map(|known| &known.ssh_authorized_keys) {
        add("ssh key", Some(parts::key_name(key).to_owned()));
    }
    for forward in &status.forwards {
        let port = format!(
            "{} -> {} ({})",
            forward.host, forward.guest_port, forward.name
        );
        add("forward", Some(port));
    }
    add("agent", Some(describe_agent(&status.agent)));
    let mut addresses = output::joined(&status.agent.addresses);
    let nics = spec.nics.iter().flat_map(BTreeMap::values);
    let mut networks = nics.map(|nic| &nic.network);
    if !addresses.is_empty() && networks.all(|network| *network == NetworkName::user()) {
        addresses += " (only inside the guest)";
    }
    add(
        "addresses",
        Some(addresses).filter(|addresses| !addresses.is_empty()),
    );
    let bare = |card: &&NicStatus| card.addresses.as_ref().is_some_and(Vec::is_empty);
    for card in status.nics.iter().filter(bare) {
        let text = format!(
            "none on {}: the guest has not set up this network card; its settings may name one with \
             another MAC address",
            card.name
        );
        add("addresses", Some(text));
    }
    add(
        "persistent",
        from("persistent", spec.persistent.map(output::yes)),
    );
    let idle = status.idle.as_ref();
    let timeout = spec.idle_timeout_seconds.map(time_text);
    add("idle timeout", from("idleTimeoutSeconds", timeout));
    let last_use = idle.and_then(|idle| idle.last_use).map(describe_use);
    add("last used", last_use);
    let unused = idle.map(|idle| {
        let why = idle.stands_still.as_ref();
        let why = why.map(|why| format!(" (not counting now: {why})"));
        output::span(idle.unused_seconds) + &why.unwrap_or_default()
    });
    add("unused for", unused);
    let stop_at = idle.and_then(|idle| idle.stop_at).map(lifetime::moment);
    let unless_used = |at| format!("{at}, unless somebody uses it");
    add("is stopped at", stop_at.map(unless_used));
    let kept = spec.keep_stopped_seconds.map(lifetime::kept);
    add("kept stopped", from("keepStoppedSeconds", kept));
    let end = status.expires_at;
    let is_sooner = |at: &UnixMillis| end.is_none_or(|end| *at < end);
    let delete_at = status.delete_at.filter(is_sooner).map(lifetime::moment);
    add(
        "kept longer",
        status.kept_longer.clone().filter(|_| delete_at.is_some()),
    );
    let (last, path) = match (spec.persistent, &delete_at) {
        (Some(false), None) => ("is deleted at", "deleteAfterSeconds"),
        (Some(false), Some(_)) => ("at the latest", "deleteAfterSeconds"),
        _ => ("is stopped at", "ttlSeconds"),
    };
    let unless_started = |at| format!("{at}, unless somebody starts it");
    add("is deleted at", delete_at.map(unless_started));
    add(last, from(path, end.map(lifetime::moment)));
    let restarts_in =
        (status.restart_at).map(|at| at.saturating_sub(parse::now()).0.div_ceil(1000));
    add(
        "restarts",
        restarts_in.map(|seconds| format!("in {seconds} s")),
    );
    let strategy = spec
        .run_strategy
        .map(|strategy| run_strategy(strategy).to_owned());
    add("run strategy", from("runStrategy", strategy));
    let autostart = spec.autostart.enabled.map(output::yes);
    add("autostart", from("autostart.enabled", autostart));
    let seconds = spec.stop.graceful_timeout_seconds;
    let seconds = seconds.map(|seconds| format!("{seconds} s"));
    add("stop timeout", from("stop.gracefulTimeoutSeconds", seconds));
    let protected = spec.protected.map(output::yes);
    add("protected", from("protected", protected));
    let pending = output::joined(&status.pending_restart);
    add(
        "at restart",
        Some(pending).filter(|pending| !pending.is_empty()),
    );
    add(
        "stopped",
        (status.last_stop.as_ref()).map(|stop| format!("{} ({})", stop.reason, stop.detail)),
    );
    add(
        "busy",
        (status.lock.as_ref()).map(|lock| format!("{} ({})", lock.reason, lock.operation)),
    );
    for missing in &status.missing {
        let text = format!("{}: {}", missing.capability, missing.message);
        add("without", Some(text));
    }
    for condition in status.conditions.iter().filter(|condition| !condition.ok) {
        let text = format!("{}: {}", condition.kind, condition.message);
        add("problem", Some(text));
    }
    lines
}

fn describe_agent(agent: &AgentStatus) -> String {
    let version = agent.version.as_ref();
    let version = version.map_or_else(String::new, |version| format!(" ({version})"));
    match agent.state {
        AgentState::Absent => match &agent.reason {
            Some(why) => format!("none: {why}"),
            None => "none has answered".to_owned(),
        },
        AgentState::Starting => {
            let why = agent.reason.as_ref().map(|why| format!("; {why}"));
            format!("not there yet{}", why.unwrap_or_default())
        }
        AgentState::Connected => format!("the guest is still starting{version}"),
        AgentState::Lost => {
            let since = agent
                .since
                .map(|since| format!(" since {}", output::time(since)));
            let why = agent.reason.as_ref().map(|why| format!(": {why}"));
            format!(
                "lost{}{}",
                since.unwrap_or_default(),
                why.unwrap_or_default()
            )
        }
        state => format!("{state}{version}"),
    }
}

fn describe_use(last: LastUse) -> String {
    let what = match last.by {
        VmUse::Stream => "a command, a login or a connection through roost",
        VmUse::Console => "somebody typed on its console",
        VmUse::Port => "traffic on a forwarded port",
        VmUse::Login => "somebody was logged in",
        VmUse::Inhibitor => "something in the guest asked not to be stopped",
        VmUse::Grant => "it asked roost for something",
        VmUse::Change => "somebody changed it or its power",
        // A newer node knows more.
        VmUse::Unknown => return output::time(last.at),
    };
    format!("{}: {what}", output::time(last.at))
}

/// As the options of the command line spell it.
const fn run_strategy(strategy: RunStrategy) -> &'static str {
    match strategy {
        RunStrategy::Always => "always",
        RunStrategy::RerunOnFailure => "rerun-on-failure",
        RunStrategy::Manual => "manual",
        RunStrategy::Halted => "halted",
    }
}

fn describe_disk(name: &Name, disk: &roost_spec::DiskSpec, size: Option<GiB>) -> String {
    use roost_spec::DiskSource;
    let source = match &disk.source {
        DiskSource::Image(image) => format!("from image {image}"),
        DiskSource::Blank => "blank".to_owned(),
        DiskSource::Volume(volume) => format!("volume {volume}"),
    };
    let size = size.map(|size| format!(", {size} GiB"));
    let order = disk.boot_order.map(|order| format!(", boot order {order}"));
    let (size, order) = (size.unwrap_or_default(), order.unwrap_or_default());
    format!("{name}: {source}{size}{order}")
}
