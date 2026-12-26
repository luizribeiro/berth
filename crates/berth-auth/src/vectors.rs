//! What is signed must never change, or nodes and clients with different versions of berth stop
//! understanding each other. Every payload is here twice: with everything in it, and with as little
//! as possible.

use std::fmt::Debug;

use berth_forms::{Sample, forms};
use berth_types::{
    Blake3, Labels, LeaseId, Millis, ObjectId, SettingLimits, Sha256, UniqueName, VmDefaults,
};
use schemars::JsonSchema;
use serde_json::{Value, json};

use crate::{
    AclSpec, BodyDigest, Ceilings, ChannelPrincipal, DelegateSpec, Demand, DeviceSpec,
    FleetSettings, GUEST_GRANTABLE, GrantSpec, Lease, PolicyKind, PolicyObject, Principal,
    Privilege, ProjectSpec, RequestProof, RequestTarget, RoleSpec, Signed, SignedPayload, SignerId,
    TokenSpec, UserSpec, UserVia,
    testing::{
        NOW, World, ceilings_of, chain, demand, device_id, fleet, guest, key, name, node,
        on_device, public, root_on, token_id, vm,
    },
};

/// Signs a payload as a sample. Fails unless it survives the way through bytes and text.
fn vector<T: SignedPayload + Debug + PartialEq>(out: &mut Vec<Sample>, title: &str, payload: &T) {
    let signed = Signed::sign(payload, &key(1)).unwrap();
    let title = format!("{} {title}", T::DOMAIN);
    out.push(Sample::new(title.trim_end(), form(&signed)));
}

fn form<T: SignedPayload>(signed: &Signed<T>) -> Value {
    json!({ "signed": signed.to_token(), "digest": signed.digest() })
}

/// Reads what any version of berth signed.
fn again(sample: &Sample) -> Result<Value, String> {
    match sample.kind() {
        RequestProof::DOMAIN => verified::<RequestProof>(sample),
        Lease::DOMAIN => verified::<Lease>(sample),
        _ => Err("nothing reads it any more, so nobody can check it".to_owned()),
    }
}

fn verified<T: SignedPayload>(sample: &Sample) -> Result<Value, String> {
    let token = sample.value["signed"].as_str().unwrap_or_default();
    let signed: Signed<T> = token.parse().map_err(|error| format!("{error}"))?;
    let read = signed.verify(signed.claimed_key());
    let read = read.map_err(|error| format!("{error}"))?.into_inner();
    let written = Signed::sign(&read, &key(1)).unwrap();
    // Otherwise a part of what was signed is not in the payload any more.
    assert_eq!(
        written.payload_bytes(),
        signed.payload_bytes(),
        "{}",
        sample.title
    );
    Ok(form(&signed))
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
    let mut out = Vec::new();
    vector(&mut out, "plain", &plain);
    vector(&mut out, "create", &place);
    vector(&mut out, "upload", &upload);
    vector(&mut out, "for the converger", &channel(converger));
    vector(&mut out, "for root", &channel(root));
    vector(&mut out, "for a user", &channel(local));
    vector(&mut out, "for a guest", &channel(workload));
    forms!("requests").check(&out, again);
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
    let mut out = Vec::new();
    vector(&mut out, "full", &lease);
    vector(&mut out, "empty", &least);
    forms!("leases").check(&out, again);
}

/// Fails if a field that `T` has is not in the sample.
fn whole<T: JsonSchema>(sample: &Value) {
    let schema = schemars::schema_for!(T);
    let fields = schema.get("properties").and_then(Value::as_object);
    for field in fields.unwrap().keys() {
        assert!(sample.get(field).is_some(), "{sample} has no {field}");
    }
}

/// The policy is JSON inside of signed changes, and what a node cannot read of it gives nobody any
/// rights.
#[test]
fn policies() {
    let vm = json!({ "vcpus": 16, "cpuWeight": 200, "memoryMib": 65536, "diskGib": 1000, "ttlSeconds": 604_800 });
    let limits = json!({
        "agent": { "install": ["off", "on"] }, "vm": vm,
        "perNode": { "vms": 9, "vcpus": 64, "memoryMib": 131072, "diskGib": 4000 },
    });
    whole::<SettingLimits>(&limits);
    let defaults = json!({
        "agent": { "install": "off" }, "stop": { "gracefulTimeoutSeconds": 600 },
    });
    whole::<VmDefaults>(&defaults);
    let agents = &World::new().policy.grants[&name("agents")];
    let project = json!({ "description": "Trying things", "defaults": defaults });
    whole::<ProjectSpec>(&project);
    let user = json!({ "displayName": "Al", "disabled": true, "localUids": { "home": 1000 } });
    whole::<UserSpec>(&user);
    let role = json!({ "description": "Everything", "privileges": Privilege::ALL });
    whole::<RoleSpec>(&role);
    let acl = |subject: Value| {
        json!({
            "path": "/projects/lab", "subject": subject, "role": "admin", "propagate": false,
        })
    };
    whole::<AclSpec>(&acl(json!({ "user": "al" })));
    let token = json!({
        "publicKey": public(1),
        "owner": "al",
        "roles": [{ "path": "/fleet", "role": "viewer", "propagate": false }],
        "expiresAt": NOW,
    });
    whole::<TokenSpec>(&token);
    let device = json!({
        "publicKey": public(1), "user": "al", "rolesCeiling": "viewer", "expiresAt": NOW,
    });
    whole::<DeviceSpec>(&device);
    let mut grant = serde_json::to_value(&agents.entry.spec).unwrap();
    grant["expiresAt"] = json!(NOW);
    grant["ceilings"]["nodes"] = json!({ "named": ["home"] });
    whole::<GrantSpec>(&grant);
    whole::<Ceilings>(&grant["ceilings"]);
    let settings = json!({
        "defaults": defaults, "limits": limits, "projectLimits": { "lab": limits },
    });
    whole::<FleetSettings>(&settings);

    let samples = [
        ("project", project),
        ("user", user),
        ("group", json!({ "members": ["al"] })),
        ("role", role),
        ("acl of a user", acl(json!({ "user": "al" }))),
        ("acl of a group", acl(json!({ "group": "crew" }))),
        ("acl of a token", acl(json!({ "token": "ci" }))),
        (
            "acl of a service",
            acl(json!({ "service": { "name": "nix", "node": "home" } })),
        ),
        ("token", token),
        ("device", device),
        (
            "grant",
            json!({ "spec": grant, "resolved": agents.resolved }),
        ),
        ("settings", settings),
    ];
    let samples = samples.map(|(title, value)| Sample::new(title, value));
    forms!("policies").check(&samples, |sample| {
        let kind = sample.kind().parse::<PolicyKind>().unwrap();
        let (spec, resolved) = match kind {
            PolicyKind::Grant => (
                &sample.value["spec"],
                sample.value["resolved"].to_string().into_bytes(),
            ),
            _ => (&sample.value, Vec::new()),
        };
        let object = PolicyObject {
            kind,
            name: name("web"),
            labels: Labels::default(),
            managed_by: None,
            spec_json: spec.to_string().into_bytes(),
            resolved_json: resolved,
        };
        let spec = object.spec().map_err(|error| error.to_string())?;
        let again = PolicyObject::new(object.name, object.labels, None, &spec).unwrap();
        let json = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap();
        Ok(match kind {
            PolicyKind::Grant => json!({
                "spec": json(&again.spec_json), "resolved": json(&again.resolved_json),
            }),
            _ => json(&again.spec_json),
        })
    });
}

/// Signed changes say who asked for them, and the audit log and the VMs say it as well.
#[test]
fn principals() {
    let service = |name| Principal::Service {
        name,
        node: node(1),
    };
    let of_the_socket = UserVia::LocalSocket {
        node: node(1),
        uid: 1001,
    };
    let all = [
        ("user", on_device("alice")),
        (
            "local user",
            Principal::User {
                user: name("bob"),
                via: of_the_socket,
            },
        ),
        (
            "token",
            Principal::Token {
                id: token_id("ci"),
                name: name("ci"),
                owner: name("bob"),
            },
        ),
        ("service", service(name("nix"))),
        ("root", root_on(1)),
        ("workload", Principal::Workload(guest(&[(1, 1), (2, 2)]))),
        ("node", Principal::Node { node: node(1) }),
    ];
    let samples = all.map(|(title, who)| Sample::new(title, serde_json::to_value(who).unwrap()));
    forms!("principals").check(&samples, berth_forms::again::<Principal>);
}
