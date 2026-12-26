//! Finds out what the names in a grant mean. The answer is kept with the grant, so that somebody who
//! may make VMs or images cannot change later what an old grant is about.

use std::{collections::BTreeMap, time::Duration};

use berth_api::{Problem, ProblemCode};
use berth_auth::{GrantEntry, GrantSpec, PolicyKind, Principal};
use berth_fleet_core::Roster;
use berth_service::{UNKNOWN_IMAGE, own_record};
use berth_types::{Name, NodeId, Sha256, UniqueName, VmId, VmRef};
use futures_util::{StreamExt as _, stream};
use tokio::time::{Instant, timeout_at};

use crate::{Access, invalid};

#[derive(Default)]
pub struct Meaning {
    pub bound: BTreeMap<VmId, NodeId>,
    pub images: BTreeMap<Name, Sha256>,
    pub projects: BTreeMap<VmId, Name>,
    /// Something in the grant does not exist. Only for those who may use what does exist: to
    /// everybody else that looks the same.
    pub missing: Option<Problem>,
}

/// How long the nodes may take to say where all the VMs are.
const PATIENCE: Duration = Duration::from_secs(5);
/// VMs that are looked for at once.
const AT_ONCE: usize = 32;

fn missing(what: String) -> Problem {
    invalid(format!("there is no {what}"))
}

/// Whether nobody can say at the moment what the name means.
fn is_out_of_reach(problem: &Problem) -> bool {
    matches!(
        problem.code,
        ProblemCode::Unreachable | ProblemCode::HostUnreachable
    )
}

impl Access {
    async fn find_until(
        &self,
        until: Instant,
        roster: &Roster,
        vm: VmRef,
        project: &Name,
    ) -> (VmRef, Result<(VmId, NodeId, UniqueName), Problem>) {
        let found = timeout_at(until, self.find_vm(roster, &vm, project)).await;
        let found = found.unwrap_or_else(|_| {
            let detail = format!("nobody said in time where the VM {vm} is");
            Err(Problem::new(ProblemCode::Unreachable, detail))
        });
        (vm, found)
    }

    pub async fn resolve(
        &self,
        roster: &Roster,
        by: &Principal,
        spec: &GrantSpec,
        before: Option<&GrantEntry>,
    ) -> Result<Meaning, Problem> {
        let same = before.filter(|before| before.entry.spec == *spec);
        let mut meaning = Meaning::default();
        let until = Instant::now() + PATIENCE;
        let found = stream::iter(spec.bind.clone());
        let found = found.map(|vm| self.find_until(until, roster, vm, &spec.project));
        let found: Vec<_> = found.buffered(AT_ONCE).collect().await;
        for (vm, found) in found {
            match (found, &vm, same) {
                (Ok((id, node, project)), ..) => {
                    meaning.bound.insert(id, node);
                    // Rights on a project say nothing about what an earlier one left behind.
                    if roster.policy().has(PolicyKind::Project, &project) {
                        meaning.projects.insert(id, project.name);
                    }
                }
                // The same words mean what they meant, until somebody can look again.
                (Err(problem), _, Some(same)) if is_out_of_reach(&problem) => {
                    return Ok(Meaning {
                        bound: same.resolved.bound.clone(),
                        images: same.resolved.images.clone(),
                        ..Meaning::default()
                    });
                }
                (Err(problem), VmRef::Id(id), _) if problem.code == ProblemCode::NotFound => {
                    meaning.bound.insert(*id, self.deps.node.id);
                    meaning.missing = Some(missing(format!("VM {vm}")));
                }
                (Err(problem), ..) if problem.code == ProblemCode::NotFound => {
                    let problem = missing(format!("VM {vm} in the project {}", spec.project));
                    return Err(problem.with_hint("a VM of another project needs its id here"));
                }
                (Err(problem), ..) => return Err(problem),
            }
        }
        self.find_images(by, spec, &mut meaning).await?;
        Ok(meaning)
    }

    async fn find_vm(
        &self,
        roster: &Roster,
        vm: &VmRef,
        project: &Name,
    ) -> Result<(VmId, NodeId, UniqueName), Problem> {
        let late = &self.deps.late;
        let here = late.vms()?.target(vm, project).await;
        match here {
            Ok(target) => match (target.vm, target.node, target.its_project()) {
                (Some(id), Some(node), Some(project)) => return Ok((id, node, project)),
                _ => return Err(crate::internal("a VM without a project")),
            },
            Err(problem) if problem.code == ProblemCode::NotFound => {}
            Err(problem) => return Err(problem),
        }
        let signed = late.fleet()?.locate(vm, project).await?;
        let record = own_record(roster, &signed)?;
        Ok((record.vm, record.node, record.project))
    }

    async fn find_images(
        &self,
        by: &Principal,
        spec: &GrantSpec,
        meaning: &mut Meaning,
    ) -> Result<(), Problem> {
        let names = &spec.ceilings.images;
        if names.is_empty() {
            return Ok(());
        }
        let images = self.deps.late.storage()?.images(by).await?;
        let known: BTreeMap<_, _> = (images.into_iter())
            .map(|image| (image.metadata.name, image.spec.sha256))
            .collect();
        for name in names {
            let digest = known.get(name).copied().unwrap_or_else(|| {
                meaning.missing = Some(missing(format!("image {name} on the home node")));
                UNKNOWN_IMAGE
            });
            meaning.images.insert(name.clone(), digest);
        }
        Ok(())
    }
}
