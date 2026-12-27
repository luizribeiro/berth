use std::sync::Arc;

use berth_auth::{CLOCK_SKEW, Signed, VerifyError};
use berth_fleet_core::{
    Admitted, HelloAudience, HelloSigner, MAX_HELLO_LIFETIME, PeerHello, Roster, RosterError,
};
use berth_types::{Millis, UnixMillis};

use crate::PeerAdmission;

/// What a node hears that is not in the roster of the one that it dials.
const STRANGER: &str = "no node of this fleet has this endpoint key";
const REMOVED: &str = "this peer is no longer a member of the fleet";

/// Whether a node that was refused for this reason is not, or no longer, in the fleet.
///
/// When no relay takes the node, the dialer gives the reasons of all of them, each after the name of
/// its relay.
pub fn is_not_a_member(reason: &str) -> bool {
    let mut said = reason.split("; ").map(|one| {
        let relay = one.strip_prefix("the relay ");
        let named = relay.and_then(|one| one.split_once(": "));
        named.map_or(one, |(_, why)| why)
    });
    said.all(|why| [STRANGER, REMOVED].contains(&why))
}

/// Admits whom the current roster admits. Nodes and relays both use it, so they never disagree.
pub struct RosterAdmission<R, C> {
    roster: R,
    now: C,
}

impl<R, C> RosterAdmission<R, C>
where
    R: Fn() -> Arc<Roster> + Send + Sync,
    C: Fn() -> UnixMillis + Send + Sync,
{
    /// `roster` is asked every time, because the roster changes while peers are connected.
    pub fn new(roster: R, now: C) -> Self {
        Self { roster, now }
    }
}

impl<R, C> PeerAdmission for RosterAdmission<R, C>
where
    R: Fn() -> Arc<Roster> + Send + Sync,
    C: Fn() -> UnixMillis + Send + Sync,
{
    fn node(&self, key: &[u8; 32]) -> Option<Admitted> {
        (self.roster)()
            .peer(key)
            .map(|node| Admitted::Node(node.id))
    }

    fn hello(
        &self,
        hello: &Signed<PeerHello>,
        key: &[u8; 32],
        audience: &HelloAudience,
    ) -> Result<Admitted, RosterError> {
        (self.roster)().admit_hello(hello, key, audience, (self.now)())
    }

    fn still(&self, admitted: &Admitted, key: &[u8; 32]) -> bool {
        (self.roster)().still_admits(admitted, key, (self.now)())
    }

    fn now(&self) -> UnixMillis {
        (self.now)()
    }
}

/// A peer that was let in. Nodes and relays decide by the same rules whom that is and for how long.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Visit {
    pub admitted: Admitted,
    /// For a peer that has only an invite.
    until: Option<UnixMillis>,
}

impl Visit {
    /// Whom the endpoint `key` belongs to, or what to tell it. A node needs no hello.
    pub fn admit(
        admission: &dyn PeerAdmission,
        key: &[u8; 32],
        hello: Option<&Signed<PeerHello>>,
        audience: &HelloAudience,
    ) -> Result<Self, String> {
        if let Some(visit) = Self::of_node(admission, key) {
            return Ok(visit);
        }
        let hello = hello.ok_or(STRANGER)?;
        let admitted = admission
            .hello(hello, key, audience)
            .map_err(|error| refusal_reason(&error, hello, admission.now()))?;
        let until = invited_until(hello, admission.now());
        Ok(Self { admitted, until })
    }

    pub fn of_node(admission: &dyn PeerAdmission, key: &[u8; 32]) -> Option<Self> {
        let admitted = admission.node(key)?;
        let until = None;
        Some(Self { admitted, until })
    }

    /// Why the peer has to go now, if it has to.
    pub fn is_over(&self, admission: &dyn PeerAdmission, key: &[u8; 32]) -> Option<&'static str> {
        if self.until.is_some_and(|until| until <= admission.now()) {
            return Some("an invite is only for joining the fleet");
        }
        let still = admission.still(&self.admitted, key);
        (!still).then_some(REMOVED)
    }
}

/// Joining a fleet takes two requests.
const JOINING: Millis = Millis(300_000);

/// When a peer has to leave that has only an invite. Its [`Admitted`] does not say when the invite
/// ends, and nobody else needs a connection that ends by itself.
fn invited_until(hello: &Signed<PeerHello>, now: UnixMillis) -> Option<UnixMillis> {
    let HelloSigner::Invite(invite) = hello.peek_unverified().ok()?.signer else {
        return None;
    };
    let ends = invite.peek_unverified().map_or(now, |it| it.not_after);
    Some(ends.min(now.after(JOINING)))
}

/// What to tell a peer whose hello was refused. The usual cause is a clock that is wrong, and
/// neither side can find that out alone.
fn refusal_reason(error: &RosterError, hello: &Signed<PeerHello>, now: UnixMillis) -> String {
    if !matches!(error, RosterError::Signature(VerifyError::Expired)) {
        return error.to_string();
    }
    let Ok(claimed) = hello.peek_unverified() else {
        return error.to_string();
    };
    let exp = claimed.exp;
    let latest = now.after(MAX_HELLO_LIFETIME).after(CLOCK_SKEW);
    if exp <= now {
        let late = (now.0 - exp.0).div_ceil(1000);
        format!("the introduction expired {late} s ago by the clock here; compare the two clocks")
    } else if exp > latest {
        let early = (exp.0 - latest.0).div_ceil(1000);
        format!(
            "the introduction is dated {early} s too far ahead of the clock here; compare the \
             two clocks"
        )
    } else {
        "the key that signed the introduction has expired".into()
    }
}
