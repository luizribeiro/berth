//! Which backup somebody means.

use std::collections::{BTreeMap, BTreeSet};

use jiff::civil::Date;
use roost_api::Backup;
use roost_fleet_core::Roster;
use roost_types::{BackupId, NodeId, UnixMillis, VmRef};

use super::node_name;
use crate::{
    exit::{not_found, usage},
    output, parse,
};

/// What somebody said about the backup.
#[derive(Default)]
pub struct Wish {
    pub vm: Option<VmRef>,
    /// The newest one that is not newer.
    pub at: Option<UnixMillis>,
    pub backup: Option<BackupId>,
    pub made_by: Option<NodeId>,
    /// The node that has it.
    pub on: Option<NodeId>,
}

const SECOND: u64 = 1000;

/// Reads a point in time, how long ago it was, or a day, which means its end.
pub fn moment(text: &str) -> Result<UnixMillis, String> {
    // A date with a time is one as well.
    let day = (text.len() == "2027-01-31".len()).then(|| text.parse::<Date>());
    let Some(Ok(day)) = day else {
        // What a list shows ends with the second, and has to find what the list has at that time.
        let time = parse::past(text)?.0;
        return Ok(UnixMillis(
            (time - time % SECOND).saturating_add(SECOND - 1),
        ));
    };
    let next = day.tomorrow().map_err(|error| error.to_string())?;
    let next = parse::past(&format!("{next}T00:00:00Z"))?;
    Ok(UnixMillis(next.0.saturating_sub(1)))
}

/// Finds the newest backup that is meant. Whoever cannot say which VM is meant is asked, because the
/// disks of another one would do harm.
pub fn choose(all: &[Backup], wish: &Wish, roster: Option<&Roster>) -> anyhow::Result<Backup> {
    let is_of_vm = |backup: &&Backup| match &wish.vm {
        None => true,
        Some(VmRef::Id(id)) => backup.vm == *id,
        Some(VmRef::Name(name)) => backup.vm_name.as_ref() == Some(name),
    };
    let is_there = |backup: &&Backup| wish.on.is_none_or(|node| backup.node == node);
    let mut found: Vec<_> = match wish.backup {
        Some(id) => all.iter().filter(|backup| backup.id == id).collect(),
        None => all.iter().filter(is_of_vm).collect(),
    };
    let what = || match (&wish.backup, &wish.vm) {
        (Some(id), _) => format!("backup {id}"),
        (None, Some(vm)) => format!("backup of {vm}"),
        (None, None) => "backup".to_owned(),
    };
    if found.is_empty() {
        return Err(not_found(format!("there is no {}", what())));
    }
    found.retain(is_there);
    if let (true, Some(node)) = (found.is_empty(), wish.on) {
        return Err(not_found(format!(
            "{} has no {}; the directory with it has to be one of its backupRoots",
            node_name(roster, node),
            what()
        )));
    }
    let vms: BTreeSet<_> = found.iter().map(|backup| backup.vm).collect();
    if vms.len() > 1 {
        return Err(usage(format!(
            "several VMs had that name; say which one by its id: {}",
            described(&found, |backup| backup.vm.to_string())
        )));
    }
    let makers: BTreeSet<_> = found.iter().map(|backup| backup.made_by).collect();
    if makers.len() > 1 && wish.made_by.is_none() {
        return Err(usage(format!(
            "several nodes made backups of this VM; say with --from-node which one to trust: {}",
            described(&found, |backup| node_name(roster, backup.made_by))
        )));
    }
    found.retain(|backup| wish.made_by.is_none_or(|node| backup.made_by == node));
    if wish.backup.is_none() && matches!(wish.vm, Some(VmRef::Name(_))) {
        // A broken signature hides the name. Its directory can still warn us that
        // this VM has a newer backup, but cannot establish the VM's identity.
        let source = |b: &Backup| (b.fleet, b.vm, b.made_by);
        let sources: BTreeSet<_> = found.iter().map(|b| source(b)).collect();
        let related = all
            .iter()
            .filter(is_there)
            .filter(|b| sources.contains(&source(b)));
        let damaged: BTreeSet<_> = related
            .clone()
            .filter(|b| b.problem.is_some() && (b.vm_name.is_none() || is_of_vm(b)))
            .map(|b| b.id)
            .collect();
        found.extend(related.filter(|b| b.vm_name.is_none() && damaged.contains(&b.id)));
    }
    // Another copy can claim a later time. Only the chosen copy gets a say about the date.
    let rank = |backup: &Backup| (backup.problem.is_none(), backup.node == backup.made_by);
    let mut copies = BTreeMap::new();
    for backup in found {
        let best = copies.entry(backup.id).or_insert(backup);
        if rank(backup) > rank(best) {
            *best = backup;
        }
    }
    let newest = copies
        .into_values()
        .filter(|backup| wish.at.is_none_or(|at| backup.taken_at <= at))
        .max_by_key(|backup| (backup.taken_at, backup.id));
    newest.cloned().ok_or_else(|| {
        not_found(match wish.at {
            Some(at) => format!("there is no {} from before {}", what(), output::time(at)),
            None => format!("that node made no {}", what()),
        })
    })
}

/// Each once, with its newest backup.
fn described(found: &[&Backup], who: impl Fn(&Backup) -> String) -> String {
    let names: BTreeSet<_> = found.iter().map(|backup| who(backup)).collect();
    output::joined(names.into_iter().map(|name| {
        let own = found.iter().filter(|backup| who(backup) == name);
        let newest = own.map(|backup| backup.taken_at).max();
        format!(
            "{name} (until {})",
            newest.map(output::time).unwrap_or_default()
        )
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const DAY: u64 = 86_400_000;

    fn backup(id: u8, vm: u8, name: Option<&str>, node: u8, made_by: u8, day: u64) -> Backup {
        serde_json::from_value(json!({
            "id": BackupId::new(UnixMillis(0), [id; 10]), "node": NodeId::new([node; 16]),
            "root": "usb", "vm": roost_types::VmId::new(UnixMillis(0), [vm; 10]), "vmName": name,
            "project": null, "madeBy": NodeId::new([made_by; 16]), "origin": "member",
            "fleet": "f_aaaaaaaaaaaaaaaaaaaaaaaaaa", "takenAt": day * DAY, "how": "stopped",
            "disks": {}, "leftOut": [], "number": 1, "bytes": 0, "staysUntil": 0, "problem": null,
        }))
        .unwrap()
    }

    fn of(vm: &str) -> Wish {
        Wish {
            vm: Some(vm.parse().unwrap()),
            ..Wish::default()
        }
    }

    fn chosen(all: &[Backup], wish: &Wish) -> Result<BackupId, String> {
        let found = choose(all, wish, None);
        found
            .map(|backup| backup.id)
            .map_err(|error| error.to_string())
    }

    #[test]
    fn a_day_means_its_end_and_a_time_means_its_second() {
        let day = |day: u64| UnixMillis(day * DAY + 999);
        assert_eq!(moment("1970-01-02"), Ok(UnixMillis(2 * DAY - 1)));
        assert_eq!(moment("1970-01-02T00:00:00Z"), Ok(day(1)));
        assert_eq!(moment("1970-12-31"), Ok(UnixMillis(365 * DAY - 1)));
        assert_eq!(moment("1970-01-02T00:00:00.5Z"), Ok(day(1)));
        assert!(moment("3d").unwrap() < parse::now());
        for wrong in ["1970-02-30", "yesterday", "", "1970"] {
            assert!(moment(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn the_newest_backup_of_the_vm_is_meant_unless_somebody_says_otherwise() {
        let all = [
            backup(1, 1, Some("db"), 1, 1, 10),
            backup(2, 1, Some("db"), 1, 1, 20),
            backup(3, 2, Some("web"), 1, 1, 30),
            backup(4, 3, None, 1, 2, 40),
        ];
        let id = |n: usize| Ok(all[n - 1].id);
        assert_eq!(chosen(&all, &of("db")), id(2));
        assert_eq!(chosen(&all, &of(&all[3].vm.to_string())), id(4));
        let before = |day: u64| Wish {
            at: Some(UnixMillis(day * DAY)),
            ..of("db")
        };
        assert_eq!(chosen(&all, &before(19)), id(1));
        assert_eq!(chosen(&all, &before(20)), id(2));
        assert!(
            chosen(&all, &before(9))
                .unwrap_err()
                .contains("from before")
        );
        let this = Wish {
            backup: Some(all[0].id),
            ..of("db")
        };
        assert_eq!(chosen(&all, &this), id(1));
        assert!(chosen(&all, &of("mail")).unwrap_err().contains("mail"));
    }

    #[test]
    fn nobody_gets_the_disks_of_another_vm_by_its_name() {
        let all = [
            backup(1, 1, Some("db"), 1, 1, 10),
            backup(2, 2, Some("db"), 1, 1, 20),
        ];
        let error = chosen(&all, &of("db")).unwrap_err();
        for backup in &all {
            assert!(error.contains(&backup.vm.to_string()), "{error}");
        }
        assert_eq!(chosen(&all, &of(&all[0].vm.to_string())), Ok(all[0].id));
    }

    #[test]
    fn of_two_nodes_that_made_backups_of_a_vm_somebody_names_one() {
        let all = [
            backup(1, 1, Some("db"), 1, 1, 10),
            backup(2, 1, None, 1, 2, 20),
        ];
        let vm = all[0].vm.to_string();
        assert!(chosen(&all, &of(&vm)).unwrap_err().contains("--from-node"));
        let from = |node: u8| Wish {
            made_by: Some(NodeId::new([node; 16])),
            ..of(&vm)
        };
        assert_eq!(chosen(&all, &from(1)), Ok(all[0].id));
        assert_eq!(chosen(&all, &from(2)), Ok(all[1].id));
        assert!(chosen(&all, &from(3)).is_err());
    }

    #[test]
    fn a_whole_copy_wins_only_among_copies_of_the_same_backup() {
        let whole = backup(1, 1, Some("db"), 1, 1, 10);
        let mut damaged = whole.clone();
        damaged.root = "broken".parse().unwrap();
        damaged.problem = Some("missing piece".into());
        damaged.taken_at = UnixMillis(11 * DAY);
        let another = backup(1, 1, Some("db"), 2, 1, 12);
        let selected = |copies: &[Backup]| choose(copies, &of("db"), None).unwrap();
        assert_eq!(selected(&[whole.clone(), damaged.clone()]), whole);
        assert_eq!(selected(&[damaged.clone(), whole.clone()]), whole);
        assert_eq!(selected(&[another.clone(), whole.clone()]), whole);
        assert_eq!(selected(&[damaged.clone(), another.clone()]), another);
        damaged.id = BackupId::new(UnixMillis(0), [2; 10]);
        assert_eq!(selected(&[damaged.clone(), whole]), damaged);
    }

    #[test]
    fn a_missing_name_cannot_hide_a_damaged_newer_backup() {
        let old = backup(1, 1, Some("db"), 1, 1, 10);
        let mut damaged = backup(2, 1, None, 1, 1, 20);
        damaged.problem = Some("invalid signature".into());
        let all = [old.clone(), damaged.clone()];
        assert_eq!(choose(&all, &of("db"), None).unwrap(), damaged);
        let mut wish = of("db");
        wish.at = Some(UnixMillis(19 * DAY));
        assert_eq!(chosen(&all, &wish), Ok(old.id));
        wish.at = None;
        wish.backup = Some(old.id);
        assert_eq!(chosen(&all, &wish), Ok(old.id));

        let replica = backup(2, 1, None, 2, 1, 20);
        let all = [old, replica.clone(), damaged.clone()];
        assert_eq!(choose(&all, &of("db"), None).unwrap(), replica);
        let here = Wish {
            on: Some(damaged.node),
            ..of("db")
        };
        assert_eq!(choose(&all, &here, None).unwrap(), damaged);
    }

    #[test]
    fn a_damaged_copy_cannot_choose_a_vm_or_override_a_selector() {
        let old = backup(1, 1, Some("db"), 1, 1, 10);
        let mut all = [
            backup(2, 2, None, 1, 1, 20),
            backup(3, 1, None, 2, 1, 21),
            backup(4, 1, None, 1, 2, 22),
            backup(5, 1, Some("renamed"), 1, 1, 23),
            backup(6, 1, None, 1, 1, 24),
        ];
        all[4].fleet = roost_types::FleetId::new([2; 16]);
        for item in &mut all {
            item.problem = Some("unrelated problem".into());
        }
        let wish = Wish {
            on: Some(old.node),
            made_by: Some(old.made_by),
            ..of("db")
        };
        assert!(chosen(&all, &wish).is_err());
        let mut all = all.to_vec();
        all.push(old.clone());
        assert_eq!(chosen(&all, &wish), Ok(old.id));
    }

    #[test]
    fn a_copy_on_another_node_is_found_there() {
        let all = [
            backup(1, 1, Some("db"), 1, 1, 10),
            backup(1, 1, Some("db"), 2, 1, 10),
        ];
        let node = |on: Option<u8>| {
            let wish = Wish {
                on: on.map(|node| NodeId::new([node; 16])),
                ..of("db")
            };
            choose(&all, &wish, None).map(|backup| backup.node)
        };
        assert_eq!(node(None).unwrap(), NodeId::new([1; 16]));
        assert_eq!(node(Some(2)).unwrap(), NodeId::new([2; 16]));
        let error = node(Some(3)).unwrap_err().to_string();
        assert!(error.contains("backupRoots"), "{error}");
    }
}
