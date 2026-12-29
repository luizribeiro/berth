use std::time::Duration;

use roost_api::{
    ListQuery, MoveVm, NoBody, NoPath, Node, NodeRef, PatchVm, Problem, ProblemCode, ProjectQuery,
    PutQuery, SwitchBackend, UnreachableNode, Vm, VmPath, ops,
};
use roost_caps::BackendId;
use roost_client::{Client, ClientError};
use roost_types::{Arch, Name, NodeId, VmId, VmRef};
use serde::Serialize;

use super::{EFI_WARNING, Which};
use crate::{app::App, output};

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
enum Action {
    Switch,
    Move,
    PortableMove,
}

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum State {
    Ready,
    Blocked,
    Unknown,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Check {
    node: NodeId,
    name: Name,
    backend: BackendId,
    action: Action,
    requires_efi_reset: bool,
    state: State,
    reasons: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    problem: Option<Box<Problem>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    vm: VmId,
    resource_version: String,
    current_node: NodeId,
    current_backend: BackendId,
    checks: Vec<Check>,
    unreachable: Vec<UnreachableNode>,
}

impl Check {
    async fn probe(
        client: &Client,
        report: &Report,
        project: Option<Name>,
        node: &Node,
        backend: &BackendId,
        action: Action,
    ) -> Self {
        let mut check = Self {
            node: node.status.id,
            name: node.metadata.name.clone(),
            backend: backend.clone(),
            action,
            requires_efi_reset: !matches!(action, Action::Move),
            state: State::Unknown,
            reasons: Vec::new(),
            problem: None,
        };
        if let Some(problem) = &node.status.problem {
            check.reasons.push(problem.clone());
        } else if !node.status.online {
            check.reasons.push("the node is offline".into());
        } else {
            match check.dry_run(client, report, project).await {
                Ok((state, reasons)) => {
                    check.state = state;
                    check.reasons = reasons;
                }
                Err(ClientError::Api(problem)) => {
                    // An access denial or a missing response says nothing about compatibility.
                    if matches!(
                        problem.code,
                        ProblemCode::Conflict
                            | ProblemCode::Locked
                            | ProblemCode::Unsupported
                            | ProblemCode::AbiChanged
                            | ProblemCode::Unprocessable
                            | ProblemCode::NoCapacity
                            | ProblemCode::ManagedByOther
                    ) {
                        check.state = State::Blocked;
                    }
                    check.reasons.push(problem.to_string());
                    check.reasons.extend(problem.hint.iter().cloned());
                    check.problem = Some(problem);
                }
                Err(error) => check.reasons.push(error.to_string()),
            }
        }
        check
    }

    async fn dry_run(
        &self,
        client: &Client,
        report: &Report,
        project: Option<Name>,
    ) -> Result<(State, Vec<String>), ClientError> {
        let path = VmPath {
            vm: VmRef::Id(report.vm),
        };
        let switch_backend = self.requires_efi_reset.then(|| SwitchBackend {
            to: self.backend.clone(),
            reset_efi: false,
        });
        if matches!(self.action, Action::Switch) {
            let query = PutQuery {
                project,
                dry_run: true,
                ..Default::default()
            };
            let body = PatchVm {
                switch_backend,
                ..Default::default()
            };
            let writer = client.if_match(&report.resource_version)?;
            let reply = writer.call(&ops::VM_PATCH, path, query, body).await?;
            let vm = reply.object;
            if vm.metadata.id != report.vm.to_string()
                || vm.metadata.resource_version != report.resource_version
                || vm.status.node.id != report.current_node
                || vm.status.lock.is_some()
                || vm
                    .status
                    .abi
                    .is_none_or(|pin| pin.backend != self.backend.as_str())
                || !reply.changed
            {
                return Err(ClientError::Reply(
                    "the node did not confirm the proposed switch".into(),
                ));
            }
            return Ok((State::Ready, Vec::new()));
        }
        let request = MoveVm {
            to: NodeRef::Id(self.node),
            dry_run: true,
            cancel: false,
            switch_backend,
        };
        let reply = client
            .move_vm(path, ProjectQuery { project }, request)
            .await?;
        if reply.from != report.current_node || reply.complete {
            return Err(ClientError::Reply(
                "the node answered a different move".into(),
            ));
        }
        let state = if reply.unavailable {
            State::Unknown
        } else if reply.blockers.is_empty() {
            State::Ready
        } else {
            State::Blocked
        };
        Ok((state, reply.blockers))
    }
}

impl Report {
    fn print(&self, app: &App, vm: &Vm) -> anyhow::Result<()> {
        output::unreachable(&self.unreachable);
        if app.is_json() {
            return output::json(self);
        }
        output::line(format!(
            "VM {} on {} using {}",
            vm.metadata.name, vm.status.node.name, self.current_backend
        ))?;
        for check in &self.checks {
            let action = match check.action {
                Action::Move => "move",
                Action::PortableMove => "portable move",
                Action::Switch => "switch",
            };
            let state = match check.state {
                State::Ready => "ready",
                State::Blocked => "blocked",
                State::Unknown => "unknown",
            };
            output::line(format!(
                "  {}/{}  {action}  {state}",
                check.name, check.backend
            ))?;
            for reason in &check.reasons {
                output::line(format!("    {reason}"))?;
            }
        }
        if self.checks.is_empty() {
            output::line("No other nodes or backends were reported.")?;
        }
        if self
            .checks
            .iter()
            .any(|check| check.requires_efi_reset && check.state == State::Ready)
        {
            output::note(EFI_WARNING);
        }
        Ok(())
    }
}

pub(super) async fn run(app: &App, which: Which) -> anyhow::Result<()> {
    let client = app
        .client()
        .await?
        .within(app.timeout().unwrap_or(Duration::from_secs(30)));
    let vm = which.get(&client).await?;
    let Some(pin) = &vm.status.abi else {
        anyhow::bail!(
            "the VM has no recorded backend. Start and stop it before checking compatibility"
        );
    };
    let nodes = client
        .call(&ops::NODE_LIST, NoPath {}, ListQuery::default(), NoBody)
        .await?;
    let source = nodes
        .items
        .iter()
        .find(|node| node.status.id == vm.status.node.id);
    let arch = vm.spec.arch.or_else(|| source.map(|node| node.status.arch));
    let mut report = Report {
        vm: vm.metadata.id.parse()?,
        resource_version: vm.metadata.resource_version.clone(),
        current_node: vm.status.node.id,
        current_backend: pin.backend.parse()?,
        checks: Vec::new(),
        unreachable: nodes.unreachable,
    };
    for node in &nodes.items {
        if report
            .unreachable
            .iter()
            .any(|missing| missing.id == node.status.id)
        {
            continue;
        }
        let local = node.status.id == report.current_node;
        let mut retry = false;
        if !local {
            let exact = Check::probe(
                &client,
                &report,
                which.project.clone(),
                node,
                &report.current_backend,
                Action::Move,
            )
            .await;
            // Even with the same backend, Macs need a fresh EFI store at the destination.
            retry = exact.state == State::Blocked;
            report.checks.push(exact);
        }
        if node.status.arch != Arch::Aarch64 || arch.is_some_and(|arch| arch != Arch::Aarch64) {
            continue;
        }
        let action = if local {
            Action::Switch
        } else {
            Action::PortableMove
        };
        for offer in &node.status.offers {
            if offer.backend == report.current_backend && !retry {
                continue;
            }
            let check = Check::probe(
                &client,
                &report,
                which.project.clone(),
                node,
                &offer.backend,
                action,
            )
            .await;
            report.checks.push(check);
        }
    }
    // The move endpoint checks the version it reads on the source. It can differ between probes.
    let path = VmPath {
        vm: VmRef::Id(report.vm),
    };
    let after = super::get(&client, path, which.project).await?;
    if after.metadata.id != vm.metadata.id
        || after.metadata.resource_version != report.resource_version
        || after.status.node.id != report.current_node
        || after.status.abi != vm.status.abi
    {
        anyhow::bail!("the VM changed while compatibility was being checked. Run the check again");
    }
    report.print(app, &vm)?;
    if !report.unreachable.is_empty()
        || report
            .checks
            .iter()
            .any(|check| check.state == State::Unknown)
    {
        return Err(crate::exit::failed());
    }
    Ok(())
}
