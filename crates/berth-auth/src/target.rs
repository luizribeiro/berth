use berth_types::{Incarnation, Name, NodeId, OperationId, VmId, VolumeRef};

use crate::{
    NodeRef, Nodes, ObjectRef, OwnerChain, PolicyKind, ScopePath, Target, TargetKind, VmClassTag,
};

impl Target {
    fn new(kind: TargetKind, own: ScopePath) -> Self {
        Self {
            kind,
            paths: Vec::new(),
            own,
            object: None,
            project: None,
            node: None,
            vm: None,
            incarnation: None,
            class: None,
            chain: None,
            managed_by: None,
        }
    }

    /// A VM that exists. The project comes from the VM's record, never from the request.
    pub fn vm(id: VmId, node: NodeId, project: Name, chain: OwnerChain) -> Self {
        Self {
            vm: Some(id),
            node: Some(node),
            project: Some(project),
            chain: Some(chain),
            ..Self::new(TargetKind::Vm, ScopePath::Vm(id))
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

    pub fn volume(volume: VolumeRef, node: NodeId, project: Name) -> Self {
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
        class: VmClassTag,
    ) -> Self {
        Self {
            node: Some(node),
            vm: Some(vm),
            incarnation,
            class: Some(class),
            ..Self::new(TargetKind::Workload, ScopePath::Vm(vm))
        }
    }

    fn covered(mut self, nodes: &Nodes) -> Self {
        self.paths = self.coverage(nodes);
        self
    }

    /// The only paths that cover a target of this kind. Where placement puts a VM never decides who
    /// controls it, so no node or pool covers a VM.
    fn coverage(&self, nodes: &Nodes) -> Vec<ScopePath> {
        let own = || Some(self.own.clone());
        let project = || self.project.clone().map(ScopePath::Project);
        let node = || self.node.as_ref().and_then(|id| nodes.get(id));
        let mut paths: Vec<ScopePath> = match self.kind {
            TargetKind::Vm | TargetKind::Operation => {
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
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use berth_types::{Labels, UnixMillis};

    use super::*;
    use crate::{Creator, NodeFacts};

    fn name(text: &str) -> Name {
        text.parse().unwrap()
    }

    #[test]
    fn nothing_but_the_table_of_the_plan_covers_a_target() {
        let node = NodeId::new([1; 16]);
        let facts = NodeFacts {
            id: node,
            name: name("attic"),
            labels: Labels::default(),
            pools: BTreeSet::from([name("rack-1"), name("arm")]),
            explicit_only: false,
        };
        let nodes = Nodes::from([(node, facts)]);
        let id = VmId::new(UnixMillis(0), [0; 10]);
        let vm = || {
            let chain = OwnerChain::new(Creator::LocalAdmin { node, uid: 0 }, id, node);
            Target::vm(id, node, name("lab"), chain)
        };
        let vm_paths = format!("/vms/{id} /projects/lab /");
        for (target, expected) in [
            (vm(), vm_paths.as_str()),
            (
                Target::operation(OperationId::new(UnixMillis(0), [0; 10]), vm()),
                &vm_paths,
            ),
            (Target::new_vm(name("lab"), node), "/projects/lab /"),
            (
                Target::volume("data".parse().unwrap(), node, name("lab")),
                "/volumes/data /projects/lab /",
            ),
            (
                Target::image(name("debian"), node),
                "/images/debian /images /",
            ),
            (
                Target::storage(name("fast"), node, &nodes),
                "/storage/fast /nodes/attic /pools/arm /pools/rack-1 /",
            ),
            (
                Target::node(node, &nodes),
                "/nodes/attic /pools/arm /pools/rack-1 /",
            ),
            (Target::network(name("lab"), node), "/projects/lab /"),
            (Target::project(name("lab")), "/projects/lab /"),
            (
                Target::grant(name("agents"), name("lab")),
                "/projects/lab /access /",
            ),
            (Target::access(None), "/access /"),
            (Target::fleet(), "/fleet /"),
            (Target::relay(name("near")), "/fleet /"),
            (Target::of_node(TargetKind::Audit, node), "/"),
            (Target::workload(id, node, None, VmClassTag::Pet), ""),
        ] {
            let paths: Vec<_> = target.paths.iter().map(ScopePath::to_string).collect();
            assert_eq!(paths.join(" "), expected, "{:?}", target.kind);
        }
    }
}
