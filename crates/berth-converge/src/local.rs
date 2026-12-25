//! What is not an object with a name: keys and signed changes, a node's settings, and images whose
//! content is a file next to the manifest.

use std::collections::{BTreeMap, BTreeSet};

use berth_api::{
    AppendChange, Image, ImagePath, ImageSpec, ImageState, ImportQuery, KeyPath, ManifestImage,
    ManifestImageSource, NoBody, NoPath, NoQuery, NodePath, NodeSettings, Problem, ProblemCode,
    ProjectQuery, PutQuery, PutRequest, RevokeQuery, RosterQuery,
    ops::{
        IMAGE_GET, IMAGE_IMPORT, KEY_REVOKE, NODE_SETTINGS_GET, NODE_SETTINGS_PUT, ROSTER_APPEND,
        ROSTER_GET,
    },
};
use berth_auth::{NodeRef, SignerId};
use berth_client::{ClientError, Upload};
use berth_types::{Labels, Name, NodeId};
use tokio::{
    fs::File,
    time::{Duration, Instant, sleep},
};

use crate::{
    Outcome,
    kinds::{Declarable, Entry, Existing, Images},
    report::{differences, document},
    run::{Run, no_node, patiently},
};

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
                    let (path, query) = (KeyPath { key: *key }, RevokeQuery { dry_run });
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
        let Some(settings) = settings else {
            return;
        };
        let outcome = match self.node {
            Some(node) => self.put_settings(node, settings).await,
            None => Ok(no_node()),
        };
        self.record("nodeSettings".into(), None, outcome);
    }

    async fn put_settings(
        &self,
        node: NodeId,
        settings: &NodeSettings,
    ) -> Result<Outcome, ClientError> {
        let path = || NodePath {
            node: NodeRef::Id(node),
        };
        let before = patiently(async || {
            (self
                .client
                .call(&NODE_SETTINGS_GET, path(), NoQuery {}, NoBody))
            .await
        });
        let before = before.await?;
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
            patiently(async || {
                (client.call(&NODE_SETTINGS_PUT, path(), query.clone(), body.clone())).await
            })
            .await
        };
        let dry = put(true).await?;
        if !dry.changed {
            return Ok(Outcome::Unchanged);
        }
        if !self.options.dry_run {
            put(false).await?;
        }
        let none = Labels::default();
        let fields = differences(
            &document(&none, &before.spec),
            &document(&none, &dry.object.spec),
        );
        Ok(Outcome::Updated { fields })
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
        let deadline = Instant::now() + self.options.timeout;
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
