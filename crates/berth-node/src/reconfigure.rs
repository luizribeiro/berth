//! Changes of a VM that exists.

use std::{sync::Arc, time::Duration};

use berth_api::{Applied, EventAction, Problem, ProblemCode, Vm};
use berth_auth::Permit;
use berth_fleet_core::VmRecord;
use berth_node_core::Ledger;
use berth_ops::{Define, OwnVolume, VmOp};
use berth_privd_proto::UnitState;
use berth_service::{About, WriteOptions};
use berth_spec::{DiskSource, FieldError, ImageRef, VmSpec, code, spec_hash, validate};
use berth_store::{Expect, StoreError, Version, Versioned};
use berth_types::{Generation, Labels};
use serde_json::Value;

use crate::{
    Node,
    admission::sign,
    definition::{no_capacity, unprocessable},
    operations::{Change, PATIENCE, event, locked},
    records::{Before, Definition, RunningAs, VmRow, addresses},
};

/// A version that was never given out cannot be the current one.
pub fn version(resource_version: &str) -> Result<Version, Problem> {
    let version = resource_version.parse().map(Version);
    version.map_err(|_| Problem::from(StoreError::Stale))
}

/// Whether the caller may change a VM that somebody else looks after.
pub fn check_manager(row: &VmRow, options: &WriteOptions) -> Result<(), Problem> {
    match (&row.manager, &options.manager) {
        (Some(manager), caller) if caller.as_ref() != Some(manager) && !options.force => {
            let detail = format!("{manager} manages this VM");
            Err(Problem::new(ProblemCode::ManagedByOther, detail))
        }
        (None, Some(manager)) if !options.adopt => {
            let detail = format!("the VM exists, and {manager} did not make it");
            Err(Problem::new(ProblemCode::ExistsUnmanaged, detail))
        }
        _ => Ok(()),
    }
}

/// The parts of a spec that a running VM was started with. Everything else applies at once.
const HARDWARE: &[&str] = &[
    "arch",
    "cloudInit",
    "cpu",
    "disks",
    "firmware",
    "memory",
    "nics",
    "stop",
];

/// The fields of the hardware that differ, as paths.
pub fn hardware_changes(from: &VmSpec, to: &VmSpec) -> Vec<String> {
    let json = |spec| serde_json::to_value(spec).unwrap_or_default();
    let (from, to) = (json(from), json(to));
    let mut paths = Vec::new();
    for field in HARDWARE {
        differences(&from[*field], &to[*field], (*field).to_owned(), &mut paths);
    }
    paths
}

fn differences(from: &Value, to: &Value, path: String, paths: &mut Vec<String>) {
    match (from, to) {
        (Value::Object(from), Value::Object(to)) => {
            let added = to.keys().filter(|key| !from.contains_key(*key));
            for key in from.keys().chain(added) {
                let field = |object: &serde_json::Map<_, _>| object.get(key).cloned();
                let (from, to) = (field(from), field(to));
                let path = format!("{path}.{key}");
                differences(
                    &from.unwrap_or_default(),
                    &to.unwrap_or_default(),
                    path,
                    paths,
                );
            }
        }
        _ if from != to => paths.push(path),
        _ => {}
    }
}

/// A JSON merge patch (RFC 7396).
pub fn merge(target: &mut Value, patch: Value) {
    let Value::Object(patch) = patch else {
        *target = patch;
        return;
    };
    if !target.is_object() {
        *target = Value::Object(serde_json::Map::new());
    }
    let Some(target) = target.as_object_mut() else {
        return;
    };
    for (key, value) in patch {
        if value.is_null() {
            target.remove(&key);
        } else {
            merge(target.entry(key).or_insert(Value::Null), value);
        }
    }
}

/// What cannot change without making another VM of it.
fn check_fixed(from: &Definition, to: &VmSpec) -> Result<(), Problem> {
    let old = &from.spec;
    let mut fields = Vec::new();
    let mut fixed = |path: String, same: bool, message: &str| {
        if !same {
            fields.push(FieldError {
                path,
                code: code::CONFLICT.to_owned(),
                message: message.to_owned(),
            });
        }
    };
    let never = "cannot change after the VM was made";
    fixed("class".into(), old.class == to.class, never);
    fixed("arch".into(), old.arch == to.arch, never);
    fixed("delegate".into(), old.delegate == to.delegate, never);
    for (name, disk) in &to.disks {
        let Some(before) = old.disks.get(name) else {
            continue;
        };
        let path = |field: &str| format!("disks.{name}.{field}");
        let size = from.disks.get(name).and_then(|row| row.size);
        let same_size = disk.size == before.size || (disk.size.is_some() && disk.size == size);
        let another = "belongs to the data on the disk; add a disk with another name";
        fixed(path("source"), disk.source == before.source, another);
        fixed(path("size"), same_size, another);
        fixed(path("storage"), disk.storage == before.storage, another);
    }
    if fields.is_empty() {
        return Ok(());
    }
    Err(Problem::unprocessable(fields))
}

impl Node {
    /// Changes labels, manager and spec. Returns once the host has the new launch file, or after a
    /// while with the operation as the VM's lock.
    pub async fn write(
        self: &Arc<Self>,
        permit: &Permit,
        labels: Option<Labels>,
        change: impl FnOnce(&VmSpec) -> Result<VmSpec, Problem> + Send,
        options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        let vm = permit.vm_id()?;
        let stored = self.row(vm).await?;
        if let Some(expected) = &options.if_match
            && version(expected)? != stored.version
        {
            return Err(StoreError::Stale.into());
        }
        check_manager(&stored.record, &options)?;
        let units = self.units().await?;
        let unit = units.iter().find(|unit| unit.vm == vm);
        let unit = unit.filter(|unit| !unit.vmm.is_down());

        let old = &stored.record;
        let mut row = old.clone();
        if options.release {
            row.manager = None;
        } else {
            row.manager = options.manager.clone().or(row.manager);
            row.labels = labels.unwrap_or(row.labels);
            let spec = change(old.spec())?;
            if spec != *old.spec() {
                validate(&spec).map_err(Problem::unprocessable)?;
                self.redefine(&mut row, spec, unit).await?;
            }
        }
        let redefined = row.definition != old.definition;
        if redefined && options.dry_run {
            let mut ledger = self.state().ledger.clone();
            self.hold_more(&mut ledger, &mut row)?;
        }
        let changed = redefined || (&row.labels, &row.manager) != (&old.labels, &old.manager);
        if options.dry_run || !changed {
            let version = stored.version;
            let object = self
                .view(
                    Versioned {
                        version,
                        record: row,
                    },
                    &units,
                )
                .await?;
            return Ok(Applied { changed, object });
        }
        if let Some(lock) = old.lock.as_ref().filter(|_| redefined) {
            return Err(locked(lock));
        }

        let on_host = redefined && !row.definition.applied;
        let (version, now) = (stored.version, self.deps.clock.now());
        let begun = if on_host {
            let is_down = unit.is_none();
            let define = Define {
                undo: is_down && old.definition.applied,
                drop: if is_down {
                    row.drop.clone()
                } else {
                    Vec::new()
                },
                ..row.definition.since(Some(&old.definition))
            };
            let op = VmOp::Reconfigure { vm, define };
            let before = Some(Before::of(old));
            let node = self.clone();
            let begun = self.begin(vm, Some(version), move |stored| {
                node.hold_more(&mut node.state().ledger, &mut row)?;
                *stored = row;
                Ok(Change { op, before })
            });
            Some(begun.await?)
        } else {
            let write = self.deps.store.write(move |tx| {
                tx.put(&row, Expect::Version(version))?;
                tx.append_event(event(&row, now, EventAction::Updated, "updated"))
            });
            write.await?;
            None
        };
        if let Some(begun) = begun {
            let patience = Duration::from_millis(PATIENCE.0);
            let _ = tokio::time::timeout(patience, begun.done).await;
            if let Some(problem) = self.failure(begun.operation.id).await? {
                return Err(problem);
            }
        }
        self.changed.notify_one();
        let object = self.view(self.row(vm).await?, &self.units().await?).await?;
        Ok(Applied { changed, object })
    }

    /// Takes what the new definition needs from the ledger.
    fn hold_more(&self, ledger: &mut Ledger, row: &mut VmRow) -> Result<(), Problem> {
        let now = self.deps.clock.monotonic();
        let ports = ledger.resize(&row.id, &row.demand(), now);
        row.definition.forwards = addresses(&ports.map_err(no_capacity)?);
        Ok(())
    }

    async fn redefine(
        &self,
        row: &mut VmRow,
        spec: VmSpec,
        unit: Option<&UnitState>,
    ) -> Result<(), Problem> {
        let old = row.definition.clone();
        check_fixed(&old, &spec)?;
        for (name, disk) in &spec.disks {
            if let DiskSource::Image(ImageRef::Name(image)) = &disk.source
                && !old.disks.contains_key(name)
            {
                let message = format!("name the content of {image} by its digest");
                let path = format!("disks.{name}.source");
                return Err(unprocessable(path, code::REQUIRED, message));
            }
        }
        let hardware = !hardware_changes(&old.spec, &spec).is_empty();
        let on_host = hardware || spec.autostart != old.spec.autostart;
        let expires = spec.ttl_seconds != old.spec.ttl_seconds;
        let volumes = self
            .existing_volumes(&spec, &row.project, Some(row.id))
            .await?;
        let mut next = self.define(spec, Some(&old), old.pins.clone(), &volumes)?;
        next.generation = Generation(old.generation.0 + 1);
        next.abi.clone_from(&old.abi);
        next.runtime = old.runtime;
        next.applied = old.applied && !on_host;
        if on_host {
            // One that never reached the host leaves its number free.
            next.launch = Generation(old.launch.0 + u64::from(old.applied));
            next.runtime = self.platform.runtime;
            next.abi = Some(self.check_hardware(row.id, &row.name, &next, old.abi.as_ref())?);
        }

        let known = next.volumes();
        let is_known = |own: &OwnVolume| known.iter().any(|known| known.id == own.id);
        let gone = old.volumes().into_iter().filter(|own| !is_known(own));
        let (of_others, own): (Vec<_>, Vec<_>) = gone.partition(|own| own.keep);
        row.unused.extend(own);
        row.drop.extend(of_others);
        row.drop.retain(|own| !is_known(own));
        row.running = match (unit, row.running.take()) {
            (Some(unit), None) if unit.generation == old.launch => Some(RunningAs {
                generation: old.generation,
                launch: old.launch,
                spec: old.spec,
                disks: old.disks,
            }),
            (Some(_), running) => running,
            (None, _) => None,
        };
        row.definition = next;
        if expires
            && row
                .expires_at()
                .is_some_and(|end| end <= self.deps.clock.now())
        {
            return Err(unprocessable(
                "ttlSeconds",
                code::OUT_OF_RANGE,
                "the VM is older than that",
            ));
        }

        let record = row.signed.peek_unverified()?;
        row.signed = sign(
            self,
            &VmRecord {
                spec_hash: spec_hash(row.spec()),
                ..record
            },
        )?;
        Ok(())
    }
}
