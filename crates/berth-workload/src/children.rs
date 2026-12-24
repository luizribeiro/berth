//! What this node has to tell the home node about VMs that guests created.

use berth_api::{Problem, ProblemCode, SettleRequest};
use berth_auth::{Lease, Signed};
use berth_fleet_core::VmRecord;
use berth_store::{Expect, Record, Store, StoreError, Tx};
use berth_types::{Epoch, UnixMillis, VmId};
use serde::{Deserialize, Serialize};

use crate::ledger::{abandoned_at, gone_at};

/// A child that a guest of this node created, for as long as a home node may ask about it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Child {
    pub vm: VmId,
    /// Only the next home node needs it, because this one wrote it.
    lease: Option<Signed<Lease>>,
    /// Absent until the child exists.
    record: Option<Signed<VmRecord>>,
    /// The epoch whose home node knows where the child is.
    told: Option<Epoch>,
}

impl Record for Child {
    const KIND: &'static str = "lease-child";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.vm.to_string()
    }
}

impl Child {
    fn lease(&self) -> Option<Lease> {
        self.lease.as_ref()?.peek_unverified().ok()
    }

    pub fn record(&self) -> Option<VmRecord> {
        self.record.as_ref()?.peek_unverified().ok()
    }

    /// What the home node of `epoch` still has to hear.
    pub fn news(&self, epoch: Epoch) -> Option<SettleRequest> {
        Some(SettleRequest {
            record: self.record.clone().filter(|_| self.told != Some(epoch))?,
            lease: self.lease.clone(),
        })
    }

    /// Whether there is nothing left to say about the child in any epoch.
    fn is_over(&self, now: UnixMillis) -> bool {
        match (self.lease(), &self.record) {
            (Some(lease), Some(_)) => gone_at(&lease).is_some_and(|gone| gone <= now),
            (Some(lease), None) => abandoned_at(&lease) <= now,
            (None, _) => self.told.is_some(),
        }
    }
}

/// A VM that is gone, until the home node has heard of it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Gone {
    pub vm: VmId,
}

impl Record for Gone {
    const KIND: &'static str = "lease-gone";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.vm.to_string()
    }
}

pub struct Children(Store);

impl Children {
    pub fn new(store: Store) -> Self {
        Self(store)
    }

    async fn write<R: Send + 'static>(
        &self,
        change: impl FnOnce(&mut Tx<'_>) -> Result<R, StoreError> + Send + 'static,
    ) -> Result<R, Problem> {
        Ok(self.0.write(change).await?)
    }

    pub async fn leased(&self, vm: VmId, lease: Signed<Lease>) -> Result<(), Problem> {
        let child = Child {
            vm,
            lease: Some(lease),
            record: None,
            told: None,
        };
        self.write(move |tx| tx.put(&child, Expect::Any).map(|_| ()))
            .await
    }

    /// Adds where the child is to what its lease says.
    pub async fn landed(&self, vm: VmId, record: Signed<VmRecord>) -> Result<Child, Problem> {
        self.write(move |tx| {
            let known = tx.get::<Child>(&vm.to_string())?;
            let child = Child {
                vm,
                lease: known.and_then(|known| known.record.lease),
                record: Some(record),
                told: None,
            };
            tx.put(&child, Expect::Any)?;
            Ok(child)
        })
        .await
    }

    /// Notes that the home node of `epoch` knows, unless the child is gone by now.
    pub async fn told(&self, vm: VmId, epoch: Epoch) -> Result<(), Problem> {
        self.write(move |tx| {
            if let Some(known) = tx.get::<Child>(&vm.to_string())? {
                let child = Child {
                    told: Some(epoch),
                    ..known.record
                };
                tx.put(&child, Expect::Any)?;
            }
            Ok(())
        })
        .await
    }

    pub async fn gone(&self, vm: VmId) -> Result<(), Problem> {
        self.write(move |tx| {
            forget::<Child>(tx, vm)?;
            tx.put(&Gone { vm }, Expect::Any).map(|_| ())
        })
        .await
    }

    pub async fn told_gone(&self, vm: VmId) -> Result<(), Problem> {
        self.write(move |tx| forget::<Gone>(tx, vm)).await
    }

    /// Drops a child that is no longer where it landed. Its own node tells the home node.
    pub async fn forget(&self, vm: VmId) -> Result<(), Problem> {
        self.write(move |tx| forget::<Child>(tx, vm)).await
    }

    /// Everything that is left to say, after dropping what nobody can ask about any more.
    pub async fn all(&self, now: UnixMillis) -> Result<(Vec<Child>, Vec<Gone>), Problem> {
        let read = |tx: &Tx<'_>| Ok((tx.list::<Child>()?, tx.list::<Gone>()?));
        let (children, gone) = self.0.read(read).await?;
        let children = children.into_iter().map(|stored| stored.record);
        let (over, children): (Vec<_>, Vec<_>) = children.partition(|child| child.is_over(now));
        if !over.is_empty() {
            self.write(move |tx| {
                for vm in over.iter().map(|child| child.vm) {
                    let latest = tx.get::<Child>(&vm.to_string())?;
                    if latest.is_some_and(|latest| latest.record.is_over(now)) {
                        forget::<Child>(tx, vm)?;
                    }
                }
                Ok(())
            })
            .await?;
        }
        let gone = gone.into_iter().map(|stored| stored.record).collect();
        Ok((children, gone))
    }
}

fn forget<R: Record>(tx: &mut Tx<'_>, vm: VmId) -> Result<(), StoreError> {
    match tx.delete::<R>(&vm.to_string(), Expect::Any) {
        Err(StoreError::Missing) => Ok(()),
        result => result,
    }
}

/// Whether the other node may or may not have acted on what it was asked.
pub fn is_unanswered(problem: &Problem) -> bool {
    matches!(
        problem.code,
        ProblemCode::Unreachable | ProblemCode::Timeout
    )
}

/// Whether the same report may be accepted later.
pub fn is_transient(problem: &Problem) -> bool {
    let codes = [
        ProblemCode::Misdirected,
        ProblemCode::ProofStale,
        ProblemCode::RateLimited,
    ];
    problem.status >= 500 || codes.contains(&problem.code)
}
