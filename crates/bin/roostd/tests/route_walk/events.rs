//! Whoever follows events hears each of them once, in time and as long as it listens.

use std::{collections::BTreeSet, time::Duration};

use http::{Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use roost_api::{Event, EventAction, Kind};
use roost_auth::{PolicyKind, PolicySpec, Privilege, RoleSpec};
use roost_transport::PeerIdentity;
use roost_types::UnixMillis;
use serde_json::Value;
use tokio::{sync::mpsc, time::timeout};

use crate::world::{Caller, PATIENCE, World, acl, name, request, root, user};

fn event(seq: u64) -> Event {
    Event {
        seq,
        at: UnixMillis(seq),
        kind: Kind::StoragePool,
        action: EventAction::Updated,
        id: "fast".to_owned(),
        name: Some(name("fast")),
        project: None,
        project_id: None,
        message: String::new(),
    }
}

/// What whoever follows next hears.
fn news(world: &World) -> mpsc::Sender<Event> {
    let (news, heard) = mpsc::channel(16);
    *world.news.lock().unwrap() = Some(heard);
    news
}

async fn watch(world: &World) -> Response<Incoming> {
    watch_as(world, root()).await
}

async fn watch_as(world: &World, peer: PeerIdentity) -> Response<Incoming> {
    let watch = request("GET", "/v1/events", &Value::Null).map(Full::new);
    let reply = roost_transport::send(world.connect(peer), watch).await;
    let reply = reply.unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    reply
}

fn events(text: &[u8]) -> impl Iterator<Item = Event> {
    let lines = text.split(|byte| *byte == b'\n');
    let events = lines.filter(|line| line.starts_with(b"{"));
    events.map(|line| serde_json::from_slice(line).unwrap())
}

#[tokio::test]
async fn events_that_come_together_are_lines_of_their_own() {
    let world = World::new().await;
    // It stays to the end, because the end of an answer also ends a line.
    let news = news(&world);
    let mut expected = String::new();
    for event in [event(1), event(2)] {
        expected += &serde_json::to_string(&event).unwrap();
        expected.push('\n');
        news.send(event).await.unwrap();
    }
    let mut body = watch(&world).await.into_body();
    let mut heard = String::new();
    while heard.len() < expected.len() {
        let frame = timeout(PATIENCE, body.frame()).await;
        let frame = frame.unwrap_or_else(|_| panic!("nothing comes after {heard:?}"));
        let data = frame.expect("the answer ended").unwrap().into_data();
        heard += str::from_utf8(&data.unwrap()).unwrap();
    }
    assert_eq!(heard, expected);
}

/// Far more events than the buffers between a sender and a client hold.
const MANY: u64 = 100_000;

#[tokio::test(flavor = "multi_thread")]
async fn whoever_is_slow_to_read_events_misses_none() {
    let world = World::new().await;
    let news = news(&world);
    let reply = watch(&world).await;
    let mut said = 0;
    // Until nothing between here and the client takes more.
    while let Ok(sent) = timeout(Duration::from_millis(500), news.send(event(said + 1))).await {
        sent.expect("the answer ended");
        said += 1;
        assert!(
            said < MANY,
            "events pile up or are dropped, as the sender never has to wait"
        );
    }
    drop(news);
    let heard = timeout(PATIENCE, reply.into_body().collect()).await;
    let heard = heard.expect("the answer does not end").unwrap().to_bytes();
    let numbers = events(&heard).map(|event| event.seq);
    assert!(numbers.eq(1..=said), "of {said}");
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_collects_events_for_whoever_is_gone() {
    let world = World::new().await;
    let news = news(&world);
    let reply = watch(&world).await;
    drop(reply);
    let ended = timeout(PATIENCE, news.closed()).await;
    ended.expect("somebody still listens");
}

/// The right to read each kind of object. Nobody else may hear what one is called, or that anything
/// happens to it.
fn read_by(kind: Kind) -> Privilege {
    match kind {
        Kind::Vm => Privilege::VmRead,
        Kind::NodeSettings => Privilege::NodeRead,
        Kind::FleetSettings => Privilege::FleetRead,
        // An invite lets somebody in, so only whoever could make one sees it.
        Kind::Invite => Privilege::FleetModify,
        kind => {
            let found = roost_api::collection(kind);
            let found = found.unwrap_or_else(|| panic!("say in `read_by` who reads {kind:?}"));
            // The tests of the operation table say which right that has to be.
            found.get.privilege.unwrap()
        }
    }
}

fn kinds() -> impl Iterator<Item = Kind> {
    let known = Kind::ALL.iter().filter(|kind| **kind != Kind::Unknown);
    known.copied()
}

/// The kinds that the caller hears about when something happens to an object of each.
async fn heard_by(world: &World, peer: PeerIdentity) -> BTreeSet<Kind> {
    let news = news(world);
    let reply = watch_as(world, peer).await;
    let lab = world.fleet.unique(PolicyKind::Project, "lab");
    for (seq, kind) in (1..).zip(kinds()) {
        let event = Event {
            kind,
            id: "01900000-0000-7000-8000-00000000abcd".to_owned(),
            project: Some(lab.name.clone()),
            project_id: Some(lab.id),
            ..event(seq)
        };
        news.send(event).await.unwrap();
    }
    drop(news);
    let heard = timeout(PATIENCE, reply.into_body().collect()).await;
    let heard = heard.expect("the answer does not end").unwrap().to_bytes();
    events(&heard).map(|event| event.kind).collect()
}

/// An event that roostd cannot judge is left out, and nobody would notice.
#[tokio::test(flavor = "multi_thread")]
async fn root_hears_about_every_kind_of_object() {
    let kinds: BTreeSet<_> = kinds().collect();
    let world = World::new().await;
    assert_eq!(heard_by(&world, root()).await, kinds);
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_holds_one_right_hears_exactly_about_the_kinds_that_it_shows() {
    let world = World::new().await;
    let give = |right: Option<Privilege>| {
        let role = RoleSpec {
            privileges: right.into_iter().collect(),
            ..RoleSpec::default()
        };
        world.fleet.put("only", &PolicySpec::Role(role));
    };
    give(None);
    world.fleet.put("vera", &acl("/", user("vera"), "only"));
    let rights = Privilege::ALL.iter().copied();
    for right in rights.filter(|right| right.fits_a_role()) {
        give(Some(right));
        let shown: BTreeSet<_> = kinds().filter(|kind| read_by(*kind) == right).collect();
        let heard = heard_by(&world, world.peer(Caller::LocalViewer)).await;
        assert_eq!(heard, shown, "{right}");
    }
}
