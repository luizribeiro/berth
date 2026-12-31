//! Defaults and limits for more VMs than one: options that set them, and what counts in the end.

use std::{collections::BTreeSet, path::PathBuf, time::Duration};

use roost_api::{
    Applied, MAX_JSON_BODY, NamePath, NoBody, NoPath, NoQuery, NoStatus, NodeSummary, Op,
    PathParams, Payload, PutQuery, PutRequest, Resource, SettingInForce, SettingsInForce,
    SettingsQuery, ops,
};
use roost_auth::{FleetSettings, NodeRef};
use roost_types::{
    AgentInstall, GiB, MiB, Name, SettingLimits, SettingOrigin, VmDefaults, time_text,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{
    app::App,
    object::{self, Write},
    output,
    parse::{self, Maybe},
};

/// Whether somebody gave one of these options.
pub fn is_given<T: Default + PartialEq>(options: &T) -> bool {
    *options != T::default()
}

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Show the defaults and the limits for new VMs of a project, and who set them.
    ///
    /// A VM gets what is marked with `if ephemeral` only if it is ephemeral, by default or because
    /// somebody asked for it.
    Show {
        #[arg(long, default_value_t = Name::default_project())]
        project: Name,
        /// Also what this node says for its own VMs.
        #[arg(long)]
        node: Option<NodeRef>,
    },
}

/// What new VMs get if nobody says it for the VM.
#[derive(Clone, Debug, Default, PartialEq, clap::Args)]
#[command(next_help_heading = "Defaults for new VMs, or `none` to set none here")]
pub struct DefaultOptions {
    /// How long the guest may take to shut down before its power is pulled, such as 5m. At most 1h.
    #[arg(long, value_name = "TIME", value_parser = parse::or_none(parse::duration))]
    stop_timeout: Option<Maybe<Duration>>,
    /// Whether a new guest gets Roost's agent: `on` or `off`.
    #[arg(long, value_name = "SWITCH", value_parser = parse::or_none(agent))]
    agent: Option<Maybe<AgentInstall>>,
}

/// How long a VM lives must not depend on where it was placed, so a node has no options for this.
#[derive(Clone, Debug, Default, PartialEq, clap::Args)]
#[command(next_help_heading = "How long new VMs live by default, or `none` to set nothing here")]
pub struct LifetimeOptions {
    /// Whether a new VM stays until somebody deletes it: `on` or `off`. With `off`, or if nobody sets
    /// this, it is ephemeral: it is stopped when nobody uses it, and deleted later. A VM in a manifest
    /// stays in any case.
    #[arg(long, value_name = "SWITCH", value_parser = parse::or_none(switch))]
    persistent: Option<Maybe<bool>>,
    /// How long nobody may use an ephemeral VM before it is stopped, at least 5m. This and the next one
    /// hold for every new ephemeral VM whose request names no hard end, also if new VMs stay by default.
    #[arg(long, value_name = "TIME", value_parser = parse::or_none(parse::duration))]
    idle_timeout: Option<Maybe<Duration>>,
    /// How long an ephemeral VM is kept after it has been stopped, such as 7d. With 0s, stopping it
    /// deletes it, and it reaches only the internet.
    #[arg(long, value_name = "TIME", value_parser = parse::or_none(parse::duration))]
    keep_stopped: Option<Maybe<Duration>>,
}

impl LifetimeOptions {
    pub fn change(&self, defaults: &mut VmDefaults) {
        if let Some(Maybe(persistent)) = self.persistent {
            defaults.persistent = persistent;
        }
        for (time, default) in [
            (self.idle_timeout, &mut defaults.idle_timeout_seconds),
            (self.keep_stopped, &mut defaults.keep_stopped_seconds),
        ] {
            if let Some(Maybe(time)) = time {
                *default = time.map(|time| time.as_secs());
            }
        }
    }
}

fn switch(text: &str) -> Result<bool, String> {
    match text {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err("expected on or off".to_owned()),
    }
}

fn agent(text: &str) -> Result<AgentInstall, String> {
    (text.parse()).map_err(|_| "expected on or off".to_owned())
}

/// A limit only takes something away, and that VMs stay is not one.
fn off(text: &str) -> Result<bool, String> {
    if text == "off" {
        Ok(false)
    } else {
        Err("expected off".to_owned())
    }
}

impl DefaultOptions {
    pub fn change(&self, defaults: &mut VmDefaults) {
        if let Some(Maybe(install)) = self.agent {
            defaults.agent.install = install;
        }
        if let Some(Maybe(time)) = self.stop_timeout {
            // More than fits is more than anybody may have, and refused for that.
            let seconds = time.map(|time| u32::try_from(time.as_secs()).unwrap_or(u32::MAX));
            defaults.stop.graceful_timeout_seconds = seconds;
        }
    }
}

/// What no VM and no project may go beyond, administrators included.
#[derive(Clone, Debug, Default, PartialEq, clap::Args)]
#[command(next_help_heading = "Limits for each VM and each project, or `none` to lift one")]
pub struct LimitOptions {
    /// Virtual CPUs of one VM.
    #[arg(long, value_name = "COUNT", value_parser = parse::or_none(parse::number::<u16>))]
    vm_vcpus: Option<Maybe<u16>>,
    /// The part of busy CPUs that one VM gets beside others. Every VM has 100 if nobody says it.
    #[arg(long, value_name = "WEIGHT", value_parser = parse::or_none(parse::number::<u16>))]
    vm_cpu_weight: Option<Maybe<u16>>,
    /// Memory of one VM, such as 64G.
    #[arg(long, value_name = "SIZE", value_parser = parse::or_none(parse::memory))]
    vm_memory: Option<Maybe<MiB>>,
    /// All disks of one VM together, such as 1T.
    #[arg(long, value_name = "SIZE", value_parser = parse::or_none(parse::disk))]
    vm_disk: Option<Maybe<GiB>>,
    /// How long a VM may run or exist, such as 30d. Every new VM needs an end then.
    #[arg(long, value_name = "TIME", value_parser = parse::or_none(parse::duration))]
    max_ttl: Option<Maybe<Duration>>,
    /// With `off`, no new VM stays until somebody deletes it, and one that says nothing about it is
    /// ephemeral.
    #[arg(long, value_name = "SWITCH", value_parser = parse::or_none(off))]
    vm_persistent: Option<Maybe<bool>>,
    /// How long nobody may use an ephemeral VM before it is stopped, at least 5m. A new one that would
    /// lack this timer gets it from here, and so it is with the next two.
    #[arg(long, value_name = "TIME", value_parser = parse::or_none(parse::duration))]
    max_idle_timeout: Option<Maybe<Duration>>,
    /// How long an ephemeral VM may be kept after it has been stopped, such as 7d.
    #[arg(long, value_name = "TIME", value_parser = parse::or_none(parse::duration))]
    max_keep_stopped: Option<Maybe<Duration>>,
    /// How long after it was made an ephemeral VM is deleted at the latest, used or not, such as 30d.
    #[arg(long, value_name = "TIME", value_parser = parse::or_none(parse::duration))]
    max_delete_after: Option<Maybe<Duration>>,
    /// The only value of `--agent` that new VMs may have. With `off` none gets Roost's agent, and
    /// with `on` nobody may turn it off.
    #[arg(long, value_name = "SWITCH", value_parser = parse::or_none(agent))]
    vm_agent: Option<Maybe<AgentInstall>>,
    /// How many VMs one project may have on each node. Those that are off count as well.
    #[arg(long, value_name = "COUNT", value_parser = parse::or_none(parse::number::<u32>))]
    node_vms: Option<Maybe<u32>>,
    /// Virtual CPUs of all VMs that one project has on a node.
    #[arg(long, value_name = "COUNT", value_parser = parse::or_none(parse::number::<u32>))]
    node_vcpus: Option<Maybe<u32>>,
    /// Memory of all VMs that one project has on a node, such as 64G.
    #[arg(long, value_name = "SIZE", value_parser = parse::or_none(parse::memory))]
    node_memory: Option<Maybe<MiB>>,
    /// Disks of all VMs that one project has on a node, such as 1T. A volume that no VM uses does not
    /// count.
    #[arg(long, value_name = "SIZE", value_parser = parse::or_none(parse::disk))]
    node_disk: Option<Maybe<GiB>>,
}

impl LimitOptions {
    fn change(&self, limits: &mut SettingLimits) {
        if let Some(Maybe(only)) = self.vm_agent {
            limits.agent.install = only.map(|only| BTreeSet::from([only]));
        }
        let vm = &mut limits.vm;
        if let Some(Maybe(most)) = self.vm_vcpus {
            vm.vcpus = most;
        }
        if let Some(Maybe(most)) = self.vm_cpu_weight {
            vm.cpu_weight = most;
        }
        if let Some(Maybe(most)) = self.vm_memory {
            vm.memory_mib = most;
        }
        if let Some(Maybe(most)) = self.vm_disk {
            vm.disk_gib = most;
        }
        if let Some(Maybe(most)) = self.max_ttl {
            vm.ttl_seconds = most.map(|most| most.as_secs());
        }
        if let Some(Maybe(may)) = self.vm_persistent {
            vm.persistent = may;
        }
        for (most, limit) in [
            (self.max_idle_timeout, &mut vm.idle_timeout_seconds),
            (self.max_keep_stopped, &mut vm.keep_stopped_seconds),
            (self.max_delete_after, &mut vm.delete_after_seconds),
        ] {
            if let Some(Maybe(most)) = most {
                *limit = most.map(|most| most.as_secs());
            }
        }
        let per_node = &mut limits.per_node;
        if let Some(Maybe(most)) = self.node_vms {
            per_node.vms = most;
        }
        if let Some(Maybe(most)) = self.node_vcpus {
            per_node.vcpus = most;
        }
        if let Some(Maybe(most)) = self.node_memory {
            per_node.memory_mib = most;
        }
        if let Some(Maybe(most)) = self.node_disk {
            per_node.disk_gib = most;
        }
    }
}

/// Without options, the settings are shown.
#[derive(Debug, clap::Args)]
pub struct OfFleet {
    #[command(flatten)]
    defaults: DefaultOptions,
    #[command(flatten)]
    lifetime: LifetimeOptions,
    #[command(flatten)]
    limits: LimitOptions,
    /// Limit only the VMs of this project. The limits of the fleet hold as well.
    #[arg(long, conflicts_with_all = ["DefaultOptions", "LifetimeOptions"])]
    project: Option<Name>,
    /// All of the settings from a JSON file, or from standard input for `-`. Other options win over
    /// it.
    #[arg(long, short)]
    file: Option<PathBuf>,
    #[command(flatten)]
    write: Write,
}

/// Settings that always exist, so they are only shown and changed.
pub struct Settings<P, S> {
    /// Whose they are, before the name of it.
    pub kind: &'static str,
    pub get: Op<P, NoQuery, NoBody, Resource<S, NoStatus>>,
    pub put: Op<P, PutQuery, PutRequest<S>, Applied<Resource<S, NoStatus>>>,
}

impl<P: PathParams + Clone, S> Settings<P, S>
where
    S: Clone + Serialize + DeserializeOwned,
    Resource<S, NoStatus>: Payload + DeserializeOwned,
    Applied<Resource<S, NoStatus>>: Payload + DeserializeOwned,
    PutRequest<S>: Payload,
{
    /// Shows them if `edit` is `None` and nothing else says what to change.
    ///
    /// What is there already is written all the same: the node that answers can be behind the one
    /// that decides, which refuses a change of settings that it does not have any more.
    ///
    /// Returns what was there and what was sent, unless this only looks.
    pub async fn change(
        &self,
        app: &App,
        path: P,
        whose: &str,
        file: Option<PathBuf>,
        write: &Write,
        edit: Option<impl FnOnce(&mut S)>,
    ) -> anyhow::Result<Option<(S, S)>> {
        let client = app.client().await?;
        let current = client.call(&self.get, path.clone(), NoQuery {}, NoBody);
        let current = current.await?;
        if edit.is_none() && file.is_none() && !write.is_change() {
            output::object(&current, app.format())?;
            return Ok(None);
        }
        let file: Option<S> = file
            .map(|file| parse::json_file(&file, MAX_JSON_BODY as u64))
            .transpose()?;
        let mut spec = file.unwrap_or_else(|| current.spec.clone());
        if let Some(edit) = edit {
            edit(&mut spec);
        }
        let labels = write.relabel(Some(&current));
        let client = client.replacing(&current.metadata)?;
        let sent = spec.clone();
        let body = PutRequest { labels, spec };
        let options = &write.options;
        let applied = client
            .call(&self.put, path, options.query(None), body)
            .await?;
        object::report(app, self.kind, whose, Some(&current), &applied, options)?;
        Ok((!options.dry_run).then_some((current.spec, sent)))
    }
}

const FLEET: Settings<NoPath, FleetSettings> = Settings {
    kind: "settings of",
    get: ops::FLEET_SETTINGS_GET,
    put: ops::FLEET_SETTINGS_PUT,
};

pub async fn of_fleet(app: &App, options: OfFleet) -> anyhow::Result<()> {
    let OfFleet {
        defaults,
        lifetime,
        limits,
        project,
        file,
        write,
    } = options;
    let has_change = is_given(&defaults) || is_given(&lifetime) || is_given(&limits);
    let mut limited = None;
    let edit = has_change.then_some(|settings: &mut FleetSettings| {
        defaults.change(&mut settings.defaults);
        lifetime.change(&mut settings.defaults);
        let Some(project) = project else {
            return limits.change(&mut settings.limits);
        };
        let own = settings.project_limits.remove(&project);
        let mut own = own.unwrap_or_default();
        limits.change(&mut own);
        if !own.is_empty() {
            limited = Some(project.clone());
            settings.project_limits.insert(project, own);
        }
    });
    let change = FLEET.change(app, NoPath {}, "the fleet", file, &write, edit);
    change.await?;
    match limited {
        Some(project) => warn_if_missing(app, project).await,
        None => Ok(()),
    }
}

/// Limits may come before their project, but a name that somebody mistyped looks the same.
async fn warn_if_missing(app: &App, name: Name) -> anyhow::Result<()> {
    let path = NamePath { name: name.clone() };
    let client = app.client().await?;
    let project = client.call(&ops::PROJECT_GET, path, NoQuery {}, NoBody);
    // The limits are set, so nothing else that goes wrong here matters.
    if let Ok(None) = object::optional(project.await) {
        output::warn(format!(
            "there is no project {name} yet; the limits hold once there is one"
        ));
    }
    Ok(())
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    let Command::Show { project, node } = command;
    let client = app.client().await?;
    let path = NamePath { name: project };
    let query = SettingsQuery { node };
    let settings = client.call(&ops::SETTINGS_SHOW, path, query, NoBody);
    let settings = settings.await?;
    if app.is_json() {
        return output::json(&settings);
    }
    show(&settings)
}

fn show(shown: &SettingsInForce) -> anyhow::Result<()> {
    const HEADER: &[&str] = &["SETTING", "DEFAULT", "FROM", "MANAGER", "AT MOST", "SAYS"];
    const TIMERS: [&str; 3] = [
        "idleTimeoutSeconds",
        "keepStoppedSeconds",
        "deleteAfterSeconds",
    ];
    let whose = |origin| whose(origin, &shown.project, shown.node.as_ref());
    let who_limits = |origin| match origin {
        // Whoever looks in the project finds no limits.
        SettingOrigin::Project => format!("the fleet, for {}", whose(origin)),
        _ => whose(origin),
    };
    let row = |setting: &SettingInForce| {
        let value = |value: &Option<Value>| {
            let value = value.as_ref().map(|value| with_unit(&setting.path, value));
            value.unwrap_or_default()
        };
        let cut = match setting.from {
            Some(from) if from != SettingOrigin::Limit && setting.cut_by.is_some() => {
                ", cut to the limit"
            }
            _ => "",
        };
        let from = setting.from.map(|from| whose(from) + cut);
        let path = &setting.path;
        // They are listed also where new VMs stay by default.
        let only = if TIMERS.contains(&&**path) {
            ", if ephemeral"
        } else {
            ""
        };
        vec![
            format!("{path}{only}"),
            value(&setting.value),
            from.unwrap_or_default(),
            output::maybe(setting.managed_by.as_ref()),
            value(&setting.limit),
            setting.limit_from.map(who_limits).unwrap_or_default(),
        ]
    };
    for unknown in &shown.unknown {
        output::warn(format!(
            "the node that answered is too old to understand {}, which {} says; if it is a limit, \
             this node makes no VM here",
            unknown.path,
            whose(unknown.from)
        ));
    }
    output::raw(output::table(HEADER, shown.settings.iter().map(row)).as_bytes())
}

fn whose(origin: SettingOrigin, project: &Name, node: Option<&NodeSummary>) -> String {
    match (origin, node) {
        (SettingOrigin::Project, _) => format!("project {project}"),
        (SettingOrigin::Node, Some(node)) => format!("node {}", node.name),
        (SettingOrigin::Node, None) => "the node".to_owned(),
        (SettingOrigin::Fleet, _) => "the fleet".to_owned(),
        (SettingOrigin::BuiltIn, _) => "Roost".to_owned(),
        (SettingOrigin::Limit, _) => "the limit".to_owned(),
        // A newer node knows more places.
        (SettingOrigin::Unknown, _) => "something else".to_owned(),
    }
}

/// The path of a setting ends in its unit.
fn with_unit(path: &str, value: &Value) -> String {
    let unit = match path {
        "memory.mib" | "perNode.memoryMib" => " MiB",
        "disks" | "perNode.diskGib" => " GiB",
        _ => "",
    };
    match value {
        Value::String(text) => text.clone(),
        Value::Number(time) if path.ends_with("Seconds") => {
            time.as_u64().map_or_else(|| time.to_string(), time_text)
        }
        Value::Array(values) => {
            let values = values.iter().map(|value| with_unit(path, value));
            match values.collect::<Vec<_>>().join(" or ") {
                // Limits that contradict each other.
                none if none.is_empty() => "nothing".to_owned(),
                values => format!("only {values}"),
            }
        }
        value => format!("{value}{unit}"),
    }
}
