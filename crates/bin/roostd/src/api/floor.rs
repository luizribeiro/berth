//! Keeps a proof from being used a second time after a restart, which forgets the nonces.

use std::sync::{Mutex, PoisonError};

use roost_api::Problem;
use roost_auth::ReplayFloor;
use roost_service::Deps;
use roost_store::{Expect, Record};
use roost_types::UnixMillis;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FloorRow {
    floor: UnixMillis,
}

const KEY: &str = "requests";

impl Record for FloorRow {
    const KIND: &'static str = "replayFloor";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        KEY.to_owned()
    }
}

pub struct Floor {
    deps: Deps,
    known: Mutex<ReplayFloor>,
    /// Lets one request write at a time. The others then mostly find nothing left to store.
    writing: AsyncMutex<()>,
    /// Proofs that were signed earlier may have been used before the start.
    pub started: UnixMillis,
}

impl Floor {
    pub async fn load(deps: Deps) -> Result<Self, Problem> {
        let stored = deps.store.read(|tx| tx.get::<FloorRow>(KEY)).await?;
        let stored = stored.map_or(UnixMillis(0), |row| row.record.floor);
        let known = ReplayFloor::new(stored);
        Ok(Self {
            started: known.started(deps.clock.now()),
            known: Mutex::new(known),
            writing: AsyncMutex::default(),
            deps,
        })
    }

    fn missing(&self, iat: UnixMillis) -> Option<UnixMillis> {
        let known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        known.raise(iat, self.deps.clock.now())
    }

    /// Returns once a later start would refuse whatever was signed at `iat`.
    pub async fn cover(&self, iat: UnixMillis, only_looks: bool) -> Result<(), Problem> {
        if self.missing(iat).is_none() {
            return Ok(());
        }
        let _writing = self.writing.lock().await;
        let Some(floor) = self.missing(iat) else {
            return Ok(());
        };
        let store = &self.deps.store;
        store
            .write(move |tx| {
                // A stop from another device may be what makes room on a full disk.
                if !only_looks {
                    tx.use_reserve();
                }
                tx.put(&FloorRow { floor }, Expect::Any)
            })
            .await?;
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        known.stored(floor);
        Ok(())
    }
}
