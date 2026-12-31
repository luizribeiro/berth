use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{StreamExt, stream::FuturesUnordered};
use http::{HeaderValue, Response};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use iroh::SecretKey;
use roost_api::{
    ExportQuery, Image, ImagePath, Metadata, MoveReply, MoveVm, NoBody, NoPath, Op, OpScope,
    OpState, Operation, OperationPath, OperationQuery, PathParams, Payload, PayloadKind, PlanReply,
    Problem, ProblemCode, ProjectQuery, RosterPage, RosterQuery, Upgrade, VmPath,
    ops::{IMAGE_EXPORT, OPERATION_GET, ROSTER_GET, VM_LOCATE, VM_MOVE},
};
use roost_auth::{NodeRef, RequestTarget, Signed, SignerId, SoftwareKey};
use roost_fleet_core::{ChainStore, Decision, InviteToken, NodeAddr, Roster, VmRecord};
use roost_spec::PlacementSpec;
use roost_transport::{
    ApiStream, BoxIo, DialError, Dialer, PathInfo, UnixDialer, UpgradeReply, request_upgrade, send,
};
use roost_transport_iroh::{IrohConfig, IrohTransport, PathPolicy};
use roost_types::{Epoch, Manager, Name, NodeId, VmRef};
use serde::{Serialize, de::DeserializeOwned};
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};

use crate::{
    ClientError, Context, ContextStore, EventStream, GUEST_SOCKET, RequestSigner, SYSTEM_SOCKET,
    Selection, Upload,
    draft::{Content, Draft, Extras, Hosted},
    place::{Placed, candidates, judge, learn, verify_record},
    route::{Destination, Learned, Route, extend, node_address, verify_since},
    sign::{InviteHello, ProofScope},
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// The next node is tried this long after the one before it, whether or not that one failed.
const STAGGER: Duration = Duration::from_millis(250);
/// A reply that is larger is not read to the end.
const MAX_REPLY: usize = 64 << 20;
/// Whoever waits hears that a node is silent after this many questions, one a second.
const PATIENCE: u32 = 5;

#[derive(Clone, Debug, Default)]
pub struct ConnectOptions {
    /// Never talk to a node directly.
    pub relay_only: bool,
    /// Ask this node instead of the first one that answers.
    pub node: Option<NodeId>,
    /// Tags what this client creates, and lets it change what has that tag.
    pub manager: Option<Manager>,
    /// For a whole call, or until a stream opens. Uploads have no limit.
    pub timeout: Option<Duration>,
    /// For a node to answer once there is a connection to it, if that is less.
    pub answer: Option<Duration>,
}

/// Cheap to clone. Clones share connections.
#[derive(Clone)]
pub struct Client {
    shared: Arc<Shared>,
    extras: Extras,
    options: Arc<ConnectOptions>,
    /// Epoch and sequence number of the newest roster that this device has seen.
    seen: Option<(Epoch, u64)>,
}

struct Shared {
    dialer: Arc<dyn Dialer>,
    /// The transport behind `dialer`, if this client made it.
    transport: Option<IrohTransport>,
    route: Route,
    learned: Mutex<Learned>,
}

enum Reply {
    Response(Response<Incoming>),
    Stream(BoxIo),
}

impl Client {
    /// Connects to whatever [`select`](crate::select) chose.
    pub async fn connect(
        selection: &Selection,
        contexts: &ContextStore,
        options: ConnectOptions,
    ) -> Result<Self, ClientError> {
        match selection {
            Selection::Context(name) => {
                let client = Self::fleet(&contexts.get(name)?, options).await?;
                Ok(client.since(contexts.seen(name)?))
            }
            Selection::Guest => Self::local_with(Path::new(GUEST_SOCKET), options).await,
            Selection::Instance { socket, .. } => Self::local_with(socket, options).await,
            Selection::System => Self::local_with(Path::new(SYSTEM_SOCKET), options).await,
        }
    }

    /// Talks to the daemon behind a Unix socket, which asks the kernel who is calling.
    pub async fn local(socket: &Path) -> Result<Self, ClientError> {
        Self::local_with(socket, ConnectOptions::default()).await
    }

    pub async fn local_with(socket: &Path, options: ConnectOptions) -> Result<Self, ClientError> {
        #[cfg(target_os = "macos")]
        roost_darwin_runtime::validate_socket(socket).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                DialError::Unreachable(error.to_string())
            } else {
                DialError::Config(error.to_string())
            }
        })?;
        let node = nowhere();
        let dialer = Arc::new(UnixDialer::new(socket));
        dialer.dial(&node).await?;
        Ok(Self::with_channel(dialer, node, options))
    }

    /// Talks to a fleet from anywhere, with an endpoint key that lasts as long as the client.
    pub async fn fleet(context: &Context, options: ConnectOptions) -> Result<Self, ClientError> {
        let signer = context.signer()?;
        let transport = bind(context.relays.clone(), &options, Arc::new(signer.clone())).await?;
        let route = Route::Fleet {
            signer,
            context: context.clone(),
        };
        Ok(Self::new(
            transport.dialer(),
            Some(transport),
            route,
            options,
        ))
    }

    /// Reaches the home node with nothing but an invite, in order to accept it.
    pub async fn invited(
        invite: &InviteToken,
        options: ConnectOptions,
    ) -> Result<Self, ClientError> {
        let invalid = |error: &dyn std::fmt::Display| {
            ClientError::Context(format!("the invite cannot be used: {error}"))
        };
        let hello = InviteHello {
            fleet: invite
                .grant
                .peek_unverified()
                .map_err(|error| invalid(&error))?
                .fleet,
            key: SoftwareKey::from_secret(invite.secret.expose())
                .map_err(|error| invalid(&error))?,
            invite: invite.grant.clone(),
        };
        let transport = bind(invite.relays.clone(), &options, Arc::new(hello)).await?;
        let route = Route::Channel(invite.home.clone());
        Ok(Self::new(
            transport.dialer(),
            Some(transport),
            route,
            options,
        ))
    }

    /// Talks to one node over a transport the caller has, without signing anything.
    pub fn with_channel(dialer: Arc<dyn Dialer>, node: NodeAddr, options: ConnectOptions) -> Self {
        Self::new(dialer, None, Route::Channel(node), options)
    }

    /// Talks to a fleet over a transport the caller has.
    pub fn with_dialer(
        dialer: Arc<dyn Dialer>,
        signer: RequestSigner,
        context: Context,
        options: ConnectOptions,
    ) -> Self {
        Self::new(dialer, None, Route::Fleet { signer, context }, options)
    }

    fn new(
        dialer: Arc<dyn Dialer>,
        transport: Option<IrohTransport>,
        route: Route,
        options: ConnectOptions,
    ) -> Self {
        Self {
            extras: Extras {
                manager: options.manager.clone(),
                if_match: None,
            },
            shared: Arc::new(Shared {
                dialer,
                transport,
                route,
                learned: Mutex::default(),
            }),
            options: Arc::new(options),
            seen: None,
        }
    }

    pub fn context(&self) -> Option<&Context> {
        match &self.shared.route {
            Route::Channel(_) => None,
            Route::Fleet { context, .. } => Some(context),
        }
    }

    pub fn options(&self) -> &ConnectOptions {
        &self.options
    }

    /// A client that waits no longer than this for one answer. Shares the connections.
    #[must_use]
    pub fn within(&self, limit: Duration) -> Self {
        let mut client = self.clone();
        Arc::make_mut(&mut client.options).timeout = Some(limit);
        client
    }

    /// A client that waits no longer than this for a node to answer, but as long as any other to reach
    /// it. Shares the connections.
    #[must_use]
    pub fn answered_within(&self, limit: Duration) -> Self {
        let mut client = self.clone();
        Arc::make_mut(&mut client.options).answer = Some(limit);
        client
    }

    /// Refuses a roster that ends before this change. A node that was removed since, or one that
    /// is behind, would otherwise bring back keys that are revoked.
    #[must_use]
    pub fn since(&self, seen: Option<(Epoch, u64)>) -> Self {
        let mut learned = self.learned();
        learned.seen = learned.seen.max(seen);
        drop(learned);
        Self {
            seen,
            ..self.clone()
        }
    }

    pub(crate) fn seen(&self) -> Option<(Epoch, u64)> {
        self.seen
    }

    /// Whose key signs the requests. `None` on a channel that identifies the caller itself.
    pub fn signer(&self) -> Option<SignerId> {
        match &self.shared.route {
            Route::Channel(_) => None,
            Route::Fleet { signer, .. } => Some(signer.id()),
        }
    }

    /// Changes made through the returned client fail with `precondition_failed` unless the object
    /// still has this [`resource_version`](roost_api::Metadata::resource_version).
    pub fn if_match(&self, resource_version: &str) -> Result<Self, ClientError> {
        let value = HeaderValue::from_str(&format!("\"{resource_version}\""))
            .map_err(|error| ClientError::Io(std::io::Error::other(error)))?;
        let mut client = self.clone();
        client.extras.if_match = Some(value);
        Ok(client)
    }

    /// The same for a change that writes the whole object back. It is refused if this program or the
    /// node that showed the object does not know all of it.
    pub fn replacing(&self, metadata: &Metadata) -> Result<Self, ClientError> {
        if metadata.partial {
            let detail = format!(
                "a newer Roost release wrote {}, and writing it with this one would drop what only that one \
                 knows; update Roost here and on the node that you talk to",
                metadata.name
            );
            return Err(Problem::new(ProblemCode::NotImplemented, detail).into());
        }
        self.if_match(&metadata.resource_version)
    }

    /// Everything that the returned client creates belongs to this manager.
    #[must_use]
    pub fn managed_by(&self, manager: Manager) -> Self {
        let mut client = self.clone();
        client.extras.manager = Some(manager.clone());
        Arc::make_mut(&mut client.options).manager = Some(manager);
        client
    }

    /// Asks this node for whatever any node could answer. Shares the connections.
    pub async fn at(&self, node: &NodeRef) -> Result<Self, ClientError> {
        if let Route::Channel(_) = self.shared.route {
            let why = "a socket leads to one node only, so no other can be chosen";
            return Err(ClientError::Context(why.into()));
        }
        let id = match node {
            NodeRef::Id(id) => *id,
            NodeRef::Name(name) => {
                let roster = self.roster().await?;
                let named = roster.nodes().find(|node| node.name == *name);
                let missing = || format!("the fleet has no node named {name}");
                named
                    .ok_or_else(|| Problem::new(ProblemCode::NotFound, missing()))?
                    .id
            }
        };
        let mut client = self.clone();
        Arc::make_mut(&mut client.options).node = Some(id);
        Ok(client)
    }

    /// How this client reaches a node now, or `None` before the first request to it.
    pub fn path(&self, node: &NodeId) -> Option<PathInfo> {
        let learned = self.learned();
        learned
            .connections
            .get(node)
            .map(|connection| connection.path())
    }

    /// Closes the connections of every clone.
    pub async fn close(&self) {
        self.learned().connections.clear();
        if let Some(transport) = &self.shared.transport {
            transport.close().await;
        }
    }

    /// Picks the node from the operation's scope, and signs the request for that node.
    pub async fn call<P, Q, B, R>(
        &self,
        op: &Op<P, Q, B, R>,
        path: P,
        query: Q,
        body: B,
    ) -> Result<R, ClientError>
    where
        P: PathParams,
        Q: Serialize,
        B: Payload + Serialize,
        R: Payload + DeserializeOwned,
    {
        const { assert!(matches!(R::KIND, PayloadKind::Json | PayloadKind::Empty)) };
        let content = match B::KIND {
            PayloadKind::Empty => Content::Empty,
            _ => Content::json(&body)?,
        };
        let mut draft = Draft::new(op, &path, &query, content)?;
        let limit = self.timeout();
        let reply = async {
            let (node, reply) = self.execute(&mut draft).await?;
            self.collect(&mut draft, node, reply).await
        };
        let bytes = match timeout(limit, reply).await {
            Ok(bytes) => bytes?,
            Err(_) => return Err(draft.unanswered(ClientError::Timeout)),
        };
        decode(&bytes)
    }

    pub async fn upload<P, Q, R>(
        &self,
        op: &Op<P, Q, roost_api::Bytes, R>,
        path: P,
        query: Q,
        body: Upload,
    ) -> Result<R, ClientError>
    where
        P: PathParams,
        Q: Serialize,
        R: Payload + DeserializeOwned,
    {
        let mut draft = Draft::new(op, &path, &query, Content::Upload(body))?;
        let (node, reply) = self.execute(&mut draft).await?;
        decode(&self.collect(&mut draft, node, reply).await?)
    }

    /// Downloads the original bytes to a new file only after verifying them against image.get.
    pub async fn export_image(&self, image: &Image, file: &Path) -> Result<(), ClientError> {
        let source = match self.shared.route {
            Route::Channel(_) => self.clone(),
            Route::Fleet { .. } => self.at(&NodeRef::Id(image.status.node)).await?,
        };
        let path = ImagePath {
            image: image.metadata.name.clone(),
        };
        let query = ExportQuery {
            sha256: image.spec.sha256,
        };
        let mut draft = Draft::new(&IMAGE_EXPORT, &path, &query, Content::Empty)?;
        let Reply::Response(reply) = source.open(&mut draft).await? else {
            return Err(ClientError::Reply("a stream instead of image bytes".into()));
        };
        crate::download::save(reply, self.timeout(), image, file).await
    }

    pub async fn stream<P, Q>(
        &self,
        op: &Op<P, Q, NoBody, Upgrade>,
        path: P,
        query: Q,
    ) -> Result<ApiStream, ClientError>
    where
        P: PathParams,
        Q: Serialize,
    {
        let mut draft = Draft::new(op, &path, &query, Content::Empty)?;
        match self.open(&mut draft).await? {
            Reply::Stream(io) => Ok(ApiStream::client(io).await),
            Reply::Response(reply) => Err(ClientError::Reply(format!(
                "{} instead of a stream",
                reply.status()
            ))),
        }
    }

    /// Follows a reply that has one document per line and no end.
    pub async fn watch<P, Q, R>(
        &self,
        op: &Op<P, Q, NoBody, R>,
        path: P,
        query: Q,
    ) -> Result<EventStream<R>, ClientError>
    where
        P: PathParams,
        Q: Serialize,
        R: Payload + DeserializeOwned,
    {
        const { assert!(matches!(R::KIND, PayloadKind::Ndjson)) };
        let mut draft = Draft::new(op, &path, &query, Content::Empty)?;
        match self.open(&mut draft).await? {
            Reply::Response(reply) => Ok(EventStream::new(reply.into_body())),
            Reply::Stream(_) => Err(ClientError::Reply("a stream instead of events".into())),
        }
    }

    /// Repeat the request to resume an interrupted transfer. Its reply waits for the disks.
    pub async fn move_vm(
        &self,
        path: VmPath,
        query: ProjectQuery,
        request: MoveVm,
    ) -> Result<MoveReply, ClientError> {
        let limit = self.options.timeout.unwrap_or(Duration::from_secs(60 * 60));
        let asked = Hosted::vm(path.vm.clone(), query.project.clone());
        let moving = !request.dry_run && !request.cancel;
        let to = request.to.clone();
        let reply = self
            .within(limit)
            .call(&VM_MOVE, path, query, request)
            .await?;
        if matches!(asked, Hosted::Vm(VmRef::Id(id), _) if id != reply.vm)
            || matches!(to, NodeRef::Id(id) if id != reply.to)
        {
            return Err(ClientError::Reply("a different move was answered".into()));
        }
        if moving && reply.complete {
            // Only a signed VM record proves the new owner. Discard stale routing hints alone.
            let mut known = self.learned();
            known.hosts.remove(&asked);
            known.hosts.remove(&Hosted::Vm(VmRef::Id(reply.vm), None));
        }
        Ok(reply)
    }

    /// The node that holds a VM, in its own words. Fails with `claimed_twice` when two nodes claim
    /// it, and nothing is sent to either.
    pub async fn locate(
        &self,
        vm: &VmRef,
        project: &Name,
    ) -> Result<Signed<VmRecord>, ClientError> {
        let path = VmPath { vm: vm.clone() };
        let query = ProjectQuery {
            project: Some(project.clone()),
        };
        let signed = self.call(&VM_LOCATE, path, query, NoBody).await?;
        let record = verify_record(&signed)?;
        let asked_for_it = match vm {
            VmRef::Id(id) => record.vm == *id,
            VmRef::Name(name) => record.name == *name && record.project.name == *project,
        };
        let in_this_fleet = (self.context()).is_none_or(|context| context.fleet == record.fleet);
        if !asked_for_it || !in_this_fleet {
            return Err(ClientError::Reply("the record of another VM".into()));
        }
        let by_id = Hosted::Vm(VmRef::Id(record.vm), None);
        let mut learned = self.learned();
        if let Some(&(fleet, other, epoch)) = learned.owners.get(&record.vm) {
            if fleet != record.fleet || record.epoch < epoch {
                return Err(ClientError::Reply(
                    "the VM record is stale or from another fleet".into(),
                ));
            }
            if other == record.node && record.epoch > epoch && !record.received_from(other, epoch) {
                return Err(ClientError::Reply(
                    "the VM record does not prove its return to this node".into(),
                ));
            }
            if other != record.node && !record.received_from(other, epoch) {
                let nodes = format!("{other} and {} claim VM {}", record.node, record.vm);
                return Err(Problem::new(ProblemCode::ClaimedTwice, nodes).into());
            }
        } else if let Some(other) = learned
            .hosts
            .get(&by_id)
            .filter(|node| **node != record.node && !record.received_from(**node, Epoch(0)))
        {
            let nodes = format!("{other} and {} claim VM {}", record.node, record.vm);
            return Err(Problem::new(ProblemCode::ClaimedTwice, nodes).into());
        }
        learned.remember(by_id, record.node);
        let as_asked = Hosted::vm(vm.clone(), Some(project.clone()));
        learned.remember(as_asked, record.node);
        learned.remember_owner(record.vm, record.fleet, record.node, record.epoch);
        drop(learned);
        Ok(signed)
    }

    /// Returns the finished operation, whether it succeeded or not. Outlasts a restart of the
    /// daemon that runs it.
    pub async fn wait(
        &self,
        operation: &Operation,
        limit: Duration,
    ) -> Result<Operation, ClientError> {
        self.wait_with(operation, limit, |_| {}).await
    }

    /// Like [`Self::wait`], and shows every state of the operation on the way, or the error if the
    /// node has not answered for a while.
    pub async fn wait_with(
        &self,
        operation: &Operation,
        limit: Duration,
        mut seen: impl FnMut(Result<&Operation, &ClientError>),
    ) -> Result<Operation, ClientError> {
        let deadline = Instant::now() + limit;
        let mut pause = Duration::from_millis(50);
        let mut latest = operation.clone();
        let hosted = Hosted::Operation(operation.id);
        self.learned().remember(hosted, operation.node);
        seen(Ok(&latest));
        let mut unanswered = 0;
        while !matches!(latest.state, OpState::Succeeded | OpState::Failed) {
            sleep_until(deadline.min(Instant::now() + pause)).await;
            pause = (pause * 2).min(Duration::from_secs(1));
            let path = OperationPath {
                operation: operation.id,
            };
            let query = OperationQuery {
                node: Some(NodeRef::Id(operation.node)),
            };
            let request = self.call(&OPERATION_GET, path, query, NoBody);
            match timeout_at(deadline, request).await {
                Err(_) => return Err(ClientError::Timeout),
                Ok(Ok(operation)) => {
                    latest = operation;
                    unanswered = 0;
                    seen(Ok(&latest));
                }
                Ok(Err(error)) if error.is_transient() => {
                    tracing::debug!(%error, "asking again for an operation");
                    unanswered += 1;
                    if unanswered >= PATIENCE {
                        seen(Err(&error));
                    }
                }
                Ok(Err(error)) => return Err(error),
            }
        }
        Ok(latest)
    }

    /// Fetches the roster and checks every signature in it.
    pub async fn roster(&self) -> Result<Arc<Roster>, ClientError> {
        Ok(Arc::new(self.chain().await?.roster().clone()))
    }

    /// Like [`Self::roster`], with the signed records behind it. Asks the node that was chosen, or
    /// else the first one that answers.
    pub async fn chain(&self) -> Result<ChainStore, ClientError> {
        let from = match &self.shared.route {
            Route::Channel(node) => Destination::channel(node.clone()),
            Route::Fleet { .. } => Destination::node(self.entry().await?),
        };
        self.chain_from(from, self.seen).await
    }

    async fn chain_from(
        &self,
        from: Destination,
        seen: Option<(Epoch, u64)>,
    ) -> Result<ChainStore, ClientError> {
        let query = RosterQuery::default();
        let mut draft = Draft::new(&ROSTER_GET, &NoPath {}, &query, Content::Empty)?;
        let limit = self.timeout();
        let reply = async {
            let reply = self.exchange(&from, &mut draft).await?;
            self.collect(&mut draft, from.node.node, reply).await
        };
        let bytes = timeout(limit, reply)
            .await
            .map_err(|_| ClientError::Timeout)??;
        let page: RosterPage = decode(&bytes)?;
        let fleet = self.context().map(|context| context.fleet);
        let chain = verify_since(fleet, page, seen)?;
        let roster = chain.roster();
        let mut learned = self.learned();
        // Clones may ask several nodes at once, and the slowest need not know the most.
        let place = |roster: &Roster| (roster.head().0, roster.head().1);
        let known = learned.roster.as_ref().map(|known| place(known));
        let newest = known
            .max(learned.seen)
            .is_none_or(|known| known <= place(roster));
        if newest {
            if let Some(transport) = &self.shared.transport {
                transport.set_relays(&roster.relays().cloned().collect::<Vec<_>>());
            }
            learned.roster = Some(Arc::new(roster.clone()));
            if let (Some(context), Some(entry)) = (self.context(), &learned.entry)
                && !learned.may_answer(context, &entry.node)
            {
                learned.entry = None;
            }
        }
        drop(learned);
        Ok(chain)
    }

    fn learned(&self) -> MutexGuard<'_, Learned> {
        self.shared
            .learned
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn timeout(&self) -> Duration {
        self.options.timeout.unwrap_or(DEFAULT_TIMEOUT)
    }

    async fn answer<T>(&self, answer: impl Future<Output = T>) -> Result<T, ClientError> {
        let limit = self.options.answer.unwrap_or(Duration::MAX);
        timeout(limit, answer)
            .await
            .map_err(|_| ClientError::Timeout)
    }

    /// Runs a request until its reply begins.
    async fn open(&self, draft: &mut Draft) -> Result<Reply, ClientError> {
        match timeout(self.timeout(), self.execute(draft)).await {
            Ok(reply) => Ok(reply?.1),
            Err(_) => Err(draft.unanswered(ClientError::Timeout)),
        }
    }

    /// Sends the request where it belongs, and once more when that turns out to be elsewhere.
    async fn execute(&self, draft: &mut Draft) -> Result<(NodeId, Reply), ClientError> {
        let to = self.destination(draft).await?;
        let error = match self.exchange(&to, draft).await {
            Ok(reply) => return Ok((to.node.node, reply)),
            Err(error) => error,
        };
        let Some(to) = self.reroute(&to, draft, &error).await? else {
            return Err(error);
        };
        let reply = self.exchange(&to, draft).await;
        let reply = reply.map_err(|again| match draft.spec.scope {
            OpScope::Home => without_home(error, again),
            _ => again,
        })?;
        Ok((to.node.node, reply))
    }

    async fn destination(&self, draft: &mut Draft) -> Result<Destination, ClientError> {
        if let Route::Channel(node) = &self.shared.route {
            // Whoever signs nothing leaves the choice of a node to the one that it talks to.
            return Ok(Destination::channel(node.clone()));
        }
        let known = match draft.spec.scope {
            OpScope::Home => self.learned().home,
            OpScope::Host => self.known_host(draft),
            OpScope::Local | OpScope::Place | OpScope::Fanout => None,
        };
        if let Some(node) = known {
            return Ok(Destination {
                remembered: true,
                ..Destination::node(self.address(node).await?)
            });
        }
        let mut to = Destination::node(self.entry().await?);
        let via = to.node.node;
        match draft.spec.scope {
            OpScope::Place => {
                let nodes = self.plan(&to, draft).await?;
                to.target = Some(RequestTarget::Place { via, nodes });
            }
            OpScope::Fanout if !draft.one_node => {
                to.target = Some(RequestTarget::Fanout { via });
            }
            // For the last two this is a guess, and the reply corrects it.
            OpScope::Fanout | OpScope::Local | OpScope::Home | OpScope::Host => {}
        }
        Ok(to)
    }

    /// Asks the entry node which nodes could take the VM, and what the images in its spec are.
    async fn plan(&self, to: &Destination, draft: &mut Draft) -> Result<Vec<NodeId>, ClientError> {
        let body = Placed::of(draft)?;
        draft.is_new_vm |= !body.has_id();
        // For an id every node has to answer, also the one that has just failed.
        let mut plan = body.plan(draft.is_new_vm)?;
        let reply = self.exchange(to, &mut plan).await?;
        let plan: PlanReply = decode(&self.collect(&mut plan, to.node.node, reply).await?)?;
        let nodes = self.suitable(to, body.placement(), &plan.decision).await?;
        let (vm, content) = body.pinned(plan.pins)?;
        (draft.vm, draft.content) = (Some(vm), content);
        Ok(nodes)
    }

    /// Which nodes of a plan may get the VM. The proof lets each of them take it, and whoever made
    /// the plan may be behind the roster, or lie.
    async fn suitable(
        &self,
        from: &Destination,
        placement: &PlacementSpec,
        plan: &Decision,
    ) -> Result<Vec<NodeId>, ClientError> {
        let judged = || match self.context() {
            None => plan.clone(),
            Some(context) => judge(plan, placement, |node| {
                self.learned().about(context, node).1
            }),
        };
        let mut decision = judged();
        if decision.chosen.len() < plan.chosen.len() {
            // This device may be the one that is behind.
            let from = Destination::node(from.node.clone());
            match self.chain_from(from, self.seen).await {
                Ok(_) => decision = judged(),
                // Whoever has rights in one project only may not see it.
                Err(ClientError::Api(problem)) if problem.code == ProblemCode::Forbidden => {}
                Err(error) => return Err(error),
            }
        }
        candidates(&decision)
    }

    fn known_host(&self, draft: &Draft) -> Option<NodeId> {
        let learned = self.learned();
        let hosted = draft.hosted.as_ref();
        if let Some(node) = hosted.and_then(|hosted| learned.hosts.get(hosted)) {
            return Some(*node);
        }
        match draft.node.as_ref()? {
            NodeRef::Id(node) => Some(*node),
            NodeRef::Name(name) => {
                let mut nodes = learned.roster.as_ref()?.nodes();
                Some(nodes.find(|node| node.name == *name)?.id)
            }
        }
    }

    /// Where to send a request that failed, if there is a better place. A claim about where
    /// something is only leads to a node of this fleet, which then decides for itself.
    async fn reroute(
        &self,
        failed: &Destination,
        draft: &mut Draft,
        error: &ClientError,
    ) -> Result<Option<Destination>, ClientError> {
        if failed.target.is_none() {
            return Ok(None);
        }
        let scope = draft.spec.scope;
        let forget = match error {
            ClientError::Api(problem) if problem.code == ProblemCode::Misdirected => {
                let right = problem.hint.as_deref().and_then(|hint| hint.parse().ok());
                let known_elsewhere = matches!(scope, OpScope::Home | OpScope::Host);
                let right = right.filter(|right| known_elsewhere && *right != failed.node.node);
                return match right {
                    Some(right) => Ok(Some(Destination::node(self.address(right).await?))),
                    None => Ok(None),
                };
            }
            // The VM may have been deleted and created again on another node.
            ClientError::Api(problem) => {
                failed.remembered
                    && scope == OpScope::Host
                    && matches!(problem.code, ProblemCode::NotFound | ProblemCode::Forbidden)
            }
            // Operations stay where they ran even when their VM has moved.
            ClientError::Dial(_) if failed.remembered => {
                scope == OpScope::Home || matches!(draft.hosted, Some(Hosted::Vm(..)))
            }
            ClientError::Dial(_) => self.options.node.is_none(),
            _ => false,
        };
        if !forget {
            return Ok(None);
        }
        {
            let mut learned = self.learned();
            if !failed.remembered {
                learned.entry = None;
            } else if scope == OpScope::Home {
                learned.home = None;
            } else if let Some(hosted) = &draft.hosted {
                learned.hosts.remove(hosted);
            }
        }
        self.destination(draft).await.map(Some)
    }

    /// The node that answers what any node can answer.
    async fn entry(&self) -> Result<NodeAddr, ClientError> {
        match self.options.node {
            Some(node) => self.address(node).await,
            None => self.any_node().await,
        }
    }

    /// The first node of the context that answers and may do so for the others, and from then on
    /// always that one.
    async fn any_node(&self) -> Result<NodeAddr, ClientError> {
        let known = self.learned().entry.clone();
        if let Some(entry) = known {
            return Ok(entry);
        }
        let Some(context) = self.context() else {
            return Err(ClientError::Context("it has no nodes".into()));
        };
        let nodes: Vec<_> = {
            let learned = self.learned();
            let nodes = context.nodes.iter();
            (nodes.filter(|node| learned.may_answer(context, &node.node))).collect()
        };
        let mut last = ClientError::Context(match context.nodes.len() {
            0 => "it has no nodes".into(),
            _ => "its nodes take only VMs that name them, so choose the one to ask with `--via`"
                .into(),
        });
        let mut dials: FuturesUnordered<_> = (0u32..)
            .zip(nodes)
            .map(|(n, node)| async move {
                sleep(STAGGER * n).await;
                (node, self.shared.dialer.dial(node).await)
            })
            .collect();
        while let Some((node, dialed)) = dials.next().await {
            match dialed {
                Ok(_) => {
                    self.learned().entry = Some(node.clone());
                    return Ok(node.clone());
                }
                Err(error) => last = error.into(),
            }
        }
        Err(last)
    }

    async fn address(&self, node: NodeId) -> Result<NodeAddr, ClientError> {
        let known = self.learned().roster.clone();
        let nodes = self.context().map_or(&[][..], |context| &context.nodes);
        let saved = nodes.iter().find(|address| address.node == node);
        if let Some(address) = known.and_then(|roster| lookup(&roster, node, saved)) {
            return Ok(address);
        }
        if let Some(address) = saved {
            return Ok(address.clone());
        }
        // Any node will do, because the one that is wanted cannot be asked yet.
        let from = Destination::node(self.any_node().await?);
        let chain = self.chain_from(from, self.seen).await?;
        lookup(chain.roster(), node, None).ok_or(ClientError::UnknownNode(node))
    }

    /// One request and its answer. A node that has just restarted refuses proofs from before,
    /// so the request is signed again once.
    async fn exchange(&self, to: &Destination, draft: &mut Draft) -> Result<Reply, ClientError> {
        match self.attempt(to, draft).await {
            Err(ClientError::Api(problem)) if problem.code == ProblemCode::ProofStale => {
                self.attempt(to, draft).await
            }
            reply => reply,
        }
    }

    async fn attempt(&self, to: &Destination, draft: &mut Draft) -> Result<Reply, ClientError> {
        let io = self.open_stream(&to.node).await?;
        let upgrade = draft.spec.reply == PayloadKind::Upgrade;
        let (mut head, digest) = draft.head(&self.extras, upgrade)?;
        if let (Route::Fleet { signer, .. }, Some(target), true) =
            (&self.shared.route, &to.target, draft.spec.auth.asks_who())
        {
            signer.sign(&mut head, ProofScope::new(target.clone(), digest))?;
        }
        let (body, returned) = draft.body().await?;
        let request = head.map(|()| body);
        (draft.sent, draft.is_new_vm) = (true, false);
        draft.via = to.target.as_ref().map(|_| to.node.node);
        let reply = if upgrade {
            match request_upgrade(io, request).await {
                Ok(UpgradeReply::Accepted(io)) => return Ok(Reply::Stream(io)),
                Ok(UpgradeReply::Refused(reply)) => Ok(reply),
                Err(error) => Err(error.into()),
            }
        } else {
            let lost = |error: hyper::Error| ClientError::Lost(error.to_string());
            let reply = self.answer(send(io, request)).await;
            reply.and_then(|reply| reply.map_err(lost))
        };
        let reply = reply.map_err(|error| draft.unanswered(self.why(&to.node.node, error)))?;
        if reply.status().is_success() {
            return Ok(Reply::Response(reply));
        }
        // A refusal is an answer: nothing was changed.
        draft.sent = false;
        let error = refusal(reply).await;
        if let Some(returned) = returned {
            draft.restore(returned).await;
        }
        Err(error)
    }

    async fn open_stream(&self, to: &NodeAddr) -> Result<BoxIo, ClientError> {
        let mut last = None;
        // A connection that was kept may have died since it was used.
        for _ in 0..2 {
            let connection = self.shared.dialer.dial(to).await?;
            self.learned()
                .connections
                .insert(to.node, connection.clone());
            match connection.open().await {
                Ok(io) => return Ok(io),
                Err(error) => last = Some(error),
            }
        }
        let error = last.unwrap_or_else(|| std::io::ErrorKind::NotConnected.into());
        Err(ClientError::Dial(error.into()))
    }

    /// A node that removes a caller in the middle of a request closes the connection and says so
    /// there.
    fn why(&self, node: &NodeId, lost: ClientError) -> ClientError {
        let learned = self.learned();
        let refusal = (learned.connections.get(node)).and_then(|connection| connection.refusal());
        refusal.map_or(lost, |why| DialError::NotAdmitted(why).into())
    }

    async fn collect(
        &self,
        draft: &mut Draft,
        node: NodeId,
        reply: Reply,
    ) -> Result<Bytes, ClientError> {
        let Reply::Response(reply) = reply else {
            return Err(ClientError::Reply("a stream instead of a document".into()));
        };
        let body = self.answer(Limited::new(reply.into_body(), MAX_REPLY).collect());
        let lost = |error: Box<dyn std::error::Error + Send + Sync>| {
            self.why(&node, ClientError::Lost(error.to_string()))
        };
        let body = body.await.and_then(|body| body.map_err(lost));
        let bytes = body.map_err(|error| draft.unanswered(error))?.to_bytes();
        if let Route::Fleet { .. } = self.shared.route {
            learn(&mut self.learned(), draft, node, &bytes);
        }
        Ok(bytes)
    }
}

/// What a dialer that knows only one node is asked for.
fn nowhere() -> NodeAddr {
    NodeAddr {
        node: NodeId::new([0; 16]),
        transport_key: [0; 32],
        direct: Vec::new(),
        relays: Vec::new(),
    }
}

/// Why something failed that only the home node does, after two nodes were asked. If one of them
/// named the home and the home did not answer, the caller has to hear that: all else still works.
fn without_home(first: ClientError, second: ClientError) -> ClientError {
    let (away, other) = match (first, second) {
        (ClientError::Dial(away), ClientError::Api(other))
        | (ClientError::Api(other), ClientError::Dial(away)) => (away, other),
        (_, second) => return second,
    };
    if other.code != ProblemCode::Misdirected {
        return ClientError::Api(other);
    }
    match away {
        DialError::Config(_) | DialError::NotAdmitted(_) => ClientError::Dial(away),
        _ => {
            let detail = format!("only the home node can do this: {away}");
            let hint = "if it never comes back, `roost fleet home set` on another node replaces it";
            (Problem::new(ProblemCode::HomeUnreachable, detail).with_hint(hint)).into()
        }
    }
}

/// Also tries the addresses that this device knew before, because a node does not know every way
/// to itself. The key decides who answers there.
fn lookup(roster: &Roster, node: NodeId, saved: Option<&NodeAddr>) -> Option<NodeAddr> {
    let mut address = node_address(roster, roster.node(&node)?);
    if let Some(saved) = saved.filter(|saved| saved.transport_key == address.transport_key) {
        extend(&mut address.direct, &saved.direct);
    }
    Some(address)
}

async fn bind(
    relays: Vec<roost_fleet_core::RelayRecord>,
    options: &ConnectOptions,
    hello: Arc<dyn roost_transport::HelloSource>,
) -> Result<IrohTransport, ClientError> {
    let config = IrohConfig {
        key: SecretKey::from_bytes(&rand::random()),
        relays,
        paths: if options.relay_only {
            PathPolicy::RelayOnly
        } else {
            PathPolicy::Any
        },
        bind: None,
    };
    Ok(IrohTransport::bind(config, hello, None).await?)
}

fn decode<R: Payload + DeserializeOwned>(bytes: &[u8]) -> Result<R, ClientError> {
    let json = match R::KIND {
        PayloadKind::Empty => b"null",
        _ => bytes,
    };
    serde_json::from_slice(json).map_err(|error| ClientError::Reply(error.to_string()))
}

async fn refusal(reply: Response<Incoming>) -> ClientError {
    let status = reply.status();
    let body = Limited::new(reply.into_body(), MAX_REPLY).collect().await;
    let problem = body
        .ok()
        .and_then(|body| serde_json::from_slice::<Problem>(&body.to_bytes()).ok());
    match problem {
        Some(problem) => problem.into(),
        None => ClientError::Reply(format!("{status} without an explanation")),
    }
}
