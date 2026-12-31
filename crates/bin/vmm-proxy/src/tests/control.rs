use std::{os::unix::fs::symlink, time::SystemTime};

use roost_vmm_proto::{
    Ack, CloseReason, ErrorKind, Hint, PortEvent, StopCause, StopMode, ToBackend, VmmCommand,
};
use rustix::fs::{CWD, Mode, mkfifoat};

use super::*;
use crate::hub::last_use;

const POWEROFF: VmmCommand = VmmCommand::Stop(StopMode::Acpi);

async fn exited(events: &mut CtlEvents) -> StopCause {
    event(events, |event| match event {
        CtlEvent::Event(VmmEvent::Exited { cause }) => Some(cause),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn a_vm_comes_up_and_goes_down() {
    local(async {
        let (rig, _proxy) = Rig::started().await;
        let (client, mut events) = rig.connect().await;
        assert_eq!(client.hello().incarnation, rig.incarnation());
        assert_eq!(observed(&mut events).await.run, RunState::Created);
        let up = client.command(VmmCommand::Bringup, COMMAND).await;
        assert_eq!(up, Ok(Ack::BroughtUp));
        state(&mut events, &RunState::Running).await;
        let down = client.command(POWEROFF, COMMAND).await;
        assert_eq!(down, Ok(Ack::Done));
        assert_eq!(exited(&mut events).await, StopCause::GuestPoweroff);

        // Whoever comes later learns it, too.
        drop((client, events));
        let (client, mut events) = rig.connect().await;
        let run = observed(&mut events).await.run;
        let cause = StopCause::GuestPoweroff;
        assert_eq!(run, RunState::Exited { cause });
        let again = client.command(VmmCommand::Pause, COMMAND).await;
        assert!(matches!(
            again.unwrap_err().kind,
            ErrorKind::Conflict { .. }
        ));
    })
    .await;
}

#[tokio::test]
async fn a_killed_vmm_is_noticed_without_anybody_asking() {
    local(async {
        let (mut rig, _proxy) = Rig::started().await;
        let (_client, mut events) = rig.connect().await;
        observed(&mut events).await;
        rig.vmm().kill();
        let cause = StopCause::Killed { signal: 9 };
        assert_eq!(exited(&mut events).await, cause);
    })
    .await;
}

#[tokio::test]
async fn a_lost_control_connection_comes_back() {
    local(async {
        let (mut rig, _proxy) = Rig::started().await;
        let (client, mut events) = rig.connect().await;
        client.command(VmmCommand::Bringup, COMMAND).await.unwrap();
        state(&mut events, &RunState::Running).await;
        rig.vmm()
            .act(|vmm, now| vmm.fault(now, FaultClass::ControlDrop));
        event(&mut events, |event| {
            matches!(event, CtlEvent::Event(VmmEvent::ControlLost { .. })).then_some(())
        })
        .await;
        assert_eq!(observed(&mut events).await.run, RunState::Running);
        assert_eq!(*rig.vmm().dials.borrow(), 2);
        let paused = client.command(VmmCommand::Pause, COMMAND).await;
        assert_eq!(paused, Ok(Ack::Done));
    })
    .await;
}

/// shows net.forward-use on any
#[tokio::test]
async fn clients_hear_that_somebody_uses_a_port() {
    async fn next(events: &mut CtlEvents) -> PortEvent {
        event(events, |event| match event {
            CtlEvent::Event(VmmEvent::Ports(event)) => Some(event),
            _ => None,
        })
        .await
    }
    local(async {
        let (rig, proxy) = Rig::started().await;
        let (client, mut events) = rig.connect().await;
        observed(&mut events).await;
        // As the network of the VM does, which may start later than the proxy.
        let file = rig.paths().vm_port_use(&rig.vm);
        let file = std::fs::File::create_new(file).unwrap();
        let used_at = |time| file.set_modified(time).unwrap();
        assert_eq!(next(&mut events).await, PortEvent::Watched);
        let now = SystemTime::now();
        // The second one is after somebody has set the clock back.
        for time in [now, now - Duration::from_secs(3600)] {
            used_at(time);
            assert_eq!(next(&mut events).await, PortEvent::Used);
        }
        let (second, mut late) = rig.connect_as(ClientRole::Vmctl).await;
        for known in [PortEvent::Watched, PortEvent::UsedBefore] {
            assert_eq!(next(&mut late).await, known);
        }

        // For a new proxy, what is in the file is not news.
        drop((client, events, second, late));
        proxy.stop().await;
        let _proxy = rig.start_proxy().await;
        let (_client, mut events) = rig.connect().await;
        assert_eq!(next(&mut events).await, PortEvent::Watched);
        let quiet = timeout(Duration::from_millis(2500), next(&mut events)).await;
        assert!(quiet.is_err(), "{quiet:?}");
        used_at(now);
        assert_eq!(next(&mut events).await, PortEvent::Used);
    })
    .await;
}

/// The network of the VM cannot note there that somebody uses a port.
#[test]
fn a_link_or_a_fifo_does_not_say_that_somebody_watches_the_ports() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name| directory.path().join(name);
    std::fs::write(path("file"), "").unwrap();
    symlink(path("file"), path("link")).unwrap();
    symlink(path("nothing"), path("dangling")).unwrap();
    mkfifoat(CWD, path("fifo"), Mode::RUSR | Mode::WUSR).unwrap();
    assert!(last_use(&path("file")).is_some());
    for name in ["link", "dangling", "fifo", "nothing"] {
        assert_eq!(last_use(&path(name)), None, "{name}");
    }
}

/// What an earlier proxy saw still explains why the VMM ended.
#[tokio::test]
async fn hints_survive_the_proxy() {
    local(async {
        let (mut rig, proxy) = Rig::started().await;
        let (client, mut events) = rig.connect().await;
        client.command(VmmCommand::Bringup, COMMAND).await.unwrap();
        rig.vmm().guest(GuestAction::Panic);
        event(&mut events, |event| {
            let CtlEvent::Event(VmmEvent::Hint(hint)) = event else {
                return None;
            };
            matches!(hint, Hint::GuestPanicked { .. }).then_some(())
        })
        .await;
        drop((proxy, client, events));

        let _proxy = rig.start_proxy().await;
        let (_client, mut events) = rig.connect().await;
        let info = None;
        let cause = StopCause::GuestPanic { info };
        assert_eq!(observed(&mut events).await.run, RunState::Exited { cause });
    })
    .await;
}

#[tokio::test]
async fn a_client_survives_the_proxy_and_the_vm_does_not_notice() {
    local(async {
        let (mut rig, proxy) = Rig::started().await;
        let (client, mut events) = rig.connect().await;
        client.command(VmmCommand::Bringup, COMMAND).await.unwrap();
        state(&mut events, &RunState::Running).await;
        drop(proxy);
        event(&mut events, |event| {
            matches!(event, CtlEvent::Lost).then_some(())
        })
        .await;
        let _proxy = rig.start_proxy().await;
        event(&mut events, |event| {
            matches!(event, CtlEvent::Back(_)).then_some(())
        })
        .await;
        assert_eq!(observed(&mut events).await.run, RunState::Running);
        assert!(rig.vmm().vmm.borrow().run().is_some());
    })
    .await;
}

#[tokio::test]
async fn the_next_run_of_the_vm_gets_a_new_endpoint() {
    local(async {
        let (mut rig, _proxy) = Rig::started().await;
        let (client, mut events) = rig.connect().await;
        client.command(VmmCommand::Bringup, COMMAND).await.unwrap();
        let first = rig.incarnation();
        rig.vmm().kill();
        exited(&mut events).await;
        rig.start_vmm();
        let hello = event(&mut events, |event| match event {
            CtlEvent::Back(hello) => Some(hello),
            _ => None,
        })
        .await;
        assert_ne!(hello.incarnation, first);
        assert_eq!(hello.incarnation, rig.incarnation());
        assert_eq!(observed(&mut events).await.run, RunState::Created);

        // roost-vmctl comes right after the launcher, when the proxy may not have looked yet, and
        // before the VMM has made its sockets.
        rig.vmm().kill();
        rig.launch();
        let (vmctl, _events) = rig.connect_as(ClientRole::Vmctl).await;
        sleep(Duration::from_millis(100)).await;
        rig.vmm = Some(TestVmm::start(&rig));
        assert_eq!(vmctl.hello().incarnation, rig.incarnation());
        let up = vmctl.command(VmmCommand::Bringup, COMMAND).await;
        assert_eq!(up, Ok(Ack::BroughtUp));
    })
    .await;
}

/// A VM that is always started again may be back before the proxy has looked.
#[tokio::test]
async fn the_end_of_a_run_is_told_before_the_next_one() {
    local(async {
        let (mut rig, _proxy) = Rig::started().await;
        let (_client, mut events) = rig.connect().await;
        observed(&mut events).await;
        rig.vmm.take();
        rig.crash();
        rig.start_vmm();
        let cause = StopCause::VmmCrashed {
            code: None,
            signal: Some(11),
        };
        assert_eq!(exited(&mut events).await, cause);
        event(&mut events, |event| {
            matches!(event, CtlEvent::Back(hello) if hello.incarnation == rig.incarnation())
                .then_some(())
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn the_first_start_is_waited_for() {
    local(async {
        let mut rig = Rig::new();
        let _proxy = rig.start_proxy().await;
        sleep(Duration::from_millis(100)).await;
        rig.launch();
        sleep(Duration::from_millis(100)).await;
        rig.vmm = Some(TestVmm::start(&rig));
        let (vmctl, _events) = rig.connect_as(ClientRole::Vmctl).await;
        let up = vmctl.command(VmmCommand::Bringup, COMMAND).await;
        assert_eq!(up, Ok(Ack::BroughtUp));
    })
    .await;
}

#[tokio::test]
async fn clients_hear_that_a_run_cannot_be_served() {
    local(async {
        let mut rig = Rig::new();
        rig.launch();
        let failed = rig.incarnation();
        let _proxy = rig
            .start_proxy_with(async move |start: StartRecord| {
                anyhow::ensure!(start.incarnation != failed, "no launch file");
                Ok(())
            })
            .await;
        let connect = || CtlClient::connect(rig.host.clone(), rig.vm, ClientRole::Vmctl);
        let error = within(connect()).await.err().unwrap().to_string();
        assert!(error.contains("no launch file"), "{error}");

        rig.start_vmm();
        let (vmctl, _events) = rig.connect_as(ClientRole::Vmctl).await;
        assert_eq!(vmctl.hello().incarnation, rig.incarnation());
    })
    .await;
}

#[tokio::test]
async fn there_is_one_client_of_each_kind() {
    local(async {
        let (rig, _proxy) = Rig::started().await;
        let (controller, _events) = rig.connect().await;
        let (vmctl, _more_events) = rig.connect_as(ClientRole::Vmctl).await;
        let refused = vmctl.command(VmmCommand::Pause, COMMAND).await;
        assert_eq!(refused.unwrap_err().kind, ErrorKind::Refused);
        let up = vmctl.command(VmmCommand::Bringup, COMMAND).await;
        assert_eq!(up, Ok(Ack::BroughtUp));
        let up = controller.command(VmmCommand::Bringup, COMMAND).await;
        assert_eq!(up, Ok(Ack::NoChange));

        let second = CtlClient::connect(rig.host.clone(), rig.vm, ClientRole::Controller).await;
        let reason = second.err().unwrap().to_string();
        assert!(reason.contains("Refused"), "{reason}");
    })
    .await;
}

/// A client that never reads must not fill the proxy's memory, nor keep the others waiting.
#[tokio::test]
async fn a_client_that_does_not_read_is_dropped() {
    local(async {
        let (rig, _proxy) = Rig::started().await;
        let socket = UnixStream::connect(rig.paths().control_socket(&rig.vm))
            .await
            .unwrap();
        let (_reader, mut writer) = roost_host::ctl::split(socket);
        let proto = roost_vmm_proto::PROTO;
        let client = ClientRole::Controller;
        let hello = ToBackend::Hello { proto, client };
        writer.write(&hello).await.unwrap();
        let flood = async {
            for id in 0.. {
                let cmd = ToBackend::Cmd {
                    id: roost_vmm_proto::CmdId(id),
                    vm: rig.vm,
                    timeout: None,
                    cmd: VmmCommand::Unknown,
                };
                if writer.write(&cmd).await.is_err() {
                    return;
                }
            }
        };
        within(flood).await;
        let (client, _events) = rig.connect().await;
        let up = client.command(VmmCommand::Bringup, COMMAND).await;
        assert_eq!(up, Ok(Ack::BroughtUp));
    })
    .await;
}

#[tokio::test]
async fn garbage_from_a_client_or_the_vmm_costs_only_the_connection() {
    local(async {
        let (mut rig, _proxy) = Rig::started().await;
        let (client, mut events) = rig.connect().await;
        observed(&mut events).await;
        let mut stranger = UnixStream::connect(rig.paths().control_socket(&rig.vm))
            .await
            .unwrap();
        stranger.write_all(&[0xff; 100]).await.unwrap();
        // Closed, whatever comes before that.
        let _ = within(stranger.read_to_end(&mut Vec::new())).await;

        // The real sockets are the VMM's, so a hostile one is another VMM.
        let kill = rig.vmm.take().unwrap();
        drop(kill);
        let hostile = listen(&rig, SocketFile::Qmp);
        for _ in 0..2 {
            let mut proxy = within(hostile.accept()).await.unwrap().0;
            let _ = proxy.write_all(&[b'x'; 200 << 10]).await;
            let _ = within(proxy.read_to_end(&mut Vec::new())).await;
        }
        let lost = event(&mut events, |event| match event {
            CtlEvent::Event(VmmEvent::ControlLost { reason }) => Some(reason),
            _ => None,
        })
        .await;
        assert!(matches!(
            lost,
            CloseReason::PeerClosed | CloseReason::Protocol(_) | CloseReason::Io(_)
        ));
        let error = client.command(VmmCommand::Probe, Millis(100)).await;
        assert!(error.is_err());
    })
    .await;
}

/// When systemd stops the proxy right after the VMM, its clients still hear why the VMM ended.
#[tokio::test]
async fn the_last_words_get_out() {
    local(async {
        let (mut rig, proxy) = Rig::started().await;
        let (_client, mut events) = rig.connect().await;
        observed(&mut events).await;
        rig.vmm.take();
        rig.crash();
        proxy.stop().await;
        let cause = StopCause::VmmCrashed {
            code: None,
            signal: Some(11),
        };
        assert_eq!(exited(&mut events).await, cause);
    })
    .await;
}
