use std::{fs, os::unix::process::CommandExt as _, path::PathBuf, process::Command};

use anyhow::Context as _;
use berth_api::{AgentState, Vm};
use berth_client::Selection;
use berth_spec::DiskSource;
use berth_types::{Name, VmId};

use super::Which;
use crate::{
    Global,
    app::{App, directory},
    output,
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
    /// A command to run instead of a login shell.
    #[arg(trailing_var_arg = true)]
    command: Vec<String>,
}

pub async fn ssh(app: &App, options: Ssh) -> anyhow::Result<()> {
    let client = app.client().await?;
    let vm = options.which.get(&client).await?;
    app.finish().await;
    let id: VmId = vm.metadata.id.parse().context("the id of the VM")?;
    let known_hosts = known_hosts(&id)?;
    if let Some(dir) = known_hosts.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let berth = std::env::current_exe().context("finding this program")?;
    let berth = berth.to_str().context("the path of this program")?;
    let known_hosts = known_hosts.to_str().context("the path of the host keys")?;
    let user = options.user.or_else(|| login(&vm));
    if has_no_key(&vm) {
        let name = &vm.metadata.name;
        output::note(format!(
            "berth: {name} was made without --ssh-key, so it may let nobody in; \
             `berth vm exec --tty {name} sh` needs no key"
        ));
    }

    let mut ssh = Command::new("ssh");
    ssh.args([
        "-o",
        &proxy_command(berth, &app.selection()?, &app.global, &id, options.port),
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

/// Who has the keys of the VM.
fn login(vm: &Vm) -> Option<String> {
    let created = vm.spec.cloud_init.as_ref();
    let created = created.and_then(|cloud_init| cloud_init.user.as_ref());
    let agent = &vm.status.agent;
    let named = agent.user.as_ref().map(ToString::to_string);
    if let Some(user) = created.map(ToString::to_string).or(named) {
        return Some(user);
    }
    // It gives the keys to root for as long as it knows of nobody else.
    let is_there = matches!(agent.state, AgentState::Connected | AgentState::Ready);
    is_there.then(|| "root".to_owned())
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

/// One file for each VM, because names are used again and ids are not.
fn known_hosts(vm: &VmId) -> anyhow::Result<PathBuf> {
    let state = directory("XDG_STATE_HOME", ".local/state")?;
    Ok(state.join("berth/known_hosts").join(vm.to_string()))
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
    berth: &str,
    selection: &Selection,
    global: &Global,
    vm: &VmId,
    port: u16,
) -> String {
    let mut command = vec![berth.to_owned()];
    let mut option = |name: &str, value: Option<String>| {
        command.extend(value.into_iter().flat_map(|value| [name.to_owned(), value]));
    };
    match selection {
        Selection::Context(context) => option("--context", Some(context.to_string())),
        Selection::Socket(_) => {
            option(
                "--instance",
                global.instance.as_ref().map(ToString::to_string),
            );
        }
        // It would go before this one as an option.
        Selection::Guest => {}
    }
    option("--via", global.via.as_ref().map(ToString::to_string));
    if global.relay_only {
        command.push("--relay-only".to_owned());
    }
    command.extend(["vm", "connect", "--stdio"].map(str::to_owned));
    command.extend([vm.to_string(), port.to_string()]);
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
    use berth_types::UnixMillis;

    #[test]
    fn ssh_reaches_the_vm_the_same_way_as_this_command() {
        let args = [
            "berth",
            "--context=home",
            "--relay-only",
            "--via=attic",
            "version",
        ];
        let global = Cli::from_args(args).unwrap().global;
        let vm = VmId::new(UnixMillis(0), [0; 10]);
        let berth = "/opt/100% my/berth";
        let context = Selection::Context("home".parse().unwrap());
        assert_eq!(
            proxy_command(berth, &context, &global, &vm, 22),
            format!(
                "ProxyCommand='/opt/100%% my/berth' --context home --via attic --relay-only \
                 vm connect --stdio {vm} 22"
            )
        );

        let args = ["berth", "--instance=dev", "version"];
        let global = Cli::from_args(args).unwrap().global;
        let command = |selection| proxy_command("berth", &selection, &global, &vm, 22);
        let connect = format!("vm connect --stdio {vm} 22");
        assert_eq!(
            command(Selection::Socket("/run/api.sock".into())),
            format!("ProxyCommand=berth --instance dev {connect}")
        );
        assert_eq!(
            command(Selection::Guest),
            format!("ProxyCommand=berth {connect}")
        );
    }

    #[test]
    fn a_word_is_one_word_for_a_shell() {
        assert_eq!(
            quote("/nix/store/x-1.0/bin/berth"),
            "/nix/store/x-1.0/bin/berth"
        );
        assert_eq!(quote("it's $HOME"), r"'it'\''s $HOME'");
    }
}
