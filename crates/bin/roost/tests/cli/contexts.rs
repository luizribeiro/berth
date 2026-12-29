//! Where commands go, as the device remembers it and says it.

use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

use serde_json::{Value, json};

use crate::{
    fleet::{Home, INIT},
    login::{away, listening},
    machine::{
        current, fails, has_system_service, in_a_guest, json as json_of, ok, run, save_current,
    },
    replies::everything,
    server::Node,
};

/// A fleet that can be reached, and its home node.
async fn fleet() -> (Arc<Home>, Node) {
    let (home, node, _) = listening().await;
    // Its own commands name their instance, so this only keeps `init` from looking for another node.
    save_current(&node, "@local");
    node.ok(INIT).await;
    (home, node)
}

async fn invite(node: &Node) -> String {
    node.ok(&["fleet", "invite", "device", "--user", "ana"])
        .await
}

/// Logs in to the fleet, which takes each device name once. Returns what the program printed and
/// said.
async fn log_in(node: &Node, device: &Node, called: &str, more: &[&str]) -> (String, String) {
    let token = invite(node).await;
    let args = [&["login", "-", "--device", called], more].concat();
    let output = run(device, &args, &[], &token).await;
    let [stdout, stderr] =
        [output.stdout, output.stderr].map(|text| String::from_utf8(text).unwrap());
    assert!(output.status.success(), "{stderr}");
    (stdout, stderr)
}

/// A device with the context `home`, which still has its local node selected.
async fn logged_in(node: &Node, called: &str) -> Node {
    let device = away();
    save_current(&device, "@local");
    log_in(node, &device, called, &[]).await;
    device
}

fn whoami(node: &Node) -> usize {
    let seen = node.seen();
    seen.iter()
        .filter(|seen| seen.op.id == "whoami.get")
        .count()
}

/// Lets an instance of this device answer, and counts what it is asked.
fn count(device: &Node, instance: &str) -> Arc<AtomicUsize> {
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = asked.clone();
    device.listen(instance, move |seen| {
        counted.fetch_add(1, Relaxed);
        everything(seen)
    });
    asked
}

struct Case {
    saved: &'static str,
    args: &'static [&'static str],
    variables: &'static [(&'static str, &'static str)],
    kind: &'static str,
    name: &'static str,
    by: &'static str,
}

const fn case(
    saved: &'static str,
    args: &'static [&'static str],
    variables: &'static [(&'static str, &'static str)],
    [kind, name, by]: [&'static str; 3],
) -> Case {
    Case {
        saved,
        args,
        variables,
        kind,
        name,
        by,
    }
}

const CASES: [Case; 8] = [
    case("@local", &[], &[], ["local", "local", "saved"]),
    case("home", &[], &[], ["fleet", "home", "saved"]),
    case(
        "@local",
        &["--context", "home"],
        &[],
        ["fleet", "home", "contextFlag"],
    ),
    case(
        "home",
        &["--context", "local"],
        &[],
        ["local", "local", "contextFlag"],
    ),
    case(
        "@local",
        &[],
        &[("ROOST_CONTEXT", "home")],
        ["fleet", "home", "contextVariable"],
    ),
    case(
        "home",
        &["--instance", "other"],
        &[],
        ["instance", "other", "instanceFlag"],
    ),
    case(
        "home",
        &[],
        &[("ROOST_INSTANCE", "other")],
        ["instance", "other", "instanceVariable"],
    ),
    case(
        "@local",
        &[],
        &[("ROOST_CONTEXT", "home"), ("ROOST_INSTANCE", "other")],
        ["fleet", "home", "contextVariable"],
    ),
];

/// What `context list` and `context show` say in this case.
async fn check(device: &Node, case: &Case) {
    save_current(device, case.saved);
    let args = |command: &[&'static str]| [case.args, command].concat();
    let said = (case.saved, case.args, case.variables);
    let saved = case.saved.trim_start_matches('@');
    let list = json_of(device, &args(&["context", "list"]), case.variables).await;
    let items = list["items"].as_array().unwrap();
    let marked = |mark: &str| -> Vec<&Value> {
        let marked = items.iter().filter(|item| item[mark] == true);
        marked.map(|item| &item["name"]).collect()
    };
    assert_eq!(marked("current"), [case.name], "{said:?}: {list}");
    assert_eq!(marked("saved"), [saved], "{said:?}: {list}");
    let item = items.iter().find(|item| item["current"] == true).unwrap();
    assert_eq!(item["kind"], case.kind, "{said:?}");
    assert_eq!(list["selectedBy"], case.by, "{said:?}");
    let fleet = items.iter().find(|item| item["kind"] == "fleet").unwrap();
    for field in ["fleet", "user", "nodes", "signer"] {
        assert!(!fleet[field].is_null(), "{field}: {fleet}");
    }
    let shown = json_of(device, &args(&["context", "show"]), case.variables).await;
    let fields = ["name", "kind", "current", "saved", "selectedBy"];
    assert_eq!(
        fields.map(|field| shown[field].clone()),
        [
            json!(case.name),
            json!(case.kind),
            json!(true),
            json!(saved == case.name),
            json!(case.by)
        ],
        "{said:?}"
    );
}

/// shows context.list on any
/// shows context.show on any
#[tokio::test(flavor = "multi_thread")]
async fn the_list_and_show_agree_with_where_the_next_command_goes() {
    if in_a_guest() {
        return;
    }
    let (_home, node) = fleet().await;
    let device = logged_in(&node, "tablet").await;
    // Nothing of this device listens yet.
    for case in &CASES {
        check(&device, case).await;
    }
    let [local, other] = ["default", "other"].map(|instance| count(&device, instance));
    for case in &CASES {
        check(&device, case).await;
        let counts = || [whoami(&node), local.load(Relaxed), other.load(Relaxed)];
        let before = counts();
        let args = [case.args, &["whoami"]].concat();
        let output = run(&device, &args, case.variables, "").await;
        assert!(output.status.success(), "{output:?}");
        let after = counts();
        let went = [0, 1, 2].map(|place| after[place] - before[place]);
        let expected = ["fleet", "local", "instance"].map(|kind| usize::from(kind == case.kind));
        assert_eq!(went, expected, "{:?} {:?}", case.args, case.variables);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_keeps_what_is_selected_and_says_how_to_switch() {
    if in_a_guest() {
        return;
    }
    let (_home, node) = fleet().await;
    let device = away();
    save_current(&device, "@local");
    let (stdout, stderr) = log_in(&node, &device, "tablet", &[]).await;
    let kept = "the current context is still local; `roost context use home` switches to home";
    assert!(stderr.contains(kept), "{stderr}");
    assert!(
        stdout.contains("the context of the fleet is home"),
        "{stdout}"
    );
    assert_eq!(current(&device).as_deref(), Some("@local"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_keeps_another_fleet_selected() {
    if in_a_guest() {
        return;
    }
    let (_home, node) = fleet().await;
    let device = logged_in(&node, "tablet").await;
    // The harness gives every fleet the same identity, so the first one passes for another.
    let context = device.path("config/roost/contexts/home.toml");
    let text = fs::read_to_string(&context).unwrap();
    let id = node.json(&["fleet", "status"]).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let other = roost_types::FleetId::new([7; 16]).to_string();
    assert!(text.contains(&id), "{text}");
    fs::write(&context, text.replace(&id, &other)).unwrap();
    // Nor does the fleet take one key twice.
    fs::remove_dir_all(device.path("config/roost/keys")).unwrap();
    save_current(&device, "home");
    let (_, stderr) = log_in(&node, &device, "second", &["--name", "work"]).await;
    let kept = "the current context is still home; `roost context use work` switches to work";
    assert!(stderr.contains(kept), "{stderr}");
    assert_eq!(current(&device).as_deref(), Some("home"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_login_selects_its_fleet() {
    if has_system_service() || in_a_guest() {
        return;
    }
    let (_home, node) = fleet().await;
    let device = away();
    let (stdout, _) = log_in(&node, &device, "tablet", &[]).await;
    assert!(stdout.contains("the current context is home"), "{stdout}");
    assert_eq!(current(&device).as_deref(), Some("home"));
}

#[tokio::test(flavor = "multi_thread")]
async fn after_logout_nothing_goes_elsewhere_until_something_is_selected() {
    if in_a_guest() {
        return;
    }
    let (_home, node) = fleet().await;
    let device = logged_in(&node, "tablet").await;
    let local = count(&device, "default");
    ok(&device, &["context", "use", "home"]).await;
    let (_, said) = ok(&device, &["logout", "home"]).await;
    assert!(said.contains("`roost context use NAME`"), "{said}");
    let before = node.seen().len();
    for args in [&["vm", "list"][..], &["vm", "start", "web"], &["whoami"]] {
        let error = fails(&device, args, 1).await;
        assert!(error.contains("roost context use"), "{args:?}: {error}");
    }
    assert_eq!((node.seen().len(), local.load(Relaxed)), (before, 0));

    // Not even a new login selects something else.
    let (_, said) = log_in(&node, &device, "second", &["--name", "work"]).await;
    assert!(said.contains("`roost context use work`"), "{said}");
    assert_eq!(current(&device).as_deref(), Some("home"));
    fails(&device, &["whoami"], 1).await;
    ok(&device, &["context", "use", "work"]).await;
    ok(&device, &["whoami"]).await;
    assert_eq!(local.load(Relaxed), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_reads_what_decided_and_which_node_to_start() {
    if in_a_guest() {
        return;
    }
    let device = Node::start(|_| panic!("nothing leads to this instance"));
    let says = async |args: &[&str], variables: &[(&str, &str)]| {
        let output = run(&device, args, variables, "").await;
        [output.stdout, output.stderr].map(|text| String::from_utf8(text).unwrap())
    };
    let [stdout, _] = says(&["context", "use", "local"], &[]).await;
    assert!(stdout.contains("the current context is local"), "{stdout}");
    let decided = |stdout: &str, by: &str| {
        let mut lines = stdout.lines();
        lines.any(|line| line.starts_with("selected by") && line.ends_with(by))
    };
    let [stdout, _] = says(&["context", "show"], &[]).await;
    assert!(decided(&stdout, "saved"), "{stdout}");

    let other = [("ROOST_INSTANCE", "dev")];
    let [stdout, _] = says(&["context", "show"], &other).await;
    assert!(decided(&stdout, "ROOST_INSTANCE"), "{stdout}");
    let [stdout, stderr] = says(&["context", "use", "local"], &other).await;
    assert!(stdout.contains("the saved context is local"), "{stdout}");
    // `roost local start` alone would start the instance of the variable.
    let hint = "`roost local start --instance default`";
    assert!(stderr.contains(hint), "{stderr}");
    let [_, stderr] = says(&["--context", "local", "vm", "list"], &other).await;
    assert!(stderr.contains(hint), "{stderr}");
}

/// shows context.use on any
#[tokio::test(flavor = "multi_thread")]
async fn context_use_switches_between_this_machine_and_a_fleet() {
    if in_a_guest() {
        return;
    }
    let (_home, node) = fleet().await;
    let device = logged_in(&node, "tablet").await;
    let local = count(&device, "default");
    for (name, saved, went) in [
        ("home", "home", (1, 0)),
        ("local", "@local", (0, 1)),
        ("home", "home", (1, 0)),
        ("@local", "@local", (0, 1)),
    ] {
        let (stdout, _) = ok(&device, &["context", "use", name]).await;
        let said = format!("the current context is {}", name.trim_start_matches('@'));
        assert!(stdout.contains(&said), "{stdout}");
        assert_eq!(current(&device).as_deref(), Some(saved));
        let before = (whoami(&node), local.load(Relaxed));
        ok(&device, &["whoami"]).await;
        let after = (whoami(&node), local.load(Relaxed));
        assert_eq!((after.0 - before.0, after.1 - before.1), went, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_fleet_leaves_the_local_node_selected() {
    if in_a_guest() {
        return;
    }
    let node = Home::new(Some("192.0.2.1:7000")).start();
    save_current(&node, "@local");
    let done = node.json(INIT).await;
    assert_eq!(done["current"], false, "{done}");
    assert_eq!(current(&node).as_deref(), Some("@local"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fleet_that_nobody_can_reach_does_not_get_a_name_that_is_still_selected() {
    let node = Home::new(None).start();
    save_current(&node, "home");
    let error = node.fails(INIT, 2).await;
    assert!(error.contains("`roost context use`"), "{error}");
    let claims = |node: &Node| node.seen().iter().any(|seen| seen.op.id == "fleet.claim");
    assert!(!claims(&node));
    assert!(!node.path("config/roost/keys").exists());

    save_current(&node, "@local");
    node.ok(INIT).await;
    assert!(claims(&node));
    assert_eq!(current(&node).as_deref(), Some("@local"));
}

/// Turns the context `home` into one that an older roost could have made.
fn rename(device: &Node, name: &str) {
    let old = device.path("config/roost/contexts/home.toml");
    let text = fs::read_to_string(&old).unwrap();
    let renamed = text.replace("name = \"home\"", &format!("name = \"{name}\""));
    assert_ne!(renamed, text);
    let new = device.path(&format!("config/roost/contexts/{name}.toml"));
    fs::write(new, renamed).unwrap();
    fs::remove_file(old).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fleet_that_is_called_like_this_machine_keeps_its_name() {
    if in_a_guest() {
        return;
    }
    // Without the retired name, `system` would be the service of whoever runs the tests.
    let names: &[&str] = if cfg!(target_os = "macos") || has_system_service() {
        &["local"]
    } else {
        &["local", "system"]
    };
    let (_home, node) = fleet().await;
    for &name in names {
        let device = logged_in(&node, name).await;
        rename(&device, name);
        let local = count(&device, "default");
        let counts = || (whoami(&node), local.load(Relaxed));
        let goes_to_fleet = async |args: &[&str]| {
            let before = counts();
            ok(&device, args).await;
            assert_eq!(counts(), (before.0 + 1, before.1), "{args:?}");
        };
        goes_to_fleet(&["--context", name, "whoami"]).await;
        ok(&device, &["context", "use", name]).await;
        assert_eq!(current(&device).as_deref(), Some(name));
        goes_to_fleet(&["whoami"]).await;
        let list = json_of(&device, &["context", "list"], &[]).await;
        let item = |wanted: &str| {
            let items = list["items"].as_array().unwrap();
            items.iter().find(|item| item["name"] == wanted).cloned()
        };
        let fleet = item(name).unwrap();
        assert_eq!(
            (&fleet["kind"], &fleet["current"]),
            (&json!("fleet"), &json!(true))
        );
        if name == "local" {
            assert_eq!(item("@local").unwrap()["current"], false, "{list}");
        }

        ok(&device, &["logout", name]).await;
        let full = format!("@{name}");
        let before = counts();
        let error = fails(&device, &["--context", name, "whoami"], 1).await;
        assert!(error.contains(&full), "{error}");
        fails(&device, &["whoami"], 1).await;
        assert_eq!(counts(), before);
        if name == "local" {
            ok(&device, &["--context", &full, "whoami"]).await;
            assert_eq!(counts(), (before.0, before.1 + 1));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_fleet_cannot_have_the_name_of_this_machine() {
    if in_a_guest() {
        return;
    }
    let (_home, node) = fleet().await;
    let device = away();
    save_current(&device, "@local");
    let token = invite(&node).await;
    for name in ["local", "system"] {
        let args = ["login", "-", "--device", "tablet", "--name", name];
        let output = run(&device, &args, &[], &token).await;
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(
            stderr.contains("stands for a node on this machine"),
            "{stderr}"
        );
    }
    assert!(!device.path("config/roost/keys").exists());
    assert_eq!(current(&device).as_deref(), Some("@local"));
}
