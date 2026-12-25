//! Shares the connections of a listener out among its peers, so that none can keep the others out.

use std::{
    collections::{BTreeMap, BTreeSet},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
};

use async_trait::async_trait;
use berth_transport::{BoxIo, Incoming, Listener, PeerIdentity, ServerLimits};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::api::Spender;

/// As many as the requests that anybody may have running.
const EACH: usize = 256;
/// Connections that are left when all others together have as many as they may.
const RESERVED: usize = 64;

#[derive(Default)]
struct Taken {
    by: BTreeMap<Spender, usize>,
    all: usize,
}

pub struct Seats {
    listener: Arc<dyn Listener>,
    /// Accounts that could stop berthd anyway. They always get in.
    trusted: BTreeSet<u32>,
    all: usize,
    taken: Arc<Mutex<Taken>>,
}

fn lock(taken: &Mutex<Taken>) -> MutexGuard<'_, Taken> {
    taken.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Seat {
    taken: Arc<Mutex<Taken>>,
    of: Spender,
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut taken = lock(&self.taken);
        taken.all -= 1;
        if let Some(own) = taken.by.get_mut(&self.of) {
            *own -= 1;
            if *own == 0 {
                taken.by.remove(&self.of);
            }
        }
    }
}

impl Seats {
    pub fn new(listener: Arc<dyn Listener>, trusted: BTreeSet<u32>, limits: ServerLimits) -> Self {
        Self {
            listener,
            trusted,
            all: limits.connections.saturating_sub(RESERVED),
            taken: Arc::default(),
        }
    }

    fn take(&self, peer: &PeerIdentity) -> Option<Seat> {
        let of = Spender::peer(peer);
        let mut taken = lock(&self.taken);
        let own = taken.by.get(&of).copied().unwrap_or(0);
        if own >= EACH || taken.all >= self.all {
            return None;
        }
        taken.by.insert(of.clone(), own + 1);
        taken.all += 1;
        Some(Seat {
            taken: self.taken.clone(),
            of,
        })
    }
}

#[async_trait]
impl Listener for Seats {
    async fn accept(&self) -> Option<Incoming> {
        loop {
            let Incoming { io, peer } = self.listener.accept().await?;
            if matches!(peer, PeerIdentity::Unix { uid, .. } if self.trusted.contains(&uid)) {
                return Some(Incoming { io, peer });
            }
            let Some(seat) = self.take(&peer) else {
                tracing::debug!(?peer, "hung up on a peer that has too many connections");
                continue;
            };
            let io = Box::new(Seated { io, _seat: seat });
            return Some(Incoming { io, peer });
        }
    }
}

/// Keeps its seat until it is closed, also after it became a console.
struct Seated {
    io: BoxIo,
    _seat: Seat,
}

impl AsyncRead for Seated {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buffer)
    }
}

impl AsyncWrite for Seated {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        slices: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write_vectored(cx, slices)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, time::Duration};

    use berth_transport::{send, serve};
    use bytes::Bytes;
    use http::{Request, Response};
    use http_body_util::Empty;
    use hyper::service::service_fn;
    use tokio::{
        io::DuplexStream,
        sync::{Mutex as AsyncMutex, mpsc},
        time::timeout,
    };

    use super::*;

    struct Queue(AsyncMutex<mpsc::UnboundedReceiver<Incoming>>);

    #[async_trait]
    impl Listener for Queue {
        async fn accept(&self) -> Option<Incoming> {
            self.0.lock().await.recv().await
        }
    }

    fn door() -> (mpsc::UnboundedSender<Incoming>, Seats) {
        let (street, queue) = mpsc::unbounded_channel();
        let queue = Queue(AsyncMutex::new(queue));
        let seats = Seats::new(Arc::new(queue), [0, 7].into(), ServerLimits::default());
        (street, seats)
    }

    fn knock(street: &mpsc::UnboundedSender<Incoming>, uid: u32) -> DuplexStream {
        let (ours, theirs) = tokio::io::duplex(1 << 10);
        let incoming = Incoming {
            io: Box::new(theirs),
            peer: PeerIdentity::Unix {
                uid,
                gid: uid,
                pid: None,
            },
        };
        assert!(street.send(incoming).is_ok());
        ours
    }

    /// The connections of whoever knocked and got in.
    async fn let_in(seats: &Seats) -> Vec<Incoming> {
        let mut inside = Vec::new();
        while let Ok(incoming) = timeout(Duration::from_millis(50), seats.accept()).await {
            inside.extend(incoming);
        }
        inside
    }

    #[tokio::test]
    async fn nobody_has_more_than_its_share() {
        let (street, seats) = door();
        for _ in 0..2 * EACH {
            knock(&street, 1000);
        }
        let mut inside = let_in(&seats).await;
        assert_eq!(inside.len(), EACH);
        knock(&street, 1000);
        knock(&street, 1001);
        assert_eq!(let_in(&seats).await.len(), 1);
        inside.pop();
        knock(&street, 1000);
        inside.extend(let_in(&seats).await);
        assert_eq!(inside.len(), EACH);
        drop(inside);
        assert!(lock(&seats.taken).by.is_empty());
    }

    #[tokio::test]
    async fn an_administrator_is_answered_while_all_others_hold_what_they_can() {
        let (street, seats) = door();
        let limits = ServerLimits::default();
        let service =
            service_fn(async |_| Ok::<_, Infallible>(Response::new(Empty::<Bytes>::new())));
        let _others: Vec<_> = (0..2 * limits.connections)
            .map(|n| knock(&street, 1000 + u32::try_from(n % 50).unwrap()))
            .collect();
        let ask = async {
            for uid in [0, 7] {
                let request = Request::get("/").body(Empty::<Bytes>::new()).unwrap();
                let reply = send(Box::new(knock(&street, uid)), request).await;
                assert!(reply.unwrap().status().is_success(), "{uid}");
            }
        };
        tokio::select! {
            () = serve(&seats, service, limits, std::future::pending()) => panic!("it closed"),
            answered = timeout(Duration::from_secs(5), ask) => answered.unwrap(),
        }
    }
}
