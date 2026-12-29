//! Images belong to a node and the VMs that use them to projects, so whoever sees one need not see
//! the other.

use std::{io, sync::Arc, time::Duration};

use bytes::Bytes;
use futures_util::{Stream, TryStreamExt as _, stream};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use roost_api::{Image, List, OpSpec, Problem, ProblemCode, ops};
use roost_auth::{PolicySpec, Privilege, RoleSpec};
use roost_service::NodeConfig;
use roost_types::{Sha256, VmId};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncWriteExt as _, duplex},
    sync::mpsc,
    task::JoinHandle,
    time::{Instant, timeout},
};
use tokio_util::io::StreamReader;

use crate::fakes::{Pictures, Upload};
use crate::world::{Caller, PATIENCE, SIGNED_CONTENT, World, acl, code, request, root, user};

async fn world() -> (World, Arc<Pictures>) {
    let pictures = Arc::new(Pictures::default());
    let world = World::build(NodeConfig::default(), Some(pictures.clone())).await;
    (world, pictures)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_image_does_not_show_whose_vms_use_it() {
    let (world, pictures) = world().await;
    let lab = world.vm("web").await;
    let yard = world.vm_in("yard", "shop").await;
    let users = [&lab, &yard].map(|vm| vm.metadata.id.parse::<VmId>().unwrap());
    pictures.add(world.me(), "debian", users.to_vec());
    let rule = acl("/images", user("oscar"), "viewer");
    world.fleet.put("oscar-images", &rule);
    for (caller, sees) in [
        (Caller::Root, &users[..]),
        (Caller::Viewer, &users[..]),
        (Caller::ForeignOperator, &users[1..]),
    ] {
        let get = request("GET", "/v1/images/debian", &Value::Null);
        let shown = world.ask(caller, roost_api::ops::IMAGE_GET.spec, get).await;
        assert_eq!(shown.status, StatusCode::OK, "{}", shown.body);
        let shown: Image = serde_json::from_value(shown.body).unwrap();
        let list = request("GET", "/v1/images", &Value::Null);
        let listed = world.ask(caller, roost_api::ops::IMAGE_LIST.spec, list);
        let listed: List<Image> = serde_json::from_value(listed.await.body).unwrap();
        for image in listed.items.iter().chain([&shown]) {
            assert_eq!(image.status.used_by, sees, "{caller:?}");
        }
        assert_eq!(listed.items.len(), 1);
    }
}

/// Rights on other objects of the same kind never help, and whoever lacks several hears about the
/// first. Whether there is such an image is not for the ears of whoever may not see it.
#[tokio::test(flavor = "multi_thread")]
#[cfg(target_os = "linux")]
async fn an_image_or_a_volume_takes_rights_on_all_that_goes_into_it() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let content = vec![0; 1 << 20];
    let digest = Sha256::of(&content);
    let path = format!("/v1/images/original/content?format=raw&sha256={digest}");
    let made = request("POST", &path, &Value::Null).map(|_| content.into());
    let made = world.send(root(), made).await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);

    use Privilege::*;
    let role = |called: &str, privileges: &[Privilege]| {
        let privileges = privileges.iter().copied().collect();
        let role = RoleSpec {
            privileges,
            ..RoleSpec::default()
        };
        world.fleet.put(called, &PolicySpec::Role(role));
    };
    role("maker", &[ImageImport, ImageRead, VolumeCreate, VolumeRead]);
    role("other", &[ImageRead, ImageUse, StorageUse]);
    role("source", &[]);
    role("pool", &[]);
    for (called, path, given) in [
        ("new-image", "/images/some", "maker"),
        ("new-volume", "/projects/lab", "maker"),
        ("other-image", "/images/other", "other"),
        ("other-pool", "/storage/other", "other"),
        ("source", "/images/original", "source"),
        ("no-source", "/images/absent", "source"),
        ("pool", "/storage/default", "pool"),
    ] {
        world.fleet.put(called, &acl(path, user("oscar"), given));
    }

    let ask = async |spec: &OpSpec, source: &str| {
        let mut call = world.call(spec, &web);
        if spec.id == "image.export" {
            let path = format!("/v1/images/{source}/content?sha256={digest}");
            *call.uri_mut() = path.parse().unwrap();
        }
        let call = call.map(|body| {
            let body = String::from_utf8(body.to_vec()).unwrap();
            body.replace("original", source).into()
        });
        let answer = world.ask(Caller::ForeignOperator, spec, call).await;
        assert!(!answer.status.is_server_error(), "{}", answer.body);
        let is_refused = answer.status == StatusCode::FORBIDDEN;
        is_refused.then(|| answer.body["detail"].as_str().unwrap().to_owned())
    };
    let no_pool = Some("storage.use on /storage/default is not allowed");
    let hidden = Some("no role gives image.read here");
    let unseen = Some("image.read on /images/original is not allowed");
    let unusable = Some("image.use on /images/original is not allowed");
    for (source, pool, goes_in, convert, export) in [
        (&[][..], &[][..], no_pool, unseen, hidden),
        (&[ImageUse], &[StorageUse], None, unseen, hidden),
        (&[ImageRead], &[], no_pool, unusable, unusable),
        (&[ImageRead, ImageUse], &[], no_pool, no_pool, None),
        (&[ImageRead, ImageUse], &[StorageUse], None, None, None),
    ] {
        role("source", source);
        role("pool", pool);
        for (spec, expected) in [
            (ops::IMAGE_PUT.spec, goes_in),
            (ops::IMAGE_IMPORT.spec, goes_in),
            (ops::VOLUME_PUT.spec, goes_in),
            (ops::IMAGE_CONVERT.spec, convert),
            (ops::IMAGE_EXPORT.spec, export),
        ] {
            let refused = ask(spec, "original").await;
            assert_eq!(refused.as_deref(), expected, "{}", spec.id);
            if !matches!(spec.id, "image.convert" | "image.export") {
                continue;
            }
            let of_nothing = ask(spec, "absent").await;
            let of_nothing = of_nothing.map(|detail| detail.replace("absent", "original"));
            assert_eq!(of_nothing, refused, "{}", spec.id);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(target_os = "linux")]
async fn whoever_names_a_pool_needs_the_right_to_that_one() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let maker = {
        use Privilege::*;
        [ImageImport, ImageRead, ImageUse, VolumeCreate, VolumeRead]
    };
    for (called, privileges) in [("maker", &maker[..]), ("pool", &[Privilege::StorageUse])] {
        let role = RoleSpec {
            privileges: privileges.iter().copied().collect(),
            ..RoleSpec::default()
        };
        world.fleet.put(called, &PolicySpec::Role(role));
    }
    for (called, path) in [("images", "/images"), ("volumes", "/projects/lab")] {
        world.fleet.put(called, &acl(path, user("oscar"), "maker"));
    }
    let refused = Some("storage.use on /storage/fast is not allowed");
    for (pool, expected) in [("default", refused), ("fast", None)] {
        let entry = acl(&format!("/storage/{pool}"), user("oscar"), "pool");
        world.fleet.put("pool", &entry);
        for spec in [
            ops::IMAGE_PUT.spec,
            ops::IMAGE_IMPORT.spec,
            ops::IMAGE_CONVERT.spec,
            ops::VOLUME_PUT.spec,
        ] {
            let mut call = world.call(spec, &web);
            if spec.id == "image.import" {
                *call.uri_mut() = format!("{}&storage=fast", call.uri()).parse().unwrap();
            } else {
                call = call.map(|body| {
                    let mut body: Value = serde_json::from_slice(&body).unwrap();
                    match body.get_mut("spec") {
                        Some(spec) => spec["storage"] = json!("fast"),
                        None => body["storage"] = json!("fast"),
                    }
                    body.to_string().into()
                });
            }
            let answer = world.ask(Caller::ForeignOperator, spec, call).await;
            assert!(!answer.status.is_server_error(), "{}", answer.body);
            let is_refused = answer.status == StatusCode::FORBIDDEN;
            let detail = is_refused.then(|| answer.body["detail"].as_str().unwrap());
            assert_eq!(detail, expected, "{} {pool}: {}", spec.id, answer.body);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_says_what_it_is_and_arrives_whole() {
    let (world, _) = world().await;
    let sha256 = "0".repeat(64);
    let content: Vec<u8> = (0..3_000_000_u32).map(|n| (n % 251) as u8).collect();
    let upload = |query: String| {
        let path = format!("/v1/images/debian/content?{query}");
        request("POST", &path, &json!(null)).map(|_| content.clone().into())
    };
    for (query, missing) in [
        ("format=raw".to_owned(), "sha256"),
        (format!("sha256={sha256}"), "format"),
    ] {
        let refused = world.send(root(), upload(query)).await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
        let problem: Problem = serde_json::from_value(refused.body).unwrap();
        assert_eq!(problem.code, ProblemCode::Unprocessable);
        assert_eq!(problem.fields[0].path, missing);
    }
    let made = upload(format!("sha256={sha256}&format=raw"));
    let made = world.send(root(), made).await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let made: Image = serde_json::from_value(made.body).unwrap();
    assert_eq!(made.status.size, content.len() as u64);
}

type Part = io::Result<Bytes>;

/// Content whose parts come as they are given.
fn content() -> (mpsc::Sender<Part>, impl Stream<Item = Part> + Send) {
    let (parts, mut given) = mpsc::channel(1);
    (parts, stream::poll_fn(move |cx| given.poll_recv(cx)))
}

type Sent = JoinHandle<hyper::Result<Response<Incoming>>>;

fn upload(world: &World) -> (mpsc::Sender<Part>, Sent) {
    let (parts, given) = content();
    let path = format!(
        "/v1/images/debian/content?format=raw&sha256={}",
        "0".repeat(64)
    );
    let request = Request::post(path).body(StreamBody::new(given.map_ok(Frame::data)));
    let io = world.connect(root());
    let reply = tokio::spawn(roost_transport::send(io, request.unwrap()));
    (parts, reply)
}

/// Whoever is slow is not gone, up to a point, and nobody has to wait for all to see the first part.
#[tokio::test]
async fn an_upload_may_pause_but_not_for_ever() {
    let (world, pictures) = world().await;
    let mut seen = pictures.upload.subscribe();
    for (pause, status, size, is_whole) in [
        (30, StatusCode::CREATED, 11, true),
        (61, StatusCode::BAD_REQUEST, 5, false),
    ] {
        let (parts, reply) = upload(&world);
        parts.send(Ok("first".into())).await.unwrap();
        let arrived = seen.wait_for(|upload| (upload.size, upload.is_whole) == (5, None));
        timeout(PATIENCE, arrived).await.unwrap().unwrap();
        // From here on, time passes as soon as everybody waits for it.
        tokio::time::pause();
        let paused = Instant::now();
        tokio::time::sleep(Duration::from_secs(pause)).await;
        // Nobody may be there to take the rest.
        let _ = parts.send(Ok("second".into())).await;
        drop(parts);
        let reply = reply.await.unwrap().unwrap();
        assert!(paused.elapsed() < Duration::from_secs(63));
        tokio::time::resume();
        assert_eq!(reply.status(), status, "a pause of {pause} s");
        let last = *pictures.upload.borrow();
        assert_eq!((last.size, last.is_whole), (size, Some(is_whole)));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_that_breaks_off_is_never_taken_for_all_of_it() {
    let (world, pictures) = world().await;
    let mut seen = pictures.upload.subscribe();
    for hangs_up in [false, true] {
        let (parts, reply) = upload(&world);
        parts.send(Ok("first".into())).await.unwrap();
        let arrived = seen.wait_for(|upload| (upload.size, upload.is_whole) == (5, None));
        timeout(PATIENCE, arrived).await.unwrap().unwrap();
        if hangs_up {
            reply.abort();
        } else {
            let unplugged = io::Error::other("the disk was unplugged");
            parts.send(Err(unplugged)).await.unwrap();
            assert!(reply.await.unwrap().is_err());
        }
        let ended = seen.wait_for(|upload| upload.is_whole.is_some());
        let ended = *timeout(PATIENCE, ended).await.unwrap().unwrap();
        assert_eq!(ended.is_whole, Some(false), "hangs up: {hangs_up}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_is_of_the_content_in_its_proof() {
    let (world, pictures) = world().await;
    let spec = ops::IMAGE_IMPORT.spec;
    let ask = async |query: &str| {
        let path = format!("/v1/images/debian/content?format=raw{query}");
        let request = request("POST", &path, &json!("content"));
        world.ask(Caller::Admin, spec, request).await
    };
    let other = ask(&format!("&sha256={}", "1".repeat(64))).await;
    assert_eq!(code(&other.body), Some(ProblemCode::Invalid));
    assert_eq!(*pictures.upload.borrow(), Upload::default());
    let made = ask("").await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    assert_eq!(pictures.upload.borrow().sha256, Some(SIGNED_CONTENT));
}

async fn download(world: &World) -> Response<Incoming> {
    let path = format!("/v1/images/debian/content?sha256={}", "0".repeat(64));
    let get = request("GET", &path, &Value::Null).map(Full::new);
    let reply = roost_transport::send(world.connect(root()), get);
    reply.await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_is_read_only_as_fast_as_somebody_takes_it() {
    let (world, pictures) = world().await;
    let content: Bytes = (0..8_000_000_u32).map(|n| (n % 251) as u8).collect();
    for takes_all in [true, false] {
        let (mut file, bytes) = duplex(1024);
        *pictures.content.lock().unwrap() = Some((content.len() as u64, Box::pin(bytes)));
        let (progress, mut read) = tokio::sync::watch::channel(0);
        let all = content.clone();
        let reading = tokio::spawn(async move {
            for part in all.chunks(1024) {
                file.write_all(part).await?;
                progress.send_modify(|read| *read += part.len());
            }
            io::Result::Ok(())
        });
        let reply = download(&world).await;
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(reply.headers()["content-length"], "8000000");
        let facts = reply.headers()[roost_api::IMAGE_FACTS_HEADER].to_str();
        let facts: roost_fleet_core::ImageFacts = serde_json::from_str(facts.unwrap()).unwrap();
        assert_eq!(facts.size, content.len() as u64);
        // The buffers on the way fill up, and then nobody asks for more.
        while (timeout(Duration::from_millis(500), read.changed()).await).is_ok() {}
        assert!(*read.borrow() < content.len() / 2, "{}", *read.borrow());
        if takes_all {
            let taken = reply.into_body().collect().await.unwrap().to_bytes();
            assert!(taken == content, "{} bytes arrived", taken.len());
            reading.await.unwrap().unwrap();
        } else {
            drop(reply);
            let ended = timeout(PATIENCE, reading)
                .await
                .expect("the file stays open");
            assert!(ended.unwrap().is_err());
        }
    }
}

/// Nobody may take a part of an image for all of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_download_that_fails_says_so_before_and_after_the_first_byte() {
    let (world, pictures) = world().await;
    let refused = download(&world).await;
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        refused.headers()["content-type"],
        "application/problem+json"
    );
    assert!(!(refused.headers()).contains_key(roost_api::IMAGE_FACTS_HEADER));
    let body = refused.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&body).unwrap();
    assert_eq!(code(&body), Some(ProblemCode::NotFound));

    for failure in [None, Some(io::Error::other("the disk is broken"))] {
        let (parts, given) = content();
        parts.send(Ok("first".into())).await.unwrap();
        *pictures.content.lock().unwrap() = Some((11, Box::pin(StreamReader::new(given))));
        let reply = download(&world).await;
        assert_eq!(reply.status(), StatusCode::OK);
        let mut body = reply.into_body();
        let first = body.frame().await.unwrap().unwrap().into_data();
        assert_eq!(first.unwrap(), "first");
        if let Some(failure) = failure {
            parts.send(Err(failure)).await.unwrap();
        }
        drop(parts);
        let rest = timeout(PATIENCE, body.collect()).await.unwrap();
        assert!(rest.is_err(), "it looks like all of it");
    }
}
