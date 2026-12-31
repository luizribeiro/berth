use std::{collections::BTreeSet, time::Duration};

use anyhow::Context as _;
use roost_api::{AgentState, MAX_JSON_BODY, PatchVm, ProblemCode, Vm, ops};
use roost_caps::CapKey;
use roost_client::ClientError;
use roost_spec::{DiskSource, PlacementRequire, VmPhase, VmSpec};
use roost_types::{AgentInstall, Name, OnExpire, Reach, SettingOrigin, VmRef};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{
    Which, lifetime,
    parts::PartOptions,
    spec::{BootOption, ComputeOptions, LifetimeOptions, RunStrategyOption, Switch},
};
use crate::{
    app::App,
    exit::usage,
    object::{self, Write},
    output, parse,
};

#[derive(Debug, clap::Args)]
#[command(mut_arg("persistent", |arg| arg.help(
    "The VM stays until somebody deletes it, and is protected from that. It also loses the time at \
     which it would be stopped or deleted, unless --stop-after gives it another"
)))]
pub struct Set {
    #[command(flatten)]
    which: Which,
    #[command(flatten)]
    compute: ComputeOptions,
    #[command(flatten)]
    parts: PartOptions,
    /// Authorize every public key now in your SSH agent. Access persists after you unload a key.
    #[arg(long, conflicts_with = "remove_ssh_key")]
    authorize_agent_keys: bool,
    #[command(flatten)]
    boot: BootOption,
    /// How far the guest gets.
    #[arg(long, value_parser = parse::reach())]
    reach: Option<Reach>,
    /// What happens when the VM stops by itself.
    #[arg(long, value_enum)]
    run_strategy: Option<RunStrategyOption>,
    /// Whether the VM starts with its host. This takes a host on which Roost runs for the whole system,
    /// not for one user.
    #[arg(long, value_enum)]
    autostart: Option<Switch>,
    /// How long the guest may take to shut down before its power is pulled, such as 5m. At most 1h.
    /// Counts from the next stop on.
    #[arg(long, value_name = "TIME", value_parser = parse::duration)]
    stop_timeout: Option<Duration>,
    /// Whether the VM is protected from being deleted.
    #[arg(long, value_enum)]
    protected: Option<Switch>,
    #[command(flatten)]
    lifetime: LifetimeOptions,
    /// The former word for --persistent.
    #[arg(
        long,
        conflicts_with_all = [
            "persistent",
            "ephemeral",
            "idle_timeout",
            "keep_stopped",
            "stop_after",
            "delete_after",
        ]
    )]
    keep: bool,
    /// Give the VM this of its backend too, such as identity.vmgenid. It keeps what it has.
    #[arg(long, value_name = "CAPABILITY", value_parser = parse::capability())]
    require_capability: Vec<CapKey>,
    /// Anything else: a JSON file with the part of the spec that changes, or `-`. A null removes
    /// what it names, and other options win over it. `roost -o json vm show` prints the whole spec.
    #[arg(long, short, value_name = "FILE")]
    file: Option<std::path::PathBuf>,
    #[command(flatten)]
    write: Write,
}

impl Set {
    /// Only what was asked for, so nothing else is overwritten.
    fn patch(&self) -> anyhow::Result<Value> {
        let mut patch = match &self.file {
            Some(path) => parse::json_file(path, MAX_JSON_BODY as u64)?,
            None => json!({}),
        };
        let spec = patch
            .as_object_mut()
            .ok_or_else(|| usage("the file must hold a JSON object"))?;
        let (mut cpu, mut memory) = Default::default();
        self.compute.add_to(&mut cpu, &mut memory);
        for (part, values) in [
            ("cpu", serde_json::to_value(cpu)?),
            ("memory", serde_json::to_value(memory)?),
        ] {
            for (key, value) in values.as_object().into_iter().flatten() {
                field(spec, &[part, key.as_str()], value.clone())?;
            }
        }
        if let Some(strategy) = self.run_strategy {
            let strategy = roost_spec::RunStrategy::from(strategy);
            field(spec, &["runStrategy"], serde_json::to_value(strategy)?)?;
        }
        if let Some(switch) = self.autostart {
            let enabled = (switch == Switch::On).into();
            field(spec, &["autostart", "enabled"], enabled)?;
        }
        if let Some(time) = self.stop_timeout {
            field(
                spec,
                &["stop", "gracefulTimeoutSeconds"],
                time.as_secs().into(),
            )?;
        }
        self.set_lifetime(spec);
        if let Some(switch) = self.protected {
            field(spec, &["protected"], (switch == Switch::On).into())?;
        }
        Ok(patch)
    }

    /// The options win over the file, which may answer the same question in other words.
    fn set_lifetime(&self, spec: &mut Map<String, Value>) {
        let options = &self.lifetime;
        let persistent = options.persistent().or(self.keep.then_some(true));
        let Some(stays) = persistent.or(options.stays()) else {
            return;
        };
        let on_expire = spec.get("onExpire");
        let on_expire = on_expire.and_then(|end| OnExpire::deserialize(end).ok());
        let replaces_end = self.keep || options.replace_end(on_expire);
        spec.retain(|field, _| match &**field {
            "persistent" => false,
            "ttlSeconds" | "onExpire" => !replaces_end,
            "idleTimeoutSeconds" | "keepStoppedSeconds" | "deleteAfterSeconds" => !stays,
            _ => true,
        });
        let mut say = |field: &str, value: Value| spec.insert(field.to_owned(), value);
        if let Some(persistent) = persistent {
            say("persistent", persistent.into());
        }
        if persistent == Some(true) {
            say("ttlSeconds", Value::Null);
            say("protected", true.into());
        }
        for (field, after) in options.timers().chain(options.end()) {
            say(field, after.as_secs().into());
            if field == "ttlSeconds" {
                say("onExpire", json!(OnExpire::Stop));
            }
        }
    }

    /// A patch replaces a whole set, so it has to name what the VM requires already.
    fn insist(&self, patch: &mut Value, current: &PlacementRequire) -> anyhow::Result<()> {
        if self.require_capability.is_empty() {
            return Ok(());
        }
        let mut all: BTreeSet<CapKey> = match patch.pointer("/placement/require/capabilities") {
            Some(listed) => Option::deserialize(listed)?.unwrap_or_default(),
            None => current.capabilities.clone(),
        };
        all.extend(self.require_capability.iter().cloned());
        let path = ["placement", "require", "capabilities"];
        let spec = patch.as_object_mut().context("a patch is an object")?;
        field(spec, &path, serde_json::to_value(all)?)
    }

    /// Whoever chooses what to boot from means it instead of what was chosen before, so the other
    /// disks lose their numbers.
    fn add_boot(&self, patch: &mut Value, current: &VmSpec) -> anyhow::Result<()> {
        if !self.boot.is_given() {
            return Ok(());
        }
        let mut disks: BTreeSet<_> = current.disks.keys().cloned().collect();
        for (name, disk) in patch["disks"].as_object().into_iter().flatten() {
            let name = name.parse()?;
            match disk {
                Value::Null => disks.remove(&name),
                _ => disks.insert(name),
            };
        }
        let spec = patch.as_object_mut().context("a patch is an object")?;
        for (name, order) in self.boot.orders(disks.iter())? {
            field(spec, &["disks", name.as_str(), "bootOrder"], json!(order))?;
        }
        Ok(())
    }

    /// A patch names each interface. A VM has one, unless its spec says more.
    fn set_reach(&self, patch: &mut Value, current: &VmSpec) -> anyhow::Result<()> {
        let Some(reach) = self.reach else {
            return Ok(());
        };
        let mut names: BTreeSet<&str> = current
            .nics
            .iter()
            .flatten()
            .map(|nic| nic.0.as_str())
            .collect();
        let named = patch.pointer("/nics").and_then(Value::as_object).cloned();
        if let Some(named) = &named {
            names.extend(named.keys().map(String::as_str));
            names.retain(|name| !named.get(*name).is_some_and(Value::is_null));
        }
        // An empty object takes all of them away.
        if names.is_empty() || named.as_ref().is_some_and(Map::is_empty) {
            return Err(usage("a VM without a network reaches nothing"));
        }
        let spec = patch.as_object_mut().context("a patch is an object")?;
        for name in names {
            field(spec, &["nics", name, "reach"], reach.key().into())?;
        }
        Ok(())
    }

    /// What a person says counts from now, and the lifetime of a VM from its creation.
    fn add_age(&self, patch: &mut Value, age: Duration) {
        if let Some((path, after)) = self.lifetime.end() {
            patch[path] = age.saturating_add(after).as_secs().into();
        }
    }
}

pub fn field(object: &mut Map<String, Value>, path: &[&str], value: Value) -> anyhow::Result<()> {
    let (first, rest) = path.split_first().context("a path has a part")?;
    if rest.is_empty() {
        object.insert((*first).to_owned(), value);
        return Ok(());
    }
    let below = object.entry(*first).or_insert_with(|| json!({}));
    let below = below.as_object_mut();
    field(
        below.ok_or_else(|| usage(format!("{first} must be an object in the file")))?,
        rest,
        value,
    )
}

/// How often a change is made if others change the same VM at the same time.
const TRIES: u32 = 10;

/// Those who were refused at the same time must not all try again at the same time.
async fn step_aside(tries: u32) {
    let longest = 20 * u64::from(tries);
    tokio::time::sleep(Duration::from_millis(rand::random::<u64>() % longest)).await;
}

fn is_outdated(error: &ClientError) -> bool {
    let problem = error.problem();
    problem.is_some_and(|problem| problem.code == ProblemCode::PreconditionFailed)
}

pub async fn set(app: &App, options: Set) -> anyhow::Result<()> {
    let (patch, mut parts) = (options.patch()?, options.parts.read()?);
    if options.authorize_agent_keys {
        if patch.pointer("/cloudInit/sshAuthorizedKeys").is_some() {
            return Err(usage(
                "--authorize-agent-keys cannot replace cloudInit.sshAuthorizedKeys in the same change",
            ));
        }
        parts.keys.extend(super::agent_keys::public_keys().await?);
    }
    let write = &options.write.options;
    let relabels = !(write.labels.label.is_empty() && options.write.unlabel.is_empty());
    let respecs = patch.as_object().is_some_and(|patch| !patch.is_empty())
        || !options.require_capability.is_empty()
        || options.parts.is_given()
        || options.authorize_agent_keys
        || options.boot.is_given()
        || options.reach.is_some();
    if !relabels && !respecs && !write.adopt {
        return Err(usage("nothing to change was given"));
    }
    let client = app.client().await?;
    let which = &options.which;
    let mut current = which.get(&client).await?;
    // The name can be that of another VM by the time of the change.
    let which = &Which {
        vm: VmRef::Id(current.metadata.id.parse()?),
        project: which.project.clone(),
    };
    let images = options.parts.images(&client, &current).await?;
    let patches = super::reconfiguration_client(app, &client);
    let mut tries = 1;
    let applied = loop {
        let mut patch = patch.clone();
        parts.add_to(&mut patch, &current.spec, &images)?;
        options.insist(&mut patch, &current.spec.placement.require)?;
        // This clock and the server's are at most a minute and a half apart, because the server
        // refuses a request that was signed at another time.
        let age = (parse::now().0).saturating_sub(current.metadata.created_at.0);
        options.add_age(&mut patch, Duration::from_millis(age));
        options.add_boot(&mut patch, &current.spec)?;
        options.set_reach(&mut patch, &current.spec)?;
        let labels = options.write.relabel(Some(&current));
        let body = PatchVm {
            switch_backend: None,
            labels: relabels.then_some(labels),
            spec: respecs.then_some(patch),
        };
        let query = write.query(which.project.clone());
        let writer = patches.if_match(&current.metadata.resource_version)?;
        let applied = writer.call(&ops::VM_PATCH, which.path(), query, body);
        match applied.await {
            // The options say what to change and not from what, so they mean the same for the VM
            // that somebody else has changed.
            Err(error) if tries < TRIES && is_outdated(&error) => {
                step_aside(tries).await;
                tries += 1;
                current = which.get(&client).await?;
            }
            applied => break applied.map_err(|error| explain(error, &options.lifetime))?,
        }
    };
    let name = options.which.vm.to_string();
    object::report(app, "VM", &name, Some(&current), &applied, write)?;
    remind(&applied.object);
    if lifetime::differs(&current, &applied.object) {
        let vm = applied.object.clone();
        if write.dry_run {
            lifetime::tell(&vm);
        } else {
            match lifetime::decided(&client, which, vm).await {
                Ok(vm) => lifetime::tell(&vm),
                Err(_) => output::note(format!("{name} is deleted by now")),
            }
        }
    }
    let taken_out = taken_out(&current.spec, &applied.object.spec);
    for disk in taken_out.filter(|_| !write.dry_run) {
        output::note(format!(
            "the disk {disk} is taken out of the VM; what the guest has written on it is kept as a \
             volume, see `roost volume list`"
        ));
    }
    if !write.dry_run
        && let Some(note) = larger_disks(&current, &applied.object)
    {
        output::note(note);
    }
    if !parts.keys.is_empty() && has_no_agent(&applied.object) {
        output::note(
            "no agent has answered in the guest, and without one it reads its keys only when it \
             boots for the first time",
        );
    }
    if options.parts.removes_keys() {
        output::note(
            "a key that the guest had at its first boot is in ~/.ssh/authorized_keys there too, and \
             can log in until somebody removes it from that file",
        );
    }
    if let Some(note) = unsaid_reach(&current, &applied.object) {
        output::note(note);
    }
    if !write.dry_run && is_newly_set_up(&current, &applied.object) {
        output::note(format!(
            "until now the VM had nothing for cloud-init: at the next start, a system that has it \
             takes itself for a new machine, with new SSH host keys and the VM's name as its own; \
             `echo '{{\"cloudInit\": null}}' | roost vm set {name} --file -` before that prevents it"
        ));
    }
    Ok(())
}

/// Names the option for what the API calls `protected: false`.
fn explain(error: ClientError, lifetime: &LifetimeOptions) -> ClientError {
    let ClientError::Api(problem) = error else {
        return error;
    };
    let is_in_the_way = problem.fields.iter().any(|field| field.path == "protected");
    if is_in_the_way && lifetime.stays() == Some(false) {
        let hint = "`--protected off` in the same command takes the protection away";
        return problem.with_hint(hint).into();
    }
    ClientError::Api(problem)
}

/// A VM that gets Roost's agent at its first boot has something for cloud-init from the beginning.
fn is_newly_set_up(before: &Vm, after: &Vm) -> bool {
    let installs_agent = before.spec.agent.install != Some(AgentInstall::Off)
        && before.spec.has_system()
        && !(before.spec.has_old_system() && before.status.origins.contains_key("agent.install"));
    before.spec.cloud_init.is_none() && after.spec.cloud_init.is_some() && !installs_agent
}

/// The disks that the VM had to itself and does not have any more.
fn taken_out<'a>(before: &'a VmSpec, after: &'a VmSpec) -> impl Iterator<Item = &'a Name> {
    let own = before.disks.iter();
    let own = own.filter(|(_, disk)| !matches!(disk.source, DiskSource::Volume(_)));
    own.filter(|(name, _)| !after.disks.contains_key(*name))
        .map(|(name, _)| name)
}

/// What is left to do about disks that grew, or will when the VM starts.
fn larger_disks(before: &Vm, after: &Vm) -> Option<String> {
    let grown = after.spec.disks.iter().filter(|(name, disk)| {
        let earlier = before.spec.disks.get(*name);
        earlier.is_some_and(|earlier| earlier.size != disk.size)
    });
    let grown: Vec<_> = grown.map(|(name, _)| name).collect();
    if grown.is_empty() {
        return None;
    }
    Some(format!(
        "more space on {}: a cloud image makes its file system larger when it boots, and any other \
         guest has to be told",
        output::joined(grown)
    ))
}

/// What another end of the VM means for its network, if nobody said it.
fn unsaid_reach(before: &Vm, after: &Vm) -> Option<&'static str> {
    // Such a VM is taken for one that runs what nobody trusts.
    let is_short =
        |vm: &Vm| vm.spec.delete_after_seconds.is_some() || vm.spec.keep_stopped_seconds == Some(0);
    let is_deleted = is_short(after);
    if is_short(before) == is_deleted {
        return None;
    }
    let had_less = |name: &Name| {
        let nic = before.spec.nics.as_ref().and_then(|nics| nics.get(name));
        nic.is_some_and(|nic| nic.reach == Some(Reach::Internet))
    };
    let mut nics = after.spec.nics.iter().flatten();
    let is_unsaid = nics.any(|(name, nic)| {
        let origin = after.status.origins.get(&format!("nics.{name}.reach"));
        nic.reach == Some(Reach::Internet)
            && origin.is_some_and(|origin| origin.from == SettingOrigin::BuiltIn)
            && !(is_deleted && had_less(name))
    });
    let note = if is_deleted {
        "from its next start on it reaches only the internet; --reach lan keeps the local network \
         open"
    } else {
        "it still reaches only the internet; --reach lan opens the local network"
    };
    is_unsaid.then_some(note)
}

fn has_no_agent(vm: &Vm) -> bool {
    vm.status.phase == VmPhase::Running && vm.status.agent.state == AgentState::Absent
}

fn remind(vm: &Vm) {
    let pending = &vm.status.pending_restart;
    if !pending.is_empty() {
        let fields = output::joined(pending);
        output::note(format!("applies when the VM restarts: {fields}"));
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Line {
        #[command(flatten)]
        set: Set,
    }

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn patch(args: &[&str]) -> anyhow::Result<Value> {
        let set = Line::try_parse_from([&["set", "web"], args].concat())?.set;
        let mut patch = set.patch()?;
        set.add_age(&mut patch, DAY);
        Ok(patch)
    }

    #[test]
    fn a_patch_holds_only_what_was_asked_for() {
        assert_eq!(patch(&[]).unwrap(), json!({}));
        let args = [
            "--memory",
            "4G",
            "--protected",
            "off",
            "--stop-timeout",
            "10m",
            "--autostart",
            "on",
        ];
        assert_eq!(
            patch(&args).unwrap(),
            json!({
                "memory": { "mib": 4096 },
                "protected": false,
                "autostart": { "enabled": true },
                "stop": { "gracefulTimeoutSeconds": 600 },
            })
        );
    }

    #[test]
    fn a_vm_goes_on_requiring_what_it_did() {
        let current = PlacementRequire {
            capabilities: ["abi.smbios".parse().unwrap()].into(),
            ..PlacementRequire::default()
        };
        let line = ["set", "web", "--require-capability", "identity.vmgenid"];
        let set = Line::try_parse_from(line).unwrap().set;
        for (file, all) in [
            (json!({}), json!(["abi.smbios", "identity.vmgenid"])),
            (
                json!(["boot.uefi"]),
                json!(["boot.uefi", "identity.vmgenid"]),
            ),
            (json!(null), json!(["identity.vmgenid"])),
        ] {
            let mut patch = match file {
                Value::Object(_) => file,
                listed => json!({ "placement": { "require": { "capabilities": listed } } }),
            };
            set.insist(&mut patch, &current).unwrap();
            assert_eq!(patch["placement"]["require"]["capabilities"], all);
        }
    }

    #[test]
    fn the_cpu_changes_without_its_size() {
        assert_eq!(
            patch(&["--cpu-type", "host", "--nested", "off"]).unwrap(),
            json!({ "cpu": { "model": "host", "nested": false } })
        );
        assert_eq!(
            patch(&["--nested", "--cpu-weight", "200"]).unwrap(),
            json!({ "cpu": { "nested": true, "weight": 200 } })
        );
    }

    #[test]
    fn an_end_counts_from_now() {
        let day = DAY.as_secs();
        let ok = |args: &[&str]| patch(args).ok();
        let stopped = json!({ "onExpire": "stop", "ttlSeconds": day + 3600 });
        assert_eq!(ok(&["--stop-after", "1h"]), Some(stopped.clone()));
        let deleted = json!({ "deleteAfterSeconds": day + 7200 });
        assert_eq!(ok(&["--delete-after", "2h"]), Some(deleted.clone()));
        for both in [
            &["--keep", "--stop-after", "1h"][..],
            &["--keep", "--persistent"],
            &["--keep", "--ephemeral"],
            &["--keep", "--idle-timeout", "1h"],
            &["--stop-after", "1h", "--delete-after", "1h"],
        ] {
            assert_eq!(ok(both), None);
        }
    }

    #[test]
    fn a_patch_says_what_the_vm_shall_be() {
        let day = DAY.as_secs();
        let kept = json!({ "persistent": true, "ttlSeconds": null, "protected": true });
        for (args, said) in [
            (&["--keep"][..], kept.clone()),
            (&["--persistent"], kept),
            (
                &["--persistent", "--stop-after", "1h", "--protected", "off"],
                json!({
                    "persistent": true, "ttlSeconds": day + 3600, "onExpire": "stop",
                    "protected": false,
                }),
            ),
            (&["--ephemeral"], json!({ "persistent": false })),
            // Both count from another moment than the creation of the VM.
            (
                &["--idle-timeout", "2h", "--keep-stopped", "0"],
                json!({ "idleTimeoutSeconds": 7200, "keepStoppedSeconds": 0 }),
            ),
        ] {
            assert_eq!(patch(args).unwrap(), said, "{args:?}");
        }
    }

    /// In whatever words it does.
    #[test]
    fn an_end_replaces_the_one_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("patch.json");
        let day = DAY.as_secs();
        let stopped = json!({ "onExpire": "stop", "ttlSeconds": day + 3600 });
        let deleted = json!({ "deleteAfterSeconds": day + 3600 });
        let kept = json!({ "persistent": true, "ttlSeconds": null, "protected": true });
        for text in [
            json!({ "persistent": false, "deleteAfterSeconds": 60 }),
            json!({ "persistent": true, "ttlSeconds": 60, "onExpire": "stop" }),
            json!({ "onExpire": "delete", "ttlSeconds": 60 }),
        ] {
            std::fs::write(&path, text.to_string()).unwrap();
            for (option, said) in [
                (&["--stop-after", "1h"][..], &stopped),
                (&["--delete-after", "1h"], &deleted),
                (&["--keep"], &kept),
                (&["--persistent"], &kept),
            ] {
                let args = [&["--file", path.to_str().unwrap()], option].concat();
                assert_eq!(patch(&args).unwrap(), *said, "{option:?} {text}");
            }
        }
        // These say something else besides.
        for (text, option, both) in [
            (
                json!({ "keepStoppedSeconds": 0, "protected": false }),
                &["--delete-after", "1h"][..],
                json!({
                    "keepStoppedSeconds": 0, "protected": false, "deleteAfterSeconds": day + 3600,
                }),
            ),
            (
                json!({ "persistent": true, "ttlSeconds": 60, "onExpire": "stop" }),
                &["--ephemeral"],
                json!({ "persistent": false }),
            ),
            (
                json!({ "onExpire": "delete", "ttlSeconds": 60 }),
                &["--idle-timeout", "1h"],
                json!({ "onExpire": "delete", "ttlSeconds": 60, "idleTimeoutSeconds": 3600 }),
            ),
        ] {
            std::fs::write(&path, text.to_string()).unwrap();
            let args = [&["--file", path.to_str().unwrap()], option].concat();
            assert_eq!(patch(&args).unwrap(), both, "{option:?} {text}");
        }
    }

    #[test]
    fn another_disk_to_boot_from_replaces_the_one_before() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("patch.json");
        let text = json!({ "disks": { "cd": { "source": "blank" }, "old": null } });
        std::fs::write(&file, text.to_string()).unwrap();
        let spec = json!({ "disks": {
            "old": { "source": "blank", "bootOrder": 2 },
            "root": { "source": "blank", "bootOrder": 1 },
        } });
        let spec = serde_json::from_value(spec).unwrap();
        let patch = |args: &[&str]| {
            let set = Line::try_parse_from([&["set", "web"], args].concat())?.set;
            let mut patch = set.patch()?;
            set.add_boot(&mut patch, &spec)?;
            anyhow::Ok(patch["disks"].take())
        };
        assert_eq!(
            patch(&["--boot", "old"]).unwrap(),
            json!({ "old": { "bootOrder": 1 }, "root": { "bootOrder": null } })
        );
        assert!(patch(&["--boot", "cd"]).is_err());
        let file = ["--file", file.to_str().unwrap()];
        assert_eq!(
            patch(&[&file[..], &["--boot", "cd"]].concat()).unwrap(),
            json!({
                "cd": { "source": "blank", "bootOrder": 1 },
                "old": null,
                "root": { "bootOrder": null },
            })
        );
        assert!(patch(&[&file[..], &["--boot", "old"]].concat()).is_err());
    }

    #[test]
    fn a_disk_that_was_taken_out_is_named_unless_it_was_a_volume() {
        let spec = |disks| serde_json::from_value::<VmSpec>(json!({ "disks": disks })).unwrap();
        let photos = json!({ "source": { "volume": "photos" } });
        let blank = json!({ "source": "blank", "size": 1 });
        let before = spec(json!({ "data": blank, "photos": photos, "root": blank }));
        let after = spec(json!({ "more": blank, "root": blank }));
        let taken: Vec<_> = taken_out(&before, &after).map(Name::as_str).collect();
        assert_eq!(taken, ["data"]);
    }

    #[test]
    fn options_are_merged_into_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("patch.json");
        let text = json!({ "cpu": { "vcpus": 1, "model": "host" }, "memory": 5 });
        std::fs::write(&file, text.to_string()).unwrap();
        let file = file.to_str().unwrap();
        let merged = patch(&["--file", file, "--cpus", "4"]).unwrap();
        assert_eq!(merged["cpu"], json!({ "vcpus": 4, "model": "host" }));
        assert_eq!(merged["memory"], 5);
        let error = patch(&["--file", file, "--memory", "1G"]).unwrap_err();
        assert!(error.is::<crate::exit::Usage>(), "{error}");
    }

    #[test]
    fn an_option_for_the_cpu_or_the_memory_changes_one_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("patch.json");
        let full = json!({
            "cpu": { "vcpus": 8, "model": "EPYC-v4", "nested": true, "weight": 50 },
            "memory": { "mib": 512 },
            "disks": {},
            "nics": {},
        });
        let nulls = json!({
            "cpu": { "vcpus": null, "model": null, "nested": null, "weight": null },
            "memory": { "mib": null },
        });
        for text in [json!({}), full, nulls] {
            std::fs::write(&path, text.to_string()).unwrap();
            let file = ["--file", path.to_str().unwrap()];
            assert_eq!(patch(&file).unwrap(), text);
            for (option, part, key, value) in [
                (["--cpus", "4"], "cpu", "vcpus", json!(4)),
                (["--cpu-type", "host"], "cpu", "model", json!("host")),
                (["--nested", "off"], "cpu", "nested", json!(false)),
                (["--cpu-weight", "200"], "cpu", "weight", json!(200)),
                (["--memory", "1G"], "memory", "mib", json!(1024)),
            ] {
                let mut expected = text.clone();
                expected[part][key] = value;
                assert_eq!(patch(&[file, option].concat()).unwrap(), expected);
            }
        }
    }
}
