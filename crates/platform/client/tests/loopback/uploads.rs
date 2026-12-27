use std::{io::Cursor, path::Path};

use berth_api::{ImagePath, ImportQuery, MAX_MESSAGE, ProblemCode, ops::IMAGE_IMPORT};
use berth_auth::BodyDigest;
use berth_client::{Client, ClientError, Upload};
use berth_types::Sha256;

use crate::fleet::{Fleet, name, now, problem};

fn image() -> (ImagePath, ImportQuery) {
    let path = ImagePath {
        image: name("debian"),
    };
    (path, ImportQuery::default())
}

/// Larger than any buffer on the way.
fn content() -> Vec<u8> {
    (0..20 * MAX_MESSAGE).map(|n| (n / 7) as u8).collect()
}

async fn import(client: &Client) -> ClientError {
    let upload = Upload::new(Cursor::new(content())).await.unwrap();
    let (path, query) = image();
    let reply = client.upload(&IMAGE_IMPORT, path, query, upload).await;
    reply.unwrap_err()
}

#[tokio::test]
async fn an_upload_is_checked_against_the_digest_in_its_proof() {
    let fleet = Fleet::default();
    fleet.start(1, |_| problem(ProblemCode::AlreadyExists));
    let error = import(&fleet.client([1])).await;
    assert_eq!(error.problem().unwrap().code, ProblemCode::AlreadyExists);
    let seen = &fleet.seen()[0];
    assert_eq!(seen.body, content());
    let digest = Sha256::of(&content());
    let proof = seen.proof.as_ref().unwrap();
    assert_eq!(proof.body, BodyDigest::Streamed(digest));
    let length: usize = seen.headers["content-length"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(length, content().len());
}

#[tokio::test]
async fn an_upload_is_repeated_in_full_after_a_stale_proof() {
    let fleet = Fleet::default();
    fleet.start_with(
        1,
        [
            problem(ProblemCode::ProofStale),
            problem(ProblemCode::AlreadyExists),
        ],
    );
    let error = import(&fleet.client([1])).await;
    assert_eq!(error.problem().unwrap().code, ProblemCode::AlreadyExists);
    assert!(fleet.seen().iter().all(|seen| seen.body == content()));
}

/// The refusal must not be lost while the client is still sending, over a socket either.
#[tokio::test]
async fn an_upload_that_is_refused_early_says_why() {
    let fleet = Fleet::default();
    let later = berth_types::UnixMillis(now().0 + 60_000);
    fleet.start_since(1, later, |_| panic!("the proof is stale"));
    let error = import(&fleet.client([1])).await;
    assert_eq!(error.problem().unwrap().code, ProblemCode::ProofStale);

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("api.sock");
    serve_refusals(&socket);
    for _ in 0..50 {
        let client = Client::local(&socket).await.unwrap();
        let error = import(&client).await;
        assert!(error.problem().is_some(), "{error}");
    }
}

fn serve_refusals(socket: &Path) {
    let listener = berth_transport::UnixTransport::bind(socket, 0o600).unwrap();
    tokio::spawn(async move {
        let refuse = hyper::service::service_fn(|_| async {
            let problem = berth_api::Problem::new(ProblemCode::Forbidden, "no");
            let body = serde_json::to_vec(&problem).unwrap();
            let mut reply = http::Response::new(http_body_util::Full::<bytes::Bytes>::from(body));
            *reply.status_mut() = http::StatusCode::FORBIDDEN;
            Ok::<_, std::convert::Infallible>(reply)
        });
        let limits = berth_transport::ServerLimits::default();
        berth_transport::serve(&listener, refuse, limits, std::future::pending()).await;
    });
}
