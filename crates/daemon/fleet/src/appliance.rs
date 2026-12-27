//! What the appliance says about its own system partition.

use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use berth_api::{OsStatus, Problem, ProblemCode, SystemAction, SystemChange};
use berth_auth::Permit;
use berth_privd_proto::HostMode;
use berth_service::{BoxRead, FleetService as _, ImageContent};
use berth_types::{Name, Sha256};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    task::spawn_blocking,
    time::timeout,
};

use crate::{FleetNode, Handle, errors::internal};

/// A unit of the appliance writes it as root, because only root can ask dm-verity.
pub const STATUS_FILE: &str = "/run/berth-os/status.json";
const MAX_LEN: u64 = 4 << 10;
/// Room that stays free. Without any, berthd can write neither its database nor the audit log, and
/// nobody has a shell on the node to make some.
const RESERVE: u64 = 1 << 30;
/// No other change of the system can begin while the bytes of one arrive. So a node that sends nothing,
/// or a byte now and then, is given up on.
const STALLED: Duration = Duration::from_secs(60);
const LEAST_BYTES_PER_SECOND: u64 = 64 << 10;

/// Only the appliance has this file.
pub fn read_status(path: &Path) -> Option<OsStatus> {
    let read = || {
        let mut text = Vec::new();
        File::open(path)?.take(MAX_LEN + 1).read_to_end(&mut text)?;
        if text.len() as u64 > MAX_LEN {
            return Err(io::Error::other("it is too long"));
        }
        Ok(serde_json::from_slice(&text)?)
    };
    match read() {
        Ok(status) => Some(status),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::warn!(%error, "cannot read {}", path.display());
            None
        }
    }
}

/// Changes of the system of this node that berthd prepares.
#[derive(Default)]
pub struct Changes {
    preparing: Arc<tokio::sync::Mutex<()>>,
    /// Why the last one never got to root, which would have noted it otherwise.
    failure: std::sync::Mutex<Option<Failure>>,
}

struct Failure {
    change: SystemChange,
    /// What root had noted by then. The clock may have been corrected since, so the times do not say
    /// which of the two is the newer one.
    noted: Option<SystemChange>,
}

/// Files for a unit of the appliance that runs as root and waits for `request`. It believes nothing
/// in here but what is signed.
struct Request(PathBuf);

impl Request {
    fn is_pending(&self) -> io::Result<bool> {
        self.0.join("request").try_exists()
    }

    /// Whoever reads `request` finds the other files complete. If this fails, nothing stays.
    async fn write(&self, what: &str, system: Option<(&str, ImageContent)>) -> Result<(), Problem> {
        let written = self.try_write(what, system).await;
        if written.is_err() {
            self.clear().await;
        }
        written
    }

    async fn try_write(
        &self,
        what: &str,
        system: Option<(&str, ImageContent)>,
    ) -> Result<(), Problem> {
        tokio::fs::create_dir_all(&self.0)
            .await
            .map_err(unwritten)?;
        if let Some((release, image)) = system {
            let size = image.facts.size;
            self.check_space(size)?;
            let release = tokio::fs::write(self.0.join("release"), release);
            release.await.map_err(unwritten)?;
            let whole = STALLED + Duration::from_secs(size / LEAST_BYTES_PER_SECOND);
            let path = self.0.join("image");
            let received = timeout(whole, receive(image.bytes, size, &path)).await;
            received.unwrap_or_else(|_| Err(stalled()))?;
        }
        let new = self.0.join("request.new");
        tokio::fs::write(&new, what).await.map_err(unwritten)?;
        let renamed = tokio::fs::rename(new, self.0.join("request")).await;
        renamed.map_err(unwritten)
    }

    fn check_space(&self, size: u64) -> Result<(), Problem> {
        let stat = rustix::fs::statvfs(&self.0).map_err(|error| unwritten(error.into()))?;
        let free = stat.f_bavail.saturating_mul(stat.f_frsize);
        if free < size.saturating_add(RESERVE) {
            let detail = format!(
                "the node has too little space for the new system: it needs {} MiB, and 1 GiB has to \
                 stay free",
                size.div_ceil(1 << 20)
            );
            return Err(Problem::new(ProblemCode::NoCapacity, detail));
        }
        Ok(())
    }

    /// Only for what root cannot see yet: `request` stays.
    async fn clear(&self) {
        for name in ["request.new", "release", "image"] {
            let path = self.0.join(name);
            match tokio::fs::remove_file(&path).await {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    tracing::warn!(%error, "cannot remove {}", path.display());
                }
                _ => {}
            }
        }
    }
}

/// Another node may have said how large it is, so it gets no more than that.
async fn receive(bytes: BoxRead, size: u64, path: &Path) -> Result<(), Problem> {
    let mut file = tokio::fs::File::create(path).await.map_err(unwritten)?;
    let mut bytes = bytes.take(size);
    let mut buffer = vec![0; 256 << 10];
    loop {
        let read = timeout(STALLED, bytes.read(&mut buffer)).await;
        let read = read.map_err(|_| stalled())?.map_err(unwritten)?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read]).await.map_err(unwritten)?;
    }
    if bytes.limit() > 0 {
        return Err(Problem::new(
            ProblemCode::Invalid,
            "the new system ended early",
        ));
    }
    // Only this says whether the last write worked.
    file.flush().await.map_err(unwritten)?;
    // Root must not find less than this after a power cut.
    file.sync_all().await.map_err(unwritten)
}

fn stalled() -> Problem {
    Problem::new(ProblemCode::Timeout, "the new system stopped arriving")
}

/// Of what berthd and root said about the last change, the newer one.
fn latest(own: Option<&Failure>, noted: Option<SystemChange>) -> Option<SystemChange> {
    match own {
        Some(own) if own.noted == noted => Some(own.change.clone()),
        _ => noted,
    }
}

fn unwritten(error: io::Error) -> Problem {
    internal(format!("keeping the system: {error}"))
}

fn conflict(detail: &str) -> Problem {
    Problem::new(ProblemCode::Conflict, detail)
}

impl FleetNode {
    fn system_request(&self) -> Request {
        Request(self.deps.host.paths().daemon().join("system"))
    }

    /// After a crash nobody else would remove the files of a change that root has not seen.
    pub(crate) async fn forget_unfinished_change(&self) {
        let request = self.system_request();
        if matches!(request.is_pending(), Ok(false)) {
            request.clear().await;
        }
    }

    pub(crate) async fn system_status(&self) -> Result<Option<OsStatus>, Problem> {
        if self.deps.host.mode() == HostMode::User {
            return Ok(None);
        }
        let status = spawn_blocking(|| read_status(Path::new(STATUS_FILE)));
        let status = status.await.map_err(|error| internal(error.to_string()))?;
        let failure =
            (self.system.failure.lock()).unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(status.map(|status| OsStatus {
            last_change: latest(failure.as_ref(), status.last_change),
            ..status
        }))
    }
}

impl Handle {
    pub(crate) async fn begin_change(
        &self,
        permit: &Permit,
        action: SystemAction,
    ) -> Result<(), Problem> {
        self.check_is_me(permit)?;
        let request = self.system_request();
        let turn = Arc::clone(&self.system.preparing).try_lock_owned();
        // Before the status, because root says how a change ended and only then drops the request.
        let pending = request
            .is_pending()
            .map_err(|error| internal(error.to_string()))?;
        let Some(status) = self.system_status().await? else {
            let detail = "this node does not run the system of berth's appliance; update it the way \
                          it was installed";
            return Err(Problem::new(ProblemCode::Unprocessable, detail));
        };
        let (Ok(turn), false) = (turn, pending) else {
            return Err(conflict("the system of this node is being changed already"));
        };
        if status.trial {
            return Err(conflict("this node is still trying a new system"));
        }
        if matches!(action, SystemAction::Rollback {}) && status.other_version.is_none() {
            return Err(conflict("there is no other system on this node"));
        }
        let this = Self(Arc::clone(&self.0));
        let permit = permit.clone();
        // An image can take longer than anybody waits for an answer.
        tokio::spawn(async move {
            let done = this.prepare(&permit, action, &request).await;
            if let Err(problem) = done {
                tracing::error!(failure = problem.detail, "cannot change the system");
                let status = spawn_blocking(|| read_status(Path::new(STATUS_FILE))).await;
                let noted = status.ok().flatten().and_then(|status| status.last_change);
                let mut last =
                    (this.system.failure.lock()).unwrap_or_else(std::sync::PoisonError::into_inner);
                *last = Some(Failure {
                    change: SystemChange {
                        at: this.deps.clock.now(),
                        succeeded: Some(false),
                        message: problem.detail,
                    },
                    noted,
                });
            }
            drop(turn);
        });
        Ok(())
    }

    async fn prepare(
        &self,
        permit: &Permit,
        action: SystemAction,
        request: &Request,
    ) -> Result<(), Problem> {
        match action {
            SystemAction::Update {
                image,
                sha256,
                release,
            } => {
                let image = self.find_system(permit, &image, &sha256).await?;
                request.write("update", Some((&release, image))).await
            }
            SystemAction::Rollback {} => request.write("rollback", None).await,
        }
    }

    /// Nobody compares the digest of what comes from another node, because root checks the content
    /// against the release.
    async fn find_system(
        &self,
        permit: &Permit,
        image: &Name,
        sha256: &Sha256,
    ) -> Result<ImageContent, Problem> {
        let storage = self.deps.late.storage()?;
        let mut problem = match storage.open_content(permit, sha256, Some(image)).await {
            Ok(content) => return Ok(content),
            Err(problem) => problem,
        };
        let me = self.deps.node.id;
        let others: Vec<_> = (self.roster().nodes())
            .map(|node| node.id)
            .filter(|node| *node != me)
            .collect();
        for node in others {
            match self.open_image(node, sha256, Some(image)).await {
                Ok(content) => return Ok(content),
                Err(other) => problem = other,
            }
        }
        Err(problem)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use berth_api::Verity;
    use berth_fleet_core::ImageFacts;
    use berth_types::{ImageFormat, UnixMillis};

    use super::*;

    fn content(size: u64, bytes: BoxRead) -> ImageContent {
        let facts = ImageFacts {
            digest: Sha256::of(b"system"),
            format: ImageFormat::Raw,
            arch: None,
            size,
            virtual_size: size,
        };
        ImageContent { facts, bytes }
    }

    #[test]
    fn a_status_that_is_missing_or_damaged_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.json");
        assert_eq!(read_status(&path), None);
        let good = r#"{"imageVersion":"0.1.0","bootId":"b","verity":"ok","rootReadOnly":true}"#;
        fs::write(&path, good).unwrap();
        let status = read_status(&path).unwrap();
        assert_eq!((status.verity, status.root_read_only), (Verity::Ok, true));
        assert_eq!((status.trial, status.other_version), (false, None));
        let too_long = format!("{good}{}", " ".repeat(MAX_LEN as usize));
        for damaged in ["", "[]", &too_long] {
            fs::write(&path, damaged).unwrap();
            assert_eq!(read_status(&path), None);
        }
    }

    #[test]
    fn an_older_message_does_not_come_back() {
        let change = |at, message: &str| {
            Some(SystemChange {
                at: UnixMillis(at),
                succeeded: Some(false),
                message: message.into(),
            })
        };
        // The clock went back in between.
        let (noted, own, next) = (change(9, "root"), change(1, "berthd"), change(2, "root"));
        let failure = Failure {
            change: own.clone().unwrap(),
            noted: noted.clone(),
        };
        assert_eq!(latest(Some(&failure), noted.clone()), own);
        assert_eq!(latest(Some(&failure), next.clone()), next);
        assert_eq!(latest(None, noted.clone()), noted);
        assert_eq!(latest(None, None), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_is_complete_when_root_can_see_it() {
        let dir = tempfile::tempdir().unwrap();
        let request = Request(dir.path().join("system"));
        assert!(!request.is_pending().unwrap());

        // Reading a directory fails.
        let broken = tokio::fs::File::open(dir.path()).await.unwrap();
        let (_other_end, silent) = tokio::io::duplex(1);
        for (system, code) in [
            (content(6, Box::pin(broken)), ProblemCode::Internal),
            (content(6, Box::pin(silent)), ProblemCode::Timeout),
            (content(6, Box::pin(&b"syste"[..])), ProblemCode::Invalid),
            // The size counts, before anything is written.
            (
                content(1 << 60, Box::pin(&b"system"[..])),
                ProblemCode::NoCapacity,
            ),
        ] {
            let written = request.write("update", Some(("signed", system))).await;
            assert_eq!(written.unwrap_err().code, code);
            let mut left = fs::read_dir(&request.0).unwrap();
            assert!(left.next().is_none(), "{left:?}");
        }

        // Whoever sends more than the size that was checked fills the disk with nothing.
        let long = content(6, Box::pin(&b"system and more"[..]));
        request
            .write("update", Some(("signed", long)))
            .await
            .unwrap();
        let read = |name: &str| fs::read_to_string(request.0.join(name)).unwrap();
        assert_eq!(read("request"), "update");
        assert_eq!(
            (read("release"), read("image")),
            ("signed".into(), "system".into())
        );
        assert!(request.is_pending().unwrap());
    }
}
