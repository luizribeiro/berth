//! The converger can read. What it writes is allowed only because root wrote the same down.

use std::{
    convert::Infallible,
    fs,
    future::pending,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
};

use http::StatusCode;
use hyper::service::service_fn;
use roost_api::{
    COLLECTIONS, MANAGER_HEADER, Manifest, OPS, OpSpec, ProblemCode, Verdict, VmCreated, ops,
};
use roost_auth::{ChannelPrincipal, PolicySpec, Principal, Privilege, RoleSpec};
use roost_client::{Client, ConnectOptions};
use roost_converge::{ApplyOptions, Outcome, Report, run};
use roost_fleet_core::NodeAddr;
use roost_service::{NodeConfig, testing::key};
use roost_transport::{MemoryTransport, PeerIdentity, ServerLimits, serve};
use roost_types::{Manager, OperationId, VmId};
use serde_json::{Value, json};

use super::world::{
    ATTIC, Answer, CONVERGER, Caller, PATIENCE, World, acl, converger, directory, is_unwritten,
    name, request, root, stranger, user,
};

fn declare(path: &Path, manifest: &Value) {
    let next = path.with_extension("next");
    fs::write(&next, manifest.to_string()).unwrap();
    fs::set_permissions(&next, fs::Permissions::from_mode(0o644)).unwrap();
    fs::rename(next, path).unwrap();
}

struct Converger {
    world: World,
    peer: PeerIdentity,
    file: std::path::PathBuf,
    _directory: tempfile::TempDir,
}

impl Converger {
    async fn new(manifest: &Value) -> Self {
        Self::at(manifest, converger()).await
    }

    async fn user(manifest: &Value) -> Self {
        let uid = rustix::process::geteuid().as_raw();
        Self::at(
            manifest,
            PeerIdentity::Unix {
                uid,
                gid: uid,
                pid: None,
            },
        )
        .await
    }

    async fn at(manifest: &Value, peer: PeerIdentity) -> Self {
        let directory = directory();
        let fixture = directory.path().join("declarations");
        fs::DirBuilder::new().mode(0o700).create(&fixture).unwrap();
        let fixture = fixture.canonicalize().unwrap();
        let file = fixture.join("manifest.json");
        declare(&file, manifest);
        let mut config = NodeConfig {
            manifest: Some(file.clone()),
            ..NodeConfig::default()
        };
        if let PeerIdentity::Unix { uid, .. } = peer
            && uid != CONVERGER
        {
            config.local_admins.extend([uid, uid + 1]);
        }
        Self {
            peer,
            world: World::with(config).await,
            file,
            _directory: directory,
        }
    }

    /// What the converger reports. Its own tests have a node that allows it everything.
    async fn apply(&self, manifest: &Value) -> Report {
        declare(&self.file, manifest);
        let me = NodeAddr {
            node: self.world.me(),
            transport_key: [1; 32],
            direct: Vec::new(),
            relays: Vec::new(),
        };
        let transport = MemoryTransport::default();
        let listener = transport.listen(me.node);
        let api = self.world.api.lock().unwrap().clone();
        let service = service_fn(move |request| {
            let api = api.clone();
            async move { Ok::<_, Infallible>(api.respond(request).await) }
        });
        let options = ConnectOptions {
            manager: Some("nix".parse().unwrap()),
            ..ConnectOptions::default()
        };
        let client = Client::with_channel(transport.dialer(self.peer), me, options);
        let options = ApplyOptions {
            prune: true,
            dry_run: false,
            state_dir: Some(self.file.parent().unwrap().join("state")),
            timeout: Some(PATIENCE),
        };
        let manifest: Manifest = serde_json::from_value(manifest.clone()).unwrap();
        tokio::select! {
            report = run(&client, &manifest, &options) => report.unwrap(),
            () = serve(&*listener, service, ServerLimits::default(), pending()) => unreachable!(),
        }
    }

    async fn ask(&self, method: &str, path: &str, body: &Value) -> Answer {
        self.ask_as(Some("nix"), method, path, body).await
    }

    async fn ask_as(
        &self,
        manager: Option<&str>,
        method: &str,
        path: &str,
        body: &Value,
    ) -> Answer {
        let mut request = request(method, path, body);
        if let Some(manager) = manager {
            let headers = request.headers_mut();
            headers.insert(MANAGER_HEADER, manager.parse().unwrap());
        }
        self.world.send(self.peer, request).await
    }
}

const SHOP: &str = "/v1/access/projects/shop";

#[tokio::test(flavor = "multi_thread")]
async fn only_the_user_daemon_owner_can_opt_into_the_configured_manifest() {
    let put = json!({ "spec": { "description": "the shop" } });
    let manifest = json!({ "version": 1, "projects": { "shop": put } });
    let nix = Converger::user(&manifest).await;
    let node = nix.world.me();
    let uid = rustix::process::geteuid().as_raw();
    let who = async |peer, manager: Option<&str>| {
        let mut req = request("GET", "/v1/whoami", &Value::Null);
        if let Some(manager) = manager {
            req.headers_mut()
                .insert(MANAGER_HEADER, manager.parse().unwrap());
        }
        let answer = nix.world.send(peer, req).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        serde_json::from_value::<Principal>(answer.body["principal"].clone()).unwrap()
    };
    let admin = |uid| Principal::LocalAdmin {
        node,
        uid,
        manifest: None,
    };
    assert_eq!(who(nix.peer, None).await, admin(uid));
    assert_eq!(who(nix.peer, Some("cli")).await, admin(uid));
    let another = PeerIdentity::Unix {
        uid: uid + 1,
        gid: uid,
        pid: None,
    };
    assert_eq!(who(another, Some("nix")).await, admin(uid + 1));
    assert_eq!(
        who(nix.peer, Some("nix")).await,
        Principal::Service {
            name: name("nix"),
            node
        }
    );
    let mut req = request("PUT", SHOP, &put);
    req.headers_mut()
        .append(MANAGER_HEADER, "nix".parse().unwrap());
    req.headers_mut()
        .append(MANAGER_HEADER, "nix".parse().unwrap());
    let answer = nix.world.send(nix.peer, req).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.body);

    let subject = roost_auth::Subject::Service {
        name: name("nix"),
        node: name("home"),
    };
    nix.world
        .fleet
        .put("nix-admin", &acl("/", subject, "admin"));
    let wrong = json!({ "spec": {} });
    let answer = nix.ask("PUT", SHOP, &wrong).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
    for invalid in [
        json!({ "version": 1, "projects": { "shop": put }, "vms": { "bad": { "spec": { "onExpire": "delete" } } } }),
        json!({ "version": 2, "projects": { "shop": put } }),
    ] {
        declare(&nix.file, &invalid);
        let answer = nix.ask("PUT", SHOP, &put).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);
    }
    declare(&nix.file, &manifest);
    fs::set_permissions(&nix.file, fs::Permissions::from_mode(0o666)).unwrap();
    let refused = nix.ask("PUT", SHOP, &put).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    fs::remove_file(&nix.file).unwrap();
    let refused = nix.ask("PUT", SHOP, &put).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    declare(&nix.file, &manifest);
    let made = nix.ask("PUT", SHOP, &put).await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.body);
    let allowed = nix.world.audit().await;
    assert!(allowed.iter().any(|record| {
        record.op == "project.put"
            && matches!(record.verdict, Verdict::Allow { .. })
            && record.principal
                == Some(Principal::LocalAdmin {
                    node,
                    uid,
                    manifest: Some(name("nix")),
                })
    }));
}

#[tokio::test(flavor = "multi_thread")]
async fn user_manifest_removal_respects_protection_and_data_retention() {
    let spec = json!({ "memory": { "mib": 128 }, "persistent": true });
    let mut protected = spec.clone();
    protected["protected"] = json!(true);
    let nix = Converger::user(&json!({
        "version": 1,
        "vms": {
            "web": { "project": "lab", "spec": spec },
            "keep": { "project": "lab", "spec": protected },
        },
    }))
    .await;
    for (called, spec) in [("web", spec), ("keep", protected)] {
        let body = json!({ "name": called, "project": "lab", "spec": spec });
        let made = nix.ask("POST", "/v1/vms", &body).await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
        let made: VmCreated = serde_json::from_value(made.body).unwrap();
        assert_eq!(
            made.vm.metadata.managed_by,
            Some(Manager::on(name("nix"), nix.world.me()))
        );
        nix.world.idle(&made.vm).await;
    }
    let web = "/v1/vms/web?project=lab&keepVolumes=true";
    let keep = "/v1/vms/keep?project=lab&keepVolumes=true";
    let delete = async |path: &str| nix.ask("DELETE", path, &Value::Null).await;
    assert_eq!(delete(web).await.status, StatusCode::FORBIDDEN);
    declare(&nix.file, &json!({ "version": 1 }));
    nix.world.restart().await;
    assert_eq!(
        delete("/v1/vms/web?project=lab").await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(delete(keep).await.status, StatusCode::CONFLICT);
    let ordinary = nix.ask_as(None, "DELETE", web, &Value::Null).await;
    assert_eq!(ordinary.status, StatusCode::CONFLICT, "{}", ordinary.body);
    let removed = delete(web).await;
    assert_eq!(removed.status, StatusCode::ACCEPTED, "{}", removed.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_converger_writes_exactly_what_root_declared() {
    let shop = json!({ "description": "the shop" });
    let nix = Converger::new(&json!({
        "version": 1,
        "projects": { "shop": { "spec": shop } },
    }))
    .await;
    let put = |spec: &Value| json!({ "spec": spec });
    // Nothing but what the file says, under the name that it uses.
    let other = json!({ "description": "another shop" });
    let admin = json!({ "path": "/", "subject": { "user": "vera" }, "role": "admin" });
    for (manager, method, path, body) in [
        (Some("nix"), "PUT", SHOP, put(&other)),
        (Some("nix"), "PUT", "/v1/access/projects/shop2", put(&shop)),
        (
            Some("nix"),
            "PUT",
            "/v1/access/groups/shop",
            put(&json!({})),
        ),
        (Some("nix"), "PUT", "/v1/access/acl/me", put(&admin)),
        (
            Some("nix"),
            "PUT",
            "/v1/access/projects/shop?force=true",
            put(&shop),
        ),
        (
            Some("nix"),
            "PUT",
            "/v1/access/projects/shop?adopt=true",
            put(&shop),
        ),
        (
            Some("nix"),
            "DELETE",
            "/v1/access/projects/yard",
            Value::Null,
        ),
        (Some("nix"), "DELETE", "/v1/access/acl/alice", Value::Null),
        (Some("tofu"), "PUT", SHOP, put(&shop)),
        (None, "PUT", SHOP, put(&shop)),
    ] {
        let answer = nix.ask_as(manager, method, path, &body).await;
        let what = format!("{method} {path} {body}: {}", answer.body);
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{what}");
    }
    // Nobody else gets the rights of the file.
    let request = request("PUT", SHOP, &put(&shop));
    let answer = nix.world.send(stranger(), request).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);

    let made = nix.ask("PUT", SHOP, &put(&shop)).await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.body);
    assert_eq!(made.body["object"]["metadata"]["managedBy"], "nix");
    let again = nix.ask("PUT", SHOP, &put(&shop)).await;
    assert_eq!(again.body["changed"], false);
    // It is still declared.
    let kept = nix.ask("DELETE", SHOP, &Value::Null).await;
    assert_eq!(kept.status, StatusCode::FORBIDDEN);

    declare(&nix.file, &json!({ "version": 1 }));
    // Whoever made it is asked, not whatever has its name.
    nix.world
        .fleet
        .put("vera-yard", &acl("/projects/yard", user("vera"), "viewer"));
    let foreign = nix
        .ask("DELETE", "/v1/access/acl/vera-yard", &Value::Null)
        .await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN, "{}", foreign.body);
    let gone = nix.ask("DELETE", SHOP, &Value::Null).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT, "{}", gone.body);

    // The log says that it was root, and through which file.
    let log = nix.world.audit().await;
    let allowed = log.iter().filter(|record| {
        record.op == "project.put" && matches!(record.verdict, Verdict::Allow { .. })
    });
    let mut count = 0;
    for record in allowed {
        count += 1;
        let Some(Principal::LocalAdmin { manifest, .. }) = &record.principal else {
            panic!("{record:?}");
        };
        assert_eq!(manifest.as_ref().unwrap().as_str(), "nix");
    }
    assert!(count > 0);
}

/// They exist before anybody declares them, and stay when nobody does any more.
#[tokio::test(flavor = "multi_thread")]
async fn the_converger_sets_the_limits_of_the_fleet_and_gives_them_up() {
    let path = "/v1/fleet/settings";
    let few = json!({ "limits": { "vm": { "vcpus": 4 } } });
    let nix = Converger::new(&json!({ "version": 1, "fleetSettings": few })).await;
    let put = |spec: &Value| json!({ "spec": spec });
    let adopt = format!("{path}?adopt=true");
    let refused = nix.ask("PUT", &adopt, &put(&json!({}))).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    let done = nix.ask("PUT", &adopt, &put(&few)).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);

    let release = format!("{path}?release=true");
    let refused = nix.ask("PUT", &release, &put(&few)).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    declare(&nix.file, &json!({ "version": 1 }));
    let refused = nix.ask("PUT", &adopt, &put(&few)).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    // Whatever is sent with it, the limits stay.
    let released = nix.ask("PUT", &release, &put(&json!({}))).await;
    assert_eq!(released.status, StatusCode::OK, "{}", released.body);
    let object = &released.body["object"];
    assert_eq!(object["metadata"]["managedBy"], Value::Null);
    assert_eq!(object["spec"]["limits"], few["limits"]);
}

/// Only what the file does not declare is given up, and nothing else changes with it.
#[tokio::test(flavor = "multi_thread")]
async fn the_converger_gives_up_the_settings_of_its_node() {
    let settings = json!({ "guestApi": false });
    let nix = Converger::new(&json!({ "version": 1, "nodeSettings": settings })).await;
    let body = json!({ "spec": settings });
    let release = "/v1/nodes/home/settings?release=true";
    let refused = nix.ask("PUT", release, &body).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    declare(&nix.file, &json!({ "version": 1 }));
    let released = nix.ask("PUT", release, &body).await;
    assert!(is_unwritten(&released), "{}", released.body);
    let write = "/v1/nodes/home/settings";
    let refused = nix.ask("PUT", write, &body).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
}

/// The service has neither `vm.credentials` nor `vm.nest`, and a file that gives a VM new keys, or lets it
/// run VMs, has that from root.
#[tokio::test(flavor = "multi_thread")]
async fn the_converger_lets_in_whom_root_declared() {
    let vm = |keys: &[&str]| {
        json!({
            "project": "lab",
            "spec": { "memory": { "mib": 128 }, "cloudInit": { "sshAuthorizedKeys": keys } },
        })
    };
    let manifest = |vm: &Value| json!({ "version": 1, "vms": { "web": vm } });
    let (old, mut new) = (
        vm(&["ssh-ed25519 AAAA vera"]),
        vm(&["ssh-ed25519 AAAA oscar"]),
    );
    new["spec"]["cpu"] = json!({ "nested": true });
    let nix = Converger::new(&manifest(&old)).await;
    let mut create = old.clone();
    create["name"] = json!("web");
    // A default would say whether this one stays.
    let refused = nix.ask("POST", "/v1/vms", &create).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    create["spec"]["persistent"] = json!(true);
    let made = nix.ask("POST", "/v1/vms", &create).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
    let made: roost_api::VmCreated = serde_json::from_value(made.body).unwrap();
    nix.world.idle(&made.vm).await;

    let web = "/v1/vms/web?project=lab";
    let body = |vm: &Value| {
        let mut body = json!({ "spec": vm["spec"] });
        body["spec"]["persistent"] = json!(true);
        body
    };
    let refused = nix.ask("PUT", web, &body(&new)).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    let refused = nix.ask("PATCH", web, &body(&new)).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    declare(&nix.file, &manifest(&new));
    let changed = nix.ask("PUT", web, &body(&new)).await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
    let keys = &changed.body["object"]["spec"]["cloudInit"]["sshAuthorizedKeys"];
    assert_eq!(*keys, new["spec"]["cloudInit"]["sshAuthorizedKeys"]);
    assert_eq!(changed.body["object"]["spec"]["cpu"]["nested"], true);
}

/// The service has no `vm.persist`, and every VM in a file is persistent.
#[tokio::test(flavor = "multi_thread")]
async fn the_converger_keeps_the_vms_that_root_declared() {
    let vm = |end: Value| {
        let mut spec = json!({ "memory": { "mib": 128 }, "nics": {}, "protected": false });
        roost_spec::merge(&mut spec, end);
        json!({ "project": "lab", "spec": spec })
    };
    let manifest = json!({
        "version": 1,
        "vms": { "web": vm(json!({})), "job": vm(json!({ "ttlSeconds": 3600 })) },
    });
    let nix = Converger::new(&manifest).await;
    let outcomes = async || {
        let report = nix.apply(&manifest).await;
        let outcomes = report.objects.into_iter().map(|object| object.outcome);
        outcomes.collect::<Vec<_>>()
    };
    // What new VMs get by default says nothing about one that is declared, before it is made and after.
    let by_default = |persistent| {
        let settings = json!({ "defaults": { "persistent": persistent } });
        let settings = PolicySpec::Settings(serde_json::from_value(settings).unwrap());
        nix.world.fleet.put("fleet", &settings);
    };
    by_default(false);
    assert_eq!(outcomes().await, [Outcome::Created, Outcome::Created]);
    for persistent in [false, true] {
        by_default(persistent);
        assert_eq!(outcomes().await, [Outcome::Unchanged, Outcome::Unchanged]);
    }
    by_default(false);

    // Somebody else has given it an end in the meantime.
    let web = nix.world.vm_named("web").await;
    let end = json!({ "deleteAfterSeconds": 3600 });
    let ephemeral = async || {
        nix.world.idle(&web).await;
        let path = format!("/v1/vms/{}?force=true", web.metadata.id);
        let patch = request("PATCH", &path, &json!({ "spec": end }));
        let patched = nix.world.send(root(), patch).await;
        assert_eq!(patched.status, StatusCode::OK, "{}", patched.body);
        assert_eq!(patched.body["object"]["spec"]["persistent"], false);
    };
    ephemeral().await;
    let mut fewer = manifest.clone();
    fewer["vms"].as_object_mut().unwrap().remove("web");
    declare(&nix.file, &fewer);
    let stays = json!({ "spec": manifest["vms"]["web"]["spec"] });
    let path = "/v1/vms/web?project=lab";
    let refused = nix.ask("PUT", path, &stays).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    let outcomes = outcomes().await;
    let [Outcome::Unchanged, Outcome::Updated { .. }] = &outcomes[..] else {
        panic!("{outcomes:?}");
    };
    assert_eq!(nix.world.idle(&web).await.spec.persistent, Some(true));
}

/// On the node that runs a declared VM the service is nobody, so root of this node asks there.
#[tokio::test(flavor = "multi_thread")]
async fn the_converger_follows_what_root_declared_to_another_node() {
    let nix = Converger::new(&json!({
        "version": 1,
        "vms": { "web": { "project": "lab", "spec": {} } },
    }))
    .await;
    let world = &nix.world;
    for (id, vm) in [(1, "web"), (2, "yard")] {
        let id = VmId::new(world.deps.clock.now(), [id; 10]);
        let record = world.record(id, name(vm), &key(ATTIC));
        world.fleet.records.lock().unwrap().push(record);
    }
    let operation = OperationId::new(world.deps.clock.now(), [0; 10]);
    let operation = format!("/v1/operations/{operation}?node={}", world.attic);
    for (path, goes_on) in [
        ("/v1/vms/web?project=lab", true),
        ("/v1/vms/yard?project=lab", false),
        (&operation, true),
    ] {
        world.fleet.forwarded.lock().unwrap().clear();
        let answer = nix.ask("GET", path, &Value::Null).await;
        let forwarded = world.fleet.forwarded.lock().unwrap().clone();
        if !goes_on {
            assert_eq!(answer.status, StatusCode::FORBIDDEN, "{path}");
            assert!(forwarded.is_empty(), "{path}");
            continue;
        }
        let [forwarded] = &forwarded[..] else {
            panic!("{path}: {}", answer.body);
        };
        assert_eq!(forwarded.node, world.attic);
        let by_root = ChannelPrincipal::LocalAdmin {
            uid: CONVERGER,
            manifest: Some(name("nix")),
        };
        assert_eq!(forwarded.on_behalf, by_root);
    }
}

/// What others can write to is not what root says.
#[tokio::test(flavor = "multi_thread")]
async fn a_manifest_that_others_can_change_gives_nothing() {
    let manifest = json!({
        "version": 1,
        "projects": { "shop": { "spec": {} } },
    });
    let nix = Converger::new(&manifest).await;
    let put = json!({ "spec": {} });
    fs::set_permissions(&nix.file, fs::Permissions::from_mode(0o666)).unwrap();
    let refused = nix.ask("PUT", SHOP, &put).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    fs::remove_file(&nix.file).unwrap();
    let refused = nix.ask("PUT", SHOP, &put).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    declare(&nix.file, &manifest);
    let parent = nix.file.parent().unwrap();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o777)).unwrap();
    let refused = nix.ask("PUT", SHOP, &put).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
    let made = nix.ask("PUT", SHOP, &put).await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.body);
}

/// Without a manifest the service is a viewer, whichever operation it tries.
#[tokio::test(flavor = "multi_thread")]
async fn the_converger_alone_changes_nothing() {
    let nix = Converger::new(&json!({ "version": 1 })).await;
    let web = nix.world.vm("web").await;
    for spec in OPS
        .iter()
        .filter(|spec| spec.method != roost_api::Method::Get)
    {
        if matches!(
            spec.auth,
            roost_api::AuthKind::Invite | roost_api::AuthKind::Authority
        ) {
            continue;
        }
        let mut request = nix.world.call(spec, &web);
        let headers = request.headers_mut();
        headers.insert(MANAGER_HEADER, "nix".parse().unwrap());
        let answer = nix.world.send(converger(), request).await;
        assert!(
            answer.status == StatusCode::FORBIDDEN || is_unwritten(&answer),
            "{} {}",
            spec.id,
            answer.body
        );
    }
    let read = nix.world.send(
        root(),
        request("GET", "/v1/vms/web?project=lab", &Value::Null),
    );
    assert_eq!(read.await.status, StatusCode::OK);
}

/// Once an entry is gone, the file cannot say what should happen to its data, so roostd remembers.
#[tokio::test(flavor = "multi_thread")]
async fn data_goes_only_with_an_entry_that_said_so() {
    let spec = json!({ "memory": { "mib": 128 }, "persistent": true });
    let size = json!({ "size": 1 });
    let vm = |on_remove: &str| json!({ "project": "lab", "spec": spec, "onRemove": on_remove });
    let volume = |on_remove: &str| json!({ "project": "lab", "spec": size, "onRemove": on_remove });
    let nix = Converger::new(&json!({
        "version": 1,
        "vms": {
            "spare": vm("deleteData"),
            "dear": vm("keepData"),
            "changed": vm("deleteData"),
        },
        "volumes": {
            "spare": volume("deleteData"),
            "dear": volume("keepData"),
            "changed": volume("deleteData"),
        },
    }))
    .await;
    for name in ["spare", "dear", "changed"] {
        let path = format!("/v1/volumes/{name}?project=lab");
        let made = nix.ask("PUT", &path, &json!({ "spec": size })).await;
        assert_eq!(made.status, StatusCode::OK, "{}", made.body);
        let body = json!({ "name": name, "project": "lab", "spec": spec });
        let made = nix.ask("POST", "/v1/vms", &body).await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
        let made: VmCreated = serde_json::from_value(made.body).unwrap();
        let vm = made.vm.metadata.id.parse().unwrap();
        let manager = Manager::on(super::world::name("nix"), nix.world.me());
        nix.world.managers.lock().unwrap().insert(vm, manager);
        nix.world.idle(&made.vm).await;
    }
    let delete = async |name: &str, keeps: bool| {
        let path = format!("/v1/vms/{name}?project=lab&keepVolumes={keeps}");
        let answer = nix.ask("DELETE", &path, &Value::Null).await;
        // Whatever is allowed may still be unwritten.
        let is_allowed = answer.status == StatusCode::ACCEPTED || is_unwritten(&answer);
        assert!(is_allowed || answer.status == StatusCode::FORBIDDEN);
        is_allowed
    };
    // How a dry run of the converger finds out whether a VM may go.
    let may_go = async |name: &str| {
        let path = format!("/v1/vms/{name}?project=lab&release=true&dryRun=true");
        let answer = nix.ask("PUT", &path, &json!({ "spec": spec })).await;
        answer.status != StatusCode::FORBIDDEN
    };
    let delete_volume = async |name: &str| {
        let path = format!("/v1/volumes/{name}?project=lab");
        nix.ask("DELETE", &path, &Value::Null).await.status
    };
    assert!(!delete("spare", false).await && !may_go("spare").await);
    assert_eq!(delete_volume("spare").await, StatusCode::FORBIDDEN);
    declare(
        &nix.file,
        &json!({
            "version": 1,
            "vms": { "changed": vm("keepData") },
            "volumes": { "changed": volume("keepData") },
        }),
    );
    // Nothing follows from the change, so the service only looks.
    let read = nix.ask("GET", "/v1/vms", &Value::Null).await;
    assert_eq!(read.status, StatusCode::OK);
    declare(&nix.file, &json!({ "version": 1 }));
    nix.world.restart().await;
    for (name, keeps, expected) in [
        ("dear", false, false),
        ("changed", false, false),
        ("spare", false, true),
        ("dear", true, true),
        ("changed", true, true),
    ] {
        assert!(may_go(name).await, "{name}");
        assert_eq!(delete(name, keeps).await, expected, "{name} {keeps}");
    }
    for (name, expected) in [
        ("dear", StatusCode::FORBIDDEN),
        ("changed", StatusCode::FORBIDDEN),
        ("spare", StatusCode::NO_CONTENT),
    ] {
        assert_eq!(delete_volume(name).await, expected, "{name}");
    }
}

impl Converger {
    /// Somebody else says that he is the converger.
    async fn pretend(&self, caller: Caller, spec: &OpSpec, path: &str, body: &Value) -> Answer {
        let manager = Manager::on(name("nix"), self.world.me()).to_string();
        self.pretend_as(&manager, caller, spec, path, body).await
    }

    async fn pretend_as(
        &self,
        manager: &str,
        caller: Caller,
        spec: &OpSpec,
        path: &str,
        body: &Value,
    ) -> Answer {
        let mut request = request(spec.method.key(), path, body);
        let headers = request.headers_mut();
        headers.insert(MANAGER_HEADER, manager.parse().unwrap());
        self.world.ask(caller, spec, request).await
    }
}

/// Each NixOS node has a service that is called nix, and both may have a VM of the same name.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_that_another_node_declares_is_neither_shown_nor_changed() {
    let spec = |of: &str| {
        let user_data = format!("password: of-{of}");
        json!({
            "persistent": true, "memory": { "mib": 128 }, "cloudInit": { "userData": user_data },
        })
    };
    let here = json!({ "project": "lab", "spec": spec("home"), "onRemove": "deleteData" });
    let nix = Converger::new(&json!({ "version": 1, "vms": { "web": here } })).await;
    let world = &nix.world;
    let id = VmId::new(world.deps.clock.now(), rand::random());
    let create = json!({ "id": id, "name": "web", "project": "lab", "spec": spec("attic") });
    let make = async |manager: &str| {
        let op = ops::VM_CREATE.spec;
        (nix.pretend_as(manager, Caller::Admin, op, "/v1/vms", &create)).await
    };
    // Whoever is on no node cannot mean the service of his own.
    let unclear = make("nix").await;
    assert_eq!(unclear.status, StatusCode::BAD_REQUEST, "{}", unclear.body);
    let of_attic = Manager::on(name("nix"), world.attic).to_string();
    let made = make(&of_attic).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
    let made: VmCreated = serde_json::from_value(made.body).unwrap();
    let made = world.idle(&made.vm).await;
    let manager = made.metadata.managed_by.as_ref().map(Manager::to_string);
    assert_eq!(manager, Some(of_attic));
    // Reading is the same for everybody, and an empty list would be a wrong answer.
    let list = nix.pretend_as(
        "nix",
        Caller::Admin,
        ops::VM_LIST.spec,
        "/v1/vms",
        &Value::Null,
    );
    let list = list.await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    assert_eq!(
        list.body["items"][0]["metadata"]["name"], "web",
        "{}",
        list.body
    );

    let web = "/v1/vms/web?project=lab";
    let seen = nix.ask("GET", web, &Value::Null).await;
    assert_eq!(seen.status, StatusCode::OK, "{}", seen.body);
    assert!(!seen.body.to_string().contains("of-attic"), "{}", seen.body);
    let put = json!({ "spec": spec("home") });
    for path in [web, "/v1/vms/web?project=lab&dryRun=true"] {
        let put = nix.ask("PUT", path, &put).await;
        assert_eq!(put.status, StatusCode::CONFLICT, "{}", put.body);
        assert_eq!(put.body["code"], "managed_by_other", "{}", put.body);
    }
    declare(&nix.file, &json!({ "version": 1 }));
    let delete = nix.ask("DELETE", web, &Value::Null).await;
    assert_eq!(delete.status, StatusCode::FORBIDDEN, "{}", delete.body);
    assert_eq!(world.idle(&made).await.spec, made.spec);
}

/// Root's file is applied to whatever the converger manages, so nobody else may put his VM there.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_else_makes_or_hands_over_a_vm_as_the_converger() {
    let declared = json!({
        "persistent": true, "memory": { "mib": 128 },
        "cloudInit": { "userData": "password: of-root" },
    });
    let nix = Converger::new(&json!({
        "version": 1,
        "vms": { "web": { "project": "lab", "spec": declared } },
    }))
    .await;
    let world = &nix.world;
    let role = RoleSpec {
        privileges: [Privilege::VmCreate, Privilege::NetworkUse].into(),
        ..RoleSpec::default()
    };
    world.fleet.put("maker", &PolicySpec::Role(role));
    let maker = acl("/projects/lab", user("oscar"), "maker");
    world.fleet.put("oscar-lab", &maker);
    let new = |name: &str| {
        let id = VmId::new(world.deps.clock.now(), rand::random());
        json!({ "id": id, "name": name, "project": "lab", "spec": { "cloudInit": {
            "userData": "password: of-oscar",
        } } })
    };
    let (oscar, create) = (Caller::ForeignOperator, ops::VM_CREATE.spec);
    let squat = nix.pretend(oscar, create, "/v1/vms", &new("web")).await;
    assert_eq!(squat.status, StatusCode::FORBIDDEN, "{}", squat.body);
    let detail = squat.body["detail"].as_str().unwrap();
    assert!(detail.contains("nix"), "{detail}");

    let operator = acl("/projects/lab", user("oscar"), "operator");
    world.fleet.put("oscar-lab", &operator);
    let own = request("POST", "/v1/vms", &new("web"));
    let own = world.ask(oscar, create, own).await;
    assert_eq!(own.status, StatusCode::ACCEPTED, "{}", own.body);
    let own: VmCreated = serde_json::from_value(own.body).unwrap();
    let own = world.idle(&own.vm).await;
    let path = format!("/v1/vms/{}", own.metadata.id);
    let nothing = json!({ "spec": {} });
    for query in ["?adopt=true", "?adopt=true&dryRun=true", ""] {
        let path = format!("{path}{query}");
        let patch = nix.pretend(oscar, ops::VM_PATCH.spec, &path, &nothing);
        let patch = patch.await;
        assert_eq!(patch.status, StatusCode::FORBIDDEN, "{}", patch.body);
    }
    let web = "/v1/vms/web?project=lab";
    let seen = nix.ask("GET", web, &Value::Null).await;
    assert_eq!(seen.status, StatusCode::OK, "{}", seen.body);
    assert!(!seen.body.to_string().contains("of-oscar"), "{}", seen.body);
    let declared = json!({ "spec": declared });
    let put = nix.ask("PUT", web, &declared).await;
    assert_eq!(put.status, StatusCode::CONFLICT, "{}", put.body);
    assert_eq!(world.idle(&own).await.spec, own.spec);

    // The name does not open what the converger manages already, either.
    declare(
        &nix.file,
        &json!({ "version": 1, "projects": { "shop": { "spec": {} } } }),
    );
    let made = nix.ask("PUT", SHOP, &nothing).await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.body);
    let role = RoleSpec {
        privileges: [Privilege::ProjectModify].into(),
        ..RoleSpec::default()
    };
    world.fleet.put("planner", &PolicySpec::Role(role));
    world
        .fleet
        .put("oscar-all", &acl("/", user("oscar"), "planner"));
    let other = json!({ "spec": { "description": "of oscar" } });
    for (caller, status) in [
        (oscar, StatusCode::FORBIDDEN),
        (Caller::Admin, StatusCode::OK),
    ] {
        let put = nix.pretend(caller, ops::PROJECT_PUT.spec, SHOP, &other);
        let put = put.await;
        assert_eq!(put.status, status, "{}", put.body);
    }
}

/// The converger's own tests cannot tell what roostd allows it.
#[tokio::test(flavor = "multi_thread")]
async fn the_converger_writes_and_removes_objects_of_every_collection() {
    let nix = Converger::new(&json!({ "version": 1 })).await;
    nix.world.fleet.trust_home();
    // The project `lab` is there already, and is not the converger's.
    let everything = include_str!("../../../../portable/api/tests/everything.json")
        .replace(r#""lab""#, r#""shop""#);
    let mut everything: Value = serde_json::from_str(&everything).unwrap();
    // The host has no other place for a pool than its own, and no image for a VM.
    everything["storagePools"]["fast"]["spec"] = json!({});
    everything["vms"] = json!({});
    everything["grants"]["runner"]["spec"]["bind"] = json!([]);
    let written = nix.apply(&everything).await;
    declare(&nix.file, &json!({ "version": 1 }));
    let deletion = nix
        .ask("DELETE", "/v1/access/devices/laptop", &Value::Null)
        .await;
    assert_eq!(deletion.status, StatusCode::FORBIDDEN, "{}", deletion.body);
    let removed = nix.apply(&json!({ "version": 1 })).await;
    for found in COLLECTIONS.iter() {
        let entries = everything[found.property].as_object();
        for name in entries.expect(found.property).keys() {
            let entry = format!("{}.{name}", found.property);
            let outcome = |report: &Report| {
                let mut objects = report.objects.iter();
                let object = objects.find(|object| object.entry == entry)?;
                Some(object.outcome.clone())
            };
            let (written, removed) = (outcome(&written), outcome(&removed));
            // These are let in, but the fleet here is a fake, and images have no worker.
            let missing = match entry.as_str() {
                "relays.porch" | "nodes.attic" => Some(ProblemCode::NotImplemented),
                "images.debian" => Some(ProblemCode::Unavailable),
                _ => None,
            };
            match written.unwrap() {
                Outcome::Failed(problem) => {
                    assert_eq!(Some(problem.code), missing, "{entry}: {problem}");
                }
                _ if found.enrolled => assert!(
                    matches!(removed, Some(Outcome::Released)),
                    "{entry}: {removed:?}"
                ),
                _ => assert!(
                    matches!(removed, Some(Outcome::Deleted)),
                    "{entry}: {removed:?}"
                ),
            }
        }
    }
}
