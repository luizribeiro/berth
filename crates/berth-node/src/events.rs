use berth_api::{Event, EventQuery, Problem};
use tokio::sync::{broadcast::error::RecvError, mpsc};

use crate::Node;

const PAGE: u32 = 256;

impl Node {
    /// Reads from the store, however slow the caller is. The broadcast only says that there is more.
    pub async fn follow(&self, query: EventQuery) -> Result<mpsc::Receiver<Event>, Problem> {
        let store = self.deps.store.clone();
        let mut news = store.watch();
        let mut seen = match query.since {
            Some(since) => since,
            None => store.read(|tx| tx.last_event()).await?,
        };
        let (events, receiver) = mpsc::channel(PAGE as usize);
        tokio::spawn(async move {
            loop {
                let page = match store.read(move |tx| tx.events_since(seen, PAGE)).await {
                    Ok(page) => page,
                    Err(error) => {
                        tracing::warn!(%error, "cannot read events");
                        return;
                    }
                };
                let is_last = page.len() < PAGE as usize;
                for event in page {
                    seen = event.seq;
                    let wanted = query.project.is_none() || event.project == query.project;
                    if wanted && events.send(event).await.is_err() {
                        return;
                    }
                }
                if !is_last {
                    continue;
                }
                tokio::select! {
                    () = events.closed() => return,
                    next = news.recv() => if matches!(next, Err(RecvError::Closed)) {
                        return;
                    },
                }
            }
        });
        Ok(receiver)
    }
}
