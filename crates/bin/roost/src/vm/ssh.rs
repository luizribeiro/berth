use std::{
    fs, os::unix::process::CommandExt as _, path::PathBuf, process::Command, time::Duration,
};

use anyhow::Context as _;
use roost_api::{AgentState, Vm};
use roost_client::{ClientError, Destination, Selection};
use roost_spec::DiskSource;
use roost_types::{Name, VmId};
use tokio::time::sleep;

use super::{
    Which,
    connect::BOOT,
    starting::{AGENT, PAUSE, Patience, Wait},
};
use crate::{
    Global,
    app::{App, directory},
    output, parse,
};

#[derive(Debug, clap::Args)]
pub struct Ssh {
    #[command(flatten)]
    which: Which,
    /// The user to log in as. When absent, the one that was created with the VM, or whoever the
    /// guest's agent names: the user that its image is made for, or root.
    #[arg(long, short)]
    user: Option<String>,
    /// The port of the guest's ssh server.
    #[arg(long, default_value_t = 22, value_parser = clap::value_parser!(u16).range(1..))]
    port: u16,
    /// An argument for ssh itself, such as --ssh-arg=-A. May be repeated.
    #[arg(long, value_name = "ARG", allow_hyphen_values = true)]
    ssh_arg: Vec<String>,
    #[command(flatten)]
    wait: Wait,
    /// A command to run instead of a login shell.
    #[arg(trailing_var_arg = true)]
    command: Vec<String>,
}

pub async fn ssh(app: &App, options: Ssh) -> anyhow::Result<()> {
    let client = app.client().await?;
    let mut vm = options.which.get(&client).await?;
    if options.user.is_none() && created_user(&vm).is_none() {
        let patience = Patience::new(options.wait.limit(app));
        vm = until_known(vm, patience, async || options.which.get(&client).await).await?;
    }
    app.finish().await;
    let id: VmId = vm.metadata.id.parse().context("the id of the VM")?;
    let known_hosts = known_hosts(&id)?;
    if let Some(dir) = known_hosts.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let program = std::env::current_exe().context("finding this program")?;
    let program = program.to_str().context("the path of this program")?;
    let known_hosts = known_hosts.to_str().context("the path of the host keys")?;
    let user = options.user.or_else(|| login(&vm));
    if has_no_key(&vm) {
        let name = &vm.metadata.name;
        output::note(format!(
            "roost: {name} was made without --ssh-key, so it may let nobody in; \
             `roost vm exec --tty {name} sh` needs no key"
        ));
    }
    let connect = Connect {
        vm: &id,
        port: options.port,
        starts_for: starts_for(&vm).map(|time| time.min(app.patience(Duration::ZERO))),
        wait: options.wait,
    };

    let mut ssh = Command::new("ssh");
    ssh.args([
        "-o",
        &proxy_command(program, &app.selection()?, &app.global, &connect),
        "-o",
        &format!("UserKnownHostsFile=\"{}\"", known_hosts.replace('%', "%%")),
        "-o",
        // The id is never used again, so another key under it is never right.
        &format!("HostKeyAlias={id}"),
        "-o",
        "StrictHostKeyChecking=accept-new",
        "-o",
        // If a user's configuration sets it, ssh hides why the proxy command failed.
        "ControlPersist=no",
    ]);
    ssh.args(user.iter().flat_map(|user| ["-l", user.as_str()]));
    ssh.args(&options.ssh_arg);
    ssh.arg("--").arg(id.to_string()).args(&options.command);
    Err(ssh.exec()).context("running ssh")
}

fn created_user(vm: &Vm) -> Option<String> {
    let user = vm.spec.cloud_init.as_ref()?.user.as_ref()?;
    Some(user.to_string())
}

/// Waits until the agent, which is the only one to know it, has said who logs in.
async fn until_known(
    mut vm: Vm,
    mut patience: Patience,
    look: impl AsyncFn() -> Result<Vm, ClientError>,
) -> anyhow::Result<Vm> {
    let what = format!("{AGENT}; --user says who logs in without it");
    // It says that a moment after it is ready, unless the guest forbids it to.
    let mut has_moment = true;
    while vm.status.agent.user.is_none() {
        let waits = match vm.status.agent.state {
            AgentState::Starting | AgentState::Connected => patience.lasts(&what).await,
            AgentState::Ready if std::mem::take(&mut has_moment) => {
                sleep(PAUSE).await;
                true
            }
            _ => false,
        };
        if !waits {
            break;
        }
        vm = look().await?;
    }
    Ok(vm)
}

/// Who has the keys of the VM.
fn login(vm: &Vm) -> Option<String> {
    let agent = &vm.status.agent;
    // It gives the keys to root for as long as it knows of nobody else.
    let is_there = matches!(agent.state, AgentState::Connected | AgentState::Ready);
    created_user(vm)
        .or_else(|| agent.user.as_ref().map(ToString::to_string))
        .or_else(|| is_there.then(|| "root".to_owned()))
}

/// Whether an image for clouds, which has no password either, was started without a key. Nobody
/// knows what is on a disk that was there before.
fn has_no_key(vm: &Vm) -> bool {
    let root = vm.spec.disks.get(&Name::root_disk());
    let is_new = root.is_some_and(|disk| matches!(disk.source, DiskSource::Image(_)));
    let user = vm.status.agent.user.as_ref();
    let is_for_clouds = user.is_some_and(|user| user.as_str() != "root");
    let has_key = vm.spec.cloud_init.as_ref().is_some_and(|cloud_init| {
        !cloud_init.ssh_authorized_keys.is_empty() || cloud_init.user_data.is_some()
    });
    is_new && is_for_clouds && !has_key
}

/// For how long a guest that has no ssh server yet may still be starting one.
fn starts_for(vm: &Vm) -> Option<Duration> {
    let until = vm.status.incarnation?.time().after(BOOT);
    let left = until.saturating_sub(parse::now()).0.div_ceil(1000);
    (left > 0).then(|| Duration::from_secs(left))
}

struct Connect<'a> {
    vm: &'a VmId,
    port: u16,
    starts_for: Option<Duration>,
    wait: Wait,
}

/// One file for each VM, because names are used again and ids are not.
fn known_hosts(vm: &VmId) -> anyhow::Result<PathBuf> {
    let state = directory("XDG_STATE_HOME", ".local/state")?;
    Ok(state.join("roost/known_hosts").join(vm.to_string()))
}

/// Drops the host keys of a VM that is gone.
pub fn forget(vm: &VmId) {
    if let Ok(path) = known_hosts(vm) {
        // Most VMs have none.
        let _ = fs::remove_file(path);
    }
}

/// How ssh starts this program again to reach the guest.
fn proxy_command(
    program: &str,
    selection: &Selection,
    global: &Global,
    connect: &Connect<'_>,
) -> String {
    let mut command = vec![program.to_owned()];
    let mut option = |name: &str, value: Option<String>| {
        command.extend(value.into_iter().flat_map(|value| [name.to_owned(), value]));
    };
    match selection {
        Selection::Context(context) => option("--context", Some(context.to_string())),
        // Named even if nobody typed it, because the saved selection may change while ssh runs.
        Selection::Instance { name, .. } => option("--instance", Some(name.to_string())),
        // The bare name could be that of a fleet.
        Selection::System => option("--context", Some(Destination::System.to_string())),
        // It would go before this one as an option.
        Selection::Guest => {}
    }
    option("--via", global.via.as_ref().map(ToString::to_string));
    if global.relay_only {
        command.push("--relay-only".to_owned());
    }
    command.extend(["vm", "connect", "--stdio"].map(str::to_owned));
    if connect.wait.no_wait {
        command.push("--no-wait".to_owned());
    } else if let Some(time) = connect.starts_for {
        let time = format!("--timeout={}s", time.as_secs());
        command.extend(["--greeted".to_owned(), time]);
    }
    command.extend([connect.vm.to_string(), connect.port.to_string()]);
    let command: Vec<_> = command.iter().map(|word| quote(word)).collect();
    format!(
        "ProxyCommand={}",
        // ssh replaces what follows a percent sign.
        command.join(" ").replace('%', "%%")
    )
}

/// For the shell that ssh starts.
fn quote(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./=:".contains(c);
    if word.chars().all(plain) {
        return word.to_owned();
    }
    format!("'{}'", word.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cli;
    use roost_types::UnixMillis;

    #[test]
    fn ssh_reaches_the_vm_the_same_way_as_this_command() {
        let args = [
            "roost",
            "--context=home",
            "--relay-only",
            "--via=attic",
            "version",
        ];
        let global = Cli::from_args(args).unwrap().global;
        let vm = VmId::new(UnixMillis(0), [0; 10]);
        let connect = |starts_for: Option<u64>, no_wait| Connect {
            vm: &vm,
            port: 22,
            starts_for: starts_for.map(Duration::from_secs),
            wait: Wait { no_wait },
        };
        let program = "/opt/100% my/roost";
        let context = Selection::Context("home".parse().unwrap());
        assert_eq!(
            proxy_command(program, &context, &global, &connect(None, false)),
            format!(
                "ProxyCommand='/opt/100%% my/roost' --context home --via attic --relay-only \
                 vm connect --stdio {vm} 22"
            )
        );

        // Nobody typed a place here, and ssh is told it all the same.
        let global = Cli::from_args(["roost", "version"]).unwrap().global;
        let command = |selection, connect| proxy_command("roost", &selection, &global, &connect);
        let instance = |name: &str| Selection::Instance {
            name: name.parse().unwrap(),
            socket: "/run/api.sock".into(),
        };
        for (selection, place) in [
            (instance("dev"), " --instance dev"),
            (instance("default"), " --instance default"),
            (Selection::System, " --context '@system'"),
            (Selection::Guest, ""),
        ] {
            assert_eq!(
                command(selection, connect(None, false)),
                format!("ProxyCommand=roost{place} vm connect --stdio {vm} 22")
            );
        }

        // Whoever does not want to wait is told at once, however young the guest is.
        for (no_wait, how) in [(false, "--greeted --timeout=90s"), (true, "--no-wait")] {
            assert_eq!(
                command(Selection::Guest, connect(Some(90), no_wait)),
                format!("ProxyCommand=roost vm connect --stdio {how} {vm} 22")
            );
        }
    }

    #[test]
    fn a_word_is_one_word_for_a_shell() {
        assert_eq!(
            quote("/nix/store/x-1.0/bin/roost"),
            "/nix/store/x-1.0/bin/roost"
        );
        assert_eq!(quote("it's $HOME"), r"'it'\''s $HOME'");
    }
}
