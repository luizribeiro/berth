use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex, PoisonError},
};

use berth_api::RelayLimits;
use berth_auth::Signed;
use berth_fleet_core::{Admitted, HelloAudience, PeerHello};
use berth_transport::{PeerAdmission, Visit};
use iroh_base::EndpointId;
use iroh_relay::server::{Access, AccessControl, ClientRequest, ConnectionId};

use crate::refusals::Refusals;

/// Redeeming an invite takes one connection. The others are for one that is lost and not yet
/// missed.
const CONNECTIONS_PER_INVITE: usize = 4;

type SessionId = (EndpointId, ConnectionId);

/// Decides who may use the relay, and remembers whom it let in.
pub(crate) struct Gate {
    admit: Arc<dyn PeerAdmission>,
    /// A hello for another relay is worth nothing here.
    audience: HelloAudience,
    limits: RelayLimits,
    refusals: Option<Arc<Refusals>>,
    sessions: Mutex<HashMap<SessionId, Visit>>,
}

impl fmt::Debug for Gate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Gate")
            .field("audience", &self.audience)
            .finish_non_exhaustive()
    }
}

impl Gate {
    pub(crate) fn new(
        admit: Arc<dyn PeerAdmission>,
        url: String,
        limits: RelayLimits,
        refusals: Option<Arc<Refusals>>,
    ) -> Self {
        Self {
            admit,
            audience: HelloAudience::Relay(url),
            limits,
            refusals,
            sessions: Mutex::default(),
        }
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, Visit>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sessions of peers that would not get in today.
    pub(crate) fn unwelcome(&self) -> Vec<SessionId> {
        let sessions = self.sessions();
        let over = sessions.iter().filter(|((endpoint, _), visit)| {
            let reason = visit.is_over(&*self.admit, endpoint.as_bytes());
            reason.is_some()
        });
        over.map(|(id, _)| *id).collect()
    }

    /// Whether there is room for one more session of this peer. Anybody but a node can sign for as
    /// many endpoints as it likes, so one key could otherwise keep the nodes out.
    fn check_room(
        &self,
        sessions: &HashMap<SessionId, Visit>,
        endpoint: EndpointId,
        admitted: Admitted,
    ) -> Result<(), &'static str> {
        let count = |wanted: &dyn Fn(&SessionId, &Visit) -> bool| {
            sessions.iter().filter(|(id, it)| wanted(id, it)).count()
        };
        let all = self.limits.max_connections as usize;
        let quarter = all.div_ceil(4);
        if sessions.len() >= all {
            return Err("the relay has as many connections as it may");
        }
        if count(&|(id, _), _| *id == endpoint) >= self.limits.connections_per_endpoint as usize {
            return Err("this endpoint has as many connections as it may");
        }
        let share = match admitted {
            Admitted::Node(_) => return Ok(()),
            Admitted::Signer(_) => quarter,
            Admitted::Invite(_) => quarter.min(CONNECTIONS_PER_INVITE),
        };
        if count(&|_, visit| visit.admitted == admitted) >= share {
            return Err("this key has as many connections as it may");
        }
        if count(&|_, visit| !matches!(visit.admitted, Admitted::Node(_))) >= all - quarter {
            return Err("the relay keeps its last connections for nodes");
        }
        Ok(())
    }

    fn enter(
        &self,
        endpoint: EndpointId,
        connection: ConnectionId,
        token: Option<String>,
    ) -> Result<(), String> {
        let hello: Option<Signed<PeerHello>> = token
            .map(|token| token.parse())
            .transpose()
            .map_err(|_| "the introduction is malformed")?;
        let key = endpoint.as_bytes();
        let visit = Visit::admit(&*self.admit, key, hello.as_ref(), &self.audience)?;
        let mut sessions = self.sessions();
        self.check_room(&sessions, endpoint, visit.admitted)?;
        sessions.insert((endpoint, connection), visit);
        Ok(())
    }
}

impl AccessControl for Gate {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let endpoint = request.endpoint_id();
        match self.enter(endpoint, request.connection_id(), request.auth_token()) {
            Ok(()) => Access::Allow,
            Err(reason) => {
                tracing::debug!(%endpoint, reason, "refused an endpoint");
                if let Some(refusals) = &self.refusals {
                    refusals.add(self.admit.now(), &endpoint.to_string(), &reason);
                }
                Access::Deny {
                    reason: Some(reason),
                }
            }
        }
    }

    fn on_disconnect(&self, endpoint: EndpointId, connection: ConnectionId) {
        self.sessions().remove(&(endpoint, connection));
    }
}

#[cfg(test)]
mod tests {
    use berth_fleet_core::Removed;
    use berth_transport::HelloSource as _;
    use iroh_base::SecretKey;
    use iroh_relay::http::ProtocolVersion;

    use super::*;
    use crate::fleet::{Fleet, HOUR, Hello, device};

    const URL: &str = "https://relay.example/";

    fn endpoint(n: u8) -> EndpointId {
        SecretKey::from_bytes(&[n; 32]).public()
    }

    fn token(from: &Hello, endpoint: EndpointId) -> String {
        let audience = HelloAudience::Relay(URL.into());
        from.hello(endpoint.as_bytes(), audience)
            .unwrap()
            .to_token()
    }

    fn request(endpoint: EndpointId, token: Option<String>) -> ClientRequest {
        let mut request = http::Request::get(URL);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let (parts, ()) = request.body(()).unwrap().into_parts();
        ClientRequest::new(endpoint, ProtocolVersion::V3, parts)
    }

    fn limits(max_connections: u32, connections_per_endpoint: u32) -> RelayLimits {
        RelayLimits {
            max_connections,
            connections_per_endpoint,
            ..RelayLimits::default()
        }
    }

    fn gate_of(fleet: &Fleet, limits: RelayLimits) -> Gate {
        Gate::new(fleet.admission(), URL.into(), limits, None)
    }

    async fn refusal(gate: &Gate, request: &ClientRequest) -> String {
        match gate.on_connect(request).await {
            Access::Deny { reason } => reason.unwrap(),
            Access::Allow => panic!("it was let in"),
        }
    }

    #[tokio::test]
    async fn the_limits_hold_per_endpoint_and_for_all() {
        let fleet = Fleet::new(1, *endpoint(1).as_bytes());
        fleet.add_device(20);
        let laptop = fleet.device(20);
        let gate = gate_of(&fleet, limits(12, 2));
        let from = |n| request(endpoint(n), Some(token(&laptop, endpoint(n))));
        let first = from(30);
        assert_eq!(gate.on_connect(&first).await, Access::Allow);
        assert_eq!(gate.on_connect(&from(30)).await, Access::Allow);
        assert!(refusal(&gate, &from(30)).await.contains("this endpoint"));
        gate.on_disconnect(first.endpoint_id(), first.connection_id());
        assert_eq!(gate.on_connect(&from(30)).await, Access::Allow);

        let gate = gate_of(&fleet, limits(1, 64));
        let home = request(endpoint(1), None);
        assert_eq!(gate.on_connect(&home).await, Access::Allow);
        assert!(refusal(&gate, &home).await.contains("the relay has"));
    }

    #[tokio::test]
    async fn nobody_can_keep_the_nodes_out() {
        let fleet = Fleet::new(1, *endpoint(1).as_bytes());
        let gate = gate_of(&fleet, limits(32, 64));
        let mut endpoints = 30..;
        // Every session is from another endpoint.
        let mut fill = async |hello: &Hello| {
            for let_in in 0.. {
                let endpoint = endpoint(endpoints.next().unwrap());
                let request = request(endpoint, Some(token(hello, endpoint)));
                if let Access::Deny { reason } = gate.on_connect(&request).await {
                    return (let_in, reason.unwrap());
                }
            }
            unreachable!()
        };
        let (let_in, reason) = fill(&fleet.invited(50, HOUR)).await;
        assert_eq!(let_in, CONNECTIONS_PER_INVITE);
        assert!(reason.contains("this key"), "{reason}");
        for (device, expected, why) in [
            (20, 8, "this key"),
            (21, 8, "this key"),
            (22, 4, "for nodes"),
        ] {
            fleet.add_device(device);
            let (let_in, reason) = fill(&fleet.device(device)).await;
            assert_eq!(let_in, expected, "{reason}");
            assert!(reason.contains(why), "{reason}");
        }
        for _ in 0..8 {
            let home = request(endpoint(1), None);
            assert_eq!(gate.on_connect(&home).await, Access::Allow);
        }
    }

    #[tokio::test]
    async fn a_token_works_for_one_endpoint_only() {
        let fleet = Fleet::new(1, *endpoint(1).as_bytes());
        fleet.add_device(20);
        let gate = gate_of(&fleet, RelayLimits::default());
        let stolen = token(&fleet.device(20), endpoint(30));
        refusal(&gate, &request(endpoint(31), Some(stolen))).await;
        let malformed = refusal(&gate, &request(endpoint(31), Some("x".into()))).await;
        assert!(malformed.contains("malformed"), "{malformed}");
        refusal(&gate, &request(endpoint(31), None)).await;
        assert_eq!(
            gate.on_connect(&request(endpoint(1), None)).await,
            Access::Allow
        );
    }

    #[tokio::test]
    async fn sessions_of_removed_peers_are_unwelcome() {
        let fleet = Fleet::new(1, *endpoint(1).as_bytes());
        fleet.add_device(20);
        let gate = gate_of(&fleet, RelayLimits::default());
        let laptop = request(endpoint(30), Some(token(&fleet.device(20), endpoint(30))));
        let home = request(endpoint(1), None);
        for request in [&laptop, &home] {
            assert_eq!(gate.on_connect(request).await, Access::Allow);
        }
        assert_eq!(gate.unwelcome(), []);
        fleet.bury(Removed::Key(device(20)));
        assert_eq!(gate.unwelcome(), [(endpoint(30), laptop.connection_id())]);
    }
}
