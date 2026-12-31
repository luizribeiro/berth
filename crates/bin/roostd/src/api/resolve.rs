//! Finds what a request is about, and the node that has to answer.

use std::collections::BTreeSet;

use roost_api::{
    NodePath, OpScope, OperationPath, OperationQuery, Problem, ProblemCode, PutVm, SettingsQuery,
    VmPath,
    ops::{NODE_SETTINGS_GET, NODE_SETTINGS_PUT, OPERATION_GET, SETTINGS_SHOW, VM_PUT},
};
use roost_auth::{
    NodeCeiling, NodeRef, Permit, PolicyKind, Privilege, ScopePath, Signed, Target, grant_of,
};
use roost_fleet_core::{VmRecord, unsuitable};
use roost_service::{any_image, own_record};
use roost_spec::{ImageRef, PlacementTarget};
use roost_types::{InviteId, Name, NodeId, OperationId, VmRef, VolumeRef};

use super::{
    call::Call,
    routes::{invalid, parse},
};

/// Where a request runs.
pub enum Place {
    /// With what its path is about, if finding the place meant finding that.
    Here(Option<Box<Target>>),
    Node(NodeId),
}

impl Call {
    fn query_value(&self, name: &str) -> Result<Option<String>, Problem> {
        let query = self.parts.uri.query().unwrap_or_default();
        let pairs: Vec<(String, String)> = serde_urlencoded::from_str(query).map_err(invalid)?;
        let mut values = pairs.into_iter().filter(|(key, _)| key == name);
        Ok(values.next().map(|(_, value)| value))
    }

    pub fn project(&self) -> Result<Name, Problem> {
        let project = self.query_value("project")?;
        let project = project.map(|name| name.parse().map_err(invalid));
        Ok(project.transpose()?.unwrap_or_else(Name::default_project))
    }

    /// What each live grant of a guest says about nodes. `None` for everybody who is not a guest.
    fn node_ceilings(&self) -> Result<Option<Vec<NodeCeiling>>, Problem> {
        let Some(who) = self.guest()? else {
            return Ok(None);
        };
        let roster = self.roster()?;
        let context = self.context(&roster);
        let grants = roster.policy().grants.keys();
        let live = grants.filter_map(|name| grant_of(&context, who, Some(name)).ok());
        let ceilings = live.map(|(_, grant)| grant.entry.spec.ceilings.nodes.clone());
        Ok(Some(ceilings.collect()))
    }

    /// Whether the caller is a guest with a grant.
    pub(super) fn has_grant(&self) -> Result<bool, Problem> {
        let grants = self.node_ceilings()?;
        Ok(grants.is_some_and(|grants| !grants.is_empty()))
    }

    /// The nodes on which a guest may make VMs, and which it may therefore hear of. `None` for
    /// everybody who is not a guest.
    pub fn guest_reach(&self) -> Result<Option<BTreeSet<NodeId>>, Problem> {
        let (Some(who), Some(ceilings)) = (self.guest()?, self.node_ceilings()?) else {
            return Ok(None);
        };
        let nodes = self.deps().late.fleet()?.node_facts();
        let within = nodes.values().filter(|node| {
            ceilings.iter().any(|ceiling| match ceiling {
                NodeCeiling::Any => true,
                NodeCeiling::Host => node.id == who.node,
                NodeCeiling::Named(names) => names.contains(&node.name),
            })
        });
        Ok(Some(within.map(|node| node.id).collect()))
    }

    /// Whether no other node can have anything for the caller: this one is the whole fleet, or the
    /// caller is a guest without a grant, which has no rights over any VM.
    pub fn asks_no_others(&self) -> Result<bool, Problem> {
        let is_alone = self.roster()?.facts().len() == 1;
        let grants = self.node_ceilings()?;
        Ok(is_alone || grants.is_some_and(|grants| grants.is_empty()))
    }

    /// The operation table says what decides about the node.
    pub(super) async fn place(&self) -> Result<Place, Problem> {
        let me = self.me();
        let at = |node: NodeId, target: Option<Target>| {
            if node == me {
                Place::Here(target.map(Box::new))
            } else {
                Place::Node(node)
            }
        };
        match self.spec.scope {
            OpScope::Home => Ok(at(self.roster()?.home(), None)),
            OpScope::Host if self.spec.id == OPERATION_GET.spec.id => {
                let path: OperationPath = self.path()?;
                let query: OperationQuery = self.query()?;
                let node = match query.node {
                    Some(node) => self.operation_node(&node, path.operation).await?,
                    None => me,
                };
                Ok(at(node, None))
            }
            OpScope::Host if self.spec.id == SETTINGS_SHOW.spec.id => {
                let query: SettingsQuery = self.query()?;
                let Some(node) = query.node else {
                    return Ok(at(me, None));
                };
                let target = self.node_with_settings(&node).await?;
                Ok(at(target.node.unwrap_or(me), Some(target)))
            }
            OpScope::Host if self.params.contains_key("backup") => {
                Ok(at(self.backup_node().await?, None))
            }
            OpScope::Host if self.params.contains_key("vm") => {
                let path: VmPath = self.path()?;
                let target = self.vm_anywhere(&path.vm, self.project()?).await?;
                let node = target.node.unwrap_or(me);
                if node != me {
                    self.screen(&target).await?;
                }
                Ok(at(node, Some(target)))
            }
            OpScope::Host => {
                let path: NodePath = self.path()?;
                let target = self.node(&path.node).await?;
                self.screen(&target).await?;
                Ok(at(target.node.unwrap_or(me), Some(target)))
            }
            OpScope::Local | OpScope::Place | OpScope::Fanout => Ok(Place::Here(None)),
        }
    }

    /// What [`Self::place`] found.
    pub fn found(&self) -> Result<&Target, Problem> {
        self.found
            .as_ref()
            .ok_or_else(|| Problem::new(ProblemCode::Internal, "nobody looked for the target"))
    }

    /// Only a caller who may do this to `instead` learns why it cannot be done. Everybody else gets
    /// the answer that an object of somebody else gives.
    pub async fn hide(&self, problem: Problem, instead: &Target) -> Problem {
        let about_the_object = matches!(
            problem.code,
            ProblemCode::NotFound
                | ProblemCode::ClaimedTwice
                | ProblemCode::ExistsUnmanaged
                | ProblemCode::HostUnreachable
                | ProblemCode::Unreachable
        );
        if !about_the_object {
            return problem;
        }
        match self.screen(instead).await {
            Ok(()) => problem,
            Err(denied) => denied,
        }
    }

    fn missing_vm(&self, vm: &VmRef, project: &Name) -> Target {
        match vm {
            VmRef::Id(id) => Target::missing_vm(*id, self.me()),
            VmRef::Name(_) => Target::new_vm(project.clone(), self.me()),
        }
    }

    /// The caller cannot know which of two VMs of one name this node has. That is as true for a look:
    /// it is how `roost` learns where to log in, and what to copy.
    async fn check_name(&self, vm: &VmRef, project: &Name) -> Result<(), Problem> {
        if matches!(vm, VmRef::Id(_)) || self.asks_no_others()? {
            return Ok(());
        }
        let fleet = self.deps().late.fleet()?;
        fleet.check_alone(vm, project, self.principal()?).await
    }

    /// A VM of any node. A request that another node passed on is about this one, because that node
    /// has looked already.
    async fn vm_anywhere(&self, vm: &VmRef, project: Name) -> Result<Target, Problem> {
        let here = self.deps().late.vms()?.target(vm, &project).await;
        let passed_on = self.caller()?.via.is_some();
        let problem = match here {
            Ok(target) => {
                if !passed_on && self.screen(&target).await.is_ok() {
                    self.check_name(vm, &project).await?;
                }
                return Ok(target);
            }
            Err(problem) => problem,
        };
        if problem.code != ProblemCode::NotFound || passed_on || self.asks_no_others()? {
            return Err(self.hide(problem, &self.missing_vm(vm, &project)).await);
        }
        let manager = match self.spec.id == VM_PUT.spec.id {
            true => self.manager()?,
            false => None,
        };
        let elsewhere = match (vm, manager) {
            (VmRef::Name(name), Some(manager)) => {
                let placement = self.deps().late.placement()?;
                match placement.managed(&manager, &project, name).await {
                    Ok(node) if node == self.me() => Err(problem),
                    Ok(node) => Ok(Target::new_vm(project.clone(), node)),
                    Err(problem) if problem.code == ProblemCode::ExistsUnmanaged => {
                        self.made_elsewhere(vm, &project, problem).await
                    }
                    Err(problem) => Err(problem),
                }
            }
            _ => match self.deps().late.fleet()?.locate(vm, &project).await {
                Ok(signed) => self.record(&signed).map(|record| target_of(&record)),
                Err(problem) => Err(problem),
            },
        };
        match elsewhere {
            Ok(target) => Ok(target),
            Err(problem) => Err(self.hide(problem, &self.missing_vm(vm, &project)).await),
        }
    }

    /// A VM that this node knows no manager of. Its manager may have asked another node for it, and
    /// then the node that has it decides.
    ///
    /// Managers of different people and nodes have the same name, and that node knows no more than the
    /// name. So the spec has to say that it means the VM there, or one manifest would take over the VM
    /// of another one.
    async fn made_elsewhere(
        &self,
        vm: &VmRef,
        project: &Name,
        unmanaged: Problem,
    ) -> Result<Target, Problem> {
        let put: PutVm = parse(&self.body)?;
        let signed = self.deps().late.fleet()?.locate(vm, project).await?;
        let target = target_of(&self.record(&signed)?);
        let roster = self.roster()?;
        let Some(node) = target.node.and_then(|node| roster.node(&node)) else {
            return Err(unmanaged);
        };
        let placement = &put.spec.placement;
        let is_named = placement.target == PlacementTarget::Node(node.name.clone());
        if is_named && unsuitable(placement, node).is_empty() {
            return Ok(target);
        }
        let name = &node.name;
        let hint = format!("if you mean that VM, name its node: `placement.target.node` is {name}");
        Err(unmanaged.with_hint(hint))
    }

    pub fn record(&self, signed: &Signed<VmRecord>) -> Result<VmRecord, Problem> {
        own_record(&*self.roster()?, signed)
    }

    /// The signed record of a VM, from the node that has it.
    pub async fn locate(
        &self,
        vm: &VmRef,
        project: Option<Name>,
    ) -> Result<(Target, Signed<VmRecord>), Problem> {
        let project = project.unwrap_or_else(Name::default_project);
        let late = &self.deps().late;
        let here = late.vms()?.target(vm, &project).await;
        let found = match here {
            Ok(target) => {
                self.screen(&target).await?;
                self.check_name(vm, &project).await?;
                let records = late.vms()?.records().await?;
                let own = records.into_iter().find(|signed| {
                    (self.record(signed)).is_ok_and(|record| Some(record.vm) == target.vm)
                });
                own.map(|signed| (target, signed))
                    .ok_or_else(|| Problem::new(ProblemCode::NotFound, "the VM is being created"))
            }
            Err(problem) if problem.code == ProblemCode::NotFound && !self.asks_no_others()? => {
                match late.fleet()?.locate(vm, &project).await {
                    Ok(signed) => (self.record(&signed)).map(|record| (target_of(&record), signed)),
                    Err(problem) => Err(problem),
                }
            }
            Err(problem) => Err(problem),
        };
        match found {
            Ok(found) => Ok(found),
            Err(problem) => Err(self.hide(problem, &self.missing_vm(vm, &project)).await),
        }
    }

    pub async fn operation(&self, id: OperationId) -> Result<Target, Problem> {
        match self.deps().late.vms()?.operation_target(id).await {
            Ok(target) => Ok(target),
            Err(problem) => Err(self.hide(problem, &self.missing_operation(id)).await),
        }
    }

    /// Nobody knows which project it would be in, so only rights on everything cover it.
    fn missing_operation(&self, id: OperationId) -> Target {
        let nobody = roost_types::VmId::new(roost_types::UnixMillis(0), [0; 10]);
        Target::operation(id, Target::missing_vm(nobody, self.me()))
    }

    /// The id of a node comes with an operation. A name tells whoever may not read nodes nothing.
    async fn operation_node(&self, node: &NodeRef, id: OperationId) -> Result<NodeId, Problem> {
        let nodes = self.deps().late.fleet()?.node_facts();
        let found = match node {
            // It is in no roster after the fleet has removed it, and goes on with what it has.
            NodeRef::Id(id) if *id == self.me() => return Ok(*id),
            NodeRef::Id(id) => nodes.get(id),
            NodeRef::Name(name) => (nodes.values())
                .find(|facts| facts.name == *name)
                .filter(|facts| self.has(Privilege::NodeRead, &Target::node(facts.id, &nodes))),
        };
        match found {
            Some(facts) => Ok(facts.id),
            None => {
                let problem = Problem::new(ProblemCode::NotFound, "there is no such node");
                Err(self.hide(problem, &self.missing_operation(id)).await)
            }
        }
    }

    /// Whoever may not read the node hears the same about one that does not exist.
    async fn node_with_settings(&self, node: &NodeRef) -> Result<Target, Problem> {
        let nodes = self.deps().late.fleet()?.node_facts();
        let known = nodes.values().find(|facts| match node {
            NodeRef::Id(id) => facts.id == *id,
            NodeRef::Name(name) => facts.name == *name,
        });
        let nobody = NodeId::new([0; 16]);
        let target = Target::node(known.map_or(nobody, |facts| facts.id), &nodes);
        if !self.has(Privilege::NodeRead, &target) {
            self.permit_to_see_settings(&target).await?;
        }
        if known.is_none() {
            let detail = "there is no such node";
            return Err(Problem::new(ProblemCode::NotFound, detail));
        }
        Ok(target)
    }

    /// Whoever hears what counts on a node sees its settings.
    pub async fn permit_to_see_settings(&self, node: &Target) -> Result<Permit, Problem> {
        let look = NODE_SETTINGS_GET.spec;
        self.permit_for(look, node, &()).await
    }

    /// Only an operation that writes has to know the manager, and finding out takes a list.
    fn needs_manager(&self) -> bool {
        self.spec.guards_manager()
    }

    pub async fn node_and_manager(&self, node: &NodeRef) -> Result<Target, Problem> {
        let fleet = self.deps().late.fleet()?;
        let mut target = fleet.node_target(node).await?;
        if self.spec.id == NODE_SETTINGS_PUT.spec.id {
            // Only the node itself knows, and decides.
            if target.node == Some(self.me()) {
                target.managed_by = fleet.settings_manager().await?;
            }
        } else if target.managed_by.is_none() {
            let nodes = fleet.nodes(self.principal()?, false).await?;
            let known = nodes.into_iter();
            let mut known = known.filter(|known| Some(known.status.id) == target.node);
            target.managed_by = known.next().and_then(|node| node.metadata.managed_by);
        }
        Ok(target)
    }

    pub async fn relay_and_manager(&self, relay: &Name) -> Result<Target, Problem> {
        let fleet = self.deps().late.fleet()?;
        let mut target = fleet.relay_target(relay).await?;
        if target.managed_by.is_none() {
            let relays = fleet.relays(self.principal()?).await?;
            let mut known = relays
                .into_iter()
                .filter(|known| known.metadata.name == *relay);
            target.managed_by = known.next().and_then(|relay| relay.metadata.managed_by);
        }
        Ok(target)
    }

    pub async fn node(&self, node: &NodeRef) -> Result<Target, Problem> {
        let fleet = self.deps().late.fleet()?;
        let target = if self.needs_manager() {
            self.node_and_manager(node).await
        } else {
            fleet.node_target(node).await
        };
        match target {
            Ok(target) => Ok(target),
            // Rights on a pool or on one node say nothing about a node that does not exist.
            Err(problem) => {
                let nobody = NodeId::new([0; 16]);
                let missing = Target::node(nobody, &fleet.node_facts());
                Err(self.hide(problem, &missing).await)
            }
        }
    }

    pub async fn image(&self, image: &ImageRef) -> Result<Target, Problem> {
        match self.deps().late.storage()?.image_target(image).await {
            Ok(target) => Ok(target),
            Err(problem) => {
                let missing = match image {
                    ImageRef::Name(name) => Target::image(name.clone(), self.me()),
                    ImageRef::Digest(_) => any_image(self.me()),
                };
                Err(self.hide(problem, &missing).await)
            }
        }
    }

    pub async fn volume(
        &self,
        volume: &VolumeRef,
        project: Option<Name>,
    ) -> Result<Target, Problem> {
        let project = project.unwrap_or_else(Name::default_project);
        let missing = match volume {
            VolumeRef::Id(id) => Target::missing_volume(*id, self.me()),
            VolumeRef::Name(_) => Target::new_volume(volume.clone(), self.me(), project.clone()),
        };
        match self
            .deps()
            .late
            .storage()?
            .volume_target(volume, &project)
            .await
        {
            // Storage has names for all its volumes, so nobody knows one that has only its id. The
            // project of the request says nothing about it.
            Ok(target) if matches!(target.own, ScopePath::Volume(VolumeRef::Id(_))) => Ok(missing),
            Ok(target) => Ok(target),
            Err(problem) => Err(self.hide(problem, &missing).await),
        }
    }

    pub async fn pool(&self, pool: &Name) -> Result<Target, Problem> {
        match self.deps().late.storage()?.pool_target(pool).await {
            Ok(target) => Ok(target),
            Err(problem) => {
                let nodes = self.deps().late.fleet()?.node_facts();
                let missing = Target::storage(pool.clone(), self.me(), &nodes);
                Err(self.hide(problem, &missing).await)
            }
        }
    }

    pub async fn policy(&self, kind: PolicyKind, name: &Name) -> Result<Target, Problem> {
        match self.deps().late.access()?.target(kind, name).await {
            Ok(target) => Ok(target),
            // Its project is not known, but rights on all of the policy cover every grant.
            Err(problem) => {
                let missing = Target::missing_grant(Some(name.clone()));
                Err(self.hide(problem, &missing).await)
            }
        }
    }

    pub async fn relay(&self, relay: &Name) -> Result<Target, Problem> {
        let target = if self.needs_manager() {
            self.relay_and_manager(relay).await
        } else {
            self.deps().late.fleet()?.relay_target(relay).await
        };
        match target {
            Ok(target) => Ok(target),
            Err(problem) => Err(self.hide(problem, &Target::relay(relay.clone())).await),
        }
    }

    pub async fn invite(&self, invite: InviteId) -> Result<Target, Problem> {
        match self.deps().late.fleet()?.invite_target(invite).await {
            Ok(target) => Ok(target),
            Err(problem) => Err(self.hide(problem, &Target::fleet()).await),
        }
    }

    pub async fn permit_found(&self) -> Result<roost_auth::Permit, Problem> {
        self.permit(self.found()?).await
    }
}

/// The VM as its record describes it. The node that has it decides again with what it knows.
pub fn target_of(record: &VmRecord) -> Target {
    let VmRecord {
        vm,
        node,
        project,
        chain,
        ..
    } = record;
    Target::vm(*vm, *node, project.clone(), chain.clone())
}
