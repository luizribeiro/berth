use std::sync::{Arc, Mutex, PoisonError};

use berth_hostfx::{Executor, UnitManager};
use berth_privd_proto::{CoreRequest, HostRefusal, HostRequest, HostResult, RefusalKind};

use crate::looks::Looks;

/// Runs an executor on blocking threads.
pub struct Local<U: UnitManager> {
    executor: Arc<Executor<U>>,
    /// One lock for each half, so a long copy of an image does not delay a start.
    core: Arc<Mutex<()>>,
    storage: Arc<Mutex<()>>,
    looks: Looks,
}

impl<U: UnitManager + 'static> Local<U> {
    pub fn new(executor: Executor<U>) -> Self {
        Self {
            executor: Arc::new(executor),
            core: Arc::default(),
            storage: Arc::default(),
            looks: Looks::default(),
        }
    }

    pub fn executor(&self) -> &Executor<U> {
        &self.executor
    }

    pub async fn call(&self, request: HostRequest) -> HostResult {
        let half = match &request {
            HostRequest::Core(_) => &self.core,
            HostRequest::Storage(_) => &self.storage,
        };
        let is_look = matches!(request, HostRequest::Core(CoreRequest::UnitStates));
        let reply = async {
            let reply = self.in_turn(half, |executor| executor.handle(request));
            reply.await?
        };
        if is_look {
            self.looks.share(reply).await
        } else {
            reply.await
        }
    }

    pub async fn release_units(&self) -> Result<(), HostRefusal> {
        let released = self.in_turn(&self.core, |executor| executor.release_units());
        Ok(released.await??)
    }

    async fn in_turn<T: Send + 'static>(
        &self,
        half: &Arc<Mutex<()>>,
        work: impl FnOnce(&Executor<U>) -> T + Send + 'static,
    ) -> Result<T, HostRefusal> {
        let (half, executor) = (Arc::clone(half), Arc::clone(&self.executor));
        let done = tokio::task::spawn_blocking(move || {
            let _turn = half.lock().unwrap_or_else(PoisonError::into_inner);
            work(&executor)
        });
        done.await.map_err(|error| {
            HostRefusal::new(
                RefusalKind::Internal,
                format!("the request was not finished: {error}"),
            )
        })
    }
}
