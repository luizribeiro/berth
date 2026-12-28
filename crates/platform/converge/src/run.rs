use std::{path::PathBuf, time::Duration};

use roost_api::{
    AclEntry, BackupKey, DeleteQuery, Device, Fleet, Grant, Group, Image, Manifest, Metadata,
    NoBody, NoPath, NoQuery, Node, OnRemove, Problem, ProblemCode, Project, PutQuery, PutRequest,
    Relay, Role, StoragePool, Token, User, Validate, Volume, ops::FLEET_GET,
};
use roost_auth::CONVERGER;
use roost_client::{Client, ClientError};
use roost_types::{Manager, Name, NodeId};
use tokio::time::sleep;

use crate::{
    ApplyError, ObjectReport, Outcome, Report,
    kinds::{Declarable, Existing, Reach, Wanted},
    ledger::{Ledger, LedgerError},
    report::{differences, document, problem},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyOptions {
    /// Delete objects of the client's manager that the manifest does not name.
    pub prune: bool,
    pub dry_run: bool,
    /// Without it, a VM or a volume that leaves the manifest stays as it is.
    pub state_dir: Option<PathBuf>,
    /// For one download, or for one operation of a VM. Without it that is as long as these usually
    /// take, and as long as a guest that shuts down may take.
    pub timeout: Option<Duration>,
}

pub(crate) struct Run<'a> {
    pub client: &'a Client,
    pub options: &'a ApplyOptions,
    /// As the client says it, and on the objects of the whole fleet.
    pub manager: Name,
    /// On the objects of one node, where the same service of another node has objects too.
    pub manager_here: Manager,
    /// The node that the parts for one node are meant for. `None` if nobody chose one.
    pub node: Option<NodeId>,
    /// Whether what this manager tagged in the fleet's policy came from this manifest.
    pub owns_policy: bool,
    /// `None` if it cannot be read or written.
    pub ledger: Option<Ledger>,
    /// Whether a real run would have made something by now that this dry run cannot refer to.
    pub lacks: bool,
    pub report: Report,
}

pub async fn fleet(client: &Client) -> Result<Fleet, ClientError> {
    patiently(async || client.call(&FLEET_GET, NoPath {}, NoQuery {}, NoBody).await).await
}

/// Applies the manifest with the client's manager.
pub async fn run(
    client: &Client,
    manifest: &Manifest,
    options: &ApplyOptions,
) -> Result<Report, ApplyError> {
    let invalid = manifest.validate().err();
    if let Some(errors) = invalid {
        return Err(ApplyError::Invalid(errors));
    }
    let manager = client.options().manager.clone();
    let manager = manager.ok_or(ApplyError::Manager)?;
    let ledger = Ledger::open(options.state_dir.as_deref(), &manager);
    let ledger = ledger.and_then(|ledger| match options.dry_run {
        true => Ok(ledger),
        false => ledger.declare(manifest),
    });

    let fleet = fleet(client).await?;
    let on_one_node = client.context().is_none();
    let manager_here = match manager.node {
        None if manager.name.as_str() == CONVERGER => Manager::on(manager.name.clone(), fleet.node),
        _ => manager.clone(),
    };
    // The services of all nodes have the same tag there, and only the one of the home node writes it.
    let owns_policy = match manager_here.node {
        Some(node) => node == fleet.home,
        None => !on_one_node || fleet.node == fleet.home,
    };
    let mut run = Run {
        client,
        options,
        manager: manager.name,
        manager_here,
        node: (on_one_node || client.options().node.is_some()).then_some(fleet.node),
        owns_policy,
        ledger: None,
        lacks: false,
        report: Report {
            dry_run: options.dry_run,
            objects: Vec::new(),
        },
    };

    match ledger {
        Ok(ledger) => run.ledger = Some(ledger),
        Err(error) => run.record_ledger(&error),
    }

    // Without `..`, so that a field nobody applies does not compile.
    let Manifest {
        version: _,
        projects: _,
        users: _,
        groups: _,
        roles: _,
        acl: _,
        tokens: _,
        devices: _,
        relays: _,
        backup_keys: _,
        nodes: _,
        grants: _,
        storage_pools: _,
        volumes: _,
        vms: _,
        fleet_settings,
        node_settings,
        images,
        revoked_keys,
        signed_changes,
    } = manifest;

    run.signed_changes(signed_changes).await;
    run.revoked_keys(revoked_keys).await;
    run.fleet_settings(fleet_settings.as_ref()).await;
    run.apply::<Project>(manifest).await;
    run.apply::<User>(manifest).await;
    run.apply::<Group>(manifest).await;
    run.apply::<Role>(manifest).await;
    // An ACL entry can name a token.
    run.apply::<Token>(manifest).await;
    run.apply::<Device>(manifest).await;
    run.apply::<AclEntry>(manifest).await;
    // Rights should not outlast their entry while an image downloads or a VM shuts down.
    run.prune::<AclEntry>(manifest).await;
    run.prune::<Grant>(manifest).await;
    run.prune::<Device>(manifest).await;
    run.prune::<Token>(manifest).await;
    run.prune::<Group>(manifest).await;
    run.prune::<User>(manifest).await;
    // A role stays while it limits a device, and deleting a user revokes the user's devices.
    run.prune::<Role>(manifest).await;
    run.apply::<Relay>(manifest).await;
    run.apply::<BackupKey>(manifest).await;
    run.apply::<Node>(manifest).await;
    run.node_settings(node_settings.as_ref()).await;
    run.apply::<StoragePool>(manifest).await;
    run.images(images).await;
    run.apply::<Volume>(manifest).await;
    // A VM that cannot be remembered would stay forever once its entry is gone.
    if run.ledger.is_some() {
        run.vms(&manifest.vms).await;
    }
    run.apply::<Grant>(manifest).await;

    run.prune_vms(manifest).await;
    run.prune::<Volume>(manifest).await;
    run.prune::<Image>(manifest).await;
    run.prune::<StoragePool>(manifest).await;
    run.prune::<Node>(manifest).await;
    run.prune::<Relay>(manifest).await;
    // A key can be for one of the projects.
    run.prune::<BackupKey>(manifest).await;
    run.prune::<Project>(manifest).await;
    Ok(run.report)
}

/// A node limits how fast one caller may ask, and a large manifest is more than that.
pub(crate) async fn patiently<T>(
    mut request: impl AsyncFnMut() -> Result<T, ClientError>,
) -> Result<T, ClientError> {
    for _ in 0..60 {
        match request().await {
            Err(ClientError::Api(problem)) if problem.code == ProblemCode::RateLimited => {
                sleep(Duration::from_secs(1)).await;
            }
            reply => return reply,
        }
    }
    request().await
}

/// For the parts of a manifest that belong to one node, when the client talks to a fleet.
pub(crate) fn no_node() -> Outcome {
    let problem = Problem::new(
        ProblemCode::Unprocessable,
        "it belongs to one node of the fleet, and none was chosen",
    );
    Outcome::Failed(problem.with_hint("name the node with --node"))
}

/// For what has the tag of this manager in an earlier project than the manifest means. Whether
/// anybody still needs it has to be decided by a person.
pub(crate) fn left_behind(command: &str) -> Outcome {
    let detail = "it is in an earlier project of the same name, so no entry means it";
    let hint = format!("remove it with `{command}` if nobody needs it");
    Outcome::Kept(Problem::new(ProblemCode::Conflict, detail).with_hint(hint))
}

pub(crate) fn is_code(error: &ClientError, code: ProblemCode) -> bool {
    error.problem().is_some_and(|problem| problem.code == code)
}

impl Run<'_> {
    pub(crate) fn is_mine(&self, reach: Reach, object: &Metadata) -> bool {
        object
            .managed_by
            .as_ref()
            .is_some_and(|manager| match reach {
                Reach::Fleet => *manager == Manager::from(self.manager.clone()),
                Reach::Node => *manager == self.manager_here,
            })
    }

    pub(crate) fn record(
        &mut self,
        entry: String,
        project: Option<Name>,
        outcome: Result<Outcome, ClientError>,
    ) {
        let object = ObjectReport {
            entry,
            project,
            outcome: outcome.unwrap_or_else(|error| Outcome::Failed(problem(error))),
        };
        self.report.objects.push(object);
    }

    /// For an object that others can refer to.
    pub(crate) fn record_object(
        &mut self,
        entry: String,
        project: Option<Name>,
        outcome: Result<Outcome, ClientError>,
    ) {
        self.lacks |= self.options.dry_run && matches!(outcome, Ok(Outcome::Created));
        self.record(entry, project, outcome);
    }

    pub(crate) fn record_ledger(&mut self, error: &LedgerError) {
        let problem = Problem::new(ProblemCode::Internal, error.to_string());
        self.record("vms".into(), None, Ok(Outcome::Failed(problem)));
    }

    pub(crate) fn note(&mut self, change: impl FnOnce(&mut Ledger) -> Result<(), LedgerError>) {
        if self.options.dry_run {
            return;
        }
        if let Some(Err(error)) = self.ledger.as_mut().map(change) {
            self.record_ledger(&error);
        }
    }

    /// What should happen to an object whose entry is gone.
    fn last_wish<K: Declarable>(&self, object: &Metadata) -> OnRemove {
        match &self.ledger {
            _ if K::ENROLLED => OnRemove::Release,
            _ if !K::HAS_DATA => OnRemove::DeleteData,
            Some(ledger) => ledger.volume(&object.id),
            None => OnRemove::KeepData,
        }
    }

    /// The objects of a kind, or what to say about every entry if nobody can tell.
    pub(crate) async fn existing<K: Declarable>(&self) -> Result<Vec<Existing<K::Spec>>, Outcome> {
        if K::REACH == Reach::Node && self.node.is_none() {
            return Err(no_node());
        }
        let existing = patiently(async || K::list(self.client).await).await;
        existing.map_err(|error| Outcome::Failed(problem(error)))
    }

    async fn apply<K: Declarable>(&mut self, manifest: &Manifest) {
        let wanted = K::wanted(manifest);
        if wanted.is_empty() {
            return;
        }
        let existing = self.existing::<K>().await;
        for wanted in wanted {
            let entry = format!("{}.{}", K::PROPERTY, wanted.name);
            let (project, on_remove) = (wanted.project.clone(), wanted.on_remove);
            let applied = match &existing {
                Ok(existing) => match self.current::<K>(&wanted, existing).await {
                    Ok(current) => self.apply_one::<K>(wanted, current).await,
                    Err(error) => Err(error),
                },
                Err(outcome) => Ok((outcome.clone(), None)),
            };
            if let (Ok((_, Some(volume))), Some(on_remove)) = (&applied, on_remove) {
                self.note(|ledger| ledger.declare_volume(volume, on_remove));
            }
            self.record_object(entry, project, applied.map(|(outcome, _)| outcome));
        }
    }

    async fn is_left_behind<K: Declarable>(&self, object: &Metadata) -> Result<bool, ClientError> {
        patiently(async || K::is_left_behind(self.client, object).await).await
    }

    /// The object that the entry is about, if it is there already.
    async fn current<'e, K: Declarable>(
        &self,
        wanted: &Wanted<K::Body>,
        existing: &'e [Existing<K::Spec>],
    ) -> Result<Option<&'e Existing<K::Spec>>, ClientError> {
        for object in existing.iter().filter(|object| wanted.is(&object.metadata)) {
            if !self.is_left_behind::<K>(&object.metadata).await? {
                return Ok(Some(object));
            }
        }
        Ok(None)
    }

    /// Also gives the object, unless a dry run would only have made it.
    pub(crate) async fn apply_one<K: Declarable>(
        &self,
        wanted: Wanted<K::Body>,
        current: Option<&Existing<K::Spec>>,
    ) -> Result<(Outcome, Option<Metadata>), ClientError> {
        let query = |dry_run| PutQuery {
            project: wanted.project.clone(),
            dry_run,
            adopt: wanted.adopt || K::ENROLLED,
            ..PutQuery::default()
        };
        let put = async |client: &Client, dry_run| {
            let request = async || {
                let body = wanted.body.clone();
                K::put(client, &wanted.name, query(dry_run), body).await
            };
            patiently(request).await
        };
        let too_early =
            |error: &ClientError| self.lacks && is_code(error, ProblemCode::Unprocessable);
        let Some(current) = current else {
            return match put(self.client, self.options.dry_run).await {
                Ok(applied) => {
                    let outcome = match applied.changed {
                        true => Outcome::Created,
                        false => Outcome::Unchanged,
                    };
                    Ok((outcome, Some(applied.object.metadata)))
                }
                Err(error) if too_early(&error) => Ok((Outcome::Created, None)),
                Err(error) => Err(error),
            };
        };
        // Nobody may change it between the comparison and the write.
        let client = self.client.if_match(&current.metadata.resource_version)?;
        let before = document(&current.metadata.labels, &current.spec);
        let mine = self.is_mine(K::REACH, &current.metadata);
        let after = match put(&client, true).await {
            Ok(dry) if !dry.changed && mine => {
                return Ok((Outcome::Unchanged, Some(current.metadata.clone())));
            }
            Ok(dry) => document(&dry.object.metadata.labels, &dry.object.spec),
            Err(error) if too_early(&error) => K::document(&wanted.body),
            Err(error) => return Err(error),
        };
        if !self.options.dry_run {
            put(&client, false).await?;
        }
        let mut fields = differences(&before, &after);
        if !mine {
            fields.insert(0, "managedBy".into());
        }
        Ok((Outcome::Updated { fields }, Some(current.metadata.clone())))
    }

    async fn prune<K: Declarable>(&mut self, manifest: &Manifest) {
        let owns = match K::REACH {
            Reach::Fleet => self.owns_policy,
            Reach::Node => self.node.is_some(),
        };
        if !self.options.prune || !owns {
            return;
        }
        let existing = match patiently(async || K::list(self.client).await).await {
            Ok(existing) => existing,
            // What cannot be listed because it does not exist yet has nothing to prune.
            Err(error) if is_code(&error, ProblemCode::NotImplemented) => return,
            Err(error) => return self.record(K::PROPERTY.into(), None, Err(error)),
        };
        let wanted = K::wanted(manifest);
        for object in existing {
            let metadata = &object.metadata;
            if !self.is_mine(K::REACH, metadata) || object.deleted {
                continue;
            }
            let entry = format!("{}.{}", K::PROPERTY, metadata.name);
            let project = metadata.project.clone();
            let (wish, id) = (self.last_wish::<K>(metadata), metadata.id.clone());
            let outcome = match self.is_left_behind::<K>(metadata).await {
                Ok(true) => {
                    // Only volumes are in a project.
                    let command = format!("roost volume delete {} --force", metadata.id);
                    Ok(left_behind(&command))
                }
                Ok(false) if wanted.iter().any(|wanted| wanted.is(metadata)) => continue,
                Ok(false) => {
                    let removed = self.remove::<K>(object, wish).await;
                    if K::HAS_DATA && matches!(removed, Ok(Outcome::Deleted | Outcome::Released)) {
                        self.note(|ledger| ledger.forget_volume(&id));
                    }
                    removed
                }
                Err(error) => Err(error),
            };
            self.record(entry, project, outcome);
        }
    }

    async fn remove<K: Declarable>(
        &self,
        object: Existing<K::Spec>,
        wish: OnRemove,
    ) -> Result<Outcome, ClientError> {
        let Existing { metadata, spec, .. } = object;
        if wish == OnRemove::KeepData {
            // Only volumes have data.
            let command = format!("roost volume delete {} --force", metadata.id);
            let detail =
                "no entry declares it any more, and none is known here that let its data go";
            let hint = format!("remove it with `{command}` if nobody needs it");
            let problem = Problem::new(ProblemCode::Conflict, detail).with_hint(hint);
            return Ok(Outcome::Kept(problem));
        }
        if wish == OnRemove::Release {
            let client = self.client.replacing(&metadata)?;
            let query = PutQuery {
                project: metadata.project,
                dry_run: self.options.dry_run,
                release: true,
                ..PutQuery::default()
            };
            let body = K::Body::from(PutRequest {
                labels: metadata.labels,
                spec,
            });
            let release =
                async || K::put(&client, &metadata.name, query.clone(), body.clone()).await;
            return patiently(release).await.map(|_| Outcome::Released);
        }
        let client = self.client.if_match(&metadata.resource_version)?;
        let query = DeleteQuery {
            project: metadata.project,
            dry_run: self.options.dry_run,
            force: false,
        };
        let delete = async || K::delete(&client, &metadata.name, query.clone()).await;
        match patiently(delete).await {
            Err(ClientError::Api(problem))
                if matches!(
                    problem.code,
                    ProblemCode::Conflict | ProblemCode::Unprocessable
                ) =>
            {
                Ok(Outcome::Kept(*problem))
            }
            // Something else may have deleted it since it was listed.
            Err(error) if !is_code(&error, ProblemCode::NotFound) => Err(error),
            _ => Ok(Outcome::Deleted),
        }
    }
}
