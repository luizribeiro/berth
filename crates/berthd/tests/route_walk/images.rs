//! Images belong to a node and the VMs that use them to projects, so whoever sees one need not see
//! the other.

use std::sync::Arc;

use berth_api::{Image, List, Problem, ProblemCode};
use berth_service::NodeConfig;
use berth_types::VmId;
use http::StatusCode;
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
        let shown = world.ask(caller, berth_api::ops::IMAGE_GET.spec, get).await;
        assert_eq!(shown.status, StatusCode::OK, "{}", shown.body);
        let shown: Image = serde_json::from_value(shown.body).unwrap();
        let list = request("GET", "/v1/images", &Value::Null);
        let listed = world.ask(caller, berth_api::ops::IMAGE_LIST.spec, list);
        let listed: List<Image> = serde_json::from_value(listed.await.body).unwrap();
        for image in listed.items.iter().chain([&shown]) {
            assert_eq!(image.status.used_by, sees, "{caller:?}");
        }
        assert_eq!(listed.items.len(), 1);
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
