//! Whoever follows events hears each of them once, in time and as long as it listens.

use std::{collections::BTreeSet, time::Duration};

use http::{Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use roost_api::{Event, EventAction, Kind};
use roost_auth::PolicyKind;
use roost_types::UnixMillis;
use serde_json::Value;
use tokio::{sync::mpsc, time::timeout};

use crate::world::{PATIENCE, World, name, request, root};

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
    let watch = request("GET", "/v1/events", &Value::Null).map(Full::new);
    let reply = roost_transport::send(world.connect(root()), watch).await;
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

/// An event that roostd cannot judge is left out, and nobody would notice.
#[tokio::test(flavor = "multi_thread")]
async fn root_hears_about_every_kind_of_object() {
    let world = World::new().await;
    let news = news(&world);
    let reply = watch(&world).await;
    let lab = world.fleet.unique(PolicyKind::Project, "lab");
    let known = Kind::ALL.iter().filter(|kind| **kind != Kind::Unknown);
    let kinds: BTreeSet<_> = known.copied().collect();
    for (seq, kind) in (1..).zip(&kinds) {
        let event = Event {
            kind: *kind,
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
    let heard: BTreeSet<_> = events(&heard).map(|event| event.kind).collect();
    assert_eq!(heard, kinds);
}
