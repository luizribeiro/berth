use tokio::task::{AbortHandle, JoinHandle};

/// A task that ends with its owner.
pub struct Task(AbortHandle);

impl Task {
    pub fn spawn(future: impl Future<Output = ()> + Send + 'static) -> Self {
        Self::adopt(&tokio::spawn(future))
    }

    pub fn adopt<T>(task: &JoinHandle<T>) -> Self {
        Self(task.abort_handle())
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}
