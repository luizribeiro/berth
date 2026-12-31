//! An agent is as old as the image of its guest, or older than the host by years. What either says
//! has to keep every part that the other knew, in the same place.
#![allow(clippy::unwrap_used)]

use roost_agent_proto::{
    AgentError, AgentErrorCode, ApiKey, FromAgent, PROTO, StreamAnswer, StreamOpen, ToAgent,
};
use roost_forms::{Sample, again, forms};
use roost_types::{
    AgentHello, Arch, ExecRequest, GuestActivity, GuestMetadata, GuestReport, Incarnation, Mac,
    MiB, NicReport, PtySize, StreamControl, UnixMillis, VmId,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;

const NOW: UnixMillis = UnixMillis(1_798_160_400_000);

fn check<M: Serialize + DeserializeOwned>(name: &str, messages: &[M]) {
    let samples: Vec<_> = (messages.iter())
        .map(|message| {
            let value = serde_json::to_value(message).unwrap();
            let title = value["t"].as_str().unwrap_or("message").to_owned();
            Sample::new(title, value)
        })
        .collect();
    forms!(name).check(&samples, again::<M>);
}

#[test]
fn what_the_host_asks() {
    let messages = [
        ToAgent::Hello {
            proto: PROTO,
            incarnation: Incarnation::new(NOW, [2; 10]),
            api_key: ApiKey::new([7; ApiKey::LEN]),
        },
        ToAgent::Shutdown { reboot: true },
        ToAgent::ShutdownIfUnused,
        ToAgent::Report,
        ToAgent::Processes,
        ToAgent::Metadata(GuestMetadata {
            vm: VmId::new(NOW, [1; 10]),
            name: "web".parse().unwrap(),
            hostname: Some("web.example.org".into()),
            ssh_authorized_keys: vec!["ssh-ed25519 AAAA".into()],
            user: Some("deploy".parse().unwrap()),
        }),
    ];
    check("to-agent", &messages);
}

#[test]
fn what_the_agent_answers() {
    let hello = AgentHello {
        proto: PROTO,
        version: "0.1.0".into(),
        boot_id: "b".into(),
    };
    let report = GuestReport {
        agent: hello.clone(),
        arch: Arch::X86_64,
        kernel: "6.18".into(),
        hostname: "web".into(),
        machine_id: "m".into(),
        uptime_ms: 12,
        cpus: 2,
        memory: MiB(2048),
        nics: vec![NicReport {
            name: "eth0".into(),
            mac: Mac::new([2, 0, 0, 0, 0, 1]),
            addresses: vec!["10.0.2.15/24".into()],
        }],
        disk_serials: vec!["root".into()],
        smbios_uuid: Some("0190f5fe-7c00-7a00-8000-0123456789ab".into()),
        login: Some("debian".parse().unwrap()),
        activity: Some(GuestActivity {
            logged_in: true,
            inhibited: false,
        }),
    };
    let codes = [
        AgentErrorCode::Unsupported,
        AgentErrorCode::Invalid,
        AgentErrorCode::NotFound,
        AgentErrorCode::PermissionDenied,
        AgentErrorCode::ConnectionRefused,
        AgentErrorCode::Refused,
        AgentErrorCode::Failed,
    ];
    let error = |code| AgentError {
        code,
        message: "no".into(),
    };
    let mut messages = vec![
        FromAgent::Hello(hello),
        FromAgent::Ready,
        FromAgent::Done,
        FromAgent::Report(Box::new(report)),
        FromAgent::Processes(roost_types::ProcessSnapshot {
            boot_id: "boot".into(),
            uptime_ms: 5200,
            truncated: false,
            processes: vec![roost_types::GuestProcess {
                pid: 2,
                ppid: 1,
                uid: 0,
                name: "init".into(),
                start_ticks: 10,
                cpu_usec: 2000,
                rss_bytes: 4096,
            }],
        }),
    ];
    messages.extend(codes.map(|code| FromAgent::Error(error(code))));
    check("from-agent", &messages);
    let answers = [
        StreamAnswer::Open,
        StreamAnswer::Error(error(AgentErrorCode::NotFound)),
    ];
    check("stream-answer", &answers);
}

/// A VM is stopped if nobody uses it, so an agent that knows nothing about that must not look like one
/// that has seen nobody.
#[test]
fn an_older_agent_cannot_tell_whether_somebody_uses_the_guest() {
    let report = json!({
        "agent": { "proto": PROTO, "version": "0.1.0", "boot_id": "b" }, "arch": "x86_64",
        "kernel": "6.18", "hostname": "web", "machine_id": "m", "uptime_ms": 12, "cpus": 2,
        "memory": 2048, "nics": [], "disk_serials": [], "smbios_uuid": null,
    });
    let answer = json!({ "t": "report", "c": report });
    let FromAgent::Report(report) = serde_json::from_value(answer).unwrap() else {
        panic!("not a report");
    };
    assert_eq!(report.activity, None);
}

#[test]
fn what_goes_through_a_stream() {
    let size = PtySize { cols: 80, rows: 24 };
    let exec = ExecRequest {
        argv: vec!["true".into()],
        env: [("A".into(), "b".into())].into(),
        cwd: Some("/".into()),
        user: Some("root".into()),
        pty: Some(size),
    };
    check(
        "stream-open",
        &[StreamOpen::Exec(exec), StreamOpen::Connect { port: 22 }],
    );
    let exited = |code, signal| StreamControl::Exited { code, signal };
    let controls = [
        StreamControl::Started { pid: 7 },
        StreamControl::Resize(size),
        StreamControl::Signal(15),
        StreamControl::StdinEof,
        exited(Some(1), None),
        exited(None, Some(9)),
    ];
    check("stream-control", &controls);
}
