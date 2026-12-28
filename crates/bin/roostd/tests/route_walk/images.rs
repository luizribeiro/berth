//! Images belong to a node and the VMs that use them to projects, so whoever sees one need not see
//! the other.

use std::sync::Arc;

use http::StatusCode;
use roost_api::{Image, List, OpSpec, Problem, ProblemCode, ops};
use roost_auth::{PolicySpec, Privilege, RoleSpec};
use roost_service::NodeConfig;
use roost_types::{Sha256, VmId};
use serde_json::{Value, json};

use crate::fakes::Pictures;
use crate::world::{Caller, World, acl, request, root, user};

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
