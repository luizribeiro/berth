//! The guest's way to the API. A connection carries one request, which goes to berthd over a socket of
//! its own that the control connection hands over.

mod http;
mod websocket;

use std::{
    future::pending,
    io,
    os::fd::{AsFd, OwnedFd},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use berth_agent_proto::{GUEST_HTTP_LIMITS, GuestRoute};
use berth_api::ProblemCode;
use berth_vmm_proto::{BudgetMeter, GuestPolicy, GuestRefusal, GuestRefused};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UnixStream, unix::OwnedReadHalf},
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch},
    time::timeout,
};

use self::{
    http::{Refused, Request},
    websocket::FrameFilter,
};
use crate::{
    clock::Clock,
    hub::Notice,
    sockets::{abandoned, drain, hung_up, stream_pair},
};

/// For the whole head, and for each further piece of the body.
const READ_TIME: Duration = Duration::from_secs(15);
/// How long the guest may leave a piece of the answer unread.
const WRITE_TIME: Duration = Duration::from_secs(60);
/// For the guest to read a refusal while it is still sending.
const FAREWELL: Duration = Duration::from_secs(2);
const CHUNK: usize = 16 << 10;
/// berthd's own limit is far below this.
const MAX_ANSWER_HEAD: usize = 64 << 10;

/// Closed until a policy comes, and again when berthd goes away.
pub struct Door {
    policy: watch::Receiver<Option<GuestPolicy>>,
    meter: Mutex<Option<(GuestPolicy, Meter)>>,
    slots: Arc<Semaphore>,
    upgrades: Vec<GuestRoute>,
    clock: Clock,
    notices: mpsc::Sender<Notice>,
}

type Meter = Arc<Mutex<BudgetMeter>>;

/// One request that the budget counts for as long as this lives.
struct Running(Meter);

impl Drop for Running {
    fn drop(&mut self) {
        locked(&self.0).finish();
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

enum End {
    Refused(Refused),
    /// Nobody is left to tell about it.
    Gone,
}

impl From<io::Error> for End {
    fn from(_: io::Error) -> Self {
        Self::Gone
    }
}

impl From<tokio::time::error::Elapsed> for End {
    fn from(_: tokio::time::error::Elapsed) -> Self {
        Self::Gone
    }
}

impl Door {
    pub fn new(
        policy: watch::Receiver<Option<GuestPolicy>>,
        clock: Clock,
        notices: mpsc::Sender<Notice>,
    ) -> Self {
        Self {
            policy,
            meter: Mutex::default(),
            slots: Arc::new(Semaphore::new(GUEST_HTTP_LIMITS.max_conns)),
            upgrades: http::upgrades(),
            clock,
            notices,
        }
    }

    /// Room for one more connection. A guest that gets none has its answer when this returns: with a
    /// task or a place in a queue for each, it could fill the memory of the proxy.
    pub fn enter(&self, guest: &UnixStream) -> Result<OwnedSemaphorePermit, GuestRefused> {
        Arc::clone(&self.slots).try_acquire_owned().map_err(|_| {
            let refused = Refused::before_reading(
                ProblemCode::RateLimited,
                GuestRefusal::TooManyConnections,
                "this VM has too many connections to the API",
            );
            let _ = guest.try_write(&http::answer(&refused));
            refused.notice()
        })
    }

    pub async fn serve(self: Arc<Self>, mut guest: UnixStream, _slot: OwnedSemaphorePermit) {
        let Err(End::Refused(refused)) = self.handle(&mut guest).await else {
            return;
        };
        // While there is no policy nobody listens, and it is not the guest's fault.
        if refused.code != ProblemCode::Unavailable {
            self.report(&refused).await;
        }
        let farewell = async {
            guest.write_all(&http::answer(&refused)).await?;
            guest.shutdown().await?;
            // Closing with something unread would take the answer away from the guest.
            drain(&mut guest).await;
            io::Result::Ok(())
        };
        let _ = timeout(FAREWELL, farewell).await;
    }

    async fn report(&self, refused: &Refused) {
        let notice = Notice::GuestRefused(refused.notice());
        let _ = self.notices.send(notice).await;
    }

    async fn handle(&self, guest: &mut UnixStream) -> Result<(), End> {
        let (request, rest) = timeout(READ_TIME, self.read_head(guest)).await??;
        let _running = self.admit(&request).map_err(End::Refused)?;

        let (mut berthd, theirs) = stream_pair()?;
        self.hand_over(theirs).await?;
        // berthd may answer and hang up before it has read everything.
        let _ = berthd.write_all(&request.head()).await;
        if request.waits && rest.len() < request.body {
            guest.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
        }
        let body = &rest[..rest.len().min(request.body)];
        let _ = berthd.write_all(body).await;
        let is_read = copy_body(guest, &mut berthd, request.body - body.len()).await?;

        if request.upgrade {
            let early = &rest[request.body.min(rest.len())..];
            let state = guest.as_fd().try_clone_to_owned()?;
            return tokio::select! {
                result = splice(guest, berthd, early) => result,
                () = abandoned(&state, pending()) => Err(End::Gone),
            };
        }
        let (mut from_guest, mut to_guest) = guest.split();
        let gone = async {
            // Whatever else it sends now is nobody's request.
            drain(&mut from_guest).await;
            // A guest that has said everything may still wait for the answer.
            hung_up(from_guest.as_ref()).await;
        };
        let passed = tokio::select! {
            result = pass_on(&mut berthd, &mut to_guest) => result,
            () = gone => return Err(End::Gone),
        };
        if !is_read {
            let farewell = async {
                guest.shutdown().await?;
                // Closing with something unread would take the answer away from the guest.
                drain(guest).await;
                io::Result::Ok(())
            };
            let _ = timeout(FAREWELL, farewell).await;
        }
        passed
    }

    async fn hand_over(&self, stream: OwnedFd) -> Result<(), End> {
        let notice = Notice::GuestConnection(stream);
        self.notices.send(notice).await.map_err(|_| End::Gone)
    }

    /// Returns also what came after the head.
    async fn read_head(&self, guest: &mut UnixStream) -> Result<(Request, Vec<u8>), End> {
        let mut bytes = Vec::with_capacity(1024);
        loop {
            // Not more than fits, so that a head that is too large is noticed as such.
            let room = GUEST_HTTP_LIMITS.max_head - bytes.len();
            if guest.take(room as u64).read_buf(&mut bytes).await? == 0 {
                return Err(End::Gone);
            }
            let read = Request::read(&bytes, &self.upgrades).map_err(End::Refused)?;
            if let Some((request, length)) = read {
                return Ok((request, bytes.split_off(length)));
            }
        }
    }

    fn admit(&self, request: &Request) -> Result<Running, Refused> {
        let refuse = |code, detail| Refused {
            code,
            reason: GuestRefusal::OverBudget,
            detail,
            method: request.method().to_owned(),
            target: request.target().to_owned(),
        };
        let policy = *self.policy.borrow();
        let Some(policy) = policy.filter(|policy| policy.self_enabled) else {
            let detail = "this VM cannot reach the API now";
            return Err(refuse(ProblemCode::Unavailable, detail));
        };
        let now = self.clock.now();
        let meter = {
            let mut known = locked(&self.meter);
            match &*known {
                Some((same, meter)) if *same == policy => Arc::clone(meter),
                _ => {
                    let meter = Arc::new(Mutex::new(BudgetMeter::new(policy.budget, now)));
                    *known = Some((policy, Arc::clone(&meter)));
                    meter
                }
            }
        };
        if locked(&meter).start(now) {
            Ok(Running(meter))
        } else {
            let detail = "this VM asks too much of the API";
            Err(refuse(ProblemCode::RateLimited, detail))
        }
    }
}

/// `false` when berthd does not want the rest, because it has answered already.
async fn copy_body(
    guest: &mut UnixStream,
    berthd: &mut UnixStream,
    mut left: usize,
) -> Result<bool, End> {
    let mut buffer = vec![0; CHUNK];
    while left > 0 {
        let room = left.min(CHUNK);
        let count = timeout(READ_TIME, guest.read(&mut buffer[..room])).await??;
        if count == 0 {
            return Err(End::Gone);
        }
        if berthd.write_all(&buffer[..count]).await.is_err() {
            return Ok(false);
        }
        left -= count;
    }
    Ok(true)
}

/// berthd's answer needs no check. A guest that stops reading it loses the connection.
async fn pass_on(
    berthd: &mut (impl AsyncRead + Unpin),
    guest: &mut (impl AsyncWrite + Unpin),
) -> Result<(), End> {
    let mut buffer = vec![0; CHUNK];
    loop {
        let count = berthd.read(&mut buffer).await?;
        if count == 0 {
            guest.shutdown().await?;
            return Ok(());
        }
        timeout(WRITE_TIME, guest.write_all(&buffer[..count])).await??;
    }
}

/// Until berthd has agreed to the upgrade, nothing more goes to it: it would read what the guest
/// sends as another request.
async fn splice(guest: &mut UnixStream, berthd: UnixStream, early: &[u8]) -> Result<(), End> {
    let (mut from_berthd, mut to_berthd) = berthd.into_split();
    let (mut from_guest, mut to_guest) = guest.split();
    let answer = read_answer(&mut from_berthd).await?;
    timeout(WRITE_TIME, to_guest.write_all(&answer)).await??;
    let mut output = std::pin::pin!(pass_on(&mut from_berthd, &mut to_guest));
    if !is_upgrade(&answer) {
        return output.await;
    }
    let mut filter = FrameFilter::default();
    let input = async {
        let mut checked = Vec::new();
        let mut bytes = early.to_vec();
        loop {
            filter.filter(&bytes, &mut checked).map_err(|_| End::Gone)?;
            to_berthd.write_all(&checked).await?;
            checked.clear();
            bytes.resize(CHUNK, 0);
            let count = from_guest.read(&mut bytes).await?;
            if count == 0 {
                return Err(End::Gone);
            }
            bytes.truncate(count);
        }
    };
    tokio::select! {
        result = &mut output => result,
        result = input => result,
    }
}

async fn read_answer(berthd: &mut OwnedReadHalf) -> Result<Vec<u8>, End> {
    let mut answer = Vec::with_capacity(1024);
    loop {
        if berthd.read_buf(&mut answer).await? == 0 || answer.len() > MAX_ANSWER_HEAD {
            return Err(End::Gone);
        }
        if answer.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            return Ok(answer);
        }
    }
}

fn is_upgrade(answer: &[u8]) -> bool {
    answer.starts_with(b"HTTP/1.1 101 ")
}
