//! Downloads of images. Each name has its own: the server behind a URL is the choice of one user, so
//! nobody who uses the same content under another name may have to wait for it.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use berth_api::{ImageState, Kind, Problem};
use berth_fleet_core::ImageFacts;
use berth_privd_proto::PoolId;
use berth_store::Expect;
use berth_types::{Name, Sha256};
use tokio::sync::watch;

use crate::{
    fetch::Reach,
    images::{Declared, ImageRow, not_uploaded},
    internal, objects,
    service::{Storage, lock},
    staging::{Staged, Transfer},
};

type Done = watch::Receiver<Option<Result<(), Problem>>>;

struct Pull {
    changes: watch::Sender<()>,
    transfer: Arc<Transfer>,
    done: Done,
}

/// The downloads that are going on.
#[derive(Default)]
pub struct Pulls(Mutex<BTreeMap<Name, Pull>>);

impl Pulls {
    pub fn state(&self, name: &Name) -> Option<ImageState> {
        let pulls = lock(&self.0);
        pulls.get(name).map(|pull| pull.transfer.state())
    }

    /// Has to follow every change of an image, so that nothing is downloaded that nobody wants.
    pub fn look_again(&self, name: &Name) {
        if let Some(pull) = lock(&self.0).get(name) {
            pull.changes.send_replace(());
        }
    }

    fn show(&self, name: &Name) -> Arc<Transfer> {
        let transfer = Arc::default();
        if let Some(pull) = lock(&self.0).get_mut(name) {
            pull.transfer = Arc::clone(&transfer);
        }
        transfer
    }
}

impl ImageRow {
    fn is_downloaded_like(&self, other: &Self) -> bool {
        (&self.spec, self.anywhere) == (&other.spec, other.anywhere)
    }
}

impl Storage {
    /// Begins to download an image, or joins whoever did.
    pub fn pull(self: &Arc<Self>, name: &Name) -> Done {
        let mut pulls = lock(&self.pulls.0);
        // The result has no sender any more if the task panicked.
        let going_on = |pull: &&Pull| pull.done.has_changed().is_ok();
        if let Some(pull) = pulls.get(name).filter(going_on) {
            return pull.done.clone();
        }
        let (changes, changed) = watch::channel(());
        let (finished, done) = watch::channel(None);
        let pull = Pull {
            changes,
            transfer: Arc::default(),
            done: done.clone(),
        };
        pulls.insert(name.clone(), pull);
        let (storage, name) = (Arc::clone(self), name.clone());
        tokio::spawn(async move {
            let result = storage.pull_until_settled(&name, changed).await;
            finished.send_replace(Some(result));
        });
        done
    }

    async fn pull_until_settled(
        &self,
        name: &Name,
        mut changed: watch::Receiver<()>,
    ) -> Result<(), Problem> {
        loop {
            changed.mark_unchanged();
            let result = match self.pull_once(name, &mut changed).await {
                Ok(None) => continue,
                Ok(Some(())) => Ok(()),
                Err(problem) => Err(problem),
            };
            let mut pulls = lock(&self.pulls.0);
            if !changed.has_changed().unwrap_or(false) {
                pulls.remove(name);
                return result;
            }
        }
    }

    /// `None` if the image changed, so that this was about something else.
    async fn pull_once(
        &self,
        name: &Name,
        changed: &mut watch::Receiver<()>,
    ) -> Result<Option<()>, Problem> {
        let row = self.image_row(name).await?;
        let row = row.ok_or_else(|| objects::missing(Kind::Image))?.record;
        if row.proven && self.content(&row.spec.sha256).await?.is_some() {
            return Ok(Some(()));
        }
        let Some(url) = &row.spec.url else {
            return Err(not_uploaded(name));
        };
        let downloaded = {
            let mut download = std::pin::pin!(self.download(&row, url));
            loop {
                tokio::select! {
                    downloaded = &mut download => break downloaded,
                    _ = changed.changed() => {
                        let now = self.image_row(name).await?;
                        if !now.is_some_and(|now| now.record.is_downloaded_like(&row)) {
                            return Ok(None);
                        }
                    }
                }
            }
        };
        let digest = row.spec.sha256;
        let _turn = self.contents.take(digest).await;
        let added = match downloaded {
            Ok((staged, pool)) => {
                let declared = Declared {
                    digest,
                    format: row.spec.format,
                    arch: None,
                    pool,
                };
                self.admit(staged, declared).await.map(|_| ())
            }
            Err(problem) => Err(problem),
        };
        if let Err(problem) = &added {
            tracing::warn!(image = %name, %problem, "an image could not be downloaded");
        }
        let failure = added.as_ref().err().map(|problem| problem.detail.clone());
        let noted = self.deps.store.write(move |tx| {
            let stored = tx.get::<ImageRow>(row.name.as_str())?;
            let Some(mut stored) = stored.filter(|stored| stored.record.is_downloaded_like(&row))
            else {
                return Ok(());
            };
            stored.record.proven |= failure.is_none();
            stored.record.failure = failure;
            tx.put(&stored.record, Expect::Version(stored.version))?;
            Ok(())
        });
        noted.await?;
        added.map(Some)
    }

    async fn download(&self, row: &ImageRow, url: &str) -> Result<(Staged, PoolId), Problem> {
        let transfer = self.pulls.show(&row.name);
        let fetcher = self.fetcher()?;
        let reach = if row.anywhere {
            Reach::Anywhere
        } else {
            Reach::Public
        };
        let _slot = self.downloading.acquire().await;
        let pool = self.known_pool(&row.spec.storage).await?;
        let mut staged = self.stage(&pool, transfer).await?;
        let hosts = self.world.settings()?.private_hosts;
        (fetcher.download(url, reach, &hosts, &mut staged)).await?;
        Ok((staged, pool))
    }

    /// Returns once a name can be used for this content, and downloads it if needed.
    pub async fn ensure_named(
        self: &Arc<Self>,
        name: &Name,
        digest: Sha256,
    ) -> Result<ImageFacts, Problem> {
        loop {
            let (row, content) = self.meaning(name, digest).await?;
            if let Some(content) = content {
                return Ok(content.facts(row.spec.arch));
            }
            if row.spec.url.is_none() {
                return Err(not_uploaded(name));
            }
            let mut done = self.pull(name);
            let result = done.wait_for(Option::is_some).await;
            let result = result.map(|result| result.clone());
            let result = result.map_err(|_| internal("the download was interrupted"))?;
            if let Some(Err(problem)) = result {
                // It may be about something that the name meant for a while.
                self.meaning(name, digest).await?;
                return Err(problem);
            }
        }
    }

    /// Goes on with the downloads that the last berthd did not finish.
    pub async fn resume_images(self: &Arc<Self>) -> Result<(), Problem> {
        for row in self.image_rows().await?.into_iter().map(|row| row.record) {
            if !row.proven && row.failure.is_none() && row.spec.url.is_some() {
                self.inspector.check_available()?;
                self.pull(&row.name);
            }
        }
        Ok(())
    }
}
