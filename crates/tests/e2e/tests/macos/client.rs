use std::{
    io::{Read, Write},
    net::UdpSocket,
    process::Stdio,
    thread,
};

use super::*;

#[track_caller]
pub(super) fn wait_for<T>(observe: impl FnMut() -> Option<T>) -> T {
    wait_until(Instant::now() + Duration::from_secs(35), observe)
}

#[track_caller]
pub(super) fn wait_until<T>(end: Instant, mut observe: impl FnMut() -> Option<T>) -> T {
    loop {
        if let Some(value) = observe() {
            return value;
        }
        assert!(
            Instant::now() < end,
            "timed out waiting for the guest or its supervisor"
        );
        thread::sleep(Duration::from_millis(200));
    }
}

#[track_caller]
pub(super) fn ok(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn read(mut pipe: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes).unwrap();
    bytes
}

#[track_caller]
pub(super) fn run(cmd: &mut Command, input: Option<&str>) -> Output {
    run_with_timeout(cmd, input, Duration::from_secs(75))
}

#[track_caller]
pub(super) fn run_with_timeout(
    cmd: &mut Command,
    input: Option<&str>,
    timeout: Duration,
) -> Output {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    thread::scope(|scope| {
        // A child can fill either pipe before finishing its input.
        scope.spawn(move || {
            if let Some(data) = input {
                let _ = stdin.write_all(data.as_bytes());
            }
        });
        let out = scope.spawn(|| read(stdout));
        let err = scope.spawn(|| read(stderr));
        let end = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= end {
                let _ = child.kill();
                let _ = child.wait();
                panic!("timed out running {:?}", cmd.get_program());
            }
            thread::sleep(Duration::from_millis(10));
        };
        Output {
            status,
            stdout: out.join().unwrap(),
            stderr: err.join().unwrap(),
        }
    })
}

impl Lab {
    pub(super) fn output(&self, args: &[&str], input: Option<&str>) -> Output {
        run(
            self.command(bin("roost"))
                .args(["--timeout", "60s", "-o", "json"])
                .args(args),
            input,
        )
    }

    #[track_caller]
    pub(super) fn cli(&self, args: &[&str]) -> Value {
        self.input(args, "")
    }

    #[track_caller]
    pub(super) fn input(&self, args: &[&str], input: &str) -> Value {
        let text = ok(self.output(args, Some(input)));
        if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap()
        }
    }

    pub(super) fn up(&self, backends: &str) {
        let mut cmd = self.command(bin("roostd"));
        cmd.args(["user", "up"]);
        if !backends.is_empty() {
            cmd.args(["--backend", backends]);
        }
        ok(run(&mut cmd, None));
    }

    pub(super) fn down(&self) {
        ok(run(
            self.command(bin("roostd")).args(["user", "down"]),
            None,
        ));
    }

    pub(super) fn loopback(&self, name: &str) -> u16 {
        fs::create_dir_all(&self.state).unwrap();
        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        fs::write(
            self.state.join("node.toml"),
            format!("name = \"{name}\"\nlisten.iroh = \"127.0.0.1:{port}\"\n"),
        )
        .unwrap();
        port
    }

    pub(super) fn wait_running(
        &self,
        uid: &str,
        reported: &Value,
        previous: Option<&str>,
    ) -> Value {
        started_vm(uid, reported, previous, || self.cli(&["vm", "show", uid]))
    }

    pub(super) fn replay(&self, name: &str, bytes: u32) -> Console {
        Console::replay(self.command(bin("roost")), name, bytes)
    }

    pub(super) fn console(&self, name: &str) -> Console {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let mut console = self.replay(name, 0);
            if console.handshake("printf 'SHELL-%s\\n' READY", "SHELL-READY", until) {
                return console;
            }
            let text = wait_for(|| console.failure());
            assert!(
                text.contains("its proxy does not answer yet") && Instant::now() < until,
                "console: {text}"
            );
            thread::sleep(Duration::from_millis(100));
        }
    }
}

pub(super) fn started_vm(
    uid: &str,
    reported: &Value,
    previous: Option<&str>,
    mut show: impl FnMut() -> Value,
) -> Value {
    let first = incarnation(reported, uid, previous);
    wait_for(|| {
        let current = show();
        let id = incarnation(&current, uid, previous)?;
        if let Some(ref seen) = first {
            assert_eq!(&id, seen);
        }
        Some(current)
    })
}

// launchd can accept a start before the first observation includes an incarnation.
fn incarnation(machine: &Value, uid: &str, previous: Option<&str>) -> Option<String> {
    let status = &machine["status"];
    assert_eq!(machine["metadata"]["id"], uid);
    assert_eq!(status["desiredPower"], "running");
    assert!(status["lock"].is_null());
    if let Some(prior) = previous {
        assert_eq!(status["lastStop"]["incarnation"], prior);
    }
    match status["phase"].as_str().unwrap() {
        "starting" | "unknown" => None,
        "running" => {
            let current = status["incarnation"].as_str()?;
            assert_ne!(Some(current), previous);
            Some(current.to_owned())
        }
        phase => panic!("expected running, got {phase}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(phase: &str, id: Option<&str>) -> Value {
        json!({
            "metadata": {"id": "vm"},
            "status": {"desiredPower": "running", "phase": phase,
                "incarnation": id, "lastStop": {"incarnation": "old"}}
        })
    }

    #[test]
    fn startup_waits_for_a_new_incarnation() {
        for phase in ["starting", "unknown", "running"] {
            assert_eq!(incarnation(&machine(phase, None), "vm", Some("old")), None);
        }
        let running = machine("running", Some("new"));
        assert_eq!(
            incarnation(&running, "vm", Some("old")).as_deref(),
            Some("new")
        );
    }

    #[test]
    fn wrong_guest_failed_start_and_reused_run_are_terminal() {
        for (id, report) in [
            ("other", machine("starting", None)),
            ("vm", machine("stopped", None)),
            ("vm", machine("running", Some("old"))),
        ] {
            assert!(std::panic::catch_unwind(|| incarnation(&report, id, Some("old"))).is_err());
        }
    }

    #[test]
    #[should_panic(expected = "timed out waiting")]
    fn unknown_phase_cannot_extend_the_deadline() {
        wait_until(Instant::now(), || {
            incarnation(&machine("unknown", None), "vm", None)
        });
    }

    #[test]
    #[should_panic(expected = "replacement")]
    fn startup_rejects_a_different_run() {
        started_vm("vm", &machine("running", Some("requested")), None, || {
            machine("running", Some("replacement"))
        });
    }

    #[test]
    fn cli_drains_output_while_feeding_large_input() {
        let data = "x".repeat(2 << 20);
        let output = run(&mut Command::new("cat"), Some(&data));
        assert_eq!(ok(output), data);
    }
}
