//! What is wrong with a body is one of several reasons to refuse a request, and the caller hears of the
//! first one.

use bytes::Bytes;
use http::Request;
use roost_api::{AuthKind, OPS, OpSpec, PayloadKind, Problem, Vm, ops};
use roost_spec::code;
use roost_transport::PeerIdentity;
use serde_json::{Value, json};

use crate::world::{Answer, BACKUP, Caller, World};

/// With more labels than an object may have, which is wrong in every body that has some.
fn crowded(world: &World, spec: &OpSpec, vm: &Vm, query: &str) -> Request<Bytes> {
    let mut request = world.call(spec, vm).map(|body| {
        let mut body: Value = serde_json::from_slice(&body).unwrap();
        body["labels"] = (0..65).map(|n| (format!("l{n}"), json!(""))).collect();
        body.to_string().into()
    });
    if !query.is_empty() {
        let uri = request.uri().to_string();
        let joint = if uri.contains('?') { '&' } else { '?' };
        *request.uri_mut() = format!("{uri}{joint}{query}").parse().unwrap();
    }
    request
}

fn is_checked(answer: &Answer) -> bool {
    let problem = serde_json::from_value::<Problem>(answer.body.clone());
    problem.is_ok_and(|problem| {
        let fields = problem.fields.iter();
        fields
            .map(|field| (&*field.path, &*field.code))
            .eq([("labels", code::TOO_MANY)])
    })
}

fn is_unknown(field: &str, answer: &Answer) -> bool {
    let detail = answer.body["detail"].as_str().unwrap_or_default();
    detail.starts_with("unknown ") && detail.contains(&format!("`{field}`"))
}

#[tokio::test(flavor = "multi_thread")]
async fn every_body_is_checked_but_for_some_that_release_the_object() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let mut unread = Vec::new();
    let has_body =
        |spec: &&&OpSpec| spec.body == PayloadKind::Json && spec.auth == AuthKind::Principal;
    for spec in OPS.iter().filter(has_body) {
        let ask = async |query| {
            let request = crowded(&world, spec, &web, query);
            world.ask(Caller::Admin, spec, request).await
        };
        let answer = ask("").await;
        if is_unknown("labels", &answer) {
            continue;
        }
        assert!(is_checked(&answer), "{spec:?}: {}", answer.body);
        let released = ask("release=true").await;
        if !is_unknown("release", &released) && !is_checked(&released) {
            unread.push(spec.id);
        }
    }
    unread.sort_unstable();
    let expected = [
        "acl.put",
        "backup.key.put",
        "device.put",
        "fleet.settings.put",
        "grant.put",
        "group.put",
        "project.put",
        "role.put",
        "token.put",
        "user.put",
        "vm.patch",
        "vm.put",
    ];
    assert_eq!(unread, expected);
}

/// Of somebody without a key, an administrator who asks for what is not there, somebody who may only
/// look, and an administrator.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_body_is_refused_in_its_turn() {
    let world = World::new().await;
    let web = world.vm("web").await;
    for (op, query, expected) in [
        (ops::VM_CLONE.spec, "", [401, 404, 422, 422]),
        (ops::VM_PUT.spec, "", [401, 404, 422, 422]),
        (ops::VM_PUT.spec, "release=true", [401, 404, 403, 200]),
        // Whoever puts something need not wait for it to be there.
        (ops::IMAGE_PUT.spec, "", [401, 422, 422, 422]),
        (ops::IMAGE_PUT.spec, "release=true", [401, 422, 422, 422]),
        (ops::BACKUP_RESTORE.spec, "", [401, 404, 403, 422]),
    ] {
        let there = crowded(&world, op, &web, query);
        let nowhere = "01900000-0000-7000-8000-000000000009";
        let path = there.uri().to_string();
        let path = path
            .replace(&web.metadata.id, nowhere)
            .replace(BACKUP, nowhere);
        let mut gone = there.clone();
        *gone.uri_mut() = path.parse().unwrap();
        let answers = [
            world.send(PeerIdentity::Memory, there.clone()).await,
            world.ask(Caller::Admin, op, gone).await,
            world.ask(Caller::Viewer, op, there.clone()).await,
            world.ask(Caller::Admin, op, there).await,
        ];
        for answer in &answers {
            assert_eq!(is_checked(answer), answer.status == 422, "{}", answer.body);
        }
        let statuses = answers.map(|answer| answer.status.as_u16());
        assert_eq!(statuses, expected, "{}?{query}", op.id);
    }
}
