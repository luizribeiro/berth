use std::{collections::BTreeMap, sync::atomic::Ordering, time::Duration};

use roost_api::{LeaseRequest, PeerKind, ProblemCode, SettleRequest, Verdict};
use roost_auth::{
    AclSpec, Ceilings, Creator, DelegateSpec, Demand, DenyCode, GUEST_GRANTABLE, LEASE_LIFETIME,
    Lease, PolicyKind, PolicySpec, Principal, Privilege, PrivilegeSet, RoleSpec, Signed,
    Signer as _, Subject, Usage, WorkloadId,
};
use roost_fleet_core::RosterOp;
use roost_service::{Clock as _, GuestRefusals, WorkloadService as _};
use roost_transport::PeerIdentity;
use roost_types::{Bytes64, FleetId, GiB, MiB, Millis, Sha256, VmId};
use roost_vmm_proto::GuestRefusal;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, duplex},
    task::JoinSet,
    time::{sleep, timeout},
};

use crate::{
    children::{Child, Gone},
    guests::reach,
    ledger::{Homes, LeaseRow, Tenure},
    service::{Ready, run_in_background},
    testing::{
        ATTIC, CELLAR, HOME, LONER, Lab, Node, PARENT, admin, ceilings, demand, incarnation, key,
        name, node, sign, user, vm,
    },
};

const MINUTE: Millis = Millis(60_000);

#[test]
fn rows_of_every_version_can_be_read() {
    roost_forms::check_rows!(LeaseRow, Tenure, Homes, Child, Gone, Ready);
}

/// Longer than an open connection may take to notice anything.
const SOON: Duration = Duration::from_secs(5);

/// The guest's end of a connection and roostd's.
async fn connect(node: &Node, of: VmId) -> (DuplexStream, roost_transport::Incoming) {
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

/// Asks for a child of `who` on a node.
async fn ask_lease(node: &Node, who: &WorkloadId, on: u8) -> Result<Signed<Lease>, ProblemCode> {
    let demand = demand(&[on]);
    let lease = node.workload.lease(who, None, &demand).await;
    lease.map_err(|problem| problem.code)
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
            let who = lab.parent().await;
            let lease = ask_lease(&lab.attic, &who, CELLAR).await;
            assert_eq!(lease.unwrap_err(), ProblemCode::Forbidden);
        }
    }

    /// A user with one right on all VMs of the project.
    fn author(lab: &Lab, called: &str, privilege: Privilege) -> Creator {
        let role = RoleSpec {
            privileges: [privilege].into(),
            ..RoleSpec::default()
        };
        let entry = AclSpec {
            path: "/projects/lab".parse().unwrap(),
            subject: Subject::User(name(called)),
            role: name(called),
            propagate: true,
        };
        lab.put(called, &user(false));
        lab.put(called, &PolicySpec::Role(role));
        lab.put(called, &PolicySpec::Acl(entry));
        let roster = lab.roster();
        let user = roster.policy().unique(PolicyKind::User, &name(called));
        Creator::User(user.unwrap())
    }

    #[tokio::test]
    async fn a_guest_reaches_no_further_than_its_grant_and_the_author_of_that() {
        use Privilege::{VmPower, VmRead};
        let lab = Lab::new();
        let who = lab.parent().await;
        let looks = author(&lab, "bob", VmRead);
        let switches = author(&lab, "carol", VmPower);
        let root = Creator::LocalAdmin {
            node: node(ATTIC),
            uid: 0,
        };
        let PolicySpec::Grant { resolved, .. } = lab.grant(ceilings()) else {
            panic!("a grant");
        };
        let alice = resolved.creator;
        let (read, power, both) = (&[VmRead][..], &[VmPower][..], &[VmRead, VmPower][..]);
        for (author, given, [home, attic, cellar]) in [
            (&alice, read, [read; 3]),
            (&alice, power, [power; 3]),
            (&alice, both, [both; 3]),
            (&looks, both, [read; 3]),
            (&switches, both, [power; 3]),
            (&switches, read, [&[]; 3]),
            // Whoever is root on one node is nobody on the others.
            (&root, both, [&[], both, &[]]),
            (&root, power, [&[], power, &[]]),
        ] {
            let mut grant = lab.grant(ceilings());
            let PolicySpec::Grant { spec, resolved } = &mut grant else {
                panic!("a grant");
            };
            spec.privileges = given.iter().copied().collect();
            resolved.creator = author.clone();
            lab.put("agents", &grant);
            let roster = lab.roster();
            let reach = reach(&roster.auth(node(ATTIC), lab.clock.now()), &who);
            let reach: BTreeMap<_, _> = (reach.into_iter())
                .map(|((grant, node), held)| ((grant.name, node), held))
                .collect();
            let expected = [(HOME, home), (ATTIC, attic), (CELLAR, cellar)];
            let expected: BTreeMap<_, PrivilegeSet> = (expected.into_iter())
                .map(|(at, held)| ((name("agents"), node(at)), held.iter().copied().collect()))
                .collect();
            assert_eq!(reach, expected, "{author:?} gives {given:?}");
        }
    }

    #[tokio::test]
    async fn a_grant_that_came_after_the_connection_ends_it_as_well() {
        let lab = Lab::new();
        lab.delete_grant();
        let (_guest, mut incoming) = connect(&lab.attic, vm(PARENT)).await;
        lab.put("agents", &lab.grant(ceilings()));
        assert!(stays(&mut incoming.io).await);
        lab.delete_grant();
        assert!(ends(incoming.io).await);
    }

    #[tokio::test]
    async fn a_grant_that_expires_ends_open_connections() {
        let lab = Lab::new();
        let mut short = lab.grant(ceilings());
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
            &lab.grant(Ceilings {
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
    async fn only_a_temporary_vm_can_delete_itself() {
        let lab = Lab::new();
        let attic = &lab.attic;
        attic.boot(5, true);
        let op = ("self.delete", Privilege::SelfDelete);
        let stays = attic.about_itself(op.0, op.1, &lab.parent().await).await;
        assert_eq!(stays.unwrap_err().code, ProblemCode::Forbidden);

        let who = attic.guest(vm(5)).await;
        let permit = attic.about_itself(op.0, op.1, &who).await.unwrap();
        attic.workload.delete_self(&permit).await.unwrap();
        let deleted = attic.services.deleted.lock().unwrap();
        assert_eq!(deleted[0].vm(), Some(vm(5)));
    }

    #[tokio::test]
    async fn the_quota_is_what_the_home_node_counted() {
        let lab = Lab::new();
        let attic = &lab.attic;
        let ask = async |of| {
            let who = attic.guest(vm(of)).await;
            let permit = attic.about_itself("self.quota", Privilege::SelfRead, &who);
            attic.workload.quota(&permit.await.unwrap()).await
        };
        assert_eq!(ask(LONER).await.unwrap().grants, []);
        // Not an invented number, because only the home node knows.
        assert_eq!(
            ask(PARENT).await.unwrap_err().code,
            ProblemCode::NotImplemented
        );

        lab.move_home(ATTIC);
        let quota = ask(PARENT).await.unwrap();
        assert_eq!(quota.grants[0].grant, name("agents"));
        assert_eq!(quota.grants[0].ceilings, ceilings());
        assert_eq!(ask(LONER).await.unwrap().grants, []);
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

mod leases {
    use super::*;

    #[tokio::test]
    async fn a_child_on_another_node_is_counted_until_it_is_gone() {
        let lab = Lab::new();
        let who = lab.parent().await;
        let demand = demand(&[CELLAR]);
        let lease = lab.attic.workload.lease(&who, None, &demand).await.unwrap();
        let read = lease.verify(&key(HOME).public()).unwrap().into_inner();
        assert_eq!((&read.chain, &read.demand), (&who.chain, &demand));
        assert_eq!(read.project, lab.attic.lab());
        assert_eq!(lab.used(&lab.home).await, 1);

        let record = lab.cellar.commit(&lease);
        lab.attic.workload.settle(record).await.unwrap();
        assert_eq!(lab.used(&lab.home).await, 1);
        lab.cellar.delete(read.child).await;
        assert_eq!(lab.used(&lab.home).await, 0);
    }

    #[tokio::test]
    async fn only_the_home_node_says_what_a_grant_has_given_out() {
        let lab = Lab::new();
        lab.child_on(&lab.cellar).await;
        let (agents, other) = (name("agents"), name("other"));
        let usage = lab.home.workload.usage(&agents).await.unwrap().unwrap();
        let child = demand(&[CELLAR]);
        assert_eq!((usage.vms, usage.memory), (1, child.memory));
        let unused = lab.home.workload.usage(&other).await.unwrap();
        assert_eq!(unused, Some(Usage::default()));
        assert_eq!(lab.attic.workload.usage(&agents).await.unwrap(), None);

        lab.delete_grant();
        lab.put("agents", &lab.grant(ceilings()));
        let next = lab.home.workload.usage(&agents).await.unwrap();
        assert_eq!(next, Some(Usage::default()));
    }

    #[tokio::test]
    async fn a_creation_that_failed_returns_what_it_took() {
        let lab = Lab::new();
        let who = lab.parent().await;
        let lease = ask_lease(&lab.attic, &who, CELLAR).await;
        let child = lease.unwrap().peek_unverified().unwrap().child;
        lab.attic.workload.release(child).await.unwrap();
        assert_eq!(lab.used(&lab.home).await, 0);
    }

    #[tokio::test]
    async fn guests_that_ask_at_the_same_time_share_the_ceiling() {
        for home in [HOME, ATTIC] {
            let lab = Lab::new();
            if home != HOME {
                lab.move_home(home);
                // Whatever the first home node may have given out is over.
                lab.home_takes_over(&lab.attic).await;
            }
            let who = lab.parent().await;
            let mut asks = JoinSet::new();
            for _ in 0..20 {
                let (workload, who) = (lab.attic.workload.clone(), who.clone());
                asks.spawn(async move { workload.lease(&who, None, &demand(&[CELLAR])).await });
            }
            let (leases, refusals): (Vec<_>, Vec<_>) =
                asks.join_all().await.into_iter().partition(Result::is_ok);
            assert_eq!((leases.len(), refusals.len()), (4, 16));
            let forbidden = |refused: Result<_, roost_api::Problem>| {
                refused.unwrap_err().code == ProblemCode::Forbidden
            };
            assert!(refusals.into_iter().all(forbidden));
        }
    }

    #[tokio::test]
    async fn every_ceiling_holds_and_every_refusal_is_audited() {
        type Bend = fn(&mut Demand);
        let bends: [(&str, Bend); 10] = [
            ("vmVcpus", |demand| demand.vcpus = 3),
            ("vmCpuWeight", |demand| demand.cpu_weight = 101),
            ("vmMemory", |demand| demand.memory = MiB(4097)),
            ("vmDisk", |demand| demand.disk = GiB(21)),
            ("maxTtlSeconds", |demand| demand.ttl_seconds = Some(3601)),
            ("persistent", |demand| demand.ttl_seconds = None),
            ("storage", |demand| {
                demand.storage.insert(name("ssd"));
            }),
            ("networks", |demand| {
                demand.networks.insert("lan".parse().unwrap());
            }),
            ("hostForwards", |demand| demand.host_forwards = 2),
            ("images", |demand| {
                demand.images.insert(name("arch"), Sha256::of(b"arch"));
            }),
        ];
        let lab = Lab::new();
        let who = lab.parent().await;
        for (at, (field, bend)) in bends.into_iter().enumerate() {
            let mut demand = demand(&[CELLAR]);
            bend(&mut demand);
            let refused = lab.attic.workload.lease(&who, None, &demand).await;
            assert_eq!(refused.unwrap_err().code, ProblemCode::Forbidden, "{field}");
            let audits = lab.home.services.audits.lock().unwrap();
            assert_eq!(audits.len(), at + 1);
            let record = &audits[at];
            let field = field.to_owned();
            let code = DenyCode::CeilingExceeded { field };
            assert_eq!(record.verdict, Verdict::Deny { code });
            assert_eq!(
                (record.op.as_str(), record.peer),
                ("vm.create", PeerKind::Fleet)
            );
            assert_eq!(record.principal, Some(Principal::Workload(who.clone())));
        }
        assert_eq!(lab.used(&lab.home).await, 0);
    }

    #[tokio::test]
    async fn a_guest_without_a_grant_creates_nothing() {
        let lab = Lab::new();
        let loner = lab.attic.guest(vm(LONER)).await;
        let demand = demand(&[ATTIC]);
        for named in [None, Some(name("agents"))] {
            let lease = lab.attic.workload.lease(&loner, named.as_ref(), &demand);
            assert_eq!(lease.await.unwrap_err().code, ProblemCode::Forbidden);
        }
        lab.delete_grant();
        let who = lab.parent().await;
        let lease = ask_lease(&lab.attic, &who, ATTIC).await;
        assert_eq!(lease.unwrap_err(), ProblemCode::Forbidden);
    }

    #[tokio::test]
    async fn an_answer_that_got_lost_is_asked_for_again() {
        let lab = Lab::new();
        let who = lab.parent().await;
        lab.home.lose_reply.store(true, Ordering::SeqCst);
        let lease = ask_lease(&lab.attic, &who, CELLAR).await;
        lease.unwrap();
        assert_eq!(
            lab.used(&lab.home).await,
            1,
            "the same lease and not a second one"
        );
    }

    #[tokio::test]
    async fn a_child_uses_what_was_passed_on_once_it_has_landed() {
        let lab = Lab::new();
        let who = lab.parent().await;
        let mut passing_on = demand(&[CELLAR]);
        passing_on.delegate = Some(DelegateSpec {
            privileges: GUEST_GRANTABLE.iter().copied().collect(),
            ceilings: Ceilings {
                max_vms: 1,
                max_depth: 1,
                ..ceilings()
            },
        });
        let lease = lab
            .attic
            .workload
            .lease(&who, None, &passing_on)
            .await
            .unwrap();
        let record = lab.cellar.commit(&lease);
        let child = lab.cellar.guest(record.peek_unverified().unwrap().vm).await;

        let ask = async || ask_lease(&lab.cellar, &child, CELLAR).await.map(|_| ());
        assert_eq!(
            ask().await,
            Err(ProblemCode::Forbidden),
            "nobody knows where it is"
        );
        lab.attic.workload.settle(record).await.unwrap();
        assert_eq!(ask().await, Ok(()));
        assert_eq!(ask().await, Err(ProblemCode::Forbidden), "it got one");
        assert_eq!(lab.used(&lab.home).await, 2);

        let (_guest, incoming) = connect(&lab.cellar, child.vm).await;
        lab.delete_grant();
        assert!(ends(incoming.io).await, "the grant of its parent is gone");
    }

    #[tokio::test]
    async fn only_the_vm_that_was_leased_settles_a_lease() {
        let lab = Lab::new();
        let who = lab.parent().await;
        let lease = ask_lease(&lab.attic, &who, CELLAR).await;
        let lease = lease.unwrap();
        let mut record = lab.cellar.commit(&lease).peek_unverified().unwrap();

        // Signed by the node that the lease does not name.
        let elsewhere = lab.home.commit(&lease);
        let refused = lab.attic.workload.settle(elsewhere).await;
        assert_eq!(refused.unwrap_err().code, ProblemCode::Forbidden);
        // Signed while the node was in another fleet.
        let mut foreign = record.clone();
        foreign.fleet = FleetId::new([9; 16]);
        let refused = lab.attic.workload.settle(sign(CELLAR, &foreign)).await;
        assert_eq!(refused.unwrap_err().code, ProblemCode::Forbidden);
        record.chain = who.chain.clone();
        let refused = lab.attic.workload.settle(sign(CELLAR, &record)).await;
        assert_eq!(refused.unwrap_err().code, ProblemCode::Invalid);
        // Without the VM's parent, it would be free of its grant.
        record.chain = roost_auth::OwnerChain::new(who.chain.root.clone(), record.vm, record.node);
        let refused = lab.attic.workload.settle(sign(CELLAR, &record)).await;
        assert_eq!(refused.unwrap_err().code, ProblemCode::Conflict);
        // Signed by somebody else than its node.
        let refused = lab.attic.workload.settle(sign(ATTIC, &record)).await;
        assert_eq!(refused.unwrap_err().code, ProblemCode::Invalid);
    }

    #[tokio::test]
    async fn a_node_cannot_end_what_runs_on_another() {
        let lab = Lab::new();
        let child = lab.child_on(&lab.cellar).await;
        let told = lab.attic.workload.report_gone(&lab.roster(), child).await;
        assert_eq!(told.unwrap_err().code, ProblemCode::Forbidden);
        assert_eq!(lab.used(&lab.home).await, 1);
    }
}

mod recovery {
    use super::*;

    #[tokio::test]
    async fn the_home_node_remembers_after_a_restart() {
        let lab = Lab::new();
        let child = lab.child_on(&lab.cellar).await;
        let who = lab.parent().await;
        for _ in 0..3 {
            let lease = ask_lease(&lab.attic, &who, CELLAR).await;
            lease.unwrap();
        }
        let home = lab.restarted(&lab.home);
        assert_eq!(lab.used(&home).await, 4);
        let fifth = ask_lease(&lab.attic, &who, CELLAR).await;
        assert_eq!(fifth.unwrap_err(), ProblemCode::Forbidden);
        lab.cellar.delete(child).await;
        assert_eq!(lab.used(&home).await, 3);
    }

    #[tokio::test]
    async fn what_the_home_node_missed_is_told_again() {
        let lab = Lab::new();
        let who = lab.parent().await;
        let lease = ask_lease(&lab.attic, &who, CELLAR).await;
        let old = lab.child_on(&lab.cellar).await;
        lab.home.power_off();

        let refused = ask_lease(&lab.attic, &who, CELLAR).await;
        assert_eq!(refused.unwrap_err(), ProblemCode::HomeUnreachable);
        let record = lab.cellar.commit(&lease.unwrap());
        lab.attic.workload.settle(record.clone()).await.unwrap();
        lab.cellar.delete(old).await;
        assert!(lab.attic.workload.catch_up().await.is_err());

        lab.home.listen();
        // Both nodes restarted in the meantime.
        lab.restarted(&lab.attic).workload.catch_up().await.unwrap();
        lab.restarted(&lab.cellar)
            .workload
            .catch_up()
            .await
            .unwrap();
        assert_eq!(lab.used(&lab.home).await, 1);
        let entries = lab.home.workload.ledger.entries().await;
        let vm = record.peek_unverified().unwrap().vm;
        assert_eq!(entries[0].lease.child, vm);
        assert_eq!(entries[0].settled, Some(node(CELLAR)));
    }

    #[tokio::test]
    async fn an_end_that_overtakes_the_landing_waits_for_it() {
        let lab = Lab::new();
        let who = lab.parent().await;
        let lease = ask_lease(&lab.attic, &who, CELLAR).await;
        let record = lab.cellar.commit(&lease.unwrap());
        lab.cellar
            .delete(record.peek_unverified().unwrap().vm)
            .await;
        assert_eq!(lab.used(&lab.home).await, 1);
        lab.attic.workload.settle(record).await.unwrap();
        lab.cellar.workload.catch_up().await.unwrap();
        assert_eq!(lab.used(&lab.home).await, 0);
    }

    #[tokio::test]
    async fn a_lease_that_nobody_settled_ends_only_when_no_node_has_the_child() {
        let lab = Lab::new();
        let who = lab.parent().await;
        let mut leases = Vec::new();
        for _ in 0..2 {
            let lease = ask_lease(&lab.attic, &who, CELLAR).await;
            leases.push(lease.unwrap());
        }
        lab.cellar.commit(&leases[0]);
        let home = &lab.home.workload;
        home.sweep(false).await.unwrap();
        assert_eq!(lab.used(&lab.home).await, 2, "both may still be created");

        lab.skip(LEASE_LIFETIME.saturating_add(MINUTE));
        lab.cellar.power_off();
        home.sweep(false).await.unwrap();
        assert_eq!(lab.used(&lab.home).await, 2, "the node cannot be asked");

        lab.cellar.listen();
        home.sweep(false).await.unwrap();
        let entries = home.ledger.entries().await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].settled, Some(node(CELLAR)));
    }

    #[tokio::test]
    async fn a_child_that_ended_without_a_word_is_found_missing() {
        let lab = Lab::new();
        let gone = lab.child_on(&lab.cellar).await;
        lab.child_on(&lab.cellar).await;
        let local = lab.child_on(&lab.home).await;
        lab.cellar.lose(gone);
        lab.home.lose(local);
        let home = &lab.home.workload;
        home.sweep(false).await.unwrap();
        assert_eq!(
            lab.used(&lab.home).await,
            2,
            "its own VMs cost nothing to check"
        );
        home.sweep(true).await.unwrap();
        assert_eq!(lab.used(&lab.home).await, 1);
    }

    #[tokio::test]
    async fn reports_and_searches_go_on_in_the_background() {
        let lab = Lab::new();
        let who = lab.parent().await;
        let lease = ask_lease(&lab.attic, &who, CELLAR).await;
        let gone = lab.child_on(&lab.cellar).await;
        lab.home.power_off();
        let record = lab.cellar.commit(&lease.unwrap());
        lab.attic.workload.settle(record).await.unwrap();
        lab.home.listen();
        lab.cellar.lose(gone);

        for node in [&lab.home, &lab.attic] {
            run_in_background(&node.workload);
        }
        let caught_up = async {
            loop {
                let entries = lab.home.workload.ledger.entries().await;
                if entries.len() == 1 && entries[0].settled == Some(node(CELLAR)) {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        };
        timeout(SOON, caught_up).await.unwrap();
    }

    #[tokio::test]
    async fn a_child_whose_time_is_over_is_looked_for() {
        let lab = Lab::new();
        let gone = lab.child_on(&lab.cellar).await;
        lab.child_on(&lab.cellar).await;
        lab.cellar.lose(gone);
        lab.skip(LEASE_LIFETIME.saturating_add(Millis(660_000)));
        lab.home.workload.sweep(false).await.unwrap();
        assert_eq!(
            lab.used(&lab.home).await,
            1,
            "the other one is late, but still there"
        );
    }

    #[tokio::test]
    async fn the_children_of_a_removed_node_are_nobodys() {
        let lab = Lab::new();
        lab.child_on(&lab.cellar).await;
        let node = node(CELLAR);
        lab.submit(RosterOp::RemoveNode { node });
        lab.home.workload.sweep(false).await.unwrap();
        assert_eq!(lab.used(&lab.home).await, 0);
    }
}

mod new_home {
    use super::*;

    async fn lease_code(lab: &Lab, grant: Option<&str>) -> Result<(), ProblemCode> {
        let (who, grant) = (lab.parent().await, grant.map(name));
        let demand = demand(&[HOME]);
        let lease = lab.attic.workload.lease(&who, grant.as_ref(), &demand);
        lease.await.map(|_| ()).map_err(|problem| problem.code)
    }

    #[tokio::test]
    async fn learns_of_children_and_waits_for_those_it_cannot_know() {
        let lab = Lab::new();
        let cellar = &lab.cellar;
        cellar.workload.catch_up().await.unwrap();
        lab.child_on(cellar).await;
        lab.move_home(CELLAR);
        assert_eq!(lease_code(&lab, None).await, Err(ProblemCode::Unavailable));
        assert_eq!(lab.used(cellar).await, 0);
        lab.attic.workload.catch_up().await.unwrap();
        assert_eq!(lab.used(cellar).await, 1);

        lab.home_takes_over(cellar).await;
        assert_eq!(lease_code(&lab, None).await, Ok(()));
        assert_eq!(lab.used(cellar).await, 2);
        assert_eq!(lab.used(&lab.restarted(cellar)).await, 2);
    }

    #[tokio::test]
    async fn trusts_a_grant_that_was_written_after_it_took_over() {
        let lab = Lab::new();
        let forever = lab.grant(Ceilings {
            persistent: true,
            ..ceilings()
        });
        lab.put("agents", &forever);
        lab.move_home(CELLAR);
        assert_eq!(lease_code(&lab, None).await, Err(ProblemCode::Unavailable));
        lab.skip(Millis(100 * 24 * 60 * MINUTE.0));
        let agents = Some("agents");
        assert_eq!(
            lease_code(&lab, agents).await,
            Err(ProblemCode::Unavailable)
        );
        lab.put("fresh", &forever);
        assert_eq!(lease_code(&lab, Some("fresh")).await, Ok(()));
        assert_eq!(
            lease_code(&lab, agents).await,
            Err(ProblemCode::Unavailable)
        );
    }

    #[tokio::test]
    async fn believes_only_a_home_node_about_a_lease() {
        let lab = Lab::new();
        let cellar = &lab.cellar;
        cellar.workload.catch_up().await.unwrap();
        let who = lab.parent().await;
        let lease = ask_lease(&lab.attic, &who, CELLAR).await;
        let genuine = lease.unwrap();
        let record = cellar.commit(&genuine);
        lab.move_home(CELLAR);
        let roster = lab.roster();
        let settle = async |lease| {
            let request = SettleRequest {
                record: record.clone(),
                lease,
            };
            let told = cellar.workload.take_settled(&roster, &request).await;
            told.map_err(|problem| problem.code)
        };
        let lease = genuine.peek_unverified().unwrap();
        assert_eq!(settle(None).await, Err(ProblemCode::NotFound));
        let forged = sign(ATTIC, &lease);
        assert_eq!(settle(Some(forged)).await, Err(ProblemCode::Forbidden));
        let foreign = Lease {
            fleet: FleetId::new([9; 16]),
            ..lease.clone()
        };
        assert_eq!(
            settle(Some(sign(HOME, &foreign))).await,
            Err(ProblemCode::Forbidden)
        );
        let other = Lease {
            child: vm(50),
            ..lease.clone()
        };
        assert_eq!(
            settle(Some(sign(HOME, &other))).await,
            Err(ProblemCode::Conflict)
        );
        let later = Lease {
            not_after: lease.not_after.after(Millis(10 * MINUTE.0)),
            ..lease
        };
        assert_eq!(
            settle(Some(sign(HOME, &later))).await,
            Err(ProblemCode::NotFound)
        );
        assert_eq!(settle(Some(genuine)).await, Ok(()));
        assert_eq!(lab.used(cellar).await, 1);
    }

    #[tokio::test]
    async fn allows_for_an_earlier_home_node_whose_clock_was_ahead() {
        let lab = Lab::new();
        let cellar = &lab.cellar;
        cellar.workload.catch_up().await.unwrap();
        let who = lab.parent().await;
        let lease = ask_lease(&lab.attic, &who, CELLAR).await;
        let mut lease = lease.unwrap().peek_unverified().unwrap();
        lease.not_after = lease.not_after.after(Millis(5_000));
        let lease = sign(HOME, &lease);
        let record = cellar.commit(&lease);
        lab.move_home(CELLAR);
        let lease = Some(lease);
        let told = SettleRequest { record, lease };
        let told = cellar.workload.take_settled(&lab.roster(), &told).await;
        told.unwrap();
        assert_eq!(lab.used(cellar).await, 1);
    }

    #[tokio::test]
    async fn does_not_guess_what_a_grant_allowed_before_it_was_edited() {
        let lab = Lab::new();
        let narrowed = Ceilings {
            max_ttl_seconds: 60,
            ..ceilings()
        };
        lab.put("agents", &lab.grant(narrowed));
        lab.move_home(CELLAR);
        lab.home_takes_over(&lab.cellar).await;
        let agents = lease_code(&lab, None).await;
        assert_eq!(agents, Err(ProblemCode::Unavailable));
    }

    #[tokio::test]
    async fn looks_for_children_that_ended_while_another_was_the_home_node() {
        let lab = Lab::new();
        let child = lab.child_on(&lab.cellar).await;
        lab.home.workload.sweep(true).await.unwrap();
        lab.move_home(ATTIC);
        lab.cellar.delete(child).await;
        lab.move_home(HOME);
        assert_eq!(lab.used(&lab.home).await, 1);
        lab.home.workload.sweep(false).await.unwrap();
        assert_eq!(lab.used(&lab.home).await, 0);
    }

    #[tokio::test]
    async fn a_node_that_is_not_the_home_node_answers_nobody() {
        let lab = Lab::new();
        let who = lab.parent().await;
        let body = LeaseRequest {
            request: Bytes64(vec![1; 16]),
            grant: None,
            demand: demand(&[CELLAR]),
        };
        let refused = lab.cellar.workload.answer_lease(&who, body).await;
        let problem = refused.unwrap_err();
        assert_eq!(problem.code, ProblemCode::Misdirected);
        assert_eq!(problem.hint, Some(node(HOME).to_string()));
    }
}
