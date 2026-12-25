//! What is signed must never change, or nodes and clients with different versions of berth stop
//! understanding each other. Every payload is here twice: with everything in it, and with as little
//! as possible.

use std::fmt::{Debug, Write as _};

use berth_types::{Blake3, LeaseId, Millis, ObjectId, Sha256, UniqueName};
use data_encoding::HEXLOWER;

use crate::{
    BodyDigest, ChannelPrincipal, DelegateSpec, Demand, GUEST_GRANTABLE, Lease, RequestProof,
    RequestTarget, Signed, SignedPayload, SignerId,
    testing::{
        NOW, World, ceilings_of, chain, demand, device_id, fleet, guest, key, name, node, public,
        token_id, vm,
    },
};

/// Fails unless the payload survives the way through bytes and text.
fn vector<T: SignedPayload + Debug + PartialEq>(out: &mut String, title: &str, payload: &T) {
    let signed = Signed::sign(payload, &key(1)).unwrap();
    let back: Signed<T> = signed.to_token().parse().unwrap();
    assert_eq!(*back.verify(&public(1)).unwrap(), *payload, "{title}");
    writeln!(out, "{} {title}", T::DOMAIN).unwrap();
    writeln!(out, "  {}", HEXLOWER.encode(signed.payload_bytes())).unwrap();
    writeln!(out, "  {}", signed.digest()).unwrap();
    writeln!(out, "  {signed}").unwrap();
}

#[test]
fn requests() {
    let plain = RequestProof {
        fleet: fleet(),
        signer: SignerId::Device(device_id("bob")),
        on_behalf: None,
        target: RequestTarget::Node(node(1)),
        method: "GET".into(),
        path_and_query: "/v1/vms?project=lab".into(),
        headers: Blake3::of(b""),
        body: BodyDigest::Empty,
        nonce: [9; 16],
        iat: NOW,
        exp: NOW.after(Millis(30_000)),
        roster_head: None,
    };
    let place = RequestProof {
        signer: SignerId::Token(token_id("ci")),
        target: RequestTarget::Place {
            via: node(1),
            nodes: vec![node(1), node(2)],
        },
        method: "POST".into(),
        path_and_query: "/v1/vms".into(),
        body: BodyDigest::of(b"{}"),
        roster_head: Some(Blake3::of(b"head")),
        ..plain.clone()
    };
    let channel = |on_behalf| RequestProof {
        signer: SignerId::Node(node(1)),
        on_behalf: Some(on_behalf),
        target: RequestTarget::Fanout { via: node(1) },
        ..plain.clone()
    };
    let upload = RequestProof {
        body: BodyDigest::Streamed(Sha256::of(b"image")),
        ..plain.clone()
    };
    let converger = ChannelPrincipal::LocalAdmin {
        uid: 990,
        manifest: Some(name("nix")),
    };
    let root = ChannelPrincipal::LocalAdmin {
        uid: 0,
        manifest: None,
    };
    let local = ChannelPrincipal::LocalUser {
        uid: 1001,
        user: name("bob"),
    };
    let workload = ChannelPrincipal::Workload(guest(&[(1, 1), (2, 2)]));
    let mut out = String::new();
    vector(&mut out, "plain", &plain);
    vector(&mut out, "create", &place);
    vector(&mut out, "upload", &upload);
    vector(&mut out, "for the converger", &channel(converger));
    vector(&mut out, "for root", &channel(root));
    vector(&mut out, "for a user", &channel(local));
    vector(&mut out, "for a guest", &channel(workload));
    insta::assert_snapshot!(out);
}

#[test]
fn leases() {
    let world = World::new();
    let lease = Lease {
        fleet: fleet(),
        id: LeaseId::new(NOW, [6; 10]),
        grant: UniqueName {
            name: name("agents"),
            id: ObjectId::new([9; 16]),
        },
        child: vm(2),
        chain: chain(&[(1, 1)]),
        project: UniqueName {
            name: name("lab"),
            id: ObjectId::new([8; 16]),
        },
        privileges: GUEST_GRANTABLE.iter().copied().collect(),
        demand: Demand {
            delegate: Some(DelegateSpec {
                privileges: GUEST_GRANTABLE.iter().copied().collect(),
                ceilings: ceilings_of(&world),
            }),
            ..demand()
        },
        nodes: vec![node(1), node(2)],
        not_after: NOW,
    };
    let least = Lease {
        privileges: [].into(),
        demand: Demand {
            ttl_seconds: None,
            images: [].into(),
            networks: [].into(),
            storage: [].into(),
            nodes: Vec::new(),
            ..demand()
        },
        nodes: Vec::new(),
        ..lease.clone()
    };
    let mut out = String::new();
    vector(&mut out, "full", &lease);
    vector(&mut out, "empty", &least);
    insta::assert_snapshot!(out);
}
