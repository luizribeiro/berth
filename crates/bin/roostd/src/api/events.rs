use std::{collections::BTreeMap, pin::pin, time::Duration};

use bytes::Bytes;
use roost_api::{Event, EventAction, EventQuery, Kind, NoPath, Problem, collection, ops};
use roost_auth::{ObjectRef, PolicyKind, Privilege, Target, TargetKind};
use roost_types::{Name, UniqueName, VmId, VolumeRef};
use tokio::{sync::mpsc, time::Interval};

use super::{
    call::Call,
    remote::RECHECK,
    reply::{BoxError, Reply, streamed},
    routes::Routes,
};

pub fn add(routes: &mut Routes) {
    routes.add_raw(&ops::EVENT_WATCH, watch);
}

/// Checks of the caller after which an idle stream sends an empty line, so that both ends notice
/// when the other one is gone.
const QUIET: u32 = 3;

struct Watch {
    call: Call,
    project: Option<Name>,
    events: mpsc::Receiver<Event>,
    /// Whose VMs they are, which never changes. After a VM is gone nobody else knows it.
    vms: BTreeMap<VmId, Target>,
    checks: Interval,
    quiet: u32,
}

async fn watch(call: Call, _: NoPath, query: EventQuery) -> Result<Reply, Problem> {
    call.audit_list().await?;
    let project = query.project.clone();
    let vms = call.deps().late.vms()?;
    let events = vms.events(call.principal()?, query).await?;
    let watch = Watch {
        project,
        events,
        vms: vms.targets().await?,
        call,
        checks: tokio::time::interval(RECHECK),
        quiet: 0,
    };
    let lines = futures_util::stream::unfold(watch, |mut watch| async {
        let line = watch.next().await?;
        Some((Ok::<_, BoxError>(line), watch))
    });
    Ok(streamed("application/x-ndjson", lines))
}

impl Watch {
    async fn next(&mut self) -> Option<Bytes> {
        let late = self.call.deps().late.clone();
        let mut left = pin!(late.left());
        loop {
            tokio::select! {
                () = &mut left => return None,
                event = self.events.recv() => {
                    let event = event?;
                    if !self.shows(&event).await {
                        continue;
                    }
                    self.quiet = 0;
                    let mut line = serde_json::to_vec(&event).ok()?;
                    line.push(b'\n');
                    return Some(line.into());
                }
                _ = self.checks.tick() => {
                    if !self.call.is_live().await {
                        return None;
                    }
                    self.quiet += 1;
                    if self.quiet > QUIET {
                        self.quiet = 0;
                        return Some(Bytes::from_static(b"\n"));
                    }
                }
            }
        }
    }

    async fn shows(&mut self, event: &Event) -> bool {
        if self.project.is_some() && self.project != event.project {
            return false;
        }
        match self.about(event).await {
            Some((privilege, target)) => self.call.has(privilege, &target),
            None => false,
        }
    }

    /// What somebody needs to hear about the event. `None` for what nobody can judge.
    async fn about(&mut self, event: &Event) -> Option<(Privilege, Target)> {
        let me = self.call.me();
        let policy = |kind| {
            let name = event.name.clone()?;
            Some(ObjectRef::Policy { kind, name })
        };
        let project = || {
            let (name, id) = (event.project.clone()?, event.project_id?);
            Some(UniqueName { name, id })
        };
        Some(match event.kind {
            Kind::Vm => {
                let id: VmId = event.id.parse().ok()?;
                if !self.vms.contains_key(&id) {
                    let vms = self.call.deps().late.vms().ok()?;
                    self.vms.extend(vms.targets().await.unwrap_or_default());
                }
                let known = if event.action == EventAction::Deleted {
                    self.vms.remove(&id)
                } else {
                    self.vms.get(&id).cloned()
                };
                // It was gone before the watch began.
                let target = match known {
                    Some(target) => target,
                    None => {
                        let project = project()?;
                        Target::new_vm(project.name, me).made_in(project.id)
                    }
                };
                (Privilege::VmRead, target)
            }
            Kind::Image => (Privilege::ImageRead, Target::image(event.name.clone()?, me)),
            Kind::Volume => {
                let volume = VolumeRef::Name(event.name.clone()?);
                let target = Target::volume(volume, me, project()?);
                (Privilege::VolumeRead, target)
            }
            Kind::StoragePool => {
                let nodes = self.call.deps().late.fleet().ok()?.node_facts();
                let target = Target::storage(event.name.clone()?, me, &nodes);
                (Privilege::StorageRead, target)
            }
            Kind::Node | Kind::NodeSettings => {
                let nodes = self.call.deps().late.fleet().ok()?.node_facts();
                let node = event.id.parse().unwrap_or(me);
                (Privilege::NodeRead, Target::node(node, &nodes))
            }
            Kind::Project => {
                let project = project()?;
                let target = Target::project(project.name).made_in(project.id);
                (Privilege::ProjectRead, target)
            }
            Kind::Grant => {
                let name = event.name.clone()?;
                let target = match project() {
                    Some(project) => Target::grant(name, project.name).made_in(project.id),
                    None => Target::missing_grant(Some(name)),
                };
                (Privilege::GrantRead, target)
            }
            Kind::Token => (Privilege::KeyRead, Target::key(policy(PolicyKind::Token)?)),
            Kind::Device => (Privilege::KeyRead, Target::key(policy(PolicyKind::Device)?)),
            Kind::Relay => (Privilege::RelayRead, Target::relay(event.name.clone()?)),
            Kind::FleetSettings => (Privilege::FleetRead, Target::fleet_settings()),
            Kind::Invite => (Privilege::FleetModify, Target::fleet()),
            kind => {
                let get = collection(kind)?.get;
                let target = match get.target {
                    TargetKind::Access => Target::access(None),
                    TargetKind::Fleet => Target::fleet(),
                    _ => return None,
                };
                (get.privilege?, target)
            }
        })
    }
}

const _: () = assert!(RECHECK.as_secs() * (QUIET as u64) <= Duration::from_secs(15).as_secs());
