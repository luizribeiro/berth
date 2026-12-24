use std::{
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::mpsc,
    thread::{self, JoinHandle},
};

use tokio::sync::oneshot;

use crate::{StoreError, database::Database};

type Job = Box<dyn FnOnce(&Database) + Send>;

/// A thread that owns a connection and runs one closure after another on it.
pub struct Worker {
    jobs: Option<mpsc::Sender<Job>>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn spawn(name: &str, database: Database) -> io::Result<Self> {
        let (jobs, queue) = mpsc::channel::<Job>();
        let thread = thread::Builder::new().name(name.into()).spawn(move || {
            for job in queue {
                // The transaction of a closure that panics is rolled back while it unwinds, so
                // the connection stays good for the next one.
                if catch_unwind(AssertUnwindSafe(|| job(&database))).is_err() {
                    tracing::error!("a closure given to the store panicked");
                }
            }
        })?;
        Ok(Self {
            jobs: Some(jobs),
            thread: Some(thread),
        })
    }

    pub async fn run<R: Send + 'static>(
        &self,
        job: impl FnOnce(&Database) -> Result<R, StoreError> + Send + 'static,
    ) -> Result<R, StoreError> {
        let (reply, result) = oneshot::channel();
        let job = Box::new(move |database: &Database| {
            // Nobody may be waiting any more.
            let _ = reply.send(job(database));
        });
        self.jobs
            .as_ref()
            .ok_or(StoreError::Closed)?
            .send(job)
            .map_err(|_| StoreError::Closed)?;
        result.await.map_err(|_| StoreError::Closed)?
    }
}

/// Waits for the queue to drain, so the same process can open the store again at once.
impl Drop for Worker {
    fn drop(&mut self) {
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != thread::current().id()
        {
            // A panic was already reported.
            let _ = thread.join();
        }
    }
}
