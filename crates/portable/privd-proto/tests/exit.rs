//! What `roost-vmctl cleanup` writes about a run and a VM's proxy of any other version may read.
#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;

use roost_privd_proto::{EXIT_VERSION, ExitError, ExitRecord, StopStep};
use roost_types::{Incarnation, UnixMillis};

fn exit(stop: Option<StopStep>) -> ExitRecord {
    ExitRecord {
        incarnation: Incarnation::new(UnixMillis(4), [4; 10]),
        code: Some(1),
        signal: Some(9),
        oom: true,
        at: UnixMillis(5),
        stop,
    }
}

#[test]
fn an_exit_record_never_changes() {
    let mut out = String::new();
    for step in [None, Some(StopStep::Kill)] {
        let bytes = exit(step).to_bytes().unwrap();
        assert_eq!(ExitRecord::from_bytes(&bytes), Ok(exit(step)));
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        writeln!(out, "{hex}").unwrap();
    }
    insta::assert_snapshot!(format!("exit-{EXIT_VERSION}"), out);
}

#[test]
fn a_later_exit_record_is_read_as_far_as_it_is_known() {
    let later = |record: ExitRecord| {
        let mut bytes = record.to_bytes().unwrap();
        bytes[0] = 2;
        bytes.extend(b"and what a later version adds");
        bytes
    };
    let record = exit(Some(StopStep::Asked));
    assert_eq!(ExitRecord::from_bytes(&later(record.clone())), Ok(record));

    let mut unknown_step = later(exit(None));
    let step = exit(None).to_bytes().unwrap().len() - 1;
    unknown_step.splice(step..=step, [1, 99]);
    let read = ExitRecord::from_bytes(&unknown_step);
    assert_eq!(read, Err(ExitError::Version(2)));
    let mut longer = exit(None).to_bytes().unwrap();
    longer.push(0);
    for damaged in [&longer[..], &[], &[1], &longer[..4]] {
        assert_eq!(ExitRecord::from_bytes(damaged), Err(ExitError::Damaged));
    }
    longer[0] = 0;
    assert_eq!(ExitRecord::from_bytes(&longer), Err(ExitError::Version(0)));
}
