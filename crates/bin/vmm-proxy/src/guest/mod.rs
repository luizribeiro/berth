//! The guest's way to the API. A connection carries one request, which berthd fetches over a connection
//! of its own.

mod http;
mod websocket;

use std::{
    collections::VecDeque,
    future::pending,
    io,
    os::fd::AsFd,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use berth_agent_proto::{ApiKey, GUEST_HTTP_LIMITS, GuestRoute};
use berth_api::ProblemCode;
use berth_vmm_proto::{BudgetMeter, GuestPolicy, GuestRefusal};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UnixStream, unix::OwnedReadHalf},
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    time::{Instant, sleep_until, timeout},
};

use self::{
    http::{Refused, Request},
    websocket::FrameFilter,
};
use crate::{
    clock::Clock,
    hub::Notice,
    sockets::{abandoned, drain, hung_up, offer},
};

/// For the agent to say the key, which it does at once.
const KEY_TIME: Duration = Duration::from_secs(5);
/// How many connections may be without the key at a time. The next one takes the place of the oldest,
/// so that somebody else in the guest who opens many keeps the agent out only while it speaks.
const MAX_STRANGERS: usize = 64;
/// For the whole head, and for each further piece of the body.
const READ_TIME: Duration = Duration::from_secs(15);
/// How long the guest may leave a piece of the answer unread.
const WRITE_TIME: Duration = Duration::from_secs(60);
/// For the final answer when the guest is still sending.
const FAREWELL: Duration = Duration::from_secs(2);
const CHUNK: usize = 16 << 10;
/// berthd's own limit is far below this.
const MAX_ANSWER_HEAD: usize = 64 << 10;

/// Closed until a policy comes, and again when berthd goes away. Only the guest's agent has the key,
/// so who in the guest may ask is up to the guest.
pub struct Door {
    key: Mutex<Option<ApiKey>>,
    strangers: Mutex<VecDeque<oneshot::Sender<()>>>,
    policy: watch::Receiver<Option<GuestPolicy>>,
    meter: Mutex<Option<(GuestPolicy, Meter)>>,
    slots: Arc<Semaphore>,
    upgrades: Vec<GuestRoute>,
    clock: Clock,
    notices: mpsc::Sender<Notice>,
}

type Meter = Arc<Mutex<BudgetMeter>>;

/// The place of a connection that has not said the key yet. Resolves when somebody else needs it.
pub type Stranger = oneshot::Receiver<()>;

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

/// Tells the guest why, and hangs up.
async fn farewell(guest: &mut UnixStream, refused: &Refused) {
    let farewell = async {
        guest.write_all(&http::answer(refused)).await?;
        guest.shutdown().await?;
        // Closing with something unread would take the answer away from the guest.
        drain(guest).await;
        io::Result::Ok(())
    };
    let _ = timeout(FAREWELL, farewell).await;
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
            key: Mutex::default(),
            strangers: Mutex::default(),
            policy,
            meter: Mutex::default(),
            slots: Arc::new(Semaphore::new(GUEST_HTTP_LIMITS.max_conns)),
            upgrades: http::upgrades(),
            clock,
            notices,
        }
    }

    /// For an agent that has just said hello. Whoever had a key before, such as the agent of the run
    /// before a restart of the guest, needs the new one.
    pub fn new_key(&self) -> ApiKey {
        let key = ApiKey::new(rand::random());
        *locked(&self.key) = Some(key.clone());
        key
    }

    /// Room for one more connection. This never waits and there is never more than so much, or a guest
    /// could fill the memory of the proxy.
    pub fn enter(&self) -> Stranger {
        let (place, stranger) = oneshot::channel();
        let mut strangers = locked(&self.strangers);
        strangers.retain(|place| !place.is_closed());
        if strangers.len() == MAX_STRANGERS {
            strangers.pop_front();
        }
        strangers.push_back(place);
        stranger
    }

    pub async fn serve(self: Arc<Self>, mut guest: UnixStream, mut stranger: Stranger) {
        let slot = tokio::select! {
            _ = &mut stranger => return,
            slot = self.admit_agent(&mut guest) => slot,
        };
        let _slot = match slot {
            Ok(slot) => slot,
            Err(End::Refused(refused)) => {
                let goodbye = async {
                    self.report(&refused).await;
                    farewell(&mut guest, &refused).await;
                };
                tokio::select! {
                    _ = stranger => {}
                    () = goodbye => {}
                }
                return;
            }
            Err(_) => return,
        };
        drop(stranger);
        let Err(End::Refused(refused)) = self.handle(&mut guest).await else {
            return;
        };
        // While there is no policy nobody listens, and it is not the guest's fault.
        if refused.code != ProblemCode::Unavailable {
            self.report(&refused).await;
        }
        farewell(&mut guest, &refused).await;
    }

    /// Only who has said the key gets one of the slots.
    async fn admit_agent(&self, guest: &mut UnixStream) -> Result<OwnedSemaphorePermit, End> {
        let (mut said, mut length) = ([0; ApiKey::LEN], 0);
        let key = async {
            while length < said.len() {
                match guest.read(&mut said[length..]).await {
                    Ok(0) | Err(_) => break,
                    Ok(more) => length += more,
                }
            }
        };
        let _ = timeout(KEY_TIME, key).await;
        if length == 0 {
            return Err(End::Gone);
        }
        // Whoever knows of no key may well say less than one is long.
        let is_whole = length == said.len();
        let is_key = locked(&self.key).as_ref().is_some_and(|key| key.is(&said));
        if !(is_whole && is_key) {
            return Err(End::Refused(Refused::before_reading(
                ProblemCode::Forbidden,
                GuestRefusal::WithoutKey,
                "only the guest's agent can connect here; programs use /run/berth-guest/api.sock",
            )));
        }
        let slot = Arc::clone(&self.slots).try_acquire_owned();
        slot.map_err(|_| {
            End::Refused(Refused::before_reading(
                ProblemCode::RateLimited,
                GuestRefusal::TooManyConnections,
                "this VM has too many connections to the API",
            ))
        })
    }

    async fn report(&self, refused: &Refused) {
        let notice = Notice::GuestRefused(refused.notice());
        let _ = self.notices.send(notice).await;
    }

    async fn handle(&self, guest: &mut UnixStream) -> Result<(), End> {
        let (request, rest) = timeout(READ_TIME, self.read_head(guest)).await??;
        let _running = self.admit(&request).map_err(End::Refused)?;

        let (offer, offered) = offer();
        let notice = Notice::GuestConnection(offer);
        self.notices.send(notice).await.map_err(|_| End::Gone)?;
        let mut berthd = offered.fetched().await.ok_or(End::Gone)?;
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
        let mut deadline = None;
        loop {
            filter.filter(&bytes, &mut checked).map_err(|_| End::Gone)?;
            // A fast exec can leave its exit status and close frame queued while
            // the guest's stdin EOF already encounters a broken pipe.
            if deadline.is_none() && to_berthd.write_all(&checked).await.is_err() {
                deadline = Some(Instant::now() + FAREWELL);
            }
            checked.clear();
            bytes.resize(CHUNK, 0);
            let read = from_guest.read(&mut bytes);
            let count = match deadline {
                None => read.await?,
                Some(end) => tokio::select! {
                    biased;
                    () = sleep_until(end) => return Err(End::Gone),
                    count = read => count?,
                },
            };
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

#[cfg(test)]
mod tests {
    use super::*;
    use berth_transport::ApiStream;
    use berth_types::{StreamChannel, StreamControl};
    use tokio::task::JoinHandle;

    async fn closed_input() -> (UnixStream, UnixStream, JoinHandle<bool>) {
        let (mut client, mut guest) = UnixStream::pair().unwrap();
        let (mut berthd, mut server) = UnixStream::pair().unwrap();
        // A fast command can finish before the first input frame reaches berthd.
        // Force the same broken pipe while keeping its answer under test control.
        berthd.shutdown().await.unwrap();
        let relay = tokio::spawn(async move { splice(&mut guest, berthd, &[]).await.is_ok() });
        let head = b"HTTP/1.1 101 Switching Protocols\r\n\r\n";
        server.write_all(head).await.unwrap();
        let mut reply = vec![0; head.len()];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, head);
        (client, server, relay)
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_stdin_eof_does_not_discard_the_exit_status() {
        let (client, server, mut relay) = closed_input().await;
        let mut caller = ApiStream::client(Box::new(client)).await;
        let eof = serde_json::to_vec(&StreamControl::StdinEof).unwrap();
        caller
            .send(StreamChannel::Control, eof.into())
            .await
            .unwrap();
        assert!(
            timeout(Duration::from_millis(10), &mut relay)
                .await
                .is_err(),
            "relay discarded the reply"
        );

        let mut response = ApiStream::server(Box::new(server)).await;
        let exit = StreamControl::Exited {
            code: Some(0),
            signal: None,
        };
        let data = serde_json::to_vec(&exit).unwrap();
        response
            .send(StreamChannel::Control, data.into())
            .await
            .unwrap();
        response.close().await.unwrap();
        let (channel, bytes) = caller.recv().await.unwrap().unwrap();
        assert_eq!(channel, StreamChannel::Control);
        assert_eq!(
            serde_json::from_slice::<StreamControl>(&bytes).unwrap(),
            exit
        );
        assert_eq!(caller.recv().await.unwrap(), None);
        assert!(relay.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn late_input_cannot_keep_the_stream_open() {
        let (mut client, _server, mut relay) = closed_input().await;
        let ping = b"\x89\x80\x00\x00\x00\x00";
        client.write_all(ping).await.unwrap();
        assert!(timeout(FAREWELL / 2, &mut relay).await.is_err());
        client.write_all(ping).await.unwrap();
        assert!(!timeout(FAREWELL * 3 / 4, relay).await.unwrap().unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn malformed_frames_and_disconnects_still_end_the_reply_at_once() {
        for disconnect in [false, true] {
            let (mut client, _server, mut relay) = closed_input().await;
            client.write_all(b"\x89\x80\x00\x00\x00\x00").await.unwrap();
            assert!(
                timeout(Duration::from_millis(10), &mut relay)
                    .await
                    .is_err()
            );
            if disconnect {
                drop(client);
            } else {
                client.write_all(b"\x89\x00").await.unwrap();
            }
            assert!(!timeout(FAREWELL / 2, relay).await.unwrap().unwrap());
        }
    }
}
