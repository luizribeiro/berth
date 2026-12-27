//! Replies that go on.

use berth_api::{
    ConsoleQuery, EventQuery, NoPath, ProblemCode, StreamChannel,
    ops::{EVENT_WATCH, VM_CONSOLE},
};
use berth_client::ClientError;

use crate::{
    fleet::{Answer, Fleet, misdirected, node, ok, problem},
    objects::by_name,
};

#[tokio::test]
async fn a_console_is_opened_at_the_host_with_a_proof_that_covers_the_upgrade() {
    let fleet = Fleet::default();
    fleet.start(1, |_| misdirected(node(2)));
    fleet.start(2, |_| Answer::Stream("login: "));
    let client = fleet.client([1, 2]);
    let mut stream = client
        .stream(&VM_CONSOLE, by_name("web"), ConsoleQuery::default())
        .await
        .unwrap();
    let message = stream.recv().await.unwrap().unwrap();
    assert_eq!(message, (StreamChannel::Stdout, "login: ".into()));
    assert_eq!(stream.recv().await.unwrap(), None);
    let seen = fleet.seen();
    assert_eq!(seen[1].node, node(2));
    assert_eq!(seen[1].headers["upgrade"], "websocket");
}

#[tokio::test]
async fn a_refused_stream_says_why() {
    let fleet = Fleet::default();
    fleet.start(1, |_| problem(ProblemCode::Forbidden));
    let client = fleet.client([1]);
    let refused = client.stream(&VM_CONSOLE, by_name("web"), ConsoleQuery::default());
    let error = refused.await.err().unwrap();
    assert_eq!(error.problem().unwrap().code, ProblemCode::Forbidden);

    fleet.start(1, |_| ok(&()));
    let odd = client.stream(&VM_CONSOLE, by_name("web"), ConsoleQuery::default());
    assert!(matches!(odd.await, Err(ClientError::Reply(_))));
}

#[tokio::test]
async fn events_arrive_one_by_one() {
    let line = r#"{"seq":1,"at":0,"kind":"vm","action":"created","id":"x","name":null,"project":null,"message":""}"#;
    let line: &'static str = format!("{line}\n").leak();
    let fleet = Fleet::default();
    fleet.start(1, move |_| Answer::Raw(200, line));
    let client = fleet.client([1]);
    let mut events = client
        .watch(&EVENT_WATCH, NoPath {}, EventQuery::default())
        .await
        .unwrap();
    assert_eq!(events.next().await.unwrap().unwrap().seq, 1);
    assert!(events.next().await.unwrap().is_none());
}
