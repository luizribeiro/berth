use berth_api::{Problem, ProblemCode};
use berth_auth::{ObjectRef, Permit, PolicyKind, ScopePath, SignerId};
use berth_types::{BackupId, InviteId, Name, NodeId, OperationId, VmId, VolumeRef};

/// What a permit is about. Each getter fails when the permit is about another kind of object, which
/// is a mistake in berthd and not in the request.
pub trait About {
    fn vm_id(&self) -> Result<VmId, Problem>;
    fn node_id(&self) -> Result<NodeId, Problem>;
    /// The project that holds the object.
    fn project_name(&self) -> Result<&Name, Problem>;
    fn image_name(&self) -> Result<&Name, Problem>;
    fn volume_ref(&self) -> Result<&VolumeRef, Problem>;
    fn storage_name(&self) -> Result<&Name, Problem>;
    fn policy(&self) -> Result<(PolicyKind, &Name), Problem>;
    fn key(&self) -> Result<SignerId, Problem>;
    fn relay_name(&self) -> Result<&Name, Problem>;
    fn invite_id(&self) -> Result<InviteId, Problem>;
    fn operation_id(&self) -> Result<OperationId, Problem>;
    fn backup_id(&self) -> Result<BackupId, Problem>;
}

fn found<T>(permit: &Permit, object: Option<T>, what: &str) -> Result<T, Problem> {
    object.ok_or_else(|| {
        let detail = format!("the permit for {} names no {what}", permit.op());
        Problem::new(ProblemCode::Internal, detail)
    })
}

impl About for Permit {
    fn vm_id(&self) -> Result<VmId, Problem> {
        found(self, self.vm(), "VM")
    }

    fn node_id(&self) -> Result<NodeId, Problem> {
        found(self, self.target().node, "node")
    }

    fn project_name(&self) -> Result<&Name, Problem> {
        found(self, self.target().project.as_ref(), "project")
    }

    fn image_name(&self) -> Result<&Name, Problem> {
        let name = match &self.target().own {
            ScopePath::Image(name) => Some(name),
            _ => None,
        };
        found(self, name, "image")
    }

    fn volume_ref(&self) -> Result<&VolumeRef, Problem> {
        let volume = match &self.target().own {
            ScopePath::Volume(volume) => Some(volume),
            _ => None,
        };
        found(self, volume, "volume")
    }

    fn storage_name(&self) -> Result<&Name, Problem> {
        let name = match &self.target().own {
            ScopePath::Storage(name) => Some(name),
            _ => None,
        };
        found(self, name, "storage pool")
    }

    fn policy(&self) -> Result<(PolicyKind, &Name), Problem> {
        let object = match &self.target().object {
            Some(ObjectRef::Policy { kind, name }) => Some((*kind, name)),
            _ => None,
        };
        found(self, object, "policy object")
    }

    fn key(&self) -> Result<SignerId, Problem> {
        let key = match &self.target().object {
            Some(ObjectRef::Key(key)) => Some(*key),
            _ => None,
        };
        found(self, key, "key")
    }

    fn relay_name(&self) -> Result<&Name, Problem> {
        let name = match &self.target().object {
            Some(ObjectRef::Relay(name)) => Some(name),
            _ => None,
        };
        found(self, name, "relay")
    }

    fn invite_id(&self) -> Result<InviteId, Problem> {
        let invite = match &self.target().object {
            Some(ObjectRef::Invite(invite)) => Some(*invite),
            _ => None,
        };
        found(self, invite, "invite")
    }

    fn backup_id(&self) -> Result<BackupId, Problem> {
        let backup = match &self.target().object {
            Some(ObjectRef::Backup(backup)) => Some(*backup),
            _ => None,
        };
        found(self, backup, "backup")
    }

    fn operation_id(&self) -> Result<OperationId, Problem> {
        let operation = match &self.target().object {
            Some(ObjectRef::Operation(operation)) => Some(*operation),
            _ => None,
        };
        found(self, operation, "operation")
    }
}
