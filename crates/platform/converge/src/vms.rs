use std::{collections::BTreeMap, time::Duration};

use roost_api::{
    CreateVm, DeleteVmQuery, DesiredPower, ListQuery, Manifest, Metadata, NoBody, NoPath, NoQuery,
    OnRemove, OpState, Operation, PowerQuery, Problem, ProblemCode, ProjectQuery, PutQuery, PutVm,
    RestartPolicy, Vm, VmEntry, VmPath, WhoAmI,
    ops::{VM_CREATE, VM_DELETE, VM_GET, VM_LIST, VM_PUT, VM_RESTART, WHOAMI_GET},
};
use roost_auth::Principal;
use roost_client::{ClientError, patience};
use roost_spec::{Asker, CompleteSpec, Completed, SpecChange, VmPhase, rewrite};
use roost_types::{Millis, Name, VmRef};

use crate::{
    Outcome, failpoint,
    kinds::Reach,
    ledger::{Declared, Made},
    report::{differences, document, problem},
    run::{Run, is_code, left_behind, patiently},
};

/// An operation that a run has to wait for.
struct Begun {
    operation: Operation,
    /// How long it waits at most for the guest to shut down.
    guest: Duration,
}

impl Begun {
    fn stopping(vm: &Vm, operation: Operation) -> Self {
        let guest = vm.spec.stop.graceful_timeout_seconds.unwrap_or_default();
        Self {
            operation,
            guest: Duration::from_secs(guest.into()),
        }
    }
}

fn path(name: &Name) -> VmPath {
    VmPath {
        vm: VmRef::Name(name.clone()),
    }
}

fn completed(vm: &Vm) -> Option<Completed> {
    let spec = CompleteSpec::try_from(vm.spec.clone()).ok()?;
    Some(Completed {
        spec,
        origins: vm.status.origins.clone(),
    })
}

struct Applied {
    outcome: Outcome,
    begun: Option<Begun>,
    /// `None` if a dry run would have made it.
    vm: Option<Metadata>,
}

/// The VM as a node would show it with the entry, as far as that can be told from here.
fn expected(before: &Vm, entry: &VmEntry) -> Vm {
    let mut vm = before.clone();
    vm.metadata.labels.clone_from(&entry.labels);
    let declared = SpecChange::Declared(&entry.spec);
    // Counts only for a hard end, and no manifest can set one.
    let age = Millis(0);
    match completed(before).map(|stored| rewrite(&stored, declared, Asker::Person, &[], age)) {
        Some(Ok(completed)) => {
            vm.spec = completed.spec.into_inner();
            vm.status.origins = completed.origins;
        }
        _ => vm.spec.clone_from(&entry.spec),
    }
    vm
}

/// The paths of what differs. A field that became a choice, or is one no longer, differs even with
/// the same value: only a choice stays when a default changes.
fn changes(before: &Vm, after: &Vm) -> Vec<String> {
    let mut fields = differences(
        &document(&before.metadata.labels, &before.spec),
        &document(&after.metadata.labels, &after.spec),
    );
    let (old, new) = (&before.status.origins, &after.status.origins);
    let one_sided = (old.keys().filter(|path| !new.contains_key(*path)))
        .chain(new.keys().filter(|path| !old.contains_key(*path)));
    fields.extend(one_sided.map(|path| format!("spec.{path}")));
    fields.sort();
    fields.dedup();
    fields
}

impl Run<'_> {
    pub(crate) async fn vms(&mut self, vms: &BTreeMap<Name, VmEntry>) {
        let mut started = Vec::new();
        for (name, entry) in vms {
            let outcome = match self.vm(name, entry).await {
                Ok(Applied { outcome, begun, vm }) => {
                    if let Some(made) = vm {
                        self.note(|ledger| {
                            ledger.identify_vm(&entry.project, name, Made::Yes(made.id))
                        });
                    }
                    started.extend(begun.map(|begun| (self.report.objects.len(), begun)));
                    Ok(outcome)
                }
                Err(error) => {
                    // The node that was asked for the VM of this entry only says so once that VM is
                    // gone or somebody else's. Over a socket it is always that node. Another one
                    // says it because it knows nothing of the request.
                    let is_certain = self.client.context().is_none();
                    if is_certain && is_code(&error, ProblemCode::ExistsUnmanaged) {
                        self.note(|ledger| ledger.identify_vm(&entry.project, name, Made::No));
                    }
                    Err(error)
                }
            };
            self.record_object(format!("vms.{name}"), Some(entry.project.clone()), outcome);
        }
        // Only now, so that the VMs of one manifest start together.
        for (index, begun) in started {
            if let Some(problem) = self.finish(&begun).await {
                self.report.objects[index].outcome = Outcome::Failed(problem);
            }
        }
    }

    /// Why the operation failed, if it did.
    async fn finish(&self, Begun { operation, guest }: &Begun) -> Option<Problem> {
        let limit = patience(self.options.timeout, operation, *guest);
        match self.client.wait(operation, limit).await {
            Err(error) => Some(problem(error)),
            Ok(operation) if operation.state == OpState::Failed => {
                let unknown = format!("{} failed", operation.kind);
                Some(
                    (operation.error)
                        .unwrap_or_else(|| Problem::new(ProblemCode::Internal, unknown)),
                )
            }
            Ok(_) => None,
        }
    }

    /// Replaces the VM that this manager made under the name, wherever it runs. Only a clear
    /// answer that there is none leads to a new one: a node that is down may well have it.
    async fn vm(&mut self, name: &Name, entry: &VmEntry) -> Result<Applied, ClientError> {
        let put = async |dry_run| {
            let query = PutQuery {
                project: Some(entry.project.clone()),
                dry_run,
                ..PutQuery::default()
            };
            patiently(async || {
                (self
                    .client
                    .call(&VM_PUT, path(name), query.clone(), entry.put()))
                .await
            })
            .await
        };
        let mut applied = match put(true).await {
            Err(error) if is_code(&error, ProblemCode::NotFound) => {
                // Or the VM is there, and its new spec names an image or a volume that is not.
                return match self.show(name, &entry.project).await {
                    Err(error) if is_code(&error, ProblemCode::NotFound) => {
                        self.create(name, entry).await
                    }
                    Ok(before) if self.lacks => {
                        let fields = changes(&before, &expected(&before, entry));
                        Ok(Applied {
                            outcome: Outcome::Updated { fields },
                            begun: None,
                            vm: Some(before.metadata),
                        })
                    }
                    found => found.and(Err(error)),
                };
            }
            dry => dry?,
        };
        let mut fields = Vec::new();
        if applied.changed {
            let before = self.show(name, &entry.project).await?;
            fields = changes(&before, &applied.object);
            if !self.options.dry_run {
                applied = put(false).await?;
            }
        }
        let Vm {
            metadata, status, ..
        } = &applied.object;
        // A VM that is stopped gets its new shape when somebody starts it.
        let waits =
            !status.pending_restart.is_empty() && status.desired_power == DesiredPower::Running;
        if waits && fields.is_empty() {
            fields.clone_from(&status.pending_restart);
        }
        let (outcome, begun) = match entry.restart {
            // A creation that failed late leaves such a VM, and nothing about it is different.
            _ if !waits
                && status.phase == VmPhase::Failed
                && status.desired_power == DesiredPower::Running =>
            {
                let detail = match &fields[..] {
                    [] => "the VM failed and does not run".to_owned(),
                    fields => format!(
                        "the VM failed and does not run, also after an update of {}",
                        fields.join(", ")
                    ),
                };
                let problem = Problem::new(ProblemCode::Conflict, detail);
                let hint = format!("see `roost vm show {name}`, and then `roost vm start {name}`");
                (Outcome::Failed(problem.with_hint(hint)), None)
            }
            _ if !waits && fields.is_empty() => (Outcome::Unchanged, None),
            _ if !waits => (Outcome::Updated { fields }, None),
            RestartPolicy::Apply => {
                let query = PowerQuery {
                    project: Some(entry.project.clone()),
                    ..PowerQuery::default()
                };
                let restart = async || {
                    (self
                        .client
                        .call(&VM_RESTART, path(name), query.clone(), NoBody))
                    .await
                };
                let begun = match self.options.dry_run {
                    true => None,
                    false => Some(Begun::stopping(&applied.object, patiently(restart).await?)),
                };
                (Outcome::Restarted { fields }, begun)
            }
            RestartPolicy::Report => (Outcome::RestartRequired { fields }, None),
        };
        Ok(Applied {
            outcome,
            begun,
            vm: Some(metadata.clone()),
        })
    }

    async fn show(&self, name: &Name, project: &Name) -> Result<Vm, ClientError> {
        let query = ProjectQuery {
            project: Some(project.clone()),
        };
        patiently(async || (self.client.call(&VM_GET, path(name), query.clone(), NoBody)).await)
            .await
    }

    async fn create(&mut self, name: &Name, entry: &VmEntry) -> Result<Applied, ClientError> {
        if self.options.dry_run {
            return Ok(Applied {
                outcome: Outcome::Created,
                begun: None,
                vm: None,
            });
        }
        // This can end before the new id is known.
        self.note(|ledger| ledger.identify_vm(&entry.project, name, Made::Maybe));
        let create = CreateVm {
            id: None,
            name: name.clone(),
            project: entry.project.clone(),
            labels: entry.labels.clone(),
            spec: entry.spec.clone(),
            pins: BTreeMap::new(),
        };
        let created = patiently(async || {
            (self
                .client
                .call(&VM_CREATE, NoPath {}, NoQuery {}, create.clone()))
            .await
        });
        let created = match created.await {
            Ok(created) => created,
            Err(error) => {
                if !error.leaves_outcome_open() {
                    self.note(|ledger| ledger.identify_vm(&entry.project, name, Made::No));
                }
                return Err(error);
            }
        };
        failpoint::after_create();
        Ok(Applied {
            outcome: Outcome::Created,
            begun: Some(Begun {
                operation: created.operation,
                guest: Duration::ZERO,
            }),
            vm: Some(created.vm.metadata),
        })
    }

    pub(crate) async fn prune_vms(&mut self, manifest: &Manifest) {
        let Some(ledger) = self.ledger.as_ref().filter(|_| self.options.prune) else {
            return;
        };
        for vm in ledger.removed_vms(manifest) {
            let outcome = self.prune_vm(&vm).await;
            let entry = format!("vms.{}", vm.name);
            let done = !matches!(&outcome, Some(Err(_) | Ok(Outcome::Failed(_))));
            if let Some(outcome) = outcome {
                self.record(entry, Some(vm.project.clone()), outcome);
            }
            if done {
                self.note(|ledger| ledger.forget_vm(&vm));
            }
        }
        self.unknown_vms(manifest).await;
    }

    /// `None` if there is nothing of ours to remove.
    async fn prune_vm(&self, vm: &Declared) -> Option<Result<Outcome, ClientError>> {
        // A VM of this name is another node's, and may be one that this service cannot see.
        if vm.made == Made::No {
            return None;
        }
        let mut looks = 0;
        loop {
            looks += 1;
            let found = match self.show(&vm.name, &vm.project).await {
                Ok(found) => found,
                Err(error) if is_code(&error, ProblemCode::NotFound) => return None,
                Err(error) => return Some(Err(error)),
            };
            let is_managed = self.is_mine(Reach::Node, &found.metadata);
            // Or somebody took it over, or made another one.
            if !is_managed || !vm.can_be(&found.metadata) {
                return None;
            }
            match self.remove_vm(vm, found).await {
                // A VM also changes by itself, for example when its guest is ready.
                Err(error) if is_code(&error, ProblemCode::PreconditionFailed) && looks < 5 => {}
                // Something else may have deleted it in the meantime.
                Err(error) if is_code(&error, ProblemCode::NotFound) => {
                    return Some(Ok(Outcome::Deleted));
                }
                removed => return Some(removed),
            }
        }
    }

    /// Names the VMs that have the tag of this manager, but were not declared here as far as the
    /// ledger knows. It may have been lost, and then nothing tells what the last entry wanted, so a
    /// person has to decide.
    async fn unknown_vms(&mut self, manifest: &Manifest) {
        let list = async || {
            let query = ListQuery::default();
            self.client.call(&VM_LIST, NoPath {}, query, NoBody).await
        };
        let vms = match patiently(list).await {
            Ok(list) => list.items,
            Err(error) => return self.record("vms".into(), None, Err(error)),
        };
        for Vm { metadata, .. } in &vms {
            let Metadata { id, name, .. } = metadata;
            let Some(project) = &metadata.project else {
                continue;
            };
            if !self.is_mine(Reach::Node, metadata) {
                continue;
            }
            let command = format!("roost vm delete {id} --override-manager");
            let outcome = match self.is_left_behind_vm(metadata, &vms).await {
                Ok(true) => Ok(left_behind(&command)),
                Ok(false) => {
                    let entry = manifest.vms.get(name);
                    let declared = entry.is_some_and(|entry| entry.project == *project);
                    let is_known = |ledger: &crate::ledger::Ledger| ledger.has_vm(metadata);
                    if declared || self.ledger.as_ref().is_some_and(is_known) {
                        continue;
                    }
                    let detail = "it was not declared here, as far as this machine remembers";
                    let hint = format!("remove it with `{command}` if nobody needs it");
                    let problem = Problem::new(ProblemCode::Conflict, detail);
                    Ok(Outcome::Kept(problem.with_hint(hint)))
                }
                Err(error) => Err(error),
            };
            self.record(format!("vms.{name}"), Some(project.clone()), outcome);
        }
    }

    /// Whether the VM is in an earlier project of the same name. Nobody has to ask as long as there
    /// is no other VM that its name could mean.
    async fn is_left_behind_vm(&self, vm: &Metadata, all: &[Vm]) -> Result<bool, ClientError> {
        let (name, Some(project)) = (&vm.name, &vm.project) else {
            return Ok(false);
        };
        let mut others = all.iter().map(|other| &other.metadata);
        let is_alone = !others.any(|other| {
            (&other.name, &other.project) == (name, &vm.project)
                && other.project_id != vm.project_id
        });
        if is_alone {
            return Ok(false);
        }
        match self.show(name, project).await {
            Ok(meant) => Ok(meant.metadata.project_id != vm.project_id),
            Err(error) if is_code(&error, ProblemCode::NotFound) => Ok(true),
            Err(error) => Err(error),
        }
    }

    /// Whether the node knows the caller as the service that applies the node's own manifest.
    async fn is_service(&self) -> Result<bool, ClientError> {
        let ask = async || (self.client.call(&WHOAMI_GET, NoPath {}, NoQuery {}, NoBody)).await;
        let WhoAmI { principal, node } = patiently(ask).await?;
        let service = Principal::Service {
            name: self.manager.clone(),
            node,
        };
        Ok(principal == service)
    }

    /// Only this very VM as it was found: by now the name can mean another one.
    async fn remove_vm(&self, vm: &Declared, found: Vm) -> Result<Outcome, ClientError> {
        if vm.on_remove == OnRemove::Release {
            return self.release(vm, &found).await.map(|()| Outcome::Released);
        }
        if self.options.dry_run {
            return self.would_delete(vm, &found).await;
        }
        let query = DeleteVmQuery {
            project: Some(vm.project.clone()),
            keep_volumes: vm.on_remove == OnRemove::KeepData,
            ..DeleteVmQuery::default()
        };
        let client = self.client.if_match(&found.metadata.resource_version)?;
        let delete =
            async || (client.call(&VM_DELETE, path(&vm.name), query.clone(), NoBody)).await;
        let begun = Begun::stopping(&found, patiently(delete).await?);
        Ok(match self.finish(&begun).await {
            Some(problem) => Outcome::Failed(problem),
            None => Outcome::Deleted,
        })
    }

    async fn release(&self, vm: &Declared, found: &Vm) -> Result<(), ClientError> {
        let query = PutQuery {
            project: Some(vm.project.clone()),
            dry_run: self.options.dry_run,
            release: true,
            ..PutQuery::default()
        };
        let client = self.client.replacing(&found.metadata)?;
        let body = PutVm {
            labels: found.metadata.labels.clone(),
            spec: found.spec.clone(),
        };
        let release =
            async || (client.call(&VM_PUT, path(&vm.name), query.clone(), body.clone())).await;
        patiently(release).await.map(drop)
    }

    /// For the node's own manifest, to remove the entry of a VM is enough to delete it, unless
    /// somebody asked for its protection.
    async fn would_delete(&self, vm: &Declared, found: &Vm) -> Result<Outcome, ClientError> {
        let is_service = self.is_service().await?;
        if is_service {
            // This may be another manifest. The node lets its service release and delete what the
            // manifest of the node does not name, and of the two only this one has a dry run.
            self.release(vm, found).await?;
        }
        let protected = completed(found).filter(|vm| vm.spec.protected());
        if protected.is_some_and(|vm| vm.is_protected_by_choice() || !is_service) {
            let detail = "the VM is protected from being deleted";
            let problem = Problem::new(ProblemCode::Conflict, detail);
            let hint = "apply its entry with protected = false first, and remove it then";
            return Ok(Outcome::Failed(problem.with_hint(hint)));
        }
        Ok(Outcome::Deleted)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use roost_spec::resolve;
    use serde_json::{Value, json};

    use super::*;

    fn shown(spec: &Value) -> Vm {
        let id = "00000000000000000000000000000000";
        let completed = resolve(
            &serde_json::from_value(spec.clone()).unwrap(),
            Asker::Manager,
            &[],
        )
        .unwrap();
        serde_json::from_value(json!({
            "kind": "vm",
            "metadata": {
                "id": id, "name": "web", "project": "default", "labels": {}, "generation": 1,
                "resourceVersion": "1", "managedBy": null, "createdAt": 0, "owner": null,
            },
            "spec": completed.spec,
            "status": {
                "phase": "running", "desiredPower": "running",
                "node": { "id": roost_types::NodeId::new([1; 16]), "name": "attic" },
                "observedGeneration": 1, "incarnation": null, "lastStop": null,
                "agent": roost_api::AgentStatus::default(), "forwards": [], "pendingRestart": [],
                "expiresAt": null, "lock": null, "conditions": [], "missing": [],
                "userDataDigest": null, "abi": null, "origins": completed.origins,
            },
        }))
        .unwrap()
    }

    /// What an entry with the spec would change about a VM that was made from `{}`.
    fn declared(spec: &Value) -> Vec<String> {
        let entry: VmEntry = serde_json::from_value(json!({ "spec": spec })).unwrap();
        let before = shown(&json!({}));
        changes(&before, &expected(&before, &entry))
    }

    #[test]
    fn what_an_entry_leaves_out_is_no_change_and_what_it_says_is_one() {
        assert_eq!(declared(&json!({})), [""; 0]);
        let same = json!({ "cpu": { "vcpus": 2 } });
        assert_eq!(declared(&same), ["spec.cpu.vcpus"]);
        let other = json!({ "cpu": { "vcpus": 4 }, "stop": { "gracefulTimeoutSeconds": 90 } });
        let paths = ["spec.cpu.vcpus", "spec.stop.gracefulTimeoutSeconds"];
        assert_eq!(declared(&other), paths);
    }

    /// Neither the file nor the VM has to say that it stays.
    #[test]
    fn an_update_changes_no_vm_that_was_declared_before() {
        let old = |spec: Value, on_expire_from: Value| {
            let mut vm = serde_json::to_value(shown(&spec)).unwrap();
            // How a node with an older version shows it.
            vm["spec"]["persistent"] = Value::Null;
            vm["spec"]["onExpire"] = "stop".into();
            let origins = vm["status"]["origins"].as_object_mut().unwrap();
            origins.remove("persistent");
            origins.insert("onExpire".into(), on_expire_from);
            serde_json::from_value::<Vm>(vm).unwrap()
        };
        for spec in [json!({}), json!({ "ttlSeconds": 7200 })] {
            let entry: VmEntry = serde_json::from_value(json!({ "spec": spec })).unwrap();
            let from = json!({ "from": "builtIn" });
            for before in [shown(&spec), old(spec, from)] {
                assert_eq!(changes(&before, &expected(&before, &entry)), [""; 0]);
            }
        }
        // Somebody has given it an end by hand.
        let entry: VmEntry = serde_json::from_value(json!({ "spec": {} })).unwrap();
        let stops = shown(&json!({ "ttlSeconds": 7200 }));
        let after = expected(&stops, &entry);
        assert_eq!(
            changes(&stops, &after),
            ["spec.onExpire", "spec.ttlSeconds"]
        );
    }
}
