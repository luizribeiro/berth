//! What is signed must never change, or fleets with different versions of berth stop trusting each
//! other. Every payload is here twice: with everything in it, and with as little as possible.

use std::fmt::{Debug, Write as _};

use berth_auth::{
    Creator, OwnerChain, PolicyKind, PolicyObject, PolicySpec, Principal, Signed, SignedPayload,
    SignerId,
};
use berth_types::{
    Arch, Blake3, DeviceId, Epoch, FleetId, Generation, InviteId, Labels, Millis, Name, ObjectId,
    ReservationId, TokenId, UniqueName, UnixMillis,
};
use data_encoding::HEXLOWER;

use crate::{
    Assurance, Change, Genesis, HandOver, HelloAudience, HelloSigner, InviteAccept, InviteGrant,
    InviteKind, KeyBinding, KeyEvidence, KeyGrant, NodeAdvert, NodeRecord, Origin, PassiveObject,
    PeerHello, RelayRecord, Removed, Reservation, RosterOp, Tombstone, VmRecord,
    testing::{
        ALICE, ATTIC, CI, HOME, LATER, NOW, ROOT, accept_node, add_key, device_of, invite, name,
        node, node_invite, public, put_user, record, sign, token_of, vm, vm_record,
    },
};

const FLEET: FleetId = FleetId::new([7; 16]);

fn unique(called: &str, id: u8) -> UniqueName {
    UniqueName {
        name: name(called),
        id: ObjectId::new([id; 16]),
    }
}

/// Fails unless the payload survives the way through bytes and text.
fn vector<T: SignedPayload + Debug + PartialEq>(out: &mut String, title: &str, payload: &T) {
    let signed = sign(ROOT, payload);
    let back: Signed<T> = signed.to_token().parse().unwrap();
    assert_eq!(*back.verify(&public(ROOT)).unwrap(), *payload, "{title}");
    writeln!(out, "{}", format!("{} {title}", T::DOMAIN).trim_end()).unwrap();
    writeln!(out, "  {}", HEXLOWER.encode(signed.payload_bytes())).unwrap();
    writeln!(out, "  {}", signed.digest()).unwrap();
    writeln!(out, "  {signed}").unwrap();
}

fn full_record() -> NodeRecord {
    NodeRecord {
        arch: Arch::Aarch64,
        labels: labels(),
        explicit_only: true,
        addrs: vec![
            "192.0.2.7:4433".parse().unwrap(),
            "[2001:db8::7]:4433".parse().unwrap(),
        ],
        ..record(ATTIC, "attic")
    }
}

fn empty_record() -> NodeRecord {
    NodeRecord {
        pools: [].into(),
        ..record(HOME, "home")
    }
}

fn labels() -> Labels {
    Labels([("site".parse().unwrap(), "attic".parse().unwrap())].into())
}

fn full_grant() -> KeyGrant {
    KeyGrant {
        roles_ceiling: Some(unique("viewer", 0)),
        not_after: Some(LATER),
        ..device_of(unique("alice", 8), "alice-laptop", ALICE)
    }
}

fn fleet_settings() -> PolicyObject {
    let settings = serde_json::json!({
        "defaults": { "stop": { "gracefulTimeoutSeconds": 600 } },
        "limits": {
            "vm": { "vcpus": 16, "memoryMib": 65536, "diskGib": 1000, "ttlSeconds": 604_800 },
        },
        "projectLimits": { "web": { "vm": { "vcpus": 4 } } },
    });
    let spec = PolicySpec::Settings(serde_json::from_value(settings).unwrap());
    PolicyObject::new(
        Name::fleet_settings(),
        labels(),
        Some(name("nix").into()),
        &spec,
    )
    .unwrap()
}

fn change(op: RosterOp, origin: Origin) -> Change {
    Change {
        fleet: FLEET,
        epoch: Epoch(1),
        seq: 300,
        prev: Blake3::of(b"prev"),
        at: NOW,
        op,
        origin,
    }
}

fn relay(host_hints: &[&str], on: Option<u8>) -> RelayRecord {
    RelayRecord {
        name: name("relay"),
        url: "https://relay.example".into(),
        host_hints: host_hints.iter().map(|ip| ip.parse().unwrap()).collect(),
        node: on.map(node),
        disabled: false,
    }
}

fn node_evidence() -> KeyEvidence {
    let record = full_record();
    KeyEvidence::Invite {
        invite: sign(ROOT, &node_invite(FLEET, 40, &record)),
        accept: sign(40, &accept_node(40, &record)),
    }
}

fn binding(grant: KeyGrant, not_after: Option<UnixMillis>) -> KeyBinding {
    KeyBinding {
        fleet: FLEET,
        grant,
        after: Generation(0),
        not_after,
    }
}

#[test]
fn genesis() {
    let genesis = |home| Genesis {
        salt: [5; 16],
        created: NOW,
        authority: public(ROOT),
        assurance: Assurance::Software,
        home,
    };
    let mut out = String::new();
    vector(&mut out, "full", &genesis(full_record()));
    vector(&mut out, "empty", &genesis(empty_record()));
    insta::assert_snapshot!(out);
}

#[test]
fn changes() {
    let key = public(ALICE);
    let device_id = SignerId::Device(DeviceId::from_digest(&key.digest()));
    let bound = |grant: &KeyGrant| KeyEvidence::Binding(sign(ROOT, &binding(grant.clone(), None)));
    let plain_token = token_of(unique("alice", 8), "ci", CI);
    let ops = [
        RosterOp::AddAuthority {
            key,
            name: name("spare"),
            assurance: Assurance::Hardware,
        },
        RosterOp::RemoveAuthority { key },
        RosterOp::TransferHome { node: node(ATTIC) },
        RosterOp::AddNode {
            record: full_record(),
            evidence: node_evidence(),
        },
        RosterOp::AddNode {
            record: empty_record(),
            evidence: KeyEvidence::HomeAuthority,
        },
        add_key(&full_grant(), bound(&full_grant())),
        add_key(&plain_token, bound(&plain_token)),
        RosterOp::RemoveNode { node: node(ATTIC) },
        RosterOp::RevokeKey { id: device_id },
        RosterOp::RevokeInvite {
            id: InviteId::new([4; 16]),
        },
        RosterOp::SetNode {
            node: node(ATTIC),
            name: name("loft"),
            labels: labels(),
            pools: [name("rack")].into(),
            explicit_only: true,
            managed_by: Some(name("rack").into()),
        },
        RosterOp::SetRelay {
            relay: relay(&["192.0.2.1", "2001:db8::1"], Some(ATTIC)),
            managed_by: Some(name("rack").into()),
        },
        RosterOp::SetRelay {
            relay: relay(&[], None),
            managed_by: None,
        },
        RosterOp::DropRelay {
            name: name("relay"),
        },
        put_user("alice"),
        RosterOp::DeletePolicy {
            kind: PolicyKind::User,
            name: name("alice"),
        },
        RosterOp::PutPassive(Box::new(PassiveObject {
            kind: name("template"),
            name: name("web"),
            labels: labels(),
            managed_by: Some(name("nix").into()),
            spec_json: b"{}".to_vec(),
        })),
        RosterOp::DropPassive {
            kind: name("template"),
            name: name("web"),
        },
        RosterOp::PutPolicy(Box::new(fleet_settings())),
    ];
    let mut out = String::new();
    for op in ops {
        let title = format!("{op:?}");
        let title: String = title.chars().take_while(|c| c.is_alphanumeric()).collect();
        vector(&mut out, &title, &change(op, Origin::Authority));
    }
    let drop_relay = || RosterOp::DropRelay {
        name: name("relay"),
    };
    let origins = [
        ("from a request", Origin::Request(b"proof".to_vec())),
        (
            "from a node",
            Origin::local(
                node(HOME),
                &Principal::LocalAdmin {
                    node: node(HOME),
                    uid: 0,
                    manifest: None,
                },
            )
            .unwrap(),
        ),
    ];
    for (title, origin) in origins {
        vector(&mut out, title, &change(drop_relay(), origin));
    }
    insta::assert_snapshot!(out);
}

#[test]
fn tombstones() {
    let mut out = String::new();
    let removed = [
        Removed::Node(node(ATTIC)),
        Removed::Key(SignerId::Token(TokenId::from_digest(&public(CI).digest()))),
        Removed::Invite(InviteId::new([4; 16])),
    ];
    for what in removed {
        let tombstone = Tombstone {
            fleet: FLEET,
            what,
            at: NOW,
        };
        vector(&mut out, "", &tombstone);
    }
    insta::assert_snapshot!(out);
}

#[test]
fn invites() {
    let device_kind = |roles_ceiling| InviteKind::Device {
        user: unique("alice", 8),
        roles_ceiling,
    };
    let mut out = String::new();
    vector(&mut out, "node", &node_invite(FLEET, 40, &full_record()));
    vector(
        &mut out,
        "plain node",
        &node_invite(FLEET, 40, &empty_record()),
    );
    let limited: InviteGrant = invite(FLEET, 41, device_kind(Some(unique("viewer", 0))));
    vector(&mut out, "device", &limited);
    vector(
        &mut out,
        "plain device",
        &invite(FLEET, 41, device_kind(None)),
    );

    let accept = accept_node(40, &full_record());
    vector(&mut out, "node", &accept);
    let accept = InviteAccept {
        transport_key: None,
        arch: None,
        ..accept
    };
    vector(&mut out, "device", &accept);
    insta::assert_snapshot!(out);
}

#[test]
fn key_bindings() {
    let mut out = String::new();
    vector(&mut out, "full", &binding(full_grant(), Some(LATER)));
    vector(
        &mut out,
        "empty",
        &binding(token_of(unique("alice", 8), "ci", CI), None),
    );
    insta::assert_snapshot!(out);
}

#[test]
fn hellos() {
    let hello = |audience, signer| PeerHello {
        fleet: FLEET,
        endpoint: [8; 32],
        audience,
        signer,
        exp: LATER,
    };
    let device = SignerId::Device(DeviceId::from_digest(&public(ALICE).digest()));
    let invited = sign(ROOT, &node_invite(FLEET, 40, &full_record()));
    let mut out = String::new();
    let to_node = hello(HelloAudience::Node(node(HOME)), HelloSigner::Key(device));
    vector(&mut out, "device to a node", &to_node);
    let audience = HelloAudience::Relay("https://relay.example".into());
    let to_relay = hello(audience, HelloSigner::Invite(invited));
    vector(&mut out, "invite to a relay", &to_relay);
    insta::assert_snapshot!(out);
}

#[test]
fn placement() {
    let reservation = Reservation {
        fleet: FLEET,
        id: ReservationId::new(NOW, [3; 10]),
        vm: vm(1),
        node: node(ATTIC),
        epoch: Epoch(1),
        body: Blake3::of(b"body"),
        ttl: Millis(15_000),
    };
    let advert = NodeAdvert {
        fleet: FLEET,
        seq: 77,
        node: node(ATTIC),
        at: NOW,
        facts_json: br#"{"version":"0.1.0"}"#.to_vec(),
    };
    let empty = NodeAdvert {
        facts_json: Vec::new(),
        ..advert.clone()
    };
    let placed: VmRecord = vm_record(1, ATTIC, "web");
    let root = Creator::LocalAdmin {
        node: node(ATTIC),
        uid: 0,
    };
    let by_root = VmRecord {
        chain: OwnerChain::new(root, vm(1), node(ATTIC)),
        ..placed.clone()
    };
    let mut out = String::new();
    vector(&mut out, "", &reservation);
    vector(&mut out, "full", &advert);
    vector(&mut out, "empty", &empty);
    vector(&mut out, "", &placed);
    vector(&mut out, "by root", &by_root);
    let hand_over = HandOver {
        fleet: placed.fleet,
        vm: placed.vm,
        from: node(HOME),
        to: node(ATTIC),
        epoch: Epoch(2),
        content: Blake3::of(b"definition and disks"),
        at: NOW,
    };
    vector(&mut out, "", &hand_over);
    let moved = VmRecord {
        epoch: Epoch(2),
        hand_overs: vec![sign(HOME, &hand_over)],
        ..placed
    };
    vector(&mut out, "moved", &moved);
    insta::assert_snapshot!(out);
}
