use std::{sync::atomic::Ordering, time::Duration};

use berth_api::{PeerKind, ProblemCode, Verdict};
use berth_auth::{Ceilings, PolicySpec, Principal, Privilege, VmClassTag};
use berth_service::{Clock as _, GuestRefusals, WorkloadService as _};
use berth_transport::PeerIdentity;
use berth_types::{Millis, VmId};
use berth_vmm_proto::GuestRefusal;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, duplex},
    time::timeout,
};

use crate::testing::{
    ATTIC, LONER, Lab, Node, PARENT, admin, ceilings, grant, incarnation, name, node, user, vm,
};

const MINUTE: Millis = Millis(60_000);

/// Longer than an open connection may take to notice anything.
const SOON: Duration = Duration::from_secs(5);

/// The guest's end of a connection and berthd's.
async fn connect(node: &Node, of: VmId) -> (DuplexStream, berth_transport::Incoming) {
    let (guest, proxy) = duplex(1024);
    let workload = node.workload.clone();
    tokio::spawn(async move {
        let run = incarnation(1);
        workload.attach(of, run, Box::new(proxy)).await;
    });
    (guest, node.next_guest().await)
}

async fn ends(mut io: impl AsyncRead + Unpin) -> bool {
    timeout(SOON, io.read_u8())
        .await
        .is_ok_and(|read| read.is_err())
}

async fn stays(mut io: impl AsyncRead + Unpin) -> bool {
    let twice_checked = Duration::from_millis(2_500);
    timeout(twice_checked, io.read_u8()).await.is_err()
}

mod identity {
    use super::*;

    #[tokio::test]
    async fn a_guest_is_known_by_the_socket_that_it_speaks_on() {
        let lab = Lab::new();
        let (mut guest, mut incoming) = connect(&lab.attic, vm(PARENT)).await;
        let peer = PeerIdentity::Guest {
            vm: vm(PARENT),
            incarnation: incarnation(1),
        };
        assert_eq!(incoming.peer, peer);
        guest.write_all(b"hello").await.unwrap();
        let mut read = [0; 5];
        incoming.io.read_exact(&mut read).await.unwrap();
        assert_eq!(&read, b"hello");

        let who = lab.parent().await;
        assert_eq!((who.vm, who.node), (vm(PARENT), node(ATTIC)));
        assert!(who.is_consistent());
    }

    #[tokio::test]
    async fn an_earlier_run_of_a_vm_is_nobody() {
        let lab = Lab::new();
        let attic = &lab.attic;
        attic.run(vm(PARENT), Some(incarnation(2))).await;
        for (of, run) in [(PARENT, 1), (PARENT, 3), (77, 1)] {
            let stranger = attic.workload.identity(vm(of), incarnation(run)).await;
            assert_eq!(stranger.unwrap_err().code, ProblemCode::Unauthenticated);
            let (guest, proxy) = duplex(1024);
            let attach = attic
                .workload
                .attach(vm(of), incarnation(run), Box::new(proxy));
            timeout(SOON, attach).await.unwrap();
            assert!(ends(guest).await);
        }
        attic.run(vm(PARENT), None).await;
        let stopped = attic.workload.identity(vm(PARENT), incarnation(2)).await;
        assert_eq!(stopped.unwrap_err().code, ProblemCode::Unauthenticated);
    }

    #[tokio::test]
    async fn a_stop_or_a_restart_ends_open_connections() {
        for next in [None, Some(incarnation(2))] {
            let lab = Lab::new();
            let (guest, incoming) = connect(&lab.attic, vm(PARENT)).await;
            let (_other_guest, other) = connect(&lab.attic, vm(LONER)).await;
            lab.attic.run(vm(PARENT), next).await;
            assert!(ends(incoming.io).await);
            assert!(ends(guest).await);
            assert!(stays(other.io).await, "another VM is not affected");
        }
    }

    #[tokio::test]
    async fn a_restart_that_nobody_announced_is_noticed_as_well() {
        let lab = Lab::new();
        let (_guest, incoming) = connect(&lab.attic, vm(PARENT)).await;
        lab.attic.run_quietly(vm(PARENT), Some(incarnation(2)));
        assert!(ends(incoming.io).await);
    }

    #[tokio::test]
    async fn a_guest_that_floods_is_turned_away_and_audited() {
        let lab = Lab::new();
        let attic = &lab.attic;
        // Kept, so that these connections stay open.
        let mut open = Vec::new();
        for _ in 0..32 {
            open.push(connect(attic, vm(LONER)).await);
        }
        for _ in 0..300 {
            let (guest, proxy) = duplex(16);
            let attach = (attic.workload).attach(vm(LONER), incarnation(1), Box::new(proxy));
            timeout(SOON, attach).await.unwrap();
            assert!(ends(guest).await);
        }
        let audits = std::mem::take(&mut *attic.services.audits.lock().unwrap());
        assert_eq!(audits.len(), 300);
        for reason in ["too_many_connections", "over_budget"] {
            let reason = reason.to_owned();
            let verdict = Verdict::Refused { reason };
            assert!(audits.iter().any(|record| record.verdict == verdict));
        }
        for record in audits {
            let Some(Principal::Workload(who)) = record.principal else {
                panic!("the guest is known");
            };
            assert_eq!((who.vm, record.op.as_str()), (vm(LONER), "connect"));
        }
        connect(attic, vm(PARENT)).await;
    }

    #[tokio::test]
    async fn many_connections_cost_no_more_to_check_than_one() {
        let lab = Lab::new();
        let mut open = Vec::new();
        for _ in 0..20 {
            open.push(connect(&lab.attic, vm(PARENT)).await);
        }
        let lookups = &lab.attic.services.lookups;
        lookups.store(0, Ordering::SeqCst);
        let (_guest, last) = open.pop().unwrap();
        assert!(stays(last.io).await);
        let checks = lookups.load(Ordering::SeqCst);
        assert!((1..=4).contains(&checks), "{checks} checks in 2.5 seconds");
    }

    #[tokio::test]
    async fn what_a_proxy_turned_away_is_in_the_audit_log() {
        let lab = Lab::new();
        let refusals = GuestRefusals {
            vm: vm(PARENT),
            reason: GuestRefusal::TooLarge,
            method: "GET\n\u{1b}[31m".repeat(100),
            path_prefix: "/v1/vms?token=secret".to_owned(),
            count: 7,
        };
        lab.attic.workload.refused(refusals).await.unwrap();
        let audits = lab.attic.services.audits.lock().unwrap();
        let [record] = &audits[..] else {
            panic!("one record");
        };
        assert_eq!((record.peer, record.count), (PeerKind::Guest, 7));
        let reason = "too_large".to_owned();
        assert_eq!(record.verdict, Verdict::Refused { reason });
        let Some(Principal::Workload(who)) = &record.principal else {
            panic!("the guest is known");
        };
        assert_eq!(who.vm, vm(PARENT));
        assert!(record.op.len() < 200 && !record.op.contains(char::is_control));
        assert!(!record.op.contains("secret"));
    }
}

mod access {
    use super::*;

    #[tokio::test]
    async fn losing_the_grant_ends_open_connections() {
        let lab = Lab::new();
        let (_guest, incoming) = connect(&lab.attic, vm(PARENT)).await;
        let (_other_guest, other) = connect(&lab.attic, vm(LONER)).await;
        lab.delete_grant();
        assert!(ends(incoming.io).await);
        assert!(stays(other.io).await, "it had no grant to lose");
    }

    #[tokio::test]
    async fn a_grant_is_worth_what_its_author_may_do() {
        let lost: [fn(&Lab); 2] = [
            |lab| lab.put("alice", &user(true)),
            |lab| {
                lab.put("bob", &user(false));
                lab.put("admins", &admin("bob"));
            },
        ];
        for lose in lost {
            let lab = Lab::new();
            let (_guest, incoming) = connect(&lab.attic, vm(PARENT)).await;
            lose(&lab);
            assert!(ends(incoming.io).await);
        }
    }

    #[tokio::test]
    async fn a_grant_that_came_after_the_connection_ends_it_as_well() {
        let lab = Lab::new();
        lab.delete_grant();
        let (_guest, mut incoming) = connect(&lab.attic, vm(PARENT)).await;
        lab.put("agents", &grant(ceilings()));
        assert!(stays(&mut incoming.io).await);
        lab.delete_grant();
        assert!(ends(incoming.io).await);
    }

    #[tokio::test]
    async fn a_grant_that_expires_ends_open_connections() {
        let lab = Lab::new();
        let mut short = grant(ceilings());
        let PolicySpec::Grant { spec, .. } = &mut short else {
            panic!("a grant");
        };
        spec.expires_at = Some(lab.clock.now().after(MINUTE));
        lab.put("agents", &short);
        let (_guest, incoming) = connect(&lab.attic, vm(PARENT)).await;
        lab.skip(MINUTE);
        assert!(ends(incoming.io).await);
    }

    #[tokio::test]
    async fn a_change_that_takes_nothing_away_leaves_connections_open() {
        let lab = Lab::new();
        let (_guest, incoming) = connect(&lab.attic, vm(PARENT)).await;
        lab.put("bob", &user(false));
        lab.put(
            "agents",
            &grant(Ceilings {
                max_vms: 9,
                ..ceilings()
            }),
        );
        assert!(stays(incoming.io).await);
    }
}

mod itself {
    use super::*;

    #[tokio::test]
    async fn a_guest_can_ask_about_itself() {
        let lab = Lab::new();
        let (attic, who) = (&lab.attic, lab.parent().await);
        let read = Privilege::SelfRead;
        let permit = attic.about_itself("self.get", read, &who).await.unwrap();
        let info = attic.workload.self_info(&permit).await.unwrap();
        assert_eq!((&info.identity, info.name), (&who, name("worker")));
        assert!(info.expires_at.is_some());

        let other = attic.workload.metadata(&permit).await.unwrap_err();
        assert_eq!(
            other.code,
            ProblemCode::Forbidden,
            "a permit is for one operation"
        );

        let permit = attic.about_itself("self.metadata", read, &who).await;
        let metadata = attic.workload.metadata(&permit.unwrap()).await.unwrap();
        assert_eq!(metadata.id, vm(PARENT));
        assert_eq!(metadata.hostname.as_deref(), Some("worker.lab"));
        assert_eq!(metadata.ssh_authorized_keys, ["ssh-ed25519 AAAA"]);
    }

    #[tokio::test]
    async fn each_run_reports_that_it_is_ready_once() {
        let lab = Lab::new();
        let attic = &lab.attic;
        let mut events = attic.store.watch();
        let mut said = async || {
            let who = lab.parent().await;
            let permit = attic.about_itself("self.ready", Privilege::SelfWrite, &who);
            attic.workload.ready(&permit.await.unwrap()).await.unwrap();
            std::iter::from_fn(|| events.try_recv().ok()).count()
        };
        assert_eq!(said().await, 1);
        assert_eq!(said().await, 0);
        attic.run_quietly(vm(PARENT), Some(incarnation(2)));
        assert_eq!(said().await, 1);
    }

    #[tokio::test]
    async fn only_a_sandbox_can_delete_itself() {
        let lab = Lab::new();
        let attic = &lab.attic;
        attic.boot(5, VmClassTag::Sandbox);
        let op = ("self.delete", Privilege::SelfDelete);
        let pet = attic.about_itself(op.0, op.1, &lab.parent().await).await;
        assert_eq!(pet.unwrap_err().code, ProblemCode::Forbidden);

        let who = attic.guest(vm(5)).await;
        let permit = attic.about_itself(op.0, op.1, &who).await.unwrap();
        attic.workload.delete_self(&permit).await.unwrap();
        let deleted = attic.services.deleted.lock().unwrap();
        assert_eq!(deleted[0].vm(), Some(vm(5)));
    }

    #[tokio::test]
    async fn without_a_grant_there_is_no_quota() {
        let lab = Lab::new();
        let attic = &lab.attic;
        let ask = async |of| {
            let who = attic.guest(vm(of)).await;
            let permit = attic.about_itself("self.quota", Privilege::SelfRead, &who);
            attic.workload.quota(&permit.await.unwrap()).await
        };
        assert_eq!(ask(LONER).await.unwrap().grants, []);
        assert_eq!(
            ask(PARENT).await.unwrap_err().code,
            ProblemCode::NotImplemented
        );
    }

    #[tokio::test]
    async fn a_node_may_say_twice_that_a_vm_is_gone() {
        let lab = Lab::new();
        let attic = &lab.attic;
        for _ in 0..2 {
            attic.workload.release(vm(PARENT)).await.unwrap();
        }
    }
}
