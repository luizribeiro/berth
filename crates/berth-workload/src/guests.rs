//! The connections of guests, and what each guest may ask for.

use std::{
    collections::BTreeMap,
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
};

use async_trait::async_trait;
use berth_auth::{
    AccessRequest, AuthContext, GrantEntry, GuestExposure, OwnerLink, PolicyKind, Principal,
    PrivilegeSet, Target, WorkloadId, authorize, grant_of,
};
use berth_transport::{BoxIo, Incoming, Listener};
use berth_types::{Millis, NodeId, UniqueName, VmId};
use berth_vmm_proto::{BudgetMeter, GuestBudget, GuestRefusal};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{Mutex as AsyncMutex, mpsc},
    time::Instant,
};
use tokio_util::sync::{CancellationToken, DropGuard, WaitForCancellationFutureOwned};

const BACKLOG: usize = 64;

/// Consoles stay open, so this is more than the requests that a proxy lets run at once.
const CONNECTIONS: usize = 32;

/// For connections, each of which carries one request of a well-behaved proxy.
///
/// The proxy counts first. This only has to hold if a guest took its proxy over, and must not refuse
/// what the proxy let pass because the two see it at different times.
const BUDGET: GuestBudget = GuestBudget {
    requests_per_second: 40,
    burst: 80,
    concurrent: u32::MAX,
};

/// Hands what guests opened to berthd, which serves it like any other listener.
pub struct GuestListener {
    incoming: AsyncMutex<mpsc::Receiver<Incoming>>,
}

pub fn listener() -> (mpsc::Sender<Incoming>, Arc<GuestListener>) {
    let (sender, incoming) = mpsc::channel(BACKLOG);
    let incoming = AsyncMutex::new(incoming);
    (sender, Arc::new(GuestListener { incoming }))
}

#[async_trait]
impl Listener for GuestListener {
    async fn accept(&self) -> Option<Incoming> {
        self.incoming.lock().await.recv().await
    }
}

/// A connection that can be cut from outside, also after it became a console.
///
/// Each direction waits for the cut on its own, because they may be polled by different tasks.
struct Tether {
    io: BoxIo,
    read_cut: Pin<Box<WaitForCancellationFutureOwned>>,
    write_cut: Pin<Box<WaitForCancellationFutureOwned>>,
    _closed: DropGuard,
}

/// The end of a connection that its guard holds.
pub struct Leash {
    /// Cancelled once nobody uses the connection any more.
    pub closed: CancellationToken,
    /// Ends the connection when it is cancelled or dropped.
    _cut: DropGuard,
}

pub fn tether(io: BoxIo) -> (BoxIo, Leash) {
    let (cut, closed) = (CancellationToken::new(), CancellationToken::new());
    let wait = || Box::pin(cut.clone().cancelled_owned());
    let tether = Tether {
        io,
        read_cut: wait(),
        write_cut: wait(),
        _closed: closed.clone().drop_guard(),
    };
    let leash = Leash {
        closed,
        _cut: cut.drop_guard(),
    };
    (Box::new(tether), leash)
}

fn check(
    cut: &mut Pin<Box<WaitForCancellationFutureOwned>>,
    cx: &mut Context<'_>,
) -> io::Result<()> {
    match cut.as_mut().poll(cx) {
        Poll::Ready(()) => Err(io::ErrorKind::ConnectionReset.into()),
        Poll::Pending => Ok(()),
    }
}

impl AsyncRead for Tether {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        check(&mut self.read_cut, cx)?;
        Pin::new(&mut self.io).poll_read(cx, buffer)
    }
}

impl AsyncWrite for Tether {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        check(&mut self.write_cut, cx)?;
        Pin::new(&mut self.io).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        check(&mut self.write_cut, cx)?;
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        check(&mut self.write_cut, cx)?;
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// Who a guest was and what it could do at some moment.
pub struct Found {
    pub at: Instant,
    pub who: WorkloadId,
    pub reach: Arc<Reach>,
}

/// Shared by all connections of a guest, so that many cost the node no more than one.
pub type LastFound = Arc<AsyncMutex<Option<Found>>>;

#[derive(Default)]
struct Guest {
    connections: usize,
    /// Survives a restart, so restarting does not refill it.
    meter: Option<BudgetMeter>,
    found: LastFound,
}

/// What the guests of this node use of the API.
#[derive(Default)]
pub struct Guests(Mutex<BTreeMap<VmId, Guest>>);

/// The right to one connection.
pub struct Seat<'a> {
    guests: &'a Guests,
    vm: VmId,
}

impl Drop for Seat<'_> {
    fn drop(&mut self) {
        if let Some(guest) = self.guests.lock().get_mut(&self.vm) {
            guest.connections = guest.connections.saturating_sub(1);
        }
    }
}

impl Guests {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<VmId, Guest>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lets the guest open another connection now, or says why not.
    pub fn seat(&self, vm: VmId, now: Millis) -> Result<Seat<'_>, GuestRefusal> {
        let mut guests = self.lock();
        let guest = guests.entry(vm).or_default();
        let meter = (guest.meter).get_or_insert_with(|| BudgetMeter::new(BUDGET, now));
        if !meter.start(now) {
            return Err(GuestRefusal::OverBudget);
        }
        meter.finish();
        if guest.connections >= CONNECTIONS {
            return Err(GuestRefusal::TooManyConnections);
        }
        guest.connections += 1;
        Ok(Seat { guests: self, vm })
    }

    pub fn found(&self, vm: VmId) -> LastFound {
        self.lock().entry(vm).or_default().found.clone()
    }

    /// Drops what is known about a VM that is gone.
    pub fn forget(&self, vm: VmId) {
        self.lock().remove(&vm);
    }
}

/// What a guest may do with the VMs it creates, by grant and by the node they run on.
pub type Reach = BTreeMap<(UniqueName, NodeId), PrivilegeSet>;

/// Asks [`authorize`] about children that do not exist, so that this can never say more than the
/// decision about a real one.
pub fn reach(cx: &AuthContext<'_>, who: &WorkloadId) -> Reach {
    let principal = Principal::Workload(who.clone());
    let vm = VmId::new(cx.now, rand::random());
    let grants = (cx.policy.grants.keys()).filter_map(|name| grant_of(cx, who, Some(name)).ok());
    let places = grants.flat_map(|grant| cx.nodes.keys().map(move |node| (grant.clone(), *node)));
    let held = |((which, grant), node): ((UniqueName, &GrantEntry), NodeId)| {
        let spec = &grant.entry.spec;
        let project = cx.policy.unique(PolicyKind::Project, &spec.project)?;
        let link = OwnerLink {
            vm,
            node,
            grant: Some(which.clone()),
            privileges: spec.privileges.clone(),
        };
        let chain = who.chain.child(link).ok()?;
        let child = Target::vm(vm, node, project, chain);
        let allowed = |privilege| {
            let request = AccessRequest {
                op: "vm.get",
                privilege,
                guest: GuestExposure::Granted,
                principal: &principal,
                target: &child,
                uses: &[],
                demand: None,
                grant: None,
                manager: None,
            };
            authorize(cx, &request).is_ok()
        };
        let privileges = spec.privileges.iter().copied();
        let held = privileges.filter(|held| allowed(*held)).collect();
        Some(((which, node), held))
    };
    places.filter_map(held).collect()
}

/// Whether everything in `before` is still in `now`.
pub fn kept(before: &Reach, now: &Reach) -> bool {
    let still = |at, held: &PrivilegeSet| match now.get(at) {
        Some(privileges) => held.is_subset(privileges),
        None => held.is_empty(),
    };
    before.iter().all(|(at, held)| still(at, held))
}

/// Who speaks for a VM of this node, from what the node knows about it.
pub fn guest_of(target: Target, me: NodeId) -> Option<WorkloadId> {
    let who = WorkloadId {
        vm: target.vm?,
        incarnation: target.incarnation?,
        node: target.node.filter(|node| *node == me)?,
        project: target.its_project()?,
        chain: target.chain?,
    };
    who.is_consistent().then_some(who)
}

#[cfg(test)]
mod tests {
    use berth_types::UnixMillis;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    use super::*;

    fn vm(n: u8) -> VmId {
        VmId::new(UnixMillis(n.into()), [n; 10])
    }

    #[tokio::test]
    async fn a_cut_ends_both_directions_while_they_wait() {
        let (ours, theirs) = duplex(16);
        let (io, leash) = tether(Box::new(theirs));
        let (mut read, mut write) = tokio::io::split(io);
        write.write_all(b"before").await.unwrap();
        let reader = tokio::spawn(async move { read.read_u8().await });
        tokio::task::yield_now().await;
        drop(leash);
        assert!(reader.await.unwrap().is_err());
        assert!(write.write_all(b"after").await.is_err());
        drop(ours);
    }

    #[tokio::test]
    async fn the_leash_learns_that_the_connection_was_closed() {
        let (_ours, theirs) = duplex(16);
        let (io, leash) = tether(Box::new(theirs));
        assert!(!leash.closed.is_cancelled());
        drop(io);
        leash.closed.cancelled().await;
    }

    #[test]
    fn a_guest_gets_a_limited_number_of_connections() {
        let guests = Guests::default();
        let sit = |n| guests.seat(vm(n), Millis(0));
        let mut seats: Vec<_> = (0..CONNECTIONS).map(|_| sit(1)).collect();
        assert!(seats.iter().all(Result::is_ok));
        assert_eq!(sit(1).err(), Some(GuestRefusal::TooManyConnections));
        assert!(sit(2).is_ok(), "guests do not share");
        seats.pop();
        assert!(sit(1).is_ok());
    }

    #[test]
    fn a_guest_that_floods_does_not_slow_another_down() {
        let guests = Guests::default();
        let sit = |n, at| guests.seat(vm(n), Millis(at)).map(drop);
        let passed = (0..1_000).filter(|_| sit(1, 0).is_ok()).count();
        assert_eq!(passed, 80);
        assert_eq!(sit(2, 0), Ok(()));
        assert_eq!(sit(1, 1), Err(GuestRefusal::OverBudget));
        assert_eq!(sit(1, 1_000), Ok(()));
    }
}
