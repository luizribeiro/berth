//! A first command that finds no node, typed by a person who can answer.

use std::{fs, os::unix::fs::PermissionsExt as _, process::Stdio, time::Duration};

use crate::{
    fleet::{Home, INIT},
    machine::{
        await_run, current, fake_roostd, has_system_service, in_a_guest, runs, save_current,
        waits_for_node,
    },
    replies::everything,
    server::Node,
    terminal::Terminal,
};

const RESTART: &str = "Your local node isn't running. Start it? [Y/n]";
const FIRST: &str = "Start a Roost node on this computer under your account? [Y/n]";
const UP: &str = "user up --instance default --as-before";
const HINT: &str = "`roost local start` starts it";

/// A device that asks nothing of the socket of the tests' usual instance.
fn device() -> Node {
    Node::start(|_| panic!("nothing leads to this instance"))
}

/// A device that has selected its local node, which does not run.
fn owner() -> Node {
    let node = device();
    save_current(&node, "@local");
    node
}

fn terminal(node: &Node, args: &[&str]) -> Terminal {
    Terminal::start_with(node, args, b"", |_| {})
}

fn asked(node: &Node) -> Vec<&'static str> {
    node.seen().iter().map(|seen| seen.op.id).collect()
}

/// Agrees to the question, and lets the default instance answer once roostd runs.
fn agree(node: &Node, terminal: &mut Terminal, question: &str) {
    terminal.expect(question);
    terminal.type_in(b"\n");
    await_run(node);
    node.listen("default", everything);
}

#[tokio::test(flavor = "multi_thread")]
async fn enter_starts_the_selected_node_and_the_command_goes_on() {
    if in_a_guest() {
        return;
    }
    let node = owner();
    fake_roostd(&node, &waits_for_node(&node));
    let mut terminal = terminal(&node, &["vm", "list"]);
    agree(&node, &mut terminal, RESTART);
    assert_eq!(terminal.wait(), Some(0));
    assert_eq!(runs(&node), [UP]);
    assert_eq!(asked(&node), ["vm.list"]);
    assert_eq!(current(&node).as_deref(), Some("@local"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_is_sent_once_after_the_node_starts() {
    if in_a_guest() {
        return;
    }
    let node = owner();
    fake_roostd(&node, &waits_for_node(&node));
    let mut terminal = terminal(&node, &["vm", "start", "web", "--no-wait"]);
    agree(&node, &mut terminal, RESTART);
    assert_eq!(terminal.wait(), Some(0));
    assert_eq!(runs(&node), [UP]);
    let asked = asked(&node);
    let starts = asked.iter().filter(|op| **op == "vm.start");
    assert_eq!(starts.count(), 1, "{asked:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pasted_newline_cannot_answer_for_the_user() {
    if in_a_guest() {
        return;
    }
    // The second is Ctrl-D.
    for answer in [&b"n\n"[..], b"\x04"] {
        let node = owner();
        fake_roostd(&node, "");
        let mut terminal = Terminal::start_with(&node, &["vm", "start", "web"], b"\n", |_| {});
        terminal.expect(RESTART);
        terminal.type_in(answer);
        assert_eq!(terminal.wait(), Some(1), "{answer:?}");
        terminal.expect(HINT);
        assert!(!terminal.shows("api.sock"));
        assert!(runs(&node).is_empty(), "{:?}", runs(&node));
        assert!(asked(&node).is_empty());
        assert_eq!(current(&node).as_deref(), Some("@local"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_does_not_start_is_not_tried_again() {
    if in_a_guest() {
        return;
    }
    let node = owner();
    // It fails although something answers by then, so another try would be seen.
    let fails = format!("{}\necho 'no room' >&2\nexit 1", waits_for_node(&node));
    fake_roostd(&node, &fails);
    let mut terminal = terminal(&node, &["vm", "list"]);
    agree(&node, &mut terminal, RESTART);
    assert_eq!(terminal.wait(), Some(1));
    // roostd has given the reason, and starting it again is no help.
    terminal.expect("no room");
    assert!(!terminal.shows(HINT));
    assert_eq!(runs(&node), [UP]);
    assert!(asked(&node).is_empty(), "{:?}", asked(&node));
    assert_eq!(current(&node).as_deref(), Some("@local"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_command_of_a_new_device_offers_a_node_and_selects_it() {
    if has_system_service() || in_a_guest() {
        return;
    }
    let node = device();
    fake_roostd(&node, &waits_for_node(&node));
    let mut terminal = terminal(&node, &["vm", "list"]);
    agree(&node, &mut terminal, FIRST);
    assert_eq!(terminal.wait(), Some(0));
    assert_eq!(runs(&node), [UP]);
    assert_eq!(asked(&node), ["vm.list"]);
    assert_eq!(current(&node).as_deref(), Some("@local"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_first_node_that_never_listens_is_not_selected() {
    if has_system_service() || in_a_guest() {
        return;
    }
    let node = device();
    fake_roostd(&node, "");
    let mut terminal = terminal(&node, INIT);
    terminal.expect(FIRST);
    terminal.type_in(b"\n");
    assert_eq!(terminal.wait(), Some(1));
    terminal.expect("roost local status");
    assert_eq!(runs(&node), [UP]);
    assert_eq!(current(&node), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_runs_already_is_used_without_starting_anything() {
    // On macOS the default place is that instance, so nothing is missing there.
    if cfg!(target_os = "macos") || has_system_service() || in_a_guest() {
        return;
    }
    let question = "Your local node is running, but not selected. Use it? [Y/n]";
    for (has_roostd, answer, code, saved, sent) in [
        (true, &b"n\n"[..], 1, None, &[][..]),
        (true, b"\n", 0, Some("@local"), &["vm.list"]),
        (false, b"\n", 0, Some("@local"), &["vm.list"]),
    ] {
        let node = device();
        if has_roostd {
            fake_roostd(&node, "");
        }
        node.listen("default", everything);
        let mut terminal = terminal(&node, &["vm", "list"]);
        terminal.expect(question);
        terminal.type_in(answer);
        assert_eq!(terminal.wait(), Some(code));
        assert!(runs(&node).is_empty(), "{:?}", runs(&node));
        assert_eq!(current(&node).as_deref(), saved);
        assert_eq!(asked(&node), sent);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_asked_where_the_offer_does_not_belong() {
    if in_a_guest() {
        return;
    }
    type Setup = fn(&mut std::process::Command);
    let plain: Setup = |_| {};
    let cases: [(&[&str], Setup, i32); 15] = [
        (&["-o", "json", "vm", "list"], plain, 1),
        (
            &["vm", "list"],
            |command| _ = command.stdout(Stdio::null()),
            1,
        ),
        (
            &["vm", "list"],
            |command| _ = command.stdin(Stdio::null()),
            1,
        ),
        (&["--via", "attic", "vm", "list"], plain, 1),
        (&["--relay-only", "vm", "list"], plain, 1),
        (&["--context", "local", "vm", "list"], plain, 1),
        (
            &["vm", "list"],
            |command| _ = command.env("ROOST_CONTEXT", "local"),
            1,
        ),
        (&["--instance", "default", "vm", "list"], plain, 1),
        (
            &["vm", "list"],
            |command| _ = command.env("ROOST_INSTANCE", "default"),
            1,
        ),
        (&["version"], plain, 0),
        (&["context", "list"], plain, 0),
        (&["local", "status"], plain, 0),
        (&["vm", "exec", "web", "ls"], plain, 1),
        (&["vm", "connect", "web", "22"], plain, 1),
        (&["apply", "--file", "-"], plain, 1),
    ];
    for (args, setup, code) in cases {
        let node = owner();
        fake_roostd(&node, "");
        let mut terminal = Terminal::start_with(&node, args, b"", setup);
        if args.contains(&"-") {
            terminal.type_in(b"{\"projects\":{\"lab\":{\"spec\":{\"description\":\"x\"}}}}\n\x04");
        }
        assert_eq!(terminal.wait(), Some(code), "{args:?}");
        assert!(!terminal.shows("[Y/n]"), "{args:?}");
        let runs = runs(&node);
        let started = runs.iter().any(|run| run.starts_with("user up"));
        assert!(!started, "{args:?}: {runs:?}");
        assert!(asked(&node).is_empty(), "{args:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_first_command_for_a_fleet_offers_no_node() {
    if has_system_service() || in_a_guest() {
        return;
    }
    for args in [
        &["--via", "attic", "vm", "list"][..],
        &["--relay-only", "vm", "list"],
    ] {
        let node = device();
        fake_roostd(&node, "");
        let mut terminal = terminal(&node, args);
        assert_eq!(terminal.wait(), Some(1), "{args:?}");
        terminal.expect("no connection is selected");
        assert!(!terminal.shows("[Y/n]"), "{args:?}");
        assert!(runs(&node).is_empty(), "{:?}", runs(&node));
        assert_eq!(current(&node), None);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_offered_without_roostd() {
    if in_a_guest() {
        return;
    }
    let node = owner();
    let mut terminal = terminal(&node, &["vm", "list"]);
    assert_eq!(terminal.wait(), Some(1));
    terminal.expect(HINT);
    assert!(!terminal.shows("[Y/n]"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fleet_that_cannot_be_reached_never_offers_a_node() {
    if in_a_guest() {
        return;
    }
    // Nothing listens on the discard port.
    let node = Home::new(Some("127.0.0.1:9")).start();
    save_current(&node, "@local");
    node.ok(INIT).await;
    save_current(&node, "home");
    fake_roostd(&node, "");
    let before = node.seen().len();
    let mut terminal = terminal(&node, &["vm", "list"]);
    // Giving up on a fleet takes longer than the terminal usually waits.
    assert_eq!(terminal.wait_within(Duration::from_secs(60)), Some(1));
    assert!(!terminal.shows("[Y/n]"));
    assert!(!terminal.shows("roost local start"));
    assert!(runs(&node).is_empty(), "{:?}", runs(&node));
    assert_eq!(node.seen().len(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_socket_that_may_not_be_reached_is_not_offered_to_be_started() {
    if in_a_guest() {
        return;
    }
    let node = owner();
    fake_roostd(&node, "");
    let closed = node.path("run/roost/default");
    fs::create_dir_all(&closed).unwrap();
    let mode = |mode| fs::set_permissions(&closed, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o000);
    if fs::read_dir(&closed).is_ok() {
        eprintln!("skipped: root may search any directory");
        mode(0o700);
        return;
    }
    let mut terminal = terminal(&node, &["vm", "list"]);
    let code = terminal.wait();
    mode(0o700);
    assert_eq!(code, Some(1));
    terminal.expect("api.sock");
    assert!(!terminal.shows("[Y/n]"));
    assert!(!terminal.shows("roost local start"));
    assert!(runs(&node).is_empty(), "{:?}", runs(&node));
}
