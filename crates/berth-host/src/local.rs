use std::sync::{Arc, Mutex, PoisonError};

use berth_hostfx::{Executor, UnitManager};
use berth_privd_proto::{HostRefusal, HostRequest, HostResult, RefusalKind};

/// Runs an executor on blocking threads.
pub struct Local<U: UnitManager> {
    executor: Arc<Executor<U>>,
    /// One lock for each half, so a long copy of an image does not delay a start.
    core: Arc<Mutex<()>>,
    storage: Arc<Mutex<()>>,
}

impl<U: UnitManager + 'static> Local<U> {
    pub fn new(executor: Executor<U>) -> Self {
        Self {
            executor: Arc::new(executor),
            core: Arc::default(),
            storage: Arc::default(),
        }
    }

    pub fn executor(&self) -> &Executor<U> {
        &self.executor
    }

    pub async fn call(&self, request: HostRequest) -> HostResult {
        let half = match &request {
            HostRequest::Core(_) => Arc::clone(&self.core),
            HostRequest::Storage(_) => Arc::clone(&self.storage),
        };
        let executor = Arc::clone(&self.executor);
        tokio::task::spawn_blocking(move || {
            let _turn = half.lock().unwrap_or_else(PoisonError::into_inner);
            executor.handle(request)
        })
        .await
        .unwrap_or_else(|error| {
            Err(HostRefusal::new(
                RefusalKind::Internal,
                format!("the request was not finished: {error}"),
            ))
        })
    }
}
