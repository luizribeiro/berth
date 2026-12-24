//! The converger against a node in memory, over the wire.

#![allow(clippy::unwrap_used)]

mod node;

use std::time::Duration;

use berth_api::{Manifest, Problem, ProblemCode};
use berth_auth::{Signed, Signer, SoftwareKey};
use berth_converge::{ApplyError, ApplyOptions, Outcome, Report, run};
use berth_fleet_core::{Assurance, KeyBinding, KeyGrant, KeyOwner, Removed, Tombstone};
use berth_types::{DeviceId, FleetId, Sha256, UnixMillis};
use node::{Node, failed, id};
use serde_json::{Value, json};
use tempfile::TempDir;

const URL: &str = "https://example.org/debian.qcow2";

fn key(n: u8) -> SoftwareKey {
    SoftwareKey::from_secret(&[n; 32]).unwrap()
}

/// One of everything that refers to something else.
fn everything() -> Value {
    json!({
        "projects": { "lab": { "spec": {} } },
        "users": { "ana": { "spec": {} } },
        "groups": { "ops": { "spec": { "members": ["ana"] } } },
        "roles": { "starter": { "spec": { "privileges": ["vm.read", "vm.power"] } } },
        "acl": {
            "ops": { "spec": { "path": "/", "subject": { "group": "ops" }, "role": "starter" } },
            "bot": { "spec": { "path": "/", "subject": { "token": "bot" }, "role": "starter" } },
        },
        "tokens": { "bot": { "spec": { "owner": "ana", "publicKey": key(7).public() } } },
        "devices": { "laptop": { "spec": { "user": "ana", "publicKey": key(8).public() } } },
        "relays": { "porch": { "spec": { "url": "https://relay.example.org" } } },
        "nodes": { "attic": { "spec": { "pools": ["quiet"] } } },
        "nodeSettings": { "guestApi": false },
        "storagePools": { "fast": { "spec": { "path": "/srv/fast" } } },
        "images": {
            "debian": {
                "source": { "url": URL }, "sha256": Sha256::of(b"debian"), "format": "qcow2",
            },
        },
        "volumes": { "data": { "spec": { "size": 8, "storage": "fast" } } },
        "grants": { "runner": { "spec": { "project": "lab" } } },
    })
}

struct Bench {
    node: Node,
    state: TempDir,
}

impl Bench {
    fn new() -> Self {
        let node = Node::start();
        node.insert("/v1/nodes/attic", None, json!({}));
        let settings = format!("/v1/nodes/{}/settings", id(1));
        node.insert(&settings, None, json!({}));
        Self {
            node,
            state: tempfile::tempdir().unwrap(),
        }
    }

    fn options(&self) -> ApplyOptions {
        ApplyOptions {
            prune: true,
            dry_run: false,
            timeout: Duration::from_secs(10),
        }
    }

    async fn try_apply(
        &self,
        manifest: &Value,
        options: &ApplyOptions,
    ) -> Result<Report, ApplyError> {
        let manifest: Manifest = serde_json::from_value(manifest.clone()).unwrap();
        run(&self.node.client("nix"), &manifest, options).await
    }

    async fn apply(&self, manifest: &Value) -> Report {
        self.try_apply(manifest, &self.options()).await.unwrap()
    }

    async fn dry_run(&self, manifest: &Value) -> Report {
        let options = ApplyOptions {
            dry_run: true,
            ..self.options()
        };
        self.try_apply(manifest, &options).await.unwrap()
    }
}

/// The entries that were not already as declared.
fn changes(report: &Report) -> Vec<(&str, &Outcome)> {
    let objects = report.objects.iter();
    objects
        .filter(|object| object.outcome != Outcome::Unchanged)
        .map(|object| (object.entry.as_str(), &object.outcome))
        .collect()
}

fn failures(report: &Report) -> Vec<(&str, ProblemCode)> {
    let changes = changes(report).into_iter();
    changes
        .filter_map(|(entry, outcome)| match outcome {
            Outcome::Failed(problem) => Some((entry, problem.code)),
            _ => None,
        })
        .collect()
}

fn updated(fields: &[&str]) -> Outcome {
    Outcome::Updated {
        fields: fields.iter().map(ToString::to_string).collect(),
    }
}

fn code(outcome: &Outcome) -> ProblemCode {
    match outcome {
        Outcome::Failed(problem) | Outcome::Kept(problem) => problem.code,
        outcome => panic!("{outcome}"),
    }
}

#[tokio::test]
async fn everything_is_created_in_an_order_that_works() {
    let bench = Bench::new();
    let report = bench.apply(&everything()).await;
    assert!(!report.failed(), "{report}");
    let created: Vec<_> = changes(&report);
    assert_eq!(created.len(), 15, "{report}");
    for (entry, outcome) in created {
        let expected = match entry {
            "nodes.attic" => updated(&["managedBy", "spec.pools"]),
            "nodeSettings" => updated(&["spec.guestApi"]),
            _ => Outcome::Created,
        };
        assert_eq!(*outcome, expected, "{entry}");
    }
    assert_eq!(bench.node.manager("/v1/volumes/data"), "nix");
}

#[tokio::test]
async fn a_second_run_writes_nothing() {
    let bench = Bench::new();
    bench.apply(&everything()).await;
    assert!(!bench.node.writes().is_empty());
    let report = bench.apply(&everything()).await;
    assert!(!report.changed(), "{report}");
    assert_eq!(report.objects.len(), 15);
    assert_eq!(bench.node.writes(), [""; 0]);
}

#[tokio::test]
async fn a_dry_run_says_what_a_real_one_would_do() {
    let bench = Bench::new();
    let dry = bench.dry_run(&everything()).await;
    assert_eq!(bench.node.writes(), [""; 0]);
    assert!(!bench.node.has("/v1/access/users/ana"));
    let real = bench.apply(&everything()).await;
    assert_eq!(dry.objects, real.objects);

    // Changes and removals too, also where one object needs another that is not there yet.
    let mut next = everything();
    next["users"]["ben"] = json!({ "spec": {} });
    next["groups"]["ops"]["spec"]["members"] = json!(["ana", "ben"]);
    next["volumes"] = json!({});
    next["grants"] = json!({});
    bench.node.writes();
    let dry = bench.dry_run(&next).await;
    assert_eq!(bench.node.writes(), [""; 0]);
    let real = bench.apply(&next).await;
    assert_eq!(dry.objects, real.objects);
    assert_eq!(
        changes(&real),
        [
            ("users.ben", &Outcome::Created),
            ("groups.ops", &updated(&["spec.members"])),
            ("grants.runner", &Outcome::Deleted),
            ("volumes.data", &Outcome::Deleted),
        ]
    );
}

#[tokio::test]
async fn a_dry_run_finds_what_the_api_would_refuse() {
    let bench = Bench::new();
    let acl = |user: &str| json!({ "spec": { "path": "/", "subject": { "user": user }, "role": "viewer" } });
    let manifest = json!({
        "roles": { "guest": { "spec": { "privileges": ["self.read"] } } },
        "acl": { "ben": acl("ben") },
    });
    let report = bench.dry_run(&manifest).await;
    let codes: Vec<_> = changes(&report).iter().map(|(_, o)| code(o)).collect();
    // The failure of the role explains nothing about the entry after it.
    assert_eq!(codes, [ProblemCode::Unprocessable; 2]);

    // Nor does a change of another object explain why one that is there would be refused.
    bench.node.insert("/v1/access/users/ana", None, json!({}));
    bench.apply(&json!({ "acl": { "ana": acl("ana") } })).await;
    let manifest = json!({
        "users": { "ana": { "labels": { "team": "ops" }, "spec": {}, "adopt": true } },
        "acl": { "ana": acl("ben") },
    });
    let report = bench.dry_run(&manifest).await;
    let [("users.ana", Outcome::Updated { .. }), ("acl.ana", refused)] = changes(&report)[..]
    else {
        panic!("{report}");
    };
    assert_eq!(code(refused), ProblemCode::Unprocessable);
}

#[tokio::test]
async fn drift_is_repaired() {
    let bench = Bench::new();
    bench.apply(&everything()).await;
    {
        let mut state = bench.node.state();
        let role = state.objects.get_mut("/v1/access/roles/starter").unwrap();
        role["spec"]["privileges"] = json!(["vm.read", "vm.power", "vm.delete"]);
    }
    bench.node.writes();
    let report = bench.apply(&everything()).await;
    let role = updated(&["spec.privileges"]);
    assert_eq!(changes(&report), [("roles.starter", &role)]);
    assert_eq!(bench.node.writes(), ["PUT /v1/access/roles/starter"]);
    let role = bench.node.spec("/v1/access/roles/starter");
    assert_eq!(role["privileges"], json!(["vm.read", "vm.power"]));
}

#[tokio::test]
async fn what_somebody_else_made_is_left_alone() {
    let bench = Bench::new();
    let node = &bench.node;
    node.insert("/v1/access/users/ana", None, json!({}));
    node.insert("/v1/access/projects/lab", Some("terraform"), json!({}));
    let mut manifest = json!({
        "users": { "ana": { "labels": { "team": "ops" }, "spec": {} } },
        "projects": { "lab": { "spec": {}, "adopt": true } },
    });
    let report = bench.apply(&manifest).await;
    let codes: Vec<_> = changes(&report).iter().map(|(_, o)| code(o)).collect();
    assert_eq!(
        codes,
        [ProblemCode::ManagedByOther, ProblemCode::ExistsUnmanaged]
    );
    assert_eq!(node.manager("/v1/access/users/ana"), Value::Null);

    manifest["users"]["ana"]["adopt"] = json!(true);
    let report = bench.apply(&manifest).await;
    let adopted = updated(&["managedBy", "labels.team"]);
    assert_eq!(changes(&report)[1], ("users.ana", &adopted));
    assert_eq!(node.manager("/v1/access/users/ana"), "nix");

    // Adopting something that is already as declared still has to be written once.
    node.insert("/v1/access/users/ben", None, json!({}));
    let manifest = json!({ "users": { "ben": { "spec": {}, "adopt": true } } });
    let report = bench.apply(&manifest).await;
    assert_eq!(report.objects[0].outcome, updated(&["managedBy"]));
    assert!(!bench.apply(&manifest).await.changed());
}

#[tokio::test]
async fn pruning_takes_only_what_this_manager_made() {
    let bench = Bench::new();
    let node = &bench.node;
    node.insert("/v1/access/users/by-hand", None, json!({}));
    node.insert("/v1/access/users/other", Some("terraform"), json!({}));
    bench.apply(&everything()).await;
    node.writes();

    let report = bench.apply(&json!({})).await;
    assert!(!report.failed(), "{report}");
    let outcomes: Vec<_> = report
        .objects
        .iter()
        .map(|object| format!("{} {}", object.entry, object.outcome))
        .collect();
    assert_eq!(
        outcomes,
        [
            "acl.bot deleted",
            "acl.ops deleted",
            "grants.runner deleted",
            "devices.laptop released",
            "tokens.bot deleted",
            "groups.ops deleted",
            "users.ana deleted",
            "roles.starter deleted",
            "volumes.data deleted",
            "images.debian deleted",
            "storagePools.fast deleted",
            "nodes.attic released",
            "relays.porch deleted",
            "projects.lab deleted",
        ]
    );
    assert!(node.has("/v1/access/users/by-hand") && node.has("/v1/access/users/other"));
    assert_eq!(node.manager("/v1/nodes/attic"), Value::Null);
    assert_eq!(node.manager("/v1/access/devices/laptop"), Value::Null);

    // A deleted token stays on record as a revoked key.
    node.writes();
    assert_eq!(bench.apply(&json!({})).await, Report::default());
    assert_eq!(node.writes(), [""; 0]);
}

#[tokio::test]
async fn a_device_whose_user_is_gone_needs_nothing_more() {
    let bench = Bench::new();
    let mut manifest = json!({
        "users": { "ana": { "spec": {} } },
        "devices": everything()["devices"],
    });
    bench.apply(&manifest).await;
    manifest["users"] = json!({});
    bench.apply(&manifest).await;
    let device = bench.node.state().objects["/v1/access/devices/laptop"].clone();
    assert_eq!(device["status"]["revoked"], true);
    let report = bench.apply(&json!({})).await;
    assert_eq!(report, Report::default(), "{report}");
}

#[tokio::test]
async fn a_role_that_limits_a_device_is_kept_as_long_as_the_device_works() {
    let bench = Bench::new();
    let mut manifest = json!({
        "users": { "ana": { "spec": {} } },
        "roles": everything()["roles"],
        "devices": everything()["devices"],
    });
    manifest["devices"]["laptop"]["spec"]["rolesCeiling"] = json!("starter");
    assert!(!bench.apply(&manifest).await.failed());
    let users = json!({ "users": manifest["users"] });
    let report = bench.apply(&users).await;
    let [
        ("devices.laptop", Outcome::Released),
        ("roles.starter", role),
    ] = changes(&report)[..]
    else {
        panic!("{report}");
    };
    assert_eq!(code(role), ProblemCode::Unprocessable);
    let report = bench.apply(&json!({})).await;
    let deleted = [
        ("users.ana", &Outcome::Deleted),
        ("roles.starter", &Outcome::Deleted),
    ];
    assert_eq!(changes(&report), deleted);
}

#[tokio::test]
async fn an_approval_goes_with_the_key_that_it_is_for() {
    let bench = Bench::new();
    let binding = |n: u8, name: &str, owner| {
        let binding = KeyBinding {
            fleet: FleetId::new([9; 16]),
            grant: KeyGrant {
                name: node::name(name),
                key: key(n).public(),
                owner,
                assurance: Assurance::Software,
                roles_ceiling: None,
                not_after: None,
            },
            not_after: None,
        };
        json!(Signed::sign(&binding, &key(1)).unwrap())
    };
    let user = node::name("ana");
    let token = binding(7, "bot", KeyOwner::Token { user: user.clone() });
    let device = binding(8, "laptop", KeyOwner::Device { user });
    let mut manifest = everything();
    manifest["tokens"]["bot"]["binding"] = token.clone();
    manifest["devices"]["laptop"]["binding"] = device.clone();
    assert!(!bench.apply(&manifest).await.failed());
    let sent = |path: &str| bench.node.state().puts[path]["binding"].clone();
    assert_eq!(sent("/v1/access/tokens/bot"), token);
    assert_eq!(sent("/v1/access/devices/laptop"), device);

    // Giving up a device brings no key into the fleet.
    bench.apply(&json!({})).await;
    assert_eq!(sent("/v1/access/devices/laptop"), Value::Null);
}

#[tokio::test]
async fn without_prune_nothing_is_removed() {
    let bench = Bench::new();
    bench.apply(&everything()).await;
    let options = ApplyOptions {
        prune: false,
        ..bench.options()
    };
    let report = bench.try_apply(&json!({}), &options).await.unwrap();
    assert_eq!(report, Report::default());
    let report = bench.apply(&json!({})).await;
    assert!(changes(&report).contains(&("volumes.data", &Outcome::Deleted)));
}

#[tokio::test]
async fn the_policy_of_the_fleet_is_pruned_only_on_its_home() {
    let bench = Bench::new();
    bench.apply(&everything()).await;
    bench.node.state().home = Some(id(2));
    let report = bench.apply(&json!({})).await;
    let entries: Vec<_> = changes(&report)
        .into_iter()
        .map(|(entry, _)| entry)
        .collect();
    let local = ["volumes.data", "images.debian", "storagePools.fast"];
    assert_eq!(entries, local);
}

#[tokio::test]
async fn what_is_in_use_is_kept_for_a_later_run() {
    let bench = Bench::new();
    bench.apply(&everything()).await;
    let problem = Problem::new(ProblemCode::Conflict, "a VM uses it");
    let request = "DELETE /v1/images/debian".to_owned();
    bench.node.state().refuse.insert(request, problem);
    let report = bench.apply(&json!({})).await;
    assert!(!report.failed(), "{report}");
    let kept = report.objects.iter().find(|o| o.entry == "images.debian");
    assert_eq!(code(&kept.unwrap().outcome), ProblemCode::Conflict);
    bench.node.state().refuse.clear();
    let report = bench.apply(&json!({})).await;
    assert_eq!(changes(&report), [("images.debian", &Outcome::Deleted)]);
}

#[tokio::test]
async fn a_download_that_failed_is_tried_again() {
    let bench = Bench::new();
    bench.apply(&everything()).await;
    let failure = failed("no route to example.org");
    bench.node.edit("/v1/images/debian", |image| {
        image["status"]["state"] = failure
    });
    let dry = bench.dry_run(&everything()).await;
    assert!(!dry.changed());
    bench.node.writes();
    let report = bench.apply(&everything()).await;
    let [("images.debian", Outcome::Failed(problem))] = changes(&report)[..] else {
        panic!("{report}");
    };
    assert_eq!(problem.detail, "no route to example.org");
    assert_eq!(bench.node.writes(), ["PUT /v1/images/debian"]);
    assert!(!bench.apply(&everything()).await.changed());
}

#[tokio::test]
async fn a_file_replaces_a_download_that_failed() {
    let bench = Bench::new();
    let mut manifest = json!({ "images": everything()["images"] });
    bench.apply(&manifest).await;
    let failure = failed("no route to example.org");
    bench.node.edit("/v1/images/debian", |image| {
        image["status"]["state"] = failure
    });

    let file = bench.state.path().join("debian.qcow2");
    std::fs::write(&file, b"debian").unwrap();
    manifest["images"]["debian"]["source"] = json!({ "file": file });
    let report = bench.apply(&manifest).await;
    assert_eq!(
        changes(&report),
        [("images.debian", &updated(&["content"]))]
    );
    assert_eq!(bench.node.state().uploads.len(), 1);
    assert!(!bench.apply(&manifest).await.changed());
}

#[tokio::test]
async fn an_image_from_a_file_is_uploaded_when_its_content_changes() {
    let bench = Bench::new();
    let file = bench.state.path().join("nixos.qcow2");
    let manifest = |labels: Value| {
        json!({ "images": { "nixos": {
            "source": { "file": file }, "format": "qcow2", "labels": labels,
        } } })
    };
    let write = |content: &[u8]| std::fs::write(&file, content).unwrap();
    let uploads = || bench.node.state().uploads.len();

    write(b"one");
    let report = bench.apply(&manifest(json!({ "os": "nixos" }))).await;
    assert_eq!(changes(&report), [("images.nixos", &Outcome::Created)]);
    let image = bench.node.state().objects["/v1/images/nixos"].clone();
    assert_eq!(image["spec"]["sha256"], json!(Sha256::of(b"one")));
    assert_eq!(image["metadata"]["labels"], json!({ "os": "nixos" }));

    let report = bench.apply(&manifest(json!({}))).await;
    assert_eq!(
        changes(&report),
        [("images.nixos", &updated(&["labels.os"]))]
    );
    assert_eq!(uploads(), 1, "the content was the same");

    write(b"two");
    let dry = bench.dry_run(&manifest(json!({}))).await;
    assert_eq!(uploads(), 1);
    let report = bench.apply(&manifest(json!({}))).await;
    assert_eq!(dry.objects, report.objects);
    assert_eq!(
        changes(&report),
        [("images.nixos", &updated(&["spec.sha256"]))]
    );
    assert_eq!(uploads(), 2);

    let mut wrong = manifest(json!({}));
    wrong["images"]["nixos"]["sha256"] = json!(Sha256::of(b"one"));
    let report = bench.apply(&wrong).await;
    assert_eq!(code(&report.objects[0].outcome), ProblemCode::PinMismatch);

    std::fs::remove_file(&file).unwrap();
    let report = bench.apply(&manifest(json!({}))).await;
    assert_eq!(code(&report.objects[0].outcome), ProblemCode::Unprocessable);
}

#[tokio::test]
async fn a_key_is_revoked_once_and_never_brought_back() {
    let bench = Bench::new();
    let laptop = DeviceId::from_digest(&key(8).public().digest());
    let manifest = json!({ "revokedKeys": [laptop] });
    let entry = format!("revokedKeys.{laptop}");
    let revoke = format!("POST /v1/access/keys/{laptop}/revoke");
    for (dry_run, outcome, writes) in [
        (true, Outcome::Created, vec![]),
        (false, Outcome::Created, vec![revoke]),
        (false, Outcome::Unchanged, vec![]),
    ] {
        let options = ApplyOptions {
            dry_run,
            ..bench.options()
        };
        let report = bench.try_apply(&manifest, &options).await.unwrap();
        assert_eq!(report.objects[0].entry, entry);
        assert_eq!(report.objects[0].outcome, outcome);
        assert_eq!(bench.node.writes(), writes);
    }
    bench.apply(&json!({})).await;
    assert_eq!(bench.node.state().revoked.len(), 1);
}

#[tokio::test]
async fn a_signed_change_is_handed_in_once() {
    let bench = Bench::new();
    let tombstone = |n: u8| {
        let tombstone = Tombstone {
            fleet: FleetId::new([9; 16]),
            what: Removed::Node(id(n)),
            at: UnixMillis(0),
        };
        json!(Signed::sign(&tombstone, &key(1)).unwrap())
    };
    bench.node.state().tombstones.push(tombstone(7));
    let manifest = json!({ "signedChanges": [
        { "tombstone": tombstone(7) }, { "tombstone": tombstone(8) },
    ] });
    let report = bench.apply(&manifest).await;
    assert_eq!(changes(&report), [("signedChanges.1", &Outcome::Created)]);
    assert_eq!(bench.node.writes(), ["POST /v1/fleet/roster"]);
    assert!(!bench.apply(&manifest).await.changed());
}

#[tokio::test]
async fn from_afar_what_belongs_to_one_node_needs_to_know_which() {
    let bench = Bench::new();
    let mut manifest = everything();
    manifest["grants"] = json!({});
    let manifest: Manifest = serde_json::from_value(manifest).unwrap();
    let client = bench.node.fleet_client("nix", None);
    let report = run(&client, &manifest, &bench.options()).await.unwrap();
    let expected = [
        ("nodeSettings", ProblemCode::Unprocessable),
        ("storagePools.fast", ProblemCode::Unprocessable),
        ("images.debian", ProblemCode::Unprocessable),
        ("volumes.data", ProblemCode::Unprocessable),
    ];
    assert_eq!(failures(&report), expected);
}

#[tokio::test]
async fn a_node_that_never_joined_is_an_error() {
    let bench = Bench::new();
    let manifest = json!({ "nodes": { "cellar": { "spec": { "pools": ["quiet"] } } } });
    let report = bench.apply(&manifest).await;
    assert_eq!(code(&report.objects[0].outcome), ProblemCode::NotFound);
}

#[tokio::test]
async fn one_failure_does_not_stop_the_rest() {
    let bench = Bench::new();
    let forbidden = Problem::new(ProblemCode::Forbidden, "not in the manifest");
    let refuse = |request: &str| {
        let request = request.to_owned();
        bench.node.state().refuse.insert(request, forbidden.clone());
    };
    refuse("GET /v1/access/groups");
    refuse("PUT /v1/access/roles/starter");
    let report = bench.apply(&everything()).await;
    let failed: Vec<_> = (failures(&report).into_iter())
        .map(|(entry, _)| entry)
        .collect();
    let without_role = ["groups.ops", "roles.starter", "acl.bot", "acl.ops"];
    // The last is about pruning, which needs the list too.
    assert_eq!(failed, [&without_role[..], &["groups"]].concat());
    assert!(bench.node.has("/v1/volumes/data"));
}

#[tokio::test]
async fn a_node_that_asks_for_patience_gets_it() {
    let bench = Bench::new();
    bench.node.state().busy = 2;
    let report = bench
        .apply(&json!({ "users": { "ana": { "spec": {} } } }))
        .await;
    assert!(!report.failed(), "{report}");
}

#[tokio::test]
async fn a_node_that_is_gone_ends_the_run() {
    let bench = Bench::new();
    bench.node.transport.disconnect(&id(1));
    let error = bench.try_apply(&everything(), &bench.options()).await;
    assert!(matches!(error, Err(ApplyError::Client(_))));
}

#[tokio::test]
async fn a_manifest_is_checked_before_anything_is_sent() {
    let bench = Bench::new();
    let manifest = json!({ "images": {
        "debian": { "source": { "url": URL }, "format": "qcow2" },
    } });
    let error = bench.try_apply(&manifest, &bench.options()).await;
    assert!(matches!(error, Err(ApplyError::Invalid(_))));
    assert_eq!(bench.node.writes(), [""; 0]);
}
