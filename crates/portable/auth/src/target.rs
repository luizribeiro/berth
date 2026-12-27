use roost_types::{
    BackupId, Incarnation, InviteId, Manager, Name, NodeId, ObjectId, OperationId, UniqueName,
    VmId, VolumeId, VolumeRef,
};

use crate::{
    NodeRef, Nodes, OwnerChain, Policy, PolicyKind, ScopePath, SignerId,
    node::{node_named, same_place},
};

roost_types::keyed_enum!(TargetKind {
    Vm => "vm",
    Image => "image",
    Backup => "backup",
    Volume => "volume",
    Storage => "storage",
    Node => "node",
    Project => "project",
    Access => "access",
    Grant => "grant",
    Key => "key",
    Fleet => "fleet",
    Relay => "relay",
    Audit => "audit",
    Operation => "operation",
    Network => "network",
    Workload => "self",
    System => "system",
});

/// Which object a request is about, when its path does not say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObjectRef {
    Policy { kind: PolicyKind, name: Name },
    Key(SignerId),
    Relay(Name),
    Invite(InviteId),
    Operation(OperationId),
    Backup(BackupId),
}

/// What a request is about, resolved by the server before authorization.
///
/// Build one with the constructor of its kind. `authorize` refuses a target whose `paths` say more
/// than its other fields support.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub kind: TargetKind,
    /// Every scope path that covers the target.
    pub paths: Vec<ScopePath>,
    pub own: ScopePath,
    pub object: Option<ObjectRef>,
    pub project: Option<Name>,
    /// Which project of that name it is in, if it exists already. Rights on a later one do not
    /// cover it.
    pub project_id: Option<ObjectId>,
    /// The node that holds the object. None for what the whole fleet shares.
    pub node: Option<NodeId>,
    pub vm: Option<VmId>,
    /// The VM's current run.
    pub incarnation: Option<Incarnation>,
    /// The VM is deleted at its end.
    pub temporary: bool,
    pub chain: Option<OwnerChain>,
    pub managed_by: Option<Manager>,
}

impl Target {
    fn new(kind: TargetKind, own: ScopePath) -> Self {
        Self {
            kind,
            paths: Vec::new(),
            own,
            object: None,
            project: None,
            project_id: None,
            node: None,
            vm: None,
            incarnation: None,
            temporary: false,
            chain: None,
            managed_by: None,
        }
    }

    /// A VM that exists. The project comes from the VM's record, never from the request.
    pub fn vm(id: VmId, node: NodeId, project: UniqueName, chain: OwnerChain) -> Self {
        Self {
            vm: Some(id),
            node: Some(node),
            project: Some(project.name),
            project_id: Some(project.id),
            chain: Some(chain),
            ..Self::new(TargetKind::Vm, ScopePath::Vm(id))
        }
        .covered(&Nodes::new())
    }

    /// A VM that nobody knows. Only rights on everything cover it, so that others cannot tell an id
    /// that is free from one that is taken.
    pub fn missing_vm(id: VmId, node: NodeId) -> Self {
        Self {
            node: Some(node),
            ..Self::new(TargetKind::Vm, ScopePath::Vm(id))
        }
        .covered(&Nodes::new())
    }

    /// Like [`Self::missing_vm`], for the id of a volume.
    pub fn missing_volume(id: VolumeId, node: NodeId) -> Self {
        Self {
            node: Some(node),
            ..Self::new(TargetKind::Volume, ScopePath::Volume(VolumeRef::Id(id)))
        }
        .covered(&Nodes::new())
    }

    /// A VM that a request would create, on the node that decides.
    pub fn new_vm(project: Name, node: NodeId) -> Self {
        Self {
            node: Some(node),
            ..Self::in_project(TargetKind::Vm, project)
        }
    }

    /// An operation on a VM is covered exactly like the VM.
    pub fn operation(id: OperationId, vm: Self) -> Self {
        Self {
            kind: TargetKind::Operation,
            object: Some(ObjectRef::Operation(id)),
            ..vm
        }
    }

    /// A backup is covered like the VM that it was made of, also when that is gone.
    /// Without a project that this fleet knows, only rights on everything cover it: any node can
    /// write a backup and claim that it is of some VM.
    pub fn backup(id: BackupId, vm: VmId, node: NodeId, project: Option<UniqueName>) -> Self {
        let (project, project_id) = project.map(|project| (project.name, project.id)).unzip();
        Self {
            object: Some(ObjectRef::Backup(id)),
            node: Some(node),
            vm: project.is_some().then_some(vm),
            project,
            project_id,
            ..Self::new(TargetKind::Backup, ScopePath::Vm(vm))
        }
        .covered(&Nodes::new())
    }

    /// For what exists already, or has existed.
    pub fn made_in(self, project: ObjectId) -> Self {
        Self {
            project_id: Some(project),
            ..self
        }
    }

    /// The project of something that exists already.
    pub fn its_project(&self) -> Option<UniqueName> {
        let (name, id) = (self.project.clone()?, self.project_id?);
        Some(UniqueName { name, id })
    }

    /// Whether whoever has rights on the project has them on this.
    pub(crate) fn is_in_its_project(&self, policy: &Policy) -> bool {
        let project = self.its_project();
        project.is_none_or(|project| policy.has(PolicyKind::Project, &project))
    }

    /// A volume that exists, or has existed. The project comes from its record, as with a VM.
    pub fn volume(volume: VolumeRef, node: NodeId, project: UniqueName) -> Self {
        Self::new_volume(volume, node, project.name).made_in(project.id)
    }

    /// A volume that a request would create, or that it names without anybody having looked.
    pub fn new_volume(volume: VolumeRef, node: NodeId, project: Name) -> Self {
        Self {
            node: Some(node),
            project: Some(project),
            ..Self::new(TargetKind::Volume, ScopePath::Volume(volume))
        }
        .covered(&Nodes::new())
    }

    pub fn image(name: Name, node: NodeId) -> Self {
        Self {
            node: Some(node),
            ..Self::new(TargetKind::Image, ScopePath::Image(name))
        }
        .covered(&Nodes::new())
    }

    pub fn storage(name: Name, node: NodeId, nodes: &Nodes) -> Self {
        Self {
            node: Some(node),
            ..Self::new(TargetKind::Storage, ScopePath::Storage(name))
        }
        .covered(nodes)
    }

    pub fn node(node: NodeId, nodes: &Nodes) -> Self {
        let name = nodes
            .get(&node)
            .map_or(NodeRef::Id(node), |facts| NodeRef::Name(facts.name.clone()));
        Self {
            node: Some(node),
            ..Self::new(TargetKind::Node, ScopePath::Node(name))
        }
        .covered(nodes)
    }

    /// The network of a VM in this project.
    pub fn network(project: Name, node: NodeId) -> Self {
        Self {
            node: Some(node),
            ..Self::in_project(TargetKind::Network, project)
        }
    }

    pub fn project(name: Name) -> Self {
        Self {
            object: Some(ObjectRef::Policy {
                kind: PolicyKind::Project,
                name: name.clone(),
            }),
            ..Self::in_project(TargetKind::Project, name)
        }
    }

    pub fn grant(name: Name, project: Name) -> Self {
        Self {
            object: Some(ObjectRef::Policy {
                kind: PolicyKind::Grant,
                name,
            }),
            ..Self::in_project(TargetKind::Grant, project)
        }
    }

    /// A grant whose project is not known. Rights on one project do not cover it.
    pub fn missing_grant(name: Option<Name>) -> Self {
        Self {
            object: name.map(|name| ObjectRef::Policy {
                kind: PolicyKind::Grant,
                name,
            }),
            ..Self::new(TargetKind::Grant, ScopePath::Access)
        }
        .covered(&Nodes::new())
    }

    fn in_project(kind: TargetKind, project: Name) -> Self {
        Self {
            project: Some(project.clone()),
            ..Self::new(kind, ScopePath::Project(project))
        }
        .covered(&Nodes::new())
    }

    /// Users, groups, roles and ACL entries.
    pub fn access(object: Option<ObjectRef>) -> Self {
        Self {
            object,
            ..Self::new(TargetKind::Access, ScopePath::Access)
        }
        .covered(&Nodes::new())
    }

    /// A device or a token.
    pub fn key(object: ObjectRef) -> Self {
        Self {
            object: Some(object),
            ..Self::new(TargetKind::Key, ScopePath::Access)
        }
        .covered(&Nodes::new())
    }

    pub fn fleet() -> Self {
        Self::new(TargetKind::Fleet, ScopePath::Fleet).covered(&Nodes::new())
    }

    pub fn fleet_settings() -> Self {
        Self {
            object: Some(ObjectRef::Policy {
                kind: PolicyKind::Settings,
                name: Name::fleet_settings(),
            }),
            ..Self::fleet()
        }
    }

    pub fn relay(name: Name) -> Self {
        Self {
            object: Some(ObjectRef::Relay(name)),
            ..Self::new(TargetKind::Relay, ScopePath::Fleet)
        }
        .covered(&Nodes::new())
    }

    /// The audit log, or anything else that belongs to one node as a whole.
    pub fn of_node(kind: TargetKind, node: NodeId) -> Self {
        Self {
            node: Some(node),
            ..Self::new(kind, ScopePath::Root)
        }
        .covered(&Nodes::new())
    }

    /// A guest that asks about itself.
    pub fn workload(
        vm: VmId,
        node: NodeId,
        incarnation: Option<Incarnation>,
        temporary: bool,
    ) -> Self {
        Self {
            node: Some(node),
            vm: Some(vm),
            incarnation,
            temporary,
            ..Self::new(TargetKind::Workload, ScopePath::Vm(vm))
        }
    }

    /// Whatever is at a path, as far as the path alone says.
    pub(crate) fn at(path: &ScopePath, nodes: &Nodes) -> Self {
        let kind = match path {
            ScopePath::Root => TargetKind::System,
            ScopePath::Project(name) => return Self::project(name.clone()),
            ScopePath::Node(NodeRef::Id(id)) => return Self::node(*id, nodes),
            ScopePath::Node(NodeRef::Name(name)) => {
                return match node_named(nodes, name) {
                    Some(node) => Self::node(node.id, nodes),
                    None => Self::new(TargetKind::Node, path.clone()).covered(nodes),
                };
            }
            ScopePath::Pool(_) => TargetKind::Node,
            ScopePath::Storage(_) => TargetKind::Storage,
            ScopePath::Vm(_) => TargetKind::Vm,
            ScopePath::Images | ScopePath::Image(_) => TargetKind::Image,
            ScopePath::Volume(_) => TargetKind::Volume,
            ScopePath::Access => TargetKind::Access,
            ScopePath::Fleet => TargetKind::Fleet,
        };
        let mut target = Self::new(kind, path.clone()).covered(nodes);
        if !target.paths.contains(path) {
            target.paths.push(path.clone());
        }
        target
    }

    /// Something that is only known to be below these paths.
    pub(crate) fn within(paths: impl IntoIterator<Item = ScopePath>) -> Self {
        let mut paths: Vec<_> = paths.into_iter().collect();
        paths.push(ScopePath::Root);
        Self {
            paths,
            ..Self::new(TargetKind::Workload, ScopePath::Root)
        }
    }

    pub(crate) fn also_within(mut self, paths: impl IntoIterator<Item = ScopePath>) -> Self {
        self.paths.extend(paths);
        self
    }

    pub(crate) fn covered(mut self, nodes: &Nodes) -> Self {
        self.paths = self.coverage(nodes);
        self
    }

    /// The only paths that cover a target of this kind. Where placement puts a VM never decides who
    /// controls it, so no node or pool covers a VM.
    pub(crate) fn coverage(&self, nodes: &Nodes) -> Vec<ScopePath> {
        let own = || Some(self.own.clone());
        let project = || self.project.clone().map(ScopePath::Project);
        let node = || self.node.as_ref().and_then(|id| nodes.get(id));
        let mut paths: Vec<ScopePath> = match self.kind {
            TargetKind::Vm | TargetKind::Operation | TargetKind::Backup => {
                let vm = self.vm.map(ScopePath::Vm);
                vm.into_iter().chain(project()).collect()
            }
            TargetKind::Volume => own().into_iter().chain(project()).collect(),
            TargetKind::Image => own().into_iter().chain([ScopePath::Images]).collect(),
            TargetKind::Storage | TargetKind::Node => {
                let storage = own().filter(|_| self.kind == TargetKind::Storage);
                let places = node().into_iter().flat_map(|node| {
                    let pools = node.pools.iter().cloned().map(ScopePath::Pool);
                    [ScopePath::Node(NodeRef::Name(node.name.clone()))]
                        .into_iter()
                        .chain(pools)
                });
                storage.into_iter().chain(places).collect()
            }
            TargetKind::Network | TargetKind::Project => project().into_iter().collect(),
            TargetKind::Grant => project().into_iter().chain([ScopePath::Access]).collect(),
            TargetKind::Access | TargetKind::Key => vec![ScopePath::Access],
            TargetKind::Fleet | TargetKind::Relay => vec![ScopePath::Fleet],
            TargetKind::Audit | TargetKind::System => Vec::new(),
            TargetKind::Workload => return Vec::new(),
        };
        paths.push(ScopePath::Root);
        paths
    }

    /// Whether every path that the server claims is one that the other fields support.
    pub(crate) fn is_sound(&self, nodes: &Nodes) -> bool {
        let coverage = self.coverage(nodes);
        self.paths
            .iter()
            .all(|path| coverage.iter().any(|real| same_place(nodes, path, real)))
            && !(self.kind == TargetKind::Vm && self.vm.is_some() && self.project.is_none())
    }

    /// Whether `path` names this very object, so that even an entry that does not propagate counts.
    fn is_at(&self, path: &ScopePath, nodes: &Nodes) -> bool {
        let names_itself = matches!(
            (self.kind, &self.own),
            (
                TargetKind::Vm | TargetKind::Operation | TargetKind::Backup,
                ScopePath::Vm(_)
            ) | (TargetKind::Volume, ScopePath::Volume(_))
                | (TargetKind::Image, ScopePath::Image(_) | ScopePath::Images)
                | (TargetKind::Storage, ScopePath::Storage(_))
                | (TargetKind::Node, ScopePath::Node(_) | ScopePath::Pool(_))
                | (TargetKind::Project, ScopePath::Project(_))
                | (TargetKind::Access, ScopePath::Access)
                | (TargetKind::Fleet, ScopePath::Fleet)
                | (TargetKind::Audit | TargetKind::System, ScopePath::Root)
        );
        names_itself && same_place(nodes, &self.own, path) && self.is_under(path, nodes)
    }

    fn is_under(&self, path: &ScopePath, nodes: &Nodes) -> bool {
        self.paths.iter().any(|own| same_place(nodes, own, path))
    }

    /// Whether an entry at `path` applies to this target.
    pub(crate) fn is_covered_by(&self, path: &ScopePath, propagate: bool, nodes: &Nodes) -> bool {
        if propagate {
            self.is_under(path, nodes)
        } else {
            self.is_at(path, nodes)
        }
    }
}
