//! What a transport and a relay learn from a roster.
#![allow(clippy::unwrap_used)]

mod fleet;

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
};

use berth_api::{RelayLimits, RelayServerSpec, RelayTls};
use berth_fleet_core::{Admitted, HelloAudience, Removed};
use berth_transport::{
    HelloSource as _, PeerAdmission as _, RelayConfig, RelayFilesError, RosterSnapshot, Visit,
    refusals_log, write_relay_files,
};
use berth_types::Millis;
use fleet::{Fleet, HOUR, device, node, now};

const HOME: u8 = 1;
const LAPTOP: u8 = 20;
const ENDPOINT: [u8; 32] = [77; 32];

fn fleet() -> Fleet {
    let fleet = Fleet::new(HOME, [HOME; 32]);
    fleet.add_device(LAPTOP);
    fleet
}

fn server() -> RelayServerSpec {
    RelayServerSpec {
        bind: "127.0.0.1:3340".parse().unwrap(),
        url: "https://relay.example".into(),
        tls: RelayTls::Files {
            cert: "/tls/cert.pem".into(),
            key: "/tls/key.pem".into(),
        },
        limits: RelayLimits::default(),
    }
}

#[test]
fn a_roster_admits_nodes_by_key_and_others_by_hello() {
    let fleet = fleet();
    let admission = fleet.admission();
    let home = admission.node(&[HOME; 32]).unwrap();
    assert_eq!(home, Admitted::Node(node(HOME)));
    assert_eq!(admission.node(&ENDPOINT), None);

    let audience = HelloAudience::Node(node(HOME));
    let hello = fleet
        .device(LAPTOP)
        .hello(&ENDPOINT, audience.clone())
        .unwrap();
    let laptop = admission.hello(&hello, &ENDPOINT, &audience).unwrap();
    assert_eq!(laptop, Admitted::Signer(device(LAPTOP)));
    assert!(admission.still(&laptop, &ENDPOINT));

    fleet.bury(Removed::Key(device(LAPTOP)));
    assert!(!admission.still(&laptop, &ENDPOINT));
    assert!(admission.hello(&hello, &ENDPOINT, &audience).is_err());
}

#[test]
fn a_wrong_clock_is_named_as_the_reason() {
    let fleet = fleet();
    let admission = fleet.admission();
    let audience = HelloAudience::Node(node(HOME));
    for (clock, said) in [
        (-300_000, "expired 240 s ago"),
        (300_000, "30 s too far ahead"),
    ] {
        let mut source = fleet.device(LAPTOP);
        source.clock = clock;
        let hello = source.hello(&ENDPOINT, audience.clone()).unwrap();
        let refused = Visit::admit(&*admission, &ENDPOINT, Some(&hello), &audience);
        let reason = refused.unwrap_err();
        assert!(reason.contains("clock"), "{reason}");
        let seconds = |text: &str| -> u64 {
            let digits = text.chars().filter(char::is_ascii_digit);
            digits.collect::<String>().parse().unwrap()
        };
        assert!(seconds(&reason).abs_diff(seconds(said)) <= 2, "{reason}");
    }
}

#[test]
fn an_invited_peer_leaves_when_its_invite_ends_or_soon_after_it_came() {
    let fleet = fleet();
    let audience = HelloAudience::Relay("https://relay.example/".into());
    for (lifetime, stays) in [(Millis(10_000), 10_000), (HOUR, 300_000)] {
        let hello = (fleet.invited(50, lifetime))
            .hello(&ENDPOINT, audience.clone())
            .unwrap();
        let visit = Visit::admit(&*fleet.admission(), &ENDPOINT, Some(&hello), &audience).unwrap();
        let is_over = |after| {
            let later = fleet.admission_by(move || now().after(Millis(after)));
            visit.is_over(&*later, &ENDPOINT)
        };
        assert_eq!(is_over(0), None);
        assert_eq!(is_over(stays - 5_000), None);
        assert!(is_over(stays).unwrap().contains("invite"));
    }
}

#[test]
fn the_relay_reads_what_berthd_wrote() {
    let fleet = fleet();
    fleet.bury(Removed::Key(device(LAPTOP)));
    let directory = tempfile::tempdir().unwrap();
    write_relay_files(directory.path(), &server(), &fleet.chain()).unwrap();

    let config = RelayConfig::read(&directory.path().join("config.toml")).unwrap();
    assert_eq!(config.server, server());
    assert_eq!(config.fleet, fleet.id());
    let snapshot = RosterSnapshot::read(&config.roster).unwrap();
    let chain = snapshot.verify(config.fleet).unwrap();
    assert_eq!(chain.roster().head(), fleet.roster().head());
    assert_eq!(chain.roster().buried(), fleet.roster().buried());

    // The relay of a system service runs as another user of the same group.
    let mode = |path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(config.roster.clone()), 0o640);
    assert_eq!(mode(refusals_log(directory.path())), 0o660);

    // berthd describes the fleet again and again, and the relay looks only at new files.
    let file = || fs::metadata(&config.roster).unwrap().ino();
    let before = file();
    write_relay_files(directory.path(), &server(), &fleet.chain()).unwrap();
    assert_eq!(file(), before);
    fleet.add_device(LAPTOP + 1);
    write_relay_files(directory.path(), &server(), &fleet.chain()).unwrap();
    assert_ne!(file(), before);
}

#[test]
fn a_roster_of_another_fleet_or_with_changes_is_not_believed() {
    let fleet = fleet();
    let other = Fleet::new(2, [2; 32]);
    let refused = RosterSnapshot::of(&other.chain()).verify(fleet.id());
    assert!(matches!(refused, Err(RelayFilesError::WrongFleet { .. })));

    let mut forged = RosterSnapshot::of(&fleet.chain());
    forged.changes.remove(0);
    assert!(forged.verify(fleet.id()).is_err());

    let directory = tempfile::tempdir().unwrap();
    write_relay_files(directory.path(), &server(), &fleet.chain()).unwrap();
    let roster = directory.path().join("roster.bin");
    let mut bytes = fs::read(&roster).unwrap();
    bytes.push(0);
    fs::write(&roster, bytes).unwrap();
    assert!(RosterSnapshot::read(&roster).is_err());
}
