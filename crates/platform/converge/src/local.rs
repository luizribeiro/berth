//! What is not an object with a name: keys and signed changes, the settings of the fleet and of a
//! node, and images whose content is a file next to the manifest.

use std::collections::{BTreeMap, BTreeSet};

use roost_api::{
    AppendChange, Applied, Image, ImagePath, ImageSpec, ImageState, ImportQuery, KeyPath,
    ManifestImage, ManifestImageSource, NoBody, NoPath, NoQuery, NoStatus, NodePath, NodeSettings,
    Problem, ProblemCode, ProjectQuery, PutQuery, PutRequest, Resource, RevokeQuery, RosterQuery,
    ops::{
        FLEET_SETTINGS_GET, FLEET_SETTINGS_PUT, IMAGE_GET, IMAGE_IMPORT, KEY_REVOKE,
        NODE_SETTINGS_GET, NODE_SETTINGS_PUT, ROSTER_APPEND, ROSTER_GET,
    },
};
use roost_auth::{FleetSettings, NodeRef, SignerId};
use roost_client::{Client, ClientError, PATIENCE, Upload};
use roost_types::{Labels, Name};
use serde::Serialize;
use tokio::{
    fs::File,
    time::{Duration, Instant, sleep},
};

use crate::{
    Outcome,
    kinds::{Declarable, Entry, Existing, Images, Reach},
    report::{differences, document},
    run::{Run, no_node, patiently},
};

/// Sends the settings of one kind.
trait PutSettings<S>:
    AsyncFn(&Client, PutQuery, PutRequest<S>) -> Result<Applied<Resource<S, NoStatus>>, ClientError>
{
}

impl<S, F> PutSettings<S> for F where
    F: AsyncFn(
        &Client,
        PutQuery,
        PutRequest<S>,
    ) -> Result<Applied<Resource<S, NoStatus>>, ClientError>
{
}

impl Run<'_> {
    /// Each takes effect once, so the ones that the roster has are done.
    pub(crate) async fn signed_changes(&mut self, changes: &[AppendChange]) {
        if changes.is_empty() {
            return;
        }
        let roster = async || {
            let query = RosterQuery::default();
            self.client
                .call(&ROSTER_GET, NoPath {}, query, NoBody)
                .await
        };
        let roster = patiently(roster).await;
        for (index, change) in changes.iter().enumerate() {
            // Without the roster, the node says itself whether the change is news.
            let known = roster.as_ref().is_ok_and(|roster| match change {
                AppendChange::Change(change) => roster.changes.contains(change),
                AppendChange::Tombstone(tombstone) => roster.tombstones.contains(tombstone),
            });
            let outcome = if known {
                Ok(Outcome::Unchanged)
            } else if self.options.dry_run {
                Ok(Outcome::Created)
            } else {
                let append = async || {
                    let change = change.clone();
                    (self
                        .client
                        .call(&ROSTER_APPEND, NoPath {}, NoQuery {}, change))
                    .await
                };
                patiently(append).await.map(|_| Outcome::Created)
            };
            self.record(format!("signedChanges.{index}"), None, outcome);
        }
    }

    pub(crate) async fn revoked_keys(&mut self, keys: &BTreeSet<SignerId>) {
        for key in keys {
            let revoke = async |dry_run| {
                let request = async || {
                    let path = KeyPath { key: *key };
                    let query = RevokeQuery {
                        dry_run,
                        ..RevokeQuery::default()
                    };
                    self.client.call(&KEY_REVOKE, path, query, NoBody).await
                };
                patiently(request).await
            };
            let outcome = match revoke(true).await {
                Ok(dry) if !dry.changed => Ok(Outcome::Unchanged),
                Ok(_) if self.options.dry_run => Ok(Outcome::Created),
                Ok(_) => revoke(false).await.map(|_| Outcome::Created),
                Err(error) => Err(error),
            };
            self.record(format!("revokedKeys.{key}"), None, outcome);
        }
    }

    pub(crate) async fn node_settings(&mut self, settings: Option<&NodeSettings>) {
        let entry = "nodeSettings";
        let Some(node) = self.node else {
            if settings.is_some() {
                self.record(entry.into(), None, Ok(no_node()));
            }
            return;
        };
        let path = || NodePath {
            node: NodeRef::Id(node),
        };
        let get = async || {
            (self
                .client
                .call(&NODE_SETTINGS_GET, path(), NoQuery {}, NoBody))
            .await
        };
        let put = async |client: &Client, query, body| {
            client.call(&NODE_SETTINGS_PUT, path(), query, body).await
        };
        if let Some(outcome) = self.settle(settings, true, Reach::Node, get, put).await {
            self.record(entry.into(), None, outcome);
        }
    }

    pub(crate) async fn fleet_settings(&mut self, settings: Option<&FleetSettings>) {
        let get = async || {
            (self
                .client
                .call(&FLEET_SETTINGS_GET, NoPath {}, NoQuery {}, NoBody))
            .await
        };
        let put = async |client: &Client, query, body| {
            let put = client.call(&FLEET_SETTINGS_PUT, NoPath {}, query, body);
            put.await
        };
        let settled = self.settle(settings, self.owns_policy, Reach::Fleet, get, put);
        let settled = settled.await;
        if let Some(outcome) = settled {
            self.record("fleetSettings".into(), None, outcome);
        }
    }

    /// Settings stay when their entry goes, and belong to nobody then: a line that is missing from a
    /// file must not lift a limit. `None` if there is nothing to do and nothing to say.
    async fn settle<S: Clone + Serialize>(
        &self,
        declared: Option<&S>,
        may_release: bool,
        reach: Reach,
        get: impl AsyncFnMut() -> Result<Resource<S, NoStatus>, ClientError>,
        put: impl PutSettings<S>,
    ) -> Option<Result<Outcome, ClientError>> {
        if declared.is_none() && !(self.options.prune && may_release) {
            return None;
        }
        match (patiently(get).await, declared) {
            (Ok(before), Some(settings)) => {
                Some(self.put_settings(before, settings, reach, put).await)
            }
            (Ok(before), None) => {
                let is_own = self.is_mine(reach, &before.metadata);
                if !is_own {
                    return None;
                }
                Some(self.release_settings(before, put).await)
            }
            // Whoever may not see them has not declared any, and nobody has where there are none yet.
            (Err(error), None)
                if matches!(
                    error.problem().map(|problem| problem.code),
                    Some(
                        ProblemCode::NotImplemented
                            | ProblemCode::Forbidden
                            | ProblemCode::NotFound
                    )
                ) =>
            {
                None
            }
            (Err(error), _) => Some(Err(error)),
        }
    }

    async fn put_settings<S: Clone + Serialize>(
        &self,
        before: Resource<S, NoStatus>,
        settings: &S,
        reach: Reach,
        put: impl PutSettings<S>,
    ) -> Result<Outcome, ClientError> {
        let client = self.client.if_match(&before.metadata.resource_version)?;
        let put = async |dry_run| {
            let query = PutQuery {
                dry_run,
                adopt: true,
                ..PutQuery::default()
            };
            let body = PutRequest {
                labels: Labels::default(),
                spec: settings.clone(),
            };
            patiently(async || put(&client, query.clone(), body.clone()).await).await
        };
        let dry = put(true).await?;
        if !dry.changed {
            return Ok(Outcome::Unchanged);
        }
        if !self.options.dry_run {
            put(false).await?;
        }
        let none = Labels::default();
        let mut fields = differences(
            &document(&none, &before.spec),
            &document(&none, &dry.object.spec),
        );
        if !self.is_mine(reach, &before.metadata) {
            fields.insert(0, "managedBy".into());
        }
        Ok(Outcome::Updated { fields })
    }

    async fn release_settings<S: Clone + Serialize>(
        &self,
        before: Resource<S, NoStatus>,
        put: impl PutSettings<S>,
    ) -> Result<Outcome, ClientError> {
        let client = self.client.replacing(&before.metadata)?;
        let query = PutQuery {
            dry_run: self.options.dry_run,
            release: true,
            ..PutQuery::default()
        };
        let body = PutRequest {
            labels: before.metadata.labels,
            spec: before.spec,
        };
        let release = async || put(&client, query.clone(), body.clone()).await;
        patiently(release).await.map(|_| Outcome::Released)
    }

    /// Uploads the images that are files, and then treats them like the others.
    pub(crate) async fn images(&mut self, images: &BTreeMap<Name, ManifestImage>) {
        if images.is_empty() {
            return;
        }
        let existing = self.existing::<Images>().await;
        for (name, image) in images {
            let outcome = match &existing {
                Ok(existing) => {
                    let mut existing = existing.iter();
                    let known = existing.find(|known| known.metadata.name == *name);
                    match &image.source {
                        ManifestImageSource::File(path) => {
                            self.image_from_file(name, image, path, known).await
                        }
                        ManifestImageSource::Url(_) => self.image(name, image, known).await,
                    }
                }
                Err(outcome) => Ok(outcome.clone()),
            };
            self.record_object(format!("images.{name}"), None, outcome);
        }
    }

    async fn image(
        &self,
        name: &Name,
        image: &ManifestImage,
        known: Option<&Existing<ImageSpec>>,
    ) -> Result<Outcome, ClientError> {
        let outcome = self.apply_one::<Images>(image.wanted(name), known);
        let (outcome, _) = outcome.await?;
        if self.options.dry_run {
            return Ok(outcome);
        }
        // A VM can only be created from an image that is there.
        let Err(problem) = self.settled(name).await? else {
            return Ok(outcome);
        };
        if outcome == Outcome::Unchanged {
            // This failure is from before. The same PUT starts another download, and the next run
            // sees how that went.
            let put = async || {
                let body = image.wanted(name).body;
                Images::put(self.client, name, PutQuery::default(), body).await
            };
            patiently(put).await?;
        }
        Ok(Outcome::Failed(problem))
    }

    async fn show_image(&self, name: &Name) -> Result<Image, ClientError> {
        patiently(async || {
            let path = ImagePath {
                image: name.clone(),
            };
            let query = ProjectQuery::default();
            self.client.call(&IMAGE_GET, path, query, NoBody).await
        })
        .await
    }

    async fn settled(&self, name: &Name) -> Result<Result<(), Problem>, ClientError> {
        let deadline = Instant::now() + self.options.timeout.unwrap_or(PATIENCE);
        loop {
            match self.show_image(name).await?.status.state {
                ImageState::Ready => return Ok(Ok(())),
                ImageState::Failed { reason } => {
                    return Ok(Err(Problem::new(ProblemCode::Conflict, reason)));
                }
                _ if Instant::now() > deadline => return Err(ClientError::Timeout),
                _ => sleep(Duration::from_millis(500)).await,
            }
        }
    }

    async fn image_from_file(
        &self,
        name: &Name,
        image: &ManifestImage,
        path: &str,
        known: Option<&Existing<ImageSpec>>,
    ) -> Result<Outcome, ClientError> {
        let unreadable = |error: std::io::Error| {
            let detail = format!("cannot read {path}: {error}");
            Problem::new(ProblemCode::Unprocessable, detail)
        };
        let upload = match File::open(path).await {
            Ok(file) => Upload::new(file).await,
            Err(error) => Err(error),
        };
        let upload = match upload {
            Ok(upload) => upload,
            Err(error) => return Ok(Outcome::Failed(unreadable(error))),
        };
        let sha256 = upload.sha256();
        if let Some(expected) = image.sha256.filter(|expected| *expected != sha256) {
            let detail = format!("{path} has the digest {sha256} and not {expected}");
            return Ok(Outcome::Failed(Problem::new(
                ProblemCode::PinMismatch,
                detail,
            )));
        }
        let mut image = image.clone();
        image.sha256 = Some(sha256);
        let same = known.map(|known| known.spec.sha256 == sha256);
        let is_here =
            same == Some(true) && self.show_image(name).await?.status.state == ImageState::Ready;
        if is_here || self.options.dry_run {
            return self.image(name, &image, known).await;
        }
        let outcome = match same {
            None => Outcome::Created,
            Some(false) => Outcome::Updated {
                fields: vec!["spec.sha256".into()],
            },
            // A download of the same content failed, or is still going on.
            Some(true) => Outcome::Updated {
                fields: vec!["content".into()],
            },
        };
        let mut upload = Some(upload);
        let import = async || {
            let upload = match upload.take() {
                Some(upload) => upload,
                None => Upload::new(File::open(path).await?).await?,
            };
            let query = ImportQuery {
                sha256: Some(sha256),
                format: Some(image.format),
                arch: image.arch,
                storage: Some(image.storage.clone()),
                adopt: image.adopt,
                force: false,
            };
            let path = ImagePath {
                image: name.clone(),
            };
            (self.client.upload(&IMAGE_IMPORT, path, query, upload)).await
        };
        patiently(import).await?;
        // An upload carries no labels.
        let uploaded = Existing::new(self.show_image(name).await?, |_| false);
        match self.image(name, &image, Some(&uploaded)).await? {
            Outcome::Failed(problem) => Ok(Outcome::Failed(problem)),
            _ => Ok(outcome),
        }
    }
}
