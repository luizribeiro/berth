//! `roost vm cp` with a guest whose programs are those of this machine.

use std::{
    collections::BTreeMap,
    fs,
    process::Stdio,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use roost_api::{ProblemCode, StreamChannel};
use roost_types::StreamControl;
use serde_json::Value;
use tokio::{io::AsyncReadExt as _, io::AsyncWriteExt as _, process::Command};

use crate::server::{Answer, Node, Seen, problem, stream};

/// Runs what the client asks the guest to run.
pub fn guest(seen: &Seen) -> Answer {
    let request: Value = serde_json::from_str(seen.query("request").unwrap()).unwrap();
    let argv: Vec<String> = serde_json::from_value(request["argv"].clone()).unwrap();
    let env: BTreeMap<String, String> = serde_json::from_value(request["env"].clone()).unwrap();
    stream(async move |stream| {
        let mut child = Command::new(&argv[0])
            .args(&argv[1..])
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut sender, mut receiver) = stream.split();
        let mut stdin = child.stdin.take().unwrap();
        let input = tokio::spawn(async move {
            while let Ok(Some((channel, data))) = receiver.recv().await {
                if channel == StreamChannel::Control {
                    break;
                }
                let _ = stdin.write_all(&data).await;
            }
        });
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let mut buffer = vec![0; 32 << 10];
        while let Ok(count @ 1..) = stdout.read(&mut buffer).await {
            let data = buffer[..count].to_vec().into();
            if sender.send(StreamChannel::Stdout, data).await.is_err() {
                return;
            }
        }
        let mut said = Vec::new();
        stderr.read_to_end(&mut said).await.unwrap();
        let _ = sender.send(StreamChannel::Stderr, said.into()).await;
        let code = child.wait().await.unwrap().code();
        let ended = StreamControl::Exited { code, signal: None };
        let ended = serde_json::to_vec(&ended).unwrap();
        let _ = sender.send(StreamChannel::Control, ended.into()).await;
        let _ = input.await;
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn files_go_into_a_guest_and_come_back() {
    let node = Node::start(guest);
    let inside = node.path("guest");
    let of_guest = |path: &str| format!("web:{}", inside.join(path).display());
    let here = |path: &str| node.path(path).to_str().unwrap().to_owned();
    fs::create_dir_all(inside.join("srv")).unwrap();
    fs::create_dir_all(node.path("site/img")).unwrap();
    let large = vec![b'x'; 3 << 20];
    node.write("site/index.html", "hello");
    fs::write(node.path("site/img/large"), &large).unwrap();
    let cp = async |from: &str, to: &str| node.ok(&["vm", "cp", from, to]).await;

    cp(&here("site"), &of_guest("srv")).await;
    assert_eq!(fs::read(inside.join("srv/site/img/large")).unwrap(), large);
    cp(&here("site/index.html"), &of_guest("srv/start")).await;
    assert_eq!(fs::read(inside.join("srv/start")).unwrap(), b"hello");

    std::os::unix::fs::symlink("srv/site", inside.join("now")).unwrap();
    cp(&of_guest("now"), &here("back")).await;
    assert_eq!(fs::read(node.path("back/img/large")).unwrap(), large);
    fs::create_dir(node.path("into")).unwrap();
    let (start, now, into) = (of_guest("srv/start"), of_guest("now"), here("into"));
    let output = node.roost(&["vm", "cp", &start, &now, &into]).await;
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("copied 3 files"), "{said}");
    assert_eq!(fs::read(node.path("into/start")).unwrap(), b"hello");
    assert!(node.path("into/now/index.html").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_that_is_not_complete_fails() {
    let node = Node::start(guest);
    let inside = node.path("guest").display().to_string();
    let file = node.write("file", "hello");
    let missing = format!("web:{inside}/missing/file");
    let refused = node.fails(&["vm", "cp", &file, &missing], 1).await;
    assert!(refused.contains("did not take everything"), "{refused}");
    let refused = node.fails(&["vm", "cp", &missing, &file], 4).await;
    assert!(refused.contains("there is no"), "{refused}");
    let refused = node
        .fails(&["vm", "cp", &file, &format!("{missing}/")], 4)
        .await;
    assert!(refused.contains("no directory"), "{refused}");
    let gone = node.path("gone").display().to_string();
    let refused = node.fails(&["vm", "cp", &gone, "web:/tmp"], 1).await;
    assert!(refused.contains("gone"), "{refused}");
    let here = node.path("").display().to_string();
    for args in [
        &[&*file, &*file][..],
        &["web:/tmp/a", "db:/tmp/a"],
        // One would take the place of the other.
        &["web:/tmp/a", "web:/srv/a", &here],
        &[&file, &file, "web:/tmp"],
    ] {
        node.fails(&[&["vm", "cp"], args].concat(), 2).await;
    }
    assert_eq!(fs::read(&file).unwrap(), b"hello");
}

/// A guest that answers whatever it likes: what a path leads to, and then an archive in parts, with
/// its complaints and exit code.
fn scripted(
    full: &'static str,
    parts: Vec<Vec<u8>>,
    said: &'static str,
    code: i32,
) -> impl Fn(&Seen) -> Answer + Send + Sync + 'static {
    move |seen| {
        let request: Value = serde_json::from_str(seen.query("request").unwrap()).unwrap();
        let (parts, said, code) = match request["argv"][0].as_str().unwrap() {
            "readlink" => (vec![format!("{full}\n").into_bytes()], "", 0),
            "tar" => (parts.clone(), said, code),
            program => panic!("the client runs {program}"),
        };
        stream(async move |stream| {
            let (mut sender, mut receiver) = stream.split();
            for part in parts {
                if (sender.send(StreamChannel::Stdout, part.into()).await).is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let _ = sender.send(StreamChannel::Stderr, said.into()).await;
            let ended = StreamControl::Exited {
                code: Some(code),
                signal: None,
            };
            let ended = serde_json::to_vec(&ended).unwrap();
            let _ = sender.send(StreamChannel::Control, ended.into()).await;
            while let Ok(Some(_)) = receiver.recv().await {}
        })
    }
}

fn archive(files: &[(&str, &str)]) -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    for (name, content) in files {
        let mut header = tar::Header::new_gnu();
        if name.ends_with('/') {
            header.set_entry_type(tar::EntryType::Directory);
        }
        header.set_mode(0o755);
        header.set_size(content.len() as u64);
        let added = archive.append_data(&mut header, name, content.as_bytes());
        added.unwrap();
    }
    archive.into_inner().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_does_not_choose_what_its_copy_replaces() {
    let sent = archive(&[(".ssh/", ""), (".ssh/authorized_keys", "of the guest")]);
    let node = Node::start(scripted("/anything/.ssh", vec![sent], "", 0));
    let home = node.path("home");
    let keys = home.join(".ssh/authorized_keys");
    fs::create_dir_all(home.join(".ssh")).unwrap();
    fs::write(&keys, "mine").unwrap();
    let into = home.to_str().unwrap();
    for (asked, name) in [("web:/var/log/", "log"), ("web:logs/", "logs")] {
        node.ok(&["vm", "cp", asked, into]).await;
        let copied = home.join(name).join("authorized_keys");
        assert_eq!(fs::read(copied).unwrap(), b"of the guest");
    }
    let asked = node.seen().len();
    for unnamed in ["web:", "web:.", "web:/srv/app/..", "web:/"] {
        let refused = node.fails(&["vm", "cp", unnamed, into], 2).await;
        assert!(refused.contains("DIRECTORY/NAME"), "{refused}");
    }
    assert_eq!(node.seen().len(), asked, "nothing is asked of the guest");
    let named = home.join("everything").display().to_string();
    node.ok(&["vm", "cp", "web:.", &named]).await;
    std::os::unix::fs::symlink(".ssh", home.join("redirect")).unwrap();
    let refused = node.fails(&["vm", "cp", "web:redirect", into], 1).await;
    assert!(refused.contains("is a link"), "{refused}");
    assert_eq!(fs::read(&keys).unwrap(), b"mine");
    let _socket = std::os::unix::net::UnixDatagram::bind(home.join("socket")).unwrap();
    let refused = node.fails(&["vm", "cp", "web:socket", into], 1).await;
    assert!(refused.contains("no ordinary file"), "{refused}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_ends_when_tar_does() {
    let sent = archive(&[("notes", "all of it")]);
    let cp = async |parts: Vec<Vec<u8>>, said, code| {
        let node = Node::start(scripted("/srv/notes", parts, said, code));
        let notes = node.write("notes", "mine");
        let output = node.roost(&["vm", "cp", "web:/srv/notes", &notes]).await;
        let said = String::from_utf8(output.stderr).unwrap();
        (output.status.code(), said, fs::read(&notes).unwrap())
    };
    // GNU tar writes 10 KiB at a time, and what fills them can come later than the end.
    let (code, said, notes) = cp(vec![sent.clone(), vec![0; 8 << 10]], "", 0).await;
    assert_eq!((code, &*notes), (Some(0), &b"all of it"[..]), "{said}");

    let changed = "tar: notes: file changed as we read it\n";
    let (code, said, notes) = cp(vec![sent.clone()], changed, 1).await;
    assert_eq!((code, &*notes), (Some(0), &b"all of it"[..]), "{said}");
    assert!(said.contains("file changed as we read it"), "{said}");
    let missing = "tar: more: Cannot open: Permission denied\n";
    let (code, said, _) = cp(vec![sent.clone()], missing, 1).await;
    assert_eq!(code, Some(1));
    assert!(said.contains("Permission denied"), "{said}");

    let (code, said, notes) = cp(vec![sent[..515].to_vec()], "", 0).await;
    assert_eq!((code, &*notes), (Some(1), &b"mine"[..]), "{said}");
}

/// On other systems, the programs of this machine are not those that guests have.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_leaves_the_directories_of_a_guest_as_they_are() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
    let node = Node::start(guest);
    let guest = node.path("guest");
    let mode = |path: &str, mode| {
        fs::set_permissions(node.path(path), fs::Permissions::from_mode(mode)).unwrap();
    };
    fs::create_dir_all(guest.join("usr/bin")).unwrap();
    fs::create_dir(guest.join("tmp")).unwrap();
    symlink("usr/bin", guest.join("bin")).unwrap();
    symlink("/not/mounted", guest.join("data")).unwrap();
    fs::write(guest.join("etc"), "a file").unwrap();
    for name in ["bin", "tmp", "etc", "data", "keys"] {
        fs::create_dir_all(node.path("new").join(name)).unwrap();
        fs::write(node.path("new").join(name).join("tool"), "new").unwrap();
    }
    mode("guest/tmp", 0o1777);
    mode("new/tmp", 0o700);
    mode("new/keys", 0o700);
    let root = format!("web:{}", guest.display());
    let cp = async |name: &str| {
        let from = node.path("new").join(name).display().to_string();
        node.roost(&["vm", "cp", &from, &root]).await
    };
    for name in ["bin", "tmp", "keys"] {
        let output = cp(name).await;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(fs::read(guest.join(name).join("tool")).unwrap(), b"new");
    }
    assert!(guest.join("bin").is_symlink());
    let mode = |name| guest.join(name).metadata().unwrap().mode() & 0o7777;
    assert_eq!((mode("tmp"), mode("keys")), (0o1777, 0o700));

    for name in ["etc", "data"] {
        let output = cp(name).await;
        assert_eq!(output.status.code(), Some(1));
        let said = String::from_utf8(output.stderr).unwrap();
        assert!(said.contains("is no directory"), "{said}");
    }
    assert_eq!(fs::read(guest.join("etc")).unwrap(), b"a file");
    assert!(guest.join("data").is_symlink());

    fs::create_dir_all(node.path("new/tmp/conf.d")).unwrap();
    let existing = guest.join("tmp/conf.d");
    fs::write(&existing, "local settings").unwrap();
    let output = cp("tmp").await;
    assert_eq!(output.status.code(), Some(1));
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(
        said.contains("tmp/conf.d") && said.contains("is no directory"),
        "{said}"
    );
    assert_eq!(fs::read(&existing).unwrap(), b"local settings");
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_copies_what_he_cannot_read_hears_why() {
    use std::os::unix::fs::PermissionsExt as _;
    let node = Node::start(guest);
    let closed = node.path("closed");
    fs::create_dir(&closed).unwrap();
    fs::write(closed.join("file"), "x").unwrap();
    let file = format!("web:{}/file", closed.display());
    for (mode, why) in [(0o000, "Permission denied"), (0o700, "")] {
        fs::set_permissions(&closed, fs::Permissions::from_mode(mode)).unwrap();
        let args = ["vm", "cp", &file, &node.path("copy").display().to_string()];
        if why.is_empty() {
            node.ok(&args).await;
        } else {
            let refused = node.fails(&args, 1).await;
            assert!(refused.contains(why), "{refused}");
        }
    }
    let missing = format!("web:{}/missing", closed.display());
    let refused = node.fails(&["vm", "cp", &missing, "."], 4).await;
    assert!(refused.contains("there is no"), "{refused}");
    if cfg!(target_os = "linux") {
        let refused = node.fails(&["vm", "cp", "web:/proc/cpuinfo", "."], 2).await;
        assert!(refused.contains("roost vm exec web -- cat"), "{refused}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_waits_for_a_guest_that_is_starting() {
    let tried = AtomicUsize::new(0);
    let node = Node::start(move |seen| match tried.fetch_add(1, Ordering::SeqCst) {
        0 => problem(ProblemCode::GuestStarting),
        _ => guest(seen),
    });
    let file = node.write("file", "hello");
    let copy = node.path("copy");
    let to = format!("web:{}", copy.display());
    node.ok(&["vm", "cp", &file, &to]).await;
    assert_eq!(fs::read(copy).unwrap(), b"hello");

    let node = Node::start(|_| problem(ProblemCode::GuestStarting));
    let args = ["vm", "cp", "--no-wait", "web:/etc/hosts", "."];
    node.fails(&args, 1).await;
    assert_eq!(node.seen().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_copies_without_an_agent_hears_of_scp() {
    let node = Node::start(|_| problem(ProblemCode::AgentUnavailable));
    let refused = node.fails(&["vm", "cp", "web:/etc/hosts", "."], 1).await;
    assert!(refused.contains("scp -o ProxyCommand="), "{refused}");
    let node = Node::start(|_| problem(ProblemCode::GuestNotFound));
    let refused = node.fails(&["vm", "cp", "web:/etc/hosts", "."], 127).await;
    assert!(refused.contains("cannot run `readlink`,"), "{refused}");
    let args = ["vm", "cp", "--user", "eva", "web:/etc/hosts", "."];
    let refused = node.fails(&args, 127).await;
    assert!(
        refused.contains("cannot run `readlink` as eva"),
        "{refused}"
    );
}
