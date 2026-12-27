use std::sync::atomic::{AtomicU64, Ordering};

use berth_privd_proto::HostResult;
use tokio::sync::Mutex;

/// Looks at which units there are. Every request about a VM needs one, and it takes the service
/// manager a while, during which it starts and stops nothing. So all who wait share the next one, or a
/// guest that asks a lot would hold up every VM of the host.
#[derive(Default)]
pub struct Looks {
    begun: AtomicU64,
    /// The number of the last look, and what it saw.
    last: Mutex<Option<(u64, HostResult)>>,
}

impl Looks {
    pub async fn share(&self, look: impl Future<Output = HostResult>) -> HostResult {
        // One that has begun may have missed what the caller knows of.
        let begun = self.begun.load(Ordering::SeqCst);
        let mut last = self.last.lock().await;
        if let Some((_, seen)) = last.as_ref().filter(|(number, _)| *number > begun) {
            return seen.clone();
        }
        let number = self.begun.fetch_add(1, Ordering::SeqCst) + 1;
        let seen = look.await;
        *last = Some((number, seen.clone()));
        seen
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use berth_privd_proto::{HostRefusal, RefusalKind};
    use tokio::{task::JoinSet, time::sleep};

    use super::*;

    /// A look that fails is shared as well: whatever keeps it from working takes its time, too.
    #[tokio::test]
    async fn all_who_wait_share_a_look_that_began_after_they_asked() {
        let (looks, world) = (Arc::new(Looks::default()), Arc::new(AtomicU64::new(0)));
        let count = Arc::new(AtomicU64::new(0));
        let mut callers = JoinSet::new();
        for _ in 0..50 {
            let (looks, world) = (Arc::clone(&looks), Arc::clone(&world));
            let count = Arc::clone(&count);
            callers.spawn(async move {
                // What this caller did before it asks.
                let done = world.fetch_add(1, Ordering::SeqCst) + 1;
                let look = async {
                    count.fetch_add(1, Ordering::SeqCst);
                    let seen = world.load(Ordering::SeqCst).to_string();
                    sleep(Duration::from_millis(20)).await;
                    Err(HostRefusal::new(RefusalKind::Internal, seen))
                };
                let seen = looks.share(look).await.unwrap_err();
                let seen: u64 = seen.message.parse().unwrap();
                assert!(seen >= done, "{seen} is older than {done}");
            });
        }
        callers.join_all().await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }
}
