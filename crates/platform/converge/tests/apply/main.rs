//! The converger against a node in memory, over the wire.

#![allow(clippy::unwrap_used)]

mod node;

use std::{path::Path, time::Duration};

use node::{Node, failed, id, name};
use roost_api::{COLLECTIONS, Kind, Manifest, Problem, ProblemCode};
use roost_auth::{Signed, Signer, SoftwareKey};
use roost_client::Client;
use roost_converge::{ApplyError, ApplyOptions, Outcome, Report, run};
use roost_fleet_core::{Assurance, KeyBinding, KeyGrant, KeyOwner, Removed, Tombstone};
use roost_spec::{Asker, resolve};
use roost_types::{
    DeviceId, FleetId, Generation, Manager, ObjectId, Sha256, UniqueName, UnixMillis, VmId,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const URL: &str = "https://example.org/debian.qcow2";

fn key(n: u8) -> SoftwareKey {
    SoftwareKey::from_secret(&[n; 32]).unwrap()
}

/// One of everything that refers to something else.
fn everything() -> Value {
    json!({
        "fleetSettings": { "limits": { "vm": { "vcpus": 8 } } },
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
        "backupKeys": { "owner": { "spec": { "recipient": "age1pq1kvzza2", "project": "lab" } } },
        "nodes": { "attic": { "spec": { "pools": ["quiet"] } } },
        "nodeSettings": { "guestApi": false },
        "storagePools": { "fast": { "spec": { "path": "/srv/fast" } } },
        "images": {
            "debian": {
                "source": { "url": URL }, "sha256": Sha256::of(b"debian"), "format": "qcow2",
            },
        },
        "volumes": {
            "data": { "spec": { "size": 8, "storage": "fast" }, "onRemove": "deleteData" },
        },
        "vms": {
            "web": { "spec": { "disks": { "root": { "source": { "image": "debian" } } } } },
        },
        "grants": { "runner": { "spec": { "project": "lab", "bind": ["web"] } } },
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
        node.insert("/v1/fleet/settings", None, json!({}));
        Self {
            node,
            state: tempfile::tempdir().unwrap(),
        }
    }

    fn options(&self) -> ApplyOptions {
        ApplyOptions {
            prune: true,
            dry_run: false,
            state_dir: Some(self.state.path().to_owned()),
            timeout: Some(Duration::from_secs(10)),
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
    assert_eq!(created.len(), 18, "{report}");
    for (entry, outcome) in created {
        let expected = match entry {
            "nodes.attic" => updated(&["managedBy", "spec.pools"]),
            "nodeSettings" => updated(&["managedBy", "spec.guestApi"]),
            "fleetSettings" => updated(&["managedBy", "spec.limits"]),
            _ => Outcome::Created,
        };
        assert_eq!(*outcome, expected, "{entry}");
    }
    let nix = Manager::on(name("nix"), id(1));
    assert_eq!(bench.node.manager("/v1/vms/web"), json!(nix));
}

/// `run` compiles without one of these as soon as its pattern says `_` for the field.
#[tokio::test]
async fn every_collection_is_applied_and_pruned() {
    let bench = Bench::new();
    let manifest = everything();
    bench.apply(&manifest).await;
    let applied = bench.node.writes();
    bench.apply(&json!({})).await;
    let pruned = bench.node.writes();
    for found in COLLECTIONS.iter() {
        let (kind, property) = (found.kind, found.property);
        let entries = manifest[property].as_object();
        let entries = entries.unwrap_or_else(|| panic!("{kind}: add one to `everything`"));
        let end = match kind {
            // They joined or logged in, so they outlive their entry and only lose their manager.
            Kind::Device | Kind::Node => "PUT",
            _ => "DELETE",
        };
        for name in entries.keys() {
            let path = format!("{}/{name}", found.list.path);
            let is_applied = applied.contains(&format!("PUT {path}"));
            assert!(is_applied, "{kind}: `run` has no `apply` for it");
            let is_pruned = pruned.contains(&format!("{end} {path}"));
            assert!(is_pruned, "{kind}: `run` has no `prune` for it");
        }
    }
}

#[tokio::test]
async fn a_second_run_writes_nothing() {
    let bench = Bench::new();
    bench.apply(&everything()).await;
    assert!(!bench.node.writes().is_empty());
    let report = bench.apply(&everything()).await;
    assert!(!report.changed(), "{report}");
    assert_eq!(report.objects.len(), 18);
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
    next["vms"] = json!({});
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
            ("vms.web", &Outcome::Deleted),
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
async fn drift_is_repaired_and_power_is_not_drift() {
    let bench = Bench::new();
    bench.apply(&everything()).await;
    {
        let mut state = bench.node.state();
        let role = state.objects.get_mut("/v1/access/roles/starter").unwrap();
        role["spec"]["privileges"] = json!(["vm.read", "vm.power", "vm.delete"]);
        let vm = state.objects.get_mut("/v1/vms/web").unwrap();
        vm["status"]["desiredPower"] = json!("stopped");
        vm["status"]["phase"] = json!("stopped");
    }
    bench.node.writes();
    let report = bench.apply(&everything()).await;
    let role = updated(&["spec.privileges"]);
    assert_eq!(changes(&report), [("roles.starter", &role)]);
    assert_eq!(
        bench.node.writes(),
        ["PUT /v1/access/roles/starter"],
        "a stopped VM stays stopped"
    );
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
    // The service of another node has the same name.
    let nix = Manager::on(name("nix"), id(2)).to_string();
    node.insert("/v1/vms/elsewhere", Some(&nix), json!({}));
    node.insert("/v1/volumes/elsewhere", Some(&nix), json!({ "size": 1 }));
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
            "fleetSettings released",
            "acl.bot deleted",
            "acl.ops deleted",
            "grants.runner deleted",
            "devices.laptop released",
            "tokens.bot deleted",
            "groups.ops deleted",
            "users.ana deleted",
            "roles.starter deleted",
            "nodeSettings released",
            "vms.web deleted",
            "volumes.data deleted",
            "images.debian deleted",
            "storagePools.fast deleted",
            "nodes.attic released",
            "relays.porch deleted",
            "backupKeys.owner deleted",
            "projects.lab deleted",
        ]
    );
    // The disk of the VM is a volume now, and belongs to nobody.
    assert!(node.has("/v1/volumes/web-root"));
    assert!(node.has("/v1/access/users/by-hand") && node.has("/v1/access/users/other"));
    assert!(node.has("/v1/vms/elsewhere") && node.has("/v1/volumes/elsewhere"));
    assert_eq!(node.manager("/v1/nodes/attic"), Value::Null);
    assert_eq!(node.manager("/v1/access/devices/laptop"), Value::Null);
    // The limits hold until somebody lifts them.
    assert_eq!(node.manager("/v1/fleet/settings"), Value::Null);
    let limits = node.spec("/v1/fleet/settings");
    assert_eq!(limits["limits"], json!({ "vm": { "vcpus": 8 } }));

    // A deleted token stays on record as a revoked key.
    node.writes();
    assert_eq!(bench.apply(&json!({})).await, Report::default());
    assert_eq!(node.writes(), [""; 0]);
}

#[tokio::test]
async fn rights_end_before_anything_that_takes_time() {
    let bench = Bench::new();
    bench.apply(&everything()).await;
    bench.node.writes();
    let mut next = everything();
    next["images"]["fedora"] = next["images"]["debian"].clone();
    next["vms"]["ci"] = json!({ "spec": {} });
    for kind in [
        "groups", "roles", "acl", "tokens", "grants", "users", "devices",
    ] {
        next[kind] = json!({});
    }
    let report = bench.apply(&next).await;
    assert!(!report.failed(), "{report}");
    let writes = bench.node.writes();
    let (rights, rest) = writes.split_at(8);
    assert!(
        rights.iter().all(|write| write.contains("/v1/access/")),
        "{writes:?}"
    );
    assert_eq!(rest, ["PUT /v1/images/fedora", "POST /v1/vms"]);
}

/// Without it, a VM could not be removed as its entry said.
#[tokio::test]
async fn a_ledger_that_cannot_be_used_holds_up_only_the_vms() {
    fn damage(state: &Path) {
        std::fs::write(state.join("nix.json"), "[{").unwrap();
    }
    fn lead_nowhere(state: &Path) {
        std::os::unix::fs::symlink("/nonexistent/roost", state.join("lost")).unwrap();
    }
    for (directory, breaks) in [("", damage as fn(&Path)), ("lost", lead_nowhere)] {
        let bench = Bench::new();
        bench.apply(&everything()).await;
        breaks(bench.state.path());
        bench.node.writes();
        let mut next = everything();
        next["tokens"] = json!({});
        next["acl"] = json!({});
        next["volumes"]["more"] = json!({ "spec": { "size": 1 } });
        next["vms"] = json!({ "ci": { "spec": {} } });
        next["grants"] = json!({});
        let options = ApplyOptions {
            state_dir: Some(bench.state.path().join(directory)),
            ..bench.options()
        };
        let report = bench.try_apply(&next, &options).await.unwrap();
        assert_eq!(failures(&report), [("vms", ProblemCode::Internal)]);
        let token = bench.node.state().objects["/v1/access/tokens/bot"].clone();
        assert_eq!(token["status"]["revoked"], true);
        assert!(bench.node.has("/v1/volumes/more"));
        assert!(bench.node.has("/v1/vms/web") && !bench.node.has("/v1/vms/ci"));
    }
}

#[tokio::test]
async fn a_vm_that_the_ledger_does_not_know_is_named_and_kept() {
    let bench = Bench::new();
    bench.node.insert("/v1/vms/by-hand", None, json!({}));
    let other = Some("terraform");
    bench.node.insert("/v1/vms/other", other, json!({}));
    bench.apply(&everything()).await;
    bench.node.writes();
    let lost = ApplyOptions {
        state_dir: None,
        ..bench.options()
    };
    let report = bench.try_apply(&everything(), &lost).await.unwrap();
    assert!(changes(&report).is_empty(), "its entry is there: {report}");
    let mut next = everything();
    next["vms"] = json!({});
    next["grants"] = json!({});
    bench.node.writes();
    let report = bench.try_apply(&next, &lost).await.unwrap();
    assert!(!report.failed(), "{report}");
    let [
        ("grants.runner", _),
        ("vms.web", outcome @ Outcome::Kept(problem)),
    ] = changes(&report)[..]
    else {
        panic!("{report}");
    };
    assert_eq!(code(outcome), ProblemCode::Conflict);
    let hint = problem.hint.as_deref().unwrap();
    let web = bench.node.id("/v1/vms/web");
    assert!(hint.contains(&format!("roost vm delete {web}")), "{hint}");
    assert_eq!(bench.node.writes(), ["DELETE /v1/access/grants/runner"]);
}

/// A node was removed while the project was deleted and made again, and has come back.
#[tokio::test]
async fn what_an_earlier_project_left_behind_is_named_and_kept() {
    let bench = Bench::new();
    let data = json!({ "size": 8, "storage": "fast" });
    let left = [
        bench.node.leave_behind("/v1/vms", "web", json!({})),
        bench.node.leave_behind("/v1/volumes", "data", data),
    ];
    let named = |report: &Report| {
        let mut named = Vec::new();
        for (entry, outcome) in changes(report) {
            if let Outcome::Kept(problem) = outcome {
                named.push((entry.to_owned(), problem.hint.clone().unwrap()));
            }
        }
        named
    };
    let report = bench.apply(&everything()).await;
    assert!(!report.failed(), "{report}");
    let made = ["/v1/vms/web", "/v1/volumes/data"];
    assert!(made.iter().all(|path| bench.node.has(path)), "{report}");
    let both = named(&report);
    let [(vm, vm_hint), (volume, volume_hint)] = &both[..] else {
        panic!("{report}");
    };
    assert_eq!((&vm[..], &volume[..]), ("vms.web", "volumes.data"));
    let command = format!("roost vm delete {} ", bench.node.id(&left[0]));
    assert!(vm_hint.contains(&command), "{vm_hint}");
    let command = format!("roost volume delete {} ", bench.node.id(&left[1]));
    assert!(volume_hint.contains(&command), "{volume_hint}");

    bench.node.writes();
    let again = bench.apply(&everything()).await;
    assert_eq!((named(&again), changes(&again).len()), (both, 2));
    assert_eq!(bench.node.writes(), [""; 0]);

    let mut next = everything();
    for field in ["vms", "volumes", "grants"] {
        next[field] = json!({});
    }
    bench.apply(&next).await;
    let last = bench.apply(&next).await;
    assert_eq!(changes(&last).len(), 2, "{last}");
    assert_eq!(named(&last).len(), 2, "{last}");
    assert!(left.iter().all(|path| bench.node.has(path)));
    assert!(!made.iter().any(|path| bench.node.has(path)));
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
            after: Generation(0),
            not_after: None,
        };
        json!(Signed::sign(&binding, &key(1)).unwrap())
    };
    let user = UniqueName {
        name: node::name("ana"),
        id: ObjectId::new([1; 16]),
    };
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
    // It is not forgotten either.
    let report = bench.apply(&json!({})).await;
    assert!(changes(&report).contains(&("vms.web", &Outcome::Deleted)));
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
    let local = [
        "nodeSettings",
        "vms.web",
        "volumes.data",
        "images.debian",
        "storagePools.fast",
    ];
    assert_eq!(entries, local);
}

/// The services of all nodes have the same tag on it.
#[tokio::test]
async fn whoever_acts_for_another_node_leaves_the_policy_of_the_fleet_alone() {
    let bench = Bench::new();
    bench.apply(&everything()).await;
    bench.node.writes();
    let manifest = serde_json::from_value(json!({})).unwrap();
    for (node, takes) in [(id(2), false), (id(1), true)] {
        let manager = Manager::on(name("nix"), node).to_string();
        let laptop = bench.node.fleet_client(&manager, None);
        let report = run(&laptop, &manifest, &bench.options()).await.unwrap();
        assert!(!report.failed(), "{report}");
        let writes = bench.node.writes();
        let has_policy = bench.node.has("/v1/access/users/ana");
        assert_eq!(has_policy, !takes, "{node}: {writes:?}");
    }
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
async fn a_vm_whose_host_is_down_is_reported_and_not_made_again() {
    let bench = Bench::new();
    bench.apply(&everything()).await;
    bench.node.state().down.insert("/v1/vms/web".into());
    bench.node.writes();
    let mut changed = everything();
    changed["vms"]["web"]["spec"]["cpu"] = json!({ "vcpus": 3 });
    let report = bench.apply(&changed).await;
    let [(entry, outcome)] = changes(&report)[..] else {
        panic!("{report}");
    };
    assert_eq!(
        (entry, code(outcome)),
        ("vms.web", ProblemCode::HostUnreachable)
    );
    assert_eq!(bench.node.writes(), [""; 0]);

    // Nor is it forgotten when its entry goes.
    let report = bench.apply(&json!({})).await;
    let vm = report
        .objects
        .iter()
        .find(|o| o.entry == "vms.web")
        .unwrap();
    assert_eq!(code(&vm.outcome), ProblemCode::HostUnreachable);
    bench.node.state().down.clear();
    let report = bench.apply(&json!({})).await;
    assert_eq!(changes(&report), [("vms.web", &Outcome::Deleted)]);
}

#[tokio::test]
async fn a_vm_that_names_something_missing_is_not_made_again() {
    let bench = Bench::new();
    let mut manifest = everything();
    bench.apply(&manifest).await;
    bench.node.writes();
    manifest["vms"]["web"]["spec"]["disks"]["more"] = json!({ "source": { "volume": "more" } });
    for report in [bench.dry_run(&manifest).await, bench.apply(&manifest).await] {
        let [("vms.web", outcome)] = changes(&report)[..] else {
            panic!("{report}");
        };
        assert_eq!(code(outcome), ProblemCode::NotFound);
    }
    assert_eq!(bench.node.writes(), [""; 0]);

    manifest["volumes"]["more"] = json!({ "spec": { "size": 1 } });
    let dry = bench.dry_run(&manifest).await;
    let expected = [
        ("volumes.more", &Outcome::Created),
        ("vms.web", &updated(&["spec.disks.more"])),
    ];
    assert_eq!(changes(&dry), expected);
    assert_eq!(changes(&bench.apply(&manifest).await), expected);
}

#[tokio::test]
async fn a_vm_that_failed_is_not_fine() {
    let bench = Bench::new();
    bench.apply(&everything()).await;
    let phase = |phase: &'static str, power: &'static str| {
        bench.node.edit("/v1/vms/web", |vm| {
            vm["status"]["phase"] = json!(phase);
            vm["status"]["desiredPower"] = json!(power);
        });
    };
    phase("failed", "running");
    let report = bench.apply(&everything()).await;
    let [("vms.web", outcome)] = changes(&report)[..] else {
        panic!("{report}");
    };
    assert_eq!(code(outcome), ProblemCode::Conflict);
    let mut changed = everything();
    changed["vms"]["web"]["labels"] = json!({ "team": "ops" });
    let report = bench.apply(&changed).await;
    let [("vms.web", Outcome::Failed(problem))] = changes(&report)[..] else {
        panic!("{report}");
    };
    assert!(problem.detail.contains("labels.team"), "{report}");
    // Somebody has seen it, and does not want it to run.
    phase("failed", "stopped");
    assert!(!bench.apply(&changed).await.changed());
}

#[tokio::test]
async fn a_creation_whose_reply_got_lost_is_found_by_the_next_run() {
    let bench = Bench::new();
    bench.node.state().lose = Some("POST /v1/vms".into());
    let report = bench.apply(&everything()).await;
    let vm = report
        .objects
        .iter()
        .find(|o| o.entry == "vms.web")
        .unwrap();
    assert_eq!(code(&vm.outcome), ProblemCode::OutcomeUnknown);
    bench.node.writes();
    let report = bench.apply(&everything()).await;
    assert!(!report.failed(), "{report}");
    assert!(!bench.node.writes().contains(&"POST /v1/vms".to_owned()));
}

#[tokio::test]
async fn a_change_that_needs_a_restart_waits_for_one_unless_told_otherwise() {
    let bench = Bench::new();
    let mut manifest = everything();
    bench.apply(&manifest).await;
    let fields = vec!["spec.cpu.vcpus".to_owned()];

    manifest["vms"]["web"]["spec"]["cpu"] = json!({ "vcpus": 3 });
    let report = bench.apply(&manifest).await;
    let waits = Outcome::RestartRequired {
        fields: fields.clone(),
    };
    assert_eq!(changes(&report), [("vms.web", &waits)]);
    // Still true the next time, although nothing is left to write.
    let report = bench.apply(&manifest).await;
    let waits = Outcome::RestartRequired {
        fields: vec!["cpu".into()],
    };
    assert_eq!(changes(&report), [("vms.web", &waits)]);

    manifest["vms"]["web"]["spec"]["cpu"] = json!({ "vcpus": 4 });
    manifest["vms"]["web"]["restart"] = json!("apply");
    bench.node.writes();
    let report = bench.apply(&manifest).await;
    assert_eq!(
        changes(&report),
        [("vms.web", &Outcome::Restarted { fields })]
    );
    let writes = bench.node.writes();
    assert_eq!(writes, ["PUT /v1/vms/web", "POST /v1/vms/web/restart"]);

    // A restart that is due since an earlier run says what it is for.
    bench.node.edit("/v1/vms/web", |vm| {
        vm["status"]["pendingRestart"] = json!(["cpu"]);
    });
    let report = bench.apply(&manifest).await;
    let fields = vec!["cpu".to_owned()];
    assert_eq!(
        changes(&report),
        [("vms.web", &Outcome::Restarted { fields })]
    );
    assert_eq!(bench.node.writes(), ["POST /v1/vms/web/restart"]);

    // Applying a manifest never starts what somebody stopped.
    manifest["vms"]["web"]["spec"]["cpu"] = json!({ "vcpus": 5 });
    let stop = |vm: &mut Value| vm["status"]["desiredPower"] = json!("stopped");
    stop(bench.node.state().objects.get_mut("/v1/vms/web").unwrap());
    let report = bench.apply(&manifest).await;
    assert_eq!(
        changes(&report),
        [("vms.web", &updated(&["spec.cpu.vcpus"]))]
    );
    assert_eq!(bench.node.writes(), ["PUT /v1/vms/web"]);
}

#[tokio::test(start_paused = true)]
async fn a_guest_gets_its_time_to_shut_down_unless_somebody_said_how_long_to_wait() {
    const MINUTE: Duration = Duration::from_secs(60);
    for (timeout, waits) in [(None, true), (Some(MINUTE), false)] {
        let bench = Bench::new();
        let options = ApplyOptions {
            timeout,
            ..bench.options()
        };
        let mut manifest = everything();
        manifest["vms"]["web"]["restart"] = json!("apply");
        manifest["vms"]["web"]["spec"]["stop"] = json!({ "gracefulTimeoutSeconds": 1800 });
        bench.apply(&manifest).await;

        bench.node.state().operations_take = 25 * MINUTE;
        manifest["vms"]["web"]["spec"]["cpu"] = json!({ "vcpus": 3 });
        let restart = bench.try_apply(&manifest, &options).await.unwrap();
        manifest["vms"] = json!({});
        manifest["grants"] = json!({});
        let delete = bench.try_apply(&manifest, &options).await.unwrap();
        for report in [restart, delete] {
            let mut vms = report.objects.iter().filter(|o| o.entry == "vms.web");
            let outcome = &vms.next().unwrap().outcome;
            let failed = matches!(outcome, Outcome::Failed(_));
            assert_eq!(failed, !waits, "{timeout:?} {outcome}");
        }
    }
}

#[tokio::test]
async fn a_vm_leaves_as_its_last_entry_said() {
    for (on_remove, outcome, vm_stays, volume_stays) in [
        ("keepData", Outcome::Deleted, false, true),
        ("deleteData", Outcome::Deleted, false, false),
        ("release", Outcome::Released, true, false),
    ] {
        let bench = Bench::new();
        let mut manifest = everything();
        manifest["vms"]["web"]["onRemove"] = json!(on_remove);
        bench.apply(&manifest).await;
        manifest["vms"] = json!({});
        manifest["grants"] = json!({});
        let report = bench.apply(&manifest).await;
        assert!(
            changes(&report).contains(&("vms.web", &outcome)),
            "{report}"
        );
        assert_eq!(bench.node.has("/v1/vms/web"), vm_stays, "{on_remove}");
        assert_eq!(bench.node.has("/v1/volumes/web-root"), volume_stays);
        if vm_stays {
            assert_eq!(bench.node.manager("/v1/vms/web"), Value::Null);
        }
        assert!(!bench.apply(&manifest).await.changed(), "{on_remove}");
    }
}

/// A manifest without the entry may be that of an older generation of the host, which was started by
/// accident.
#[tokio::test]
async fn a_volume_goes_only_if_its_last_entry_said_so() {
    let path = "/v1/volumes/data";
    let mut manifest = json!({ "volumes": { "data": { "spec": { "size": 8 } } } });
    let entry = |report: &Report| {
        let [object] = &report.objects[..] else {
            panic!("{report}");
        };
        assert_eq!(object.entry, "volumes.data");
        object.outcome.clone()
    };

    let bench = Bench::new();
    bench.apply(&manifest).await;
    bench.node.writes();
    let dry = bench.dry_run(&json!({})).await;
    let report = bench.apply(&json!({})).await;
    assert_eq!(dry.objects, report.objects);
    assert!(!report.failed() && !report.changed(), "{report}");
    let Outcome::Kept(problem) = entry(&report) else {
        panic!("{report}");
    };
    let hint = problem.hint.unwrap();
    let command = format!("roost volume delete {} --force", bench.node.id(path));
    assert!(hint.contains(&command), "{hint}");
    // It is as if nothing had happened, once the entry is back.
    assert_eq!(entry(&bench.apply(&manifest).await), Outcome::Unchanged);
    assert_eq!(bench.node.writes(), [""; 0]);

    for (on_remove, outcome) in [
        ("deleteData", Outcome::Deleted),
        ("release", Outcome::Released),
    ] {
        let bench = Bench::new();
        manifest["volumes"]["data"]["onRemove"] = json!(on_remove);
        bench.apply(&manifest).await;
        // Who does not remember what the entry said cannot delete it.
        let lost = ApplyOptions {
            state_dir: None,
            ..bench.options()
        };
        let report = bench.try_apply(&json!({}), &lost).await.unwrap();
        assert!(matches!(entry(&report), Outcome::Kept(_)), "{report}");

        let report = bench.apply(&json!({})).await;
        assert_eq!(entry(&report), outcome);
        assert_eq!(bench.node.has(path), on_remove == "release");
        assert!(bench.apply(&json!({})).await.objects.is_empty());
    }
}

/// What an entry said counts for the volume that it was about, and for no other one of that name.
#[tokio::test]
async fn the_last_wish_of_a_volume_is_not_that_of_another_one() {
    let path = "/v1/volumes/data";
    let volume = |on_remove: &str| json!({ "volumes": { "data": { "spec": { "size": 8 }, "onRemove": on_remove } } });
    let (keep, delete) = (volume("keepData"), volume("deleteData"));
    let (attic, cellar) = (Bench::new(), Bench::new());

    // One machine takes care of two nodes.
    attic.apply(&keep).await;
    let same_machine = attic.options();
    let report = cellar.try_apply(&delete, &same_machine).await.unwrap();
    assert!(report.changed(), "{report}");
    let report = attic.apply(&json!({})).await;
    assert!(!report.changed(), "{report}");
    assert!(attic.node.has(path));

    // Somebody deleted the volume, and another machine declared a new one of that name.
    cellar.node.state().objects.remove(path);
    cellar.apply(&keep).await;
    let report = cellar.try_apply(&json!({}), &same_machine).await.unwrap();
    assert!(!report.changed(), "{report}");
    assert!(cellar.node.has(path));
}

/// The same for the disks of a VM.
#[tokio::test]
async fn the_last_wish_of_a_vm_is_not_that_of_another_one() {
    let path = "/v1/vms/web";
    let vm = |on_remove: &str| json!({ "vms": { "web": { "spec": {}, "onRemove": on_remove } } });
    let bench = Bench::new();
    let elsewhere = tempfile::tempdir().unwrap();
    let another_machine = ApplyOptions {
        state_dir: Some(elsewhere.path().to_owned()),
        ..bench.options()
    };

    bench.apply(&vm("deleteData")).await;
    let old = bench.node.id(path);
    bench.node.state().objects.remove(path);
    let made = bench.try_apply(&vm("keepData"), &another_machine).await;
    assert!(made.unwrap().changed());
    assert_ne!(bench.node.id(path), old);

    let preview = ApplyOptions {
        dry_run: true,
        ..bench.options()
    };
    for options in [preview, bench.options()] {
        let report = bench.try_apply(&json!({}), &options).await.unwrap();
        assert!(!report.changed(), "{report}");
        let [object] = &report.objects[..] else {
            panic!("{report}");
        };
        assert!(matches!(object.outcome, Outcome::Kept(_)), "{report}");
    }
    assert!(bench.node.has(path));
}

#[tokio::test]
async fn a_vm_that_was_made_again_goes_even_if_the_reply_got_lost() {
    let path = "/v1/vms/web";
    let manifest = json!({ "vms": { "web": { "spec": {} } } });
    let bench = Bench::new();
    bench.apply(&manifest).await;
    bench.node.state().objects.remove(path);
    bench.node.state().lose = Some("POST /v1/vms".into());
    assert!(bench.apply(&manifest).await.failed());
    assert!(bench.node.has(path));

    let report = bench.apply(&json!({})).await;
    assert!(!report.failed(), "{report}");
    assert!(!bench.node.has(path));
}

#[tokio::test]
async fn a_vm_that_could_not_be_made_leaves_that_of_another_machine_alone() {
    let path = "/v1/vms/web";
    let vm = |on_remove: &str| json!({ "vms": { "web": { "spec": {}, "onRemove": on_remove } } });
    let bench = Bench::new();
    let request = "POST /v1/vms".to_owned();
    let refusal = Problem::new(ProblemCode::NoCapacity, "no node has room");
    (bench.node.state().refuse).insert(request, refusal);
    assert!(bench.apply(&vm("deleteData")).await.failed());
    bench.node.state().refuse.clear();

    let elsewhere = tempfile::tempdir().unwrap();
    let another_machine = ApplyOptions {
        state_dir: Some(elsewhere.path().to_owned()),
        ..bench.options()
    };
    let made = bench.try_apply(&vm("keepData"), &another_machine).await;
    assert!(made.unwrap().changed());

    let report = bench.apply(&json!({})).await;
    assert!(!report.changed(), "{report}");
    assert!(bench.node.has(path));
}

/// A service sees no VM on another node that is not its own, and would fail there for good.
#[tokio::test]
async fn an_entry_whose_name_another_node_has_can_be_taken_out() {
    let vm = json!({ "vms": { "web": { "spec": {} } } });
    for had_its_own in [false, true] {
        let bench = Bench::new();
        if had_its_own {
            bench.apply(&vm).await;
            bench.node.state().objects.remove("/v1/vms/web");
        }
        let problem = |code| Problem::new(code, "it is on another node");
        (bench.node.state().refuse).extend([
            (
                "PUT /v1/vms/web".to_owned(),
                problem(ProblemCode::ExistsUnmanaged),
            ),
            (
                "GET /v1/vms/web".to_owned(),
                problem(ProblemCode::Forbidden),
            ),
        ]);
        let report = bench.apply(&vm).await;
        assert_eq!(
            failures(&report),
            [("vms.web", ProblemCode::ExistsUnmanaged)]
        );
        for _ in 0..2 {
            let report = bench.apply(&json!({})).await;
            assert!(!report.failed() && !report.changed(), "{report}");
        }
    }
}

/// It was made through a node that is not the one which answers now.
#[tokio::test]
async fn a_node_that_knows_no_manager_of_a_vm_makes_nobody_forget_it() {
    let bench = Bench::new();
    let apply = async |client: Client, manifest: &Value| {
        let manifest = serde_json::from_value(manifest.clone()).unwrap();
        run(&client, &manifest, &bench.options()).await.unwrap()
    };
    let laptop = || bench.node.fleet_client("cli", None);
    let vm = json!({ "vms": { "web": { "spec": {}, "onRemove": "deleteData" } } });
    let report = apply(bench.node.client("cli"), &vm).await;
    assert!(!report.failed(), "{report}");
    let refusal = Problem::new(ProblemCode::ExistsUnmanaged, "nobody asked here for it");
    (bench.node.state().refuse).insert("PUT /v1/vms/web".to_owned(), refusal);
    let report = apply(laptop(), &vm).await;
    assert_eq!(
        failures(&report),
        [("vms.web", ProblemCode::ExistsUnmanaged)]
    );
    bench.node.state().refuse.clear();
    let report = apply(laptop(), &json!({})).await;
    assert_eq!(changes(&report), [("vms.web", &Outcome::Deleted)]);
}

#[tokio::test]
async fn only_the_vm_that_was_looked_at_is_removed() {
    let path = "/v1/vms/web";
    for (on_remove, request) in [
        ("deleteData", "DELETE /v1/vms/web"),
        ("release", "PUT /v1/vms/web"),
    ] {
        for is_another in [false, true] {
            let bench = Bench::new();
            let vm = json!({ "vms": { "web": { "spec": {}, "onRemove": on_remove } } });
            bench.apply(&vm).await;
            bench.node.state().meanwhile = Some((
                request.to_owned(),
                Box::new(move |state| {
                    let metadata = &mut state.objects.get_mut(path).unwrap()["metadata"];
                    metadata["resourceVersion"] = json!("99");
                    if is_another {
                        metadata["id"] = json!(VmId::new(UnixMillis(0), [99; 10]));
                    }
                }),
            ));
            let report = bench.apply(&json!({})).await;
            assert!(!report.failed(), "{report}");
            assert_eq!(report.changed(), !is_another, "{on_remove}: {report}");
            let is_ours = bench.node.has(path) && bench.node.manager(path) != Value::Null;
            assert_eq!(is_ours, is_another, "{on_remove}");
        }
    }
}

/// A run can end anywhere, for example because the disk is full or the power fails.
#[tokio::test]
async fn a_volume_that_should_stay_is_safe_before_anything_else_is_done() {
    let bench = Bench::new();
    let volume = |on_remove: &str| json!({ "volumes": { "data": { "spec": { "size": 8 }, "onRemove": on_remove } } });
    bench.apply(&volume("deleteData")).await;
    let refusal = Problem::new(ProblemCode::Internal, "later");
    (bench.node.state().refuse).insert("GET /v1/fleet".to_owned(), refusal);
    let failed = bench.try_apply(&volume("keepData"), &bench.options()).await;
    assert!(matches!(failed, Err(ApplyError::Client(_))));
    bench.node.state().refuse.clear();
    assert!(!bench.apply(&json!({})).await.changed());
    assert!(bench.node.has("/v1/volumes/data"));
}

#[tokio::test]
async fn a_dry_run_says_that_a_protected_vm_stays() {
    let mut without_vms = everything();
    without_vms["vms"] = json!({});
    without_vms["grants"] = json!({});
    for (is_person, protected, stays) in [
        (false, Value::Null, false),
        (false, json!(true), true),
        (true, Value::Null, true),
        (true, json!(false), false),
    ] {
        let bench = Bench::new();
        bench.node.state().is_person = is_person;
        let mut manifest = everything();
        manifest["vms"]["web"]["spec"]["protected"] = protected.clone();
        bench.apply(&manifest).await;
        bench.node.edit("/v1/vms/web", |vm| {
            let asked = serde_json::from_value(vm["spec"].clone()).unwrap();
            let shown = resolve(&asked, Asker::Person, &[]).unwrap();
            vm["spec"] = json!(shown.spec);
            vm["status"]["origins"] = json!(shown.origins);
        });
        let options = ApplyOptions {
            dry_run: true,
            ..bench.options()
        };
        let report = bench.try_apply(&without_vms, &options).await.unwrap();
        let mut vms = report.objects.iter().filter(|o| o.entry == "vms.web");
        let outcome = &vms.next().unwrap().outcome;
        if stays {
            assert_eq!(code(outcome), ProblemCode::Conflict);
        } else {
            assert_eq!(*outcome, Outcome::Deleted);
        }
    }
}

/// The service of a node may delete a VM only if the manifest of the node does not name it.
#[tokio::test]
async fn a_dry_run_of_another_manifest_says_that_the_node_keeps_its_vm() {
    let mut without_vms = everything();
    without_vms["vms"] = json!({});
    without_vms["grants"] = json!({});
    for (is_person, outcome) in [
        (false, Err(ProblemCode::Forbidden)),
        (true, Ok(Outcome::Deleted)),
    ] {
        let bench = Bench::new();
        bench.node.state().is_person = is_person;
        bench.apply(&everything()).await;
        if !is_person {
            for method in ["PUT", "DELETE"] {
                let request = format!("{method} /v1/vms/web");
                let problem = Problem::new(ProblemCode::Forbidden, "not declared");
                bench.node.state().refuse.insert(request, problem);
            }
        }
        for report in [
            bench.dry_run(&without_vms).await,
            bench.apply(&without_vms).await,
        ] {
            let mut vms = report.objects.iter().filter(|o| o.entry == "vms.web");
            let found = &vms.next().unwrap().outcome;
            match &outcome {
                Ok(outcome) => assert_eq!(found, outcome),
                Err(refusal) => assert_eq!(code(found), *refusal),
            }
        }
    }
}

#[tokio::test]
async fn a_vm_that_somebody_deletes_meanwhile_is_gone_all_the_same() {
    let bench = Bench::new();
    bench.apply(&everything()).await;
    let problem = Problem::new(ProblemCode::NotFound, "no such VM");
    let request = "DELETE /v1/vms/web".to_owned();
    bench.node.state().refuse.insert(request, problem);
    let mut manifest = everything();
    manifest["vms"] = json!({});
    manifest["grants"] = json!({});
    let report = bench.apply(&manifest).await;
    assert!(changes(&report).contains(&("vms.web", &Outcome::Deleted)));
}

#[tokio::test]
async fn an_operation_that_fails_is_reported() {
    let bench = Bench::new();
    bench.node.state().failing_operations = true;
    let report = bench.apply(&everything()).await;
    let vm = report
        .objects
        .iter()
        .find(|o| o.entry == "vms.web")
        .unwrap();
    assert_eq!(code(&vm.outcome), ProblemCode::Internal);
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
async fn from_afar_a_host_that_does_not_answer_is_one_failure_of_many() {
    let bench = Bench::new();
    let elsewhere = Problem::new(ProblemCode::Misdirected, "not here");
    let elsewhere = elsewhere.with_hint(id(2).to_string());
    let request = "PUT /v1/vms/web".to_owned();
    bench.node.state().refuse.insert(request, elsewhere);
    let manifest: Manifest = serde_json::from_value(everything()).unwrap();

    let client = bench.node.fleet_client("tofu", Some(id(1)));
    let report = run(&client, &manifest, &bench.options()).await.unwrap();
    let expected = [
        ("vms.web", ProblemCode::Unreachable),
        ("grants.runner", ProblemCode::Unprocessable),
    ];
    assert_eq!(failures(&report), expected);
}

#[tokio::test]
async fn from_afar_what_belongs_to_one_node_needs_to_know_which() {
    let bench = Bench::new();
    let mut manifest = everything();
    manifest["vms"] = json!({});
    manifest["grants"] = json!({});
    let manifest: Manifest = serde_json::from_value(manifest).unwrap();
    let client = bench.node.fleet_client("tofu", None);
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
    assert!(bench.node.has("/v1/vms/web"));
}

/// Settings that the manifest does not have are looked at only to release them.
#[tokio::test]
async fn whoever_may_not_see_the_settings_of_a_node_can_apply_the_rest() {
    let bench = Bench::new();
    let settings = format!("GET /v1/nodes/{}/settings", id(1));
    for code in [ProblemCode::Forbidden, ProblemCode::NotFound] {
        let problem = Problem::new(code, "node.read is missing");
        (bench.node.state().refuse).insert(settings.clone(), problem);
        let report = bench.apply(&json!({})).await;
        assert!(!report.failed(), "{report}");
    }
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
    assert!(
        Path::new(bench.state.path())
            .read_dir()
            .unwrap()
            .next()
            .is_none()
    );
}
