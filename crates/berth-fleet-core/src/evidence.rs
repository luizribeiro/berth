use berth_auth::{
    BodyDigest, Lease, NonceUse, Principal, ReplayCache, RequestProof, RequestTarget, Signed,
    SignerId, VerifyContext, VerifyError, headers_digest, is_placed, manager_meant, principal_of,
    verify_proof,
};
use berth_types::{Blake3, Manager, NodeId, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Lets the node that will run a VM check for itself who asked for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CallerEvidence {
    /// The caller's own proof, or that of the node on whose channel the caller spoke. It was made
    /// for the entry node, so it also names every node that may run the VM.
    pub proof: Signed<RequestProof>,
    /// The headers of the request that the proof covers, from [`berth_auth::covered_headers`].
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// Capacity that the home node set aside. Always for a guest and never for anybody else.
    #[serde(default)]
    pub lease: Option<Signed<Lease>>,
}

/// What the evidence is used for.
#[derive(Debug)]
pub enum EvidenceUse<'a> {
    /// A question, which leaves the nonce unused.
    Quote,
    /// The same reserve again is the same reserve.
    Reserve {
        vm: VmId,
        replay: &'a mut ReplayCache,
    },
}

/// Only [`verify_evidence`] creates one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedCaller {
    principal: Principal,
    manager: Option<Manager>,
    lease: Option<Lease>,
}

impl VerifiedCaller {
    pub fn principal(&self) -> &Principal {
        &self.principal
    }

    /// Who the caller says will manage the VM.
    pub fn manager(&self) -> Option<&Manager> {
        self.manager.as_ref()
    }

    /// Present for every guest. The node still compares it with what the VM needs, with
    /// [`Lease::admits`], and creates the VM with [`Lease::child_chain`].
    pub fn lease(&self) -> Option<&Lease> {
        self.lease.as_ref()
    }
}

/// Checks who asked for a VM, on a node that another node asks to run it. `create` is the digest of
/// the exact body of the create request, and `delivered_by` the node at the other end of the
/// transport. A node that runs the VM of a request it received itself has checked the proof already.
pub fn verify_evidence(
    evidence: &CallerEvidence,
    create: Blake3,
    delivered_by: NodeId,
    cx: &VerifyContext<'_>,
    used_for: EvidenceUse<'_>,
) -> Result<VerifiedCaller, VerifyError> {
    let proof = verify_proof(&evidence.proof, cx)?;
    let RequestTarget::Place { via, nodes } = &proof.target else {
        return Err(VerifyError::WrongTarget);
    };
    if *via != delivered_by || !nodes.contains(&cx.me) {
        return Err(VerifyError::WrongTarget);
    }
    if !is_placed(&proof.method, &proof.path_and_query) {
        return Err(VerifyError::Mismatch("path"));
    }
    if proof.body != BodyDigest::Blake3(create) {
        return Err(VerifyError::Mismatch("body"));
    }
    let headers: Vec<_> = (evidence.headers.iter())
        .map(|(name, value)| (name.as_str(), value.as_bytes()))
        .collect();
    if proof.headers != headers_digest(&headers) {
        return Err(VerifyError::Mismatch("headers"));
    }
    // A node may vouch for a caller on its own channels, and only at its own door.
    if let SignerId::Node(node) = proof.signer
        && (node != *via || proof.on_behalf.is_none())
    {
        return Err(VerifyError::NotItsChannel);
    }
    let principal = principal_of(&proof, cx)?;
    let manager = manager(&evidence.headers, &principal)?;
    let lease = match (&principal, &evidence.lease) {
        (Principal::Workload(who), Some(lease)) => {
            let home = SignerId::Node(cx.keys.home());
            let home = cx.keys.key(&home).ok_or(VerifyError::UnknownSigner)?;
            let lease = lease.verify(&home.key)?.into_inner();
            if lease.fleet != cx.keys.fleet() {
                return Err(VerifyError::WrongFleet);
            }
            if lease.not_after <= cx.now {
                return Err(VerifyError::Expired);
            }
            if lease.chain != who.chain || !lease.nodes.contains(&cx.me) {
                return Err(VerifyError::Mismatch("lease"));
            }
            Some(lease)
        }
        (Principal::Workload(_), None) | (_, Some(_)) => {
            return Err(VerifyError::Mismatch("lease"));
        }
        (_, None) => None,
    };
    if let EvidenceUse::Reserve { vm, replay } = used_for {
        if lease.as_ref().is_some_and(|lease| lease.child != vm) {
            return Err(VerifyError::Mismatch("lease"));
        }
        let once = NonceUse::Create { vm, body: create };
        replay.consume(&proof.signer, &proof.nonce, proof.exp, once, cx.now)?;
    }
    Ok(VerifiedCaller {
        principal,
        manager,
        lease,
    })
}

fn manager(
    headers: &[(String, String)],
    caller: &Principal,
) -> Result<Option<Manager>, VerifyError> {
    let mut managers = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("berth-manager"));
    let manager = managers.next().map(|(_, value)| value.parse());
    let (Ok(named), None) = (manager.transpose(), managers.next()) else {
        return Err(VerifyError::Mismatch("headers"));
    };
    let meant = named.map(|named| manager_meant(named, caller, false));
    (meant.transpose()).map_err(|_| VerifyError::Mismatch("headers"))
}

#[cfg(test)]
mod tests {
    use berth_auth::{
        ChannelPrincipal, Creator, Demand, GUEST_GRANTABLE, OwnerChain, UserVia, WorkloadId,
    };
    use berth_types::{
        DeviceId, FleetId, GiB, Incarnation, LeaseId, MiB, Millis, ObjectId, Reach, UniqueName,
        UnixMillis,
    };

    use super::*;
    use crate::{
        Removed, RosterOp,
        testing::{
            ALICE, ATTIC, BOB, CELLAR, HOME, Lab, NOBODY, NOW, name, node, public, sign, user, vm,
        },
    };

    const BODY: &[u8] = b"{}";

    fn alice() -> SignerId {
        SignerId::Device(DeviceId::from_digest(&public(ALICE).digest()))
    }

    /// Alice asks `cellar` for a VM on `attic` or `home`.
    fn by_alice(lab: &Lab) -> RequestProof {
        RequestProof {
            fleet: lab.fleet(),
            signer: alice(),
            on_behalf: None,
            target: RequestTarget::Place {
                via: node(CELLAR),
                nodes: vec![node(ATTIC), node(HOME)],
            },
            method: "POST".into(),
            path_and_query: "/v1/vms".into(),
            headers: headers_digest(&[]),
            body: BodyDigest::of(BODY),
            nonce: [1; 16],
            iat: NOW,
            exp: NOW.after(Millis(30_000)),
            roster_head: None,
        }
    }

    fn guest() -> WorkloadId {
        let creator = Creator::User(user("alice"));
        WorkloadId {
            vm: vm(1),
            incarnation: Incarnation::new(NOW, [1; 10]),
            node: node(CELLAR),
            project: Lab::new().project("default"),
            chain: OwnerChain::new(creator, vm(1), node(CELLAR)),
        }
    }

    /// A guest on `cellar` asks for a child.
    fn by_guest(lab: &Lab) -> RequestProof {
        RequestProof {
            signer: SignerId::Node(node(CELLAR)),
            on_behalf: Some(ChannelPrincipal::Workload(guest())),
            ..by_alice(lab)
        }
    }

    fn lease() -> Lease {
        Lease {
            fleet: Lab::new().fleet(),
            id: LeaseId::new(NOW, [2; 10]),
            grant: UniqueName {
                name: name("agents"),
                id: ObjectId::new([5; 16]),
            },
            child: vm(2),
            chain: guest().chain,
            project: Lab::new().project("default"),
            privileges: GUEST_GRANTABLE.iter().copied().collect(),
            demand: Demand {
                vcpus: 1,
                memory: MiB(512),
                disk: GiB(1),
                ttl_seconds: Some(60),
                images: [].into(),
                networks: [].into(),
                storage: [].into(),
                host_forwards: 0,
                exposes: false,
                nested: false,
                reach: Reach::Internet,
                cpu_weight: 100,
                nodes: vec![node(ATTIC)],
                delegate: None,
            },
            nodes: vec![node(ATTIC)],
            not_after: NOW.after(Millis(1000)),
        }
    }

    fn evidence(proof: Signed<RequestProof>, lease: Option<Signed<Lease>>) -> CallerEvidence {
        CallerEvidence {
            proof,
            headers: Vec::new(),
            lease,
        }
    }

    fn verify_on(
        me: u8,
        lab: &Lab,
        evidence: &CallerEvidence,
        used_for: EvidenceUse<'_>,
    ) -> Result<VerifiedCaller, VerifyError> {
        let cx = VerifyContext {
            me: node(me),
            keys: lab.roster(),
            now: NOW,
            started: UnixMillis(0),
        };
        verify_evidence(evidence, Blake3::of(BODY), node(CELLAR), &cx, used_for)
    }

    fn quote(
        lab: &Lab,
        by: u8,
        proof: &RequestProof,
        lease: Option<Signed<Lease>>,
    ) -> Result<VerifiedCaller, VerifyError> {
        let proof = sign(by, proof);
        verify_on(ATTIC, lab, &evidence(proof, lease), EvidenceUse::Quote)
    }

    #[test]
    fn the_node_that_runs_a_vm_learns_who_asked_for_it() {
        let lab = Lab::new();
        let user = quote(&lab, ALICE, &by_alice(&lab), None).unwrap();
        let expected = Principal::User {
            user: name("alice"),
            via: UserVia::Device(DeviceId::from_digest(&public(ALICE).digest())),
        };
        assert_eq!((user.principal(), user.lease()), (&expected, None));

        let signed = sign(HOME, &lease());
        let caller = quote(&lab, CELLAR, &by_guest(&lab), Some(signed)).unwrap();
        assert_eq!(*caller.principal(), Principal::Workload(guest()));
        assert_eq!(caller.lease(), Some(&lease()));

        let root = RequestProof {
            on_behalf: Some(ChannelPrincipal::LocalAdmin {
                uid: 0,
                manifest: None,
            }),
            ..by_guest(&lab)
        };
        let caller = quote(&lab, CELLAR, &root, None).unwrap();
        let expected = Principal::LocalAdmin {
            node: node(CELLAR),
            uid: 0,
            manifest: None,
        };
        assert_eq!(*caller.principal(), expected);
    }

    #[test]
    fn a_proof_for_another_purpose_is_no_evidence() {
        type Bend = fn(&mut RequestProof);
        let table: [(&str, Bend, VerifyError); 12] = [
            (
                "for another node",
                |p| p.target = RequestTarget::Node(node(ATTIC)),
                VerifyError::WrongTarget,
            ),
            (
                "for a read",
                |p| p.target = RequestTarget::Fanout { via: node(CELLAR) },
                VerifyError::WrongTarget,
            ),
            (
                "not for this node",
                |p| {
                    p.target = RequestTarget::Place {
                        via: node(CELLAR),
                        nodes: vec![node(HOME)],
                    };
                },
                VerifyError::WrongTarget,
            ),
            (
                "through another node",
                |p| {
                    p.target = RequestTarget::Place {
                        via: node(HOME),
                        nodes: vec![node(ATTIC)],
                    };
                },
                VerifyError::WrongTarget,
            ),
            (
                "a delete",
                |p| p.method = "DELETE".into(),
                VerifyError::Mismatch("path"),
            ),
            (
                "another route",
                |p| p.path_and_query = "/v1/images".into(),
                VerifyError::Mismatch("path"),
            ),
            (
                "another body",
                |p| p.body = BodyDigest::of(b"{ }"),
                VerifyError::Mismatch("body"),
            ),
            (
                "no body",
                |p| p.body = BodyDigest::Empty,
                VerifyError::Mismatch("body"),
            ),
            (
                "another fleet",
                |p| p.fleet = FleetId::new([1; 16]),
                VerifyError::WrongFleet,
            ),
            (
                "an old one",
                |p| (p.iat, p.exp) = (UnixMillis(1), UnixMillis(2)),
                VerifyError::Expired,
            ),
            (
                "for years",
                |p| p.exp = UnixMillis(u64::MAX),
                VerifyError::LifetimeTooLong,
            ),
            (
                "a device for somebody else",
                |p| p.on_behalf = Some(ChannelPrincipal::Workload(guest())),
                VerifyError::NotItsChannel,
            ),
        ];
        let lab = Lab::new();
        for (case, bend, expected) in table {
            let mut proof = by_alice(&lab);
            bend(&mut proof);
            assert_eq!(quote(&lab, ALICE, &proof, None), Err(expected), "{case}");
        }

        let forged = quote(&lab, BOB, &by_alice(&lab), None);
        assert_eq!(forged, Err(VerifyError::WrongKey));
        let mut revoked = lab.clone();
        revoked.push(HOME, RosterOp::RevokeKey { id: alice() });
        let result = quote(&revoked, ALICE, &by_alice(&lab), None);
        assert_eq!(result, Err(VerifyError::Revoked));
    }

    #[test]
    fn a_node_speaks_only_for_its_own_channels_at_its_own_door() {
        let lab = Lab::new();
        let signed = || Some(sign(HOME, &lease()));
        let by_home = RequestProof {
            signer: SignerId::Node(node(HOME)),
            ..by_guest(&lab)
        };
        let nobody = RequestProof {
            on_behalf: None,
            ..by_guest(&lab)
        };
        let mut elsewhere = guest();
        elsewhere.node = node(HOME);
        let elsewhere = RequestProof {
            on_behalf: Some(ChannelPrincipal::Workload(elsewhere)),
            ..by_guest(&lab)
        };
        let stranger = RequestProof {
            on_behalf: Some(ChannelPrincipal::LocalUser {
                uid: 1000,
                user: name("alice"),
            }),
            ..by_guest(&lab)
        };
        // True, but cellar did not see it and only passes it on.
        let root = ChannelPrincipal::LocalAdmin {
            uid: 0,
            manifest: None,
        };
        let through_cellar = RequestProof {
            signer: SignerId::Node(node(HOME)),
            on_behalf: Some(root),
            ..by_guest(&lab)
        };
        for (case, by, proof) in [
            (
                "root on home, says home through cellar",
                HOME,
                through_cellar,
            ),
            ("a guest of cellar, says home", HOME, by_home),
            ("the node itself", CELLAR, nobody),
            ("a guest of home", CELLAR, elsewhere),
            ("an account that is not alice's", CELLAR, stranger),
        ] {
            let result = quote(&lab, by, &proof, signed());
            assert_eq!(result, Err(VerifyError::NotItsChannel), "{case}");
        }
        let mut evicted = lab.clone();
        evicted.bury(Removed::Node(node(CELLAR)));
        let result = quote(&evicted, CELLAR, &by_guest(&lab), signed());
        assert_eq!(result, Err(VerifyError::UnknownSigner));
    }

    #[test]
    fn a_guest_needs_capacity_from_the_home_node() {
        type Bend = fn(&mut Lease);
        let lab = Lab::new();
        let proof = by_guest(&lab);
        let with = |by: u8, lease: &Lease| quote(&lab, CELLAR, &proof, Some(sign(by, lease)));
        let mismatch = Err(VerifyError::Mismatch("lease"));
        assert_eq!(quote(&lab, CELLAR, &proof, None), mismatch);
        let of_user = quote(&lab, ALICE, &by_alice(&lab), Some(sign(HOME, &lease())));
        assert_eq!(of_user, mismatch);
        for by in [CELLAR, ATTIC, ALICE, NOBODY] {
            assert_eq!(with(by, &lease()), Err(VerifyError::WrongKey));
        }
        let table: [(Bend, VerifyError); 4] = [
            (|l| l.not_after = NOW, VerifyError::Expired),
            (|l| l.fleet = FleetId::new([1; 16]), VerifyError::WrongFleet),
            (
                |l| l.nodes = vec![node(HOME)],
                VerifyError::Mismatch("lease"),
            ),
            (
                |l| {
                    let creator = Creator::User(user("bob"));
                    l.chain = OwnerChain::new(creator, vm(1), node(CELLAR));
                },
                VerifyError::Mismatch("lease"),
            ),
        ];
        for (bend, expected) in table {
            let mut bent = lease();
            bend(&mut bent);
            assert_eq!(with(HOME, &bent), Err(expected));
        }
    }

    #[test]
    fn the_headers_are_those_that_the_caller_signed() {
        let lab = Lab::new();
        let sent = [
            ("Berth-Manager", &b"tofu"[..]),
            ("content-type", b"application/json"),
            ("user-agent", b"berth"),
        ];
        let ask = |signed: &[(&str, &[u8])], passed_on: Vec<(String, String)>| {
            let mut proof = by_alice(&lab);
            proof.headers = headers_digest(signed);
            let evidence = CallerEvidence {
                headers: passed_on,
                ..evidence(sign(ALICE, &proof), None)
            };
            let caller = verify_on(ATTIC, &lab, &evidence, EvidenceUse::Quote)?;
            Ok(caller.manager().cloned())
        };
        let mismatch = Err(VerifyError::Mismatch("headers"));
        let covered = berth_auth::covered_headers(&sent);
        assert_eq!(covered.len(), 2);
        assert_eq!(ask(&sent, covered.clone()), Ok(Some(name("tofu").into())));
        assert_eq!(ask(&[], Vec::new()), Ok(None));
        assert_eq!(ask(&sent, Vec::new()), mismatch);
        assert_eq!(ask(&[], covered), mismatch);
        // Alice is on no node, so she has to say of which one nix is.
        for managers in [&[&b"Not a name"[..]][..], &[b"tofu", b"tofu"], &[b"nix"]] {
            let sent: Vec<_> = (managers.iter())
                .map(|value| ("berth-manager", *value))
                .collect();
            assert_eq!(ask(&sent, berth_auth::covered_headers(&sent)), mismatch);
        }
    }

    #[test]
    fn a_reserve_counts_once_for_one_vm() {
        let lab = Lab::new();
        let mut replay = ReplayCache::default();
        let mut reserve = |evidence: &CallerEvidence, n: u8| {
            let replay = &mut replay;
            let used_for = EvidenceUse::Reserve { vm: vm(n), replay };
            verify_on(ATTIC, &lab, evidence, used_for).map(|_| ())
        };
        let by_user = evidence(sign(ALICE, &by_alice(&lab)), None);
        verify_on(ATTIC, &lab, &by_user, EvidenceUse::Quote).unwrap();
        assert_eq!(reserve(&by_user, 5), Ok(()));
        assert_eq!(reserve(&by_user, 5), Ok(()));
        assert_eq!(reserve(&by_user, 6), Err(VerifyError::Replayed));

        let by_guest = evidence(sign(CELLAR, &by_guest(&lab)), Some(sign(HOME, &lease())));
        // The home node chose the id of the child.
        assert_eq!(reserve(&by_guest, 5), Err(VerifyError::Mismatch("lease")));
        assert_eq!(reserve(&by_guest, 2), Ok(()));
    }

    #[test]
    fn evidence_is_strict_about_its_fields() {
        let lab = Lab::new();
        let evidence = evidence(sign(ALICE, &by_alice(&lab)), None);
        let mut json = serde_json::to_value(&evidence).unwrap();
        assert_eq!(
            serde_json::from_value::<CallerEvidence>(json.clone()).unwrap(),
            evidence
        );
        json["admin"] = true.into();
        serde_json::from_value::<CallerEvidence>(json).unwrap_err();
    }
}
