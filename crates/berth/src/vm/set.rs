use std::collections::BTreeSet;

use anyhow::Context as _;
use berth_api::{MAX_JSON_BODY, PatchVm, Vm, ops};
use berth_caps::CapKey;
use berth_spec::PlacementRequire;
use berth_types::{GiB, MiB, Name};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{
    Which,
    spec::{RunStrategyOption, Switch},
};
use crate::{
    app::App,
    exit::usage,
    object::{self, Write},
    output, parse,
};

#[derive(Debug, clap::Args)]
pub struct Set {
    #[command(flatten)]
    which: Which,
    /// How many virtual CPUs the VM gets.
    #[arg(long)]
    cpus: Option<u16>,
    /// For example 512M or 2G.
    #[arg(long, value_parser = parse::memory)]
    memory: Option<MiB>,
    /// The new size of a disk, such as data=50G. A disk can only grow.
    #[arg(long, value_name = "NAME=SIZE", value_parser = disk)]
    disk_size: Vec<(Name, GiB)>,
    /// What happens when the VM stops by itself.
    #[arg(long, value_enum)]
    run_strategy: Option<RunStrategyOption>,
    /// Whether the VM is protected from being deleted.
    #[arg(long, value_enum)]
    protected: Option<Switch>,
    /// How long the VM may exist after its creation, such as 2h, or `never`.
    #[arg(long, value_parser = ttl)]
    ttl: Option<Ttl>,
    /// Give the VM this of its backend too, such as identity.vmgenid. It keeps what it has.
    #[arg(long, value_name = "CAPABILITY", value_parser = parse::capability())]
    require_capability: Vec<CapKey>,
    /// Anything else: a JSON file with the part of the spec that changes, or `-`. A null removes
    /// what it names.
    #[arg(long, short, value_name = "FILE")]
    file: Option<std::path::PathBuf>,
    #[command(flatten)]
    write: Write,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ttl {
    Never,
    Seconds(u64),
}

fn ttl(text: &str) -> Result<Ttl, String> {
    if text == "never" {
        return Ok(Ttl::Never);
    }
    parse::duration(text).map(|ttl| Ttl::Seconds(ttl.as_secs()))
}

fn disk(text: &str) -> Result<(Name, GiB), String> {
    let (name, size) = text.split_once('=').ok_or("expected NAME=SIZE")?;
    let name = name
        .parse()
        .map_err(|error: berth_types::ParseError| error.to_string())?;
    Ok((name, parse::disk(size)?))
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
        if let Some(cpus) = self.cpus {
            field(spec, &["cpu", "vcpus"], cpus.into())?;
        }
        if let Some(memory) = self.memory {
            field(spec, &["memory", "mib"], memory.0.into())?;
        }
        for (name, size) in &self.disk_size {
            field(spec, &["disks", name.as_str(), "size"], size.0.into())?;
        }
        if let Some(strategy) = self.run_strategy {
            let strategy = berth_spec::RunStrategy::from(strategy);
            field(spec, &["runStrategy"], serde_json::to_value(strategy)?)?;
        }
        if let Some(switch) = self.protected {
            field(spec, &["protected"], (switch == Switch::On).into())?;
        }
        match self.ttl {
            Some(Ttl::Never) => field(spec, &["ttlSeconds"], Value::Null)?,
            Some(Ttl::Seconds(seconds)) => field(spec, &["ttlSeconds"], seconds.into())?,
            None => {}
        }
        Ok(patch)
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
}

fn field(object: &mut Map<String, Value>, path: &[&str], value: Value) -> anyhow::Result<()> {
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

pub async fn set(app: &App, options: Set) -> anyhow::Result<()> {
    let mut patch = options.patch()?;
    let relabels = !(options.write.labels.label.is_empty() && options.write.unlabel.is_empty());
    let respecs = patch.as_object().is_some_and(|patch| !patch.is_empty())
        || !options.require_capability.is_empty();
    if !relabels && !respecs && !options.write.adopt {
        return Err(usage("nothing to change was given"));
    }
    let client = app.client().await?;
    let which = &options.which;
    let current = which.get(&client).await?;
    options.insist(&mut patch, &current.spec.placement.require)?;
    let labels = options.write.relabel(Some(&current));
    let body = PatchVm {
        labels: relabels.then_some(labels),
        spec: respecs.then_some(patch),
    };
    let query = options.write.query(which.project.clone());
    let client = client.if_match(&current.metadata.resource_version)?;
    let applied = client.call(&ops::VM_PATCH, which.path(), query, body);
    let applied = applied.await?;
    let name = which.vm.to_string();
    object::report(app, "VM", &name, Some(&current), &applied, &options.write)?;
    remind(&applied.object);
    Ok(())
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

    fn patch(args: &[&str]) -> anyhow::Result<Value> {
        Line::try_parse_from([&["set", "web"], args].concat())?
            .set
            .patch()
    }

    #[test]
    fn a_patch_holds_only_what_was_asked_for() {
        assert_eq!(patch(&[]).unwrap(), json!({}));
        let args = [
            "--memory",
            "4G",
            "--disk-size",
            "data=50G",
            "--ttl",
            "never",
            "--protected",
            "off",
        ];
        assert_eq!(
            patch(&args).unwrap(),
            json!({
                "memory": { "mib": 4096 },
                "disks": { "data": { "size": 50 } },
                "ttlSeconds": null,
                "protected": false,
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
    fn options_are_merged_into_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("patch.json");
        let text = json!({ "cpu": { "vcpus": 1, "model": "host" }, "memory": 5 });
        std::fs::write(&file, text.to_string()).unwrap();
        let file = file.to_str().unwrap();
        let merged = patch(&["--file", file, "--cpus", "4"]).unwrap();
        assert_eq!(merged["cpu"], json!({ "vcpus": 4, "model": "host" }));
        assert!(patch(&["--file", file, "--memory", "1G"]).is_err());
    }
}
