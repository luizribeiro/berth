//! Downloads of images. Each name has its own: the server behind a URL is the choice of one user, so
//! nobody who uses the same content under another name may have to wait for it.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
};

use berth_api::{ImageState, Kind, Problem, ProblemCode};
use berth_fleet_core::ImageFacts;
use berth_privd_proto::PoolId;
use berth_store::{Expect, Version};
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
pub struct Pulls(Mutex<PullState>);

#[derive(Default)]
struct PullState {
    active: BTreeMap<Name, Pull>,
    failures: VecDeque<(Name, Version, String)>,
}

enum PullOutcome {
    Ready,
    Retryable(Version, Problem),
}

// A terminal diagnostic is useful to a polling client, even when the name must
// remain eligible for recovery on the next start of berthd.
const RECENT_FAILURES: usize = 128;

impl PullState {
    fn forget_failure(&mut self, name: &Name) {
        self.failures.retain(|(failed, _, _)| failed != name);
    }

    fn remember_failure(&mut self, name: &Name, version: Version, problem: &Problem) {
        self.forget_failure(name);
        if self.failures.len() == RECENT_FAILURES {
            self.failures.pop_front();
        }
        let reason = match &problem.hint {
            Some(hint) => format!("{} ({hint})", problem.detail),
            None => problem.detail.clone(),
        };
        self.failures.push_back((name.clone(), version, reason));
    }
}

impl Pulls {
    pub fn state(&self, name: &Name, version: Version) -> Option<ImageState> {
        let pulls = lock(&self.0);
        if let Some(pull) = pulls.active.get(name) {
            return Some(pull.transfer.state());
        }
        pulls.failures.iter().find_map(|(failed, seen, reason)| {
            (failed == name && *seen == version).then(|| ImageState::Failed {
                reason: reason.clone(),
            })
        })
    }

    /// Has to follow every change of an image, so that nothing is downloaded that nobody wants.
    pub fn look_again(&self, name: &Name) {
        let mut pulls = lock(&self.0);
        pulls.forget_failure(name);
        if let Some(pull) = pulls.active.get(name) {
            pull.changes.send_replace(());
        }
    }

    fn show(&self, name: &Name) -> Arc<Transfer> {
        let transfer = Arc::default();
        if let Some(pull) = lock(&self.0).active.get_mut(name) {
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
        if let Some(pull) = pulls.active.get(name).filter(going_on) {
            return pull.done.clone();
        }
        pulls.forget_failure(name);
        let (changes, changed) = watch::channel(());
        let (finished, done) = watch::channel(None);
        let pull = Pull {
            changes,
            transfer: Arc::default(),
            done: done.clone(),
        };
        pulls.active.insert(name.clone(), pull);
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
                result => result,
            };
            let mut pulls = lock(&self.pulls.0);
            if !changed.has_changed().unwrap_or(false) {
                pulls.active.remove(name);
                return match result {
                    Ok(Some(PullOutcome::Retryable(version, problem))) => {
                        pulls.remember_failure(name, version, &problem);
                        Err(problem)
                    }
                    Ok(_) => Ok(()),
                    Err(problem) => Err(problem),
                };
            }
        }
    }

    /// `None` if the image changed, so that this was about something else.
    async fn pull_once(
        &self,
        name: &Name,
        changed: &mut watch::Receiver<()>,
    ) -> Result<Option<PullOutcome>, Problem> {
        let stored = self
            .image_row(name)
            .await?
            .ok_or_else(|| objects::missing(Kind::Image))?;
        let mut version = stored.version;
        let row = stored.record;
        if row.proven && self.content(&row.spec.sha256).await?.is_some() {
            return Ok(Some(PullOutcome::Ready));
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
                        let now = self.image_row(name).await?.filter(|now| now.record.is_downloaded_like(&row));
                        let Some(now) = now else {
                            return Ok(None);
                        };
                        version = now.version;
                    }
                }
            }
        };
        let digest = row.spec.sha256;
        let _turn = self.contents.take(digest).await;
        let admitting = downloaded.is_ok();
        let added = match downloaded {
            Ok((staged, pool)) => {
                let declared = Declared {
                    digest,
                    format: row.spec.format,
                    arch: None,
                    pool,
                    expected_virtual_size: None,
                };
                self.admit(staged, declared).await.map(|_| ())
            }
            Err(problem) => Err(problem),
        };
        if let Err(problem) = &added {
            tracing::warn!(image = %name, %problem, "an image could not be downloaded");
            // A local failure leaves the name eligible for recovery. A rejection
            // of its bytes or a download error still explains why the name failed.
            let record = if admitting {
                problem.code == ProblemCode::Unprocessable
            } else {
                !matches!(
                    problem.code,
                    ProblemCode::Internal | ProblemCode::NoCapacity
                )
            };
            if !record {
                return Ok(Some(PullOutcome::Retryable(version, problem.clone())));
            }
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
        added.map(|()| Some(PullOutcome::Ready))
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
