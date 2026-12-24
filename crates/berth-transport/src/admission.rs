use std::sync::Arc;

use berth_auth::{CLOCK_SKEW, Signed, VerifyError};
use berth_fleet_core::{
    Admitted, HelloAudience, MAX_HELLO_LIFETIME, PeerHello, Roster, RosterError,
};
use berth_types::UnixMillis;

use crate::PeerAdmission;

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
}

/// What to tell a peer whose hello was refused. The usual cause is a clock that is wrong, and
/// neither side can find that out alone.
pub fn refusal_reason(error: &RosterError, hello: &Signed<PeerHello>, now: UnixMillis) -> String {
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
