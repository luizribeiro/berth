//! Recovery keys in the roster, that is, their public halves. A node that cannot read one makes no
//! backups for it, and nobody can do more because of that.

use roost_auth::{PolicyEntry, PolicyError, PolicyKind};
use roost_types::{Labels, Manager, Name, UniqueName};
use serde::{Deserialize, Serialize};

use crate::{PassiveObject, Roster, RosterError, RosterOp, passive::PassiveEntry};

const KIND: &str = "backup-key";

/// Who can open the backups that are made from now on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupKey {
    /// The public half of an age key.
    pub recipient: String,
    /// Opens only the backups of this project. A later one of the same name is another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<UniqueName>,
}

fn kind() -> Result<Name, RosterError> {
    KIND.parse().map_err(|_| RosterError::Outdated)
}

/// Whether it is the public half of a key for backups. Finds a mistake in copying: age keys end in a
/// checksum, which Bech32 defines.
pub fn is_recipient(text: &str) -> bool {
    const LETTERS: &str = "qpzry9x8gf2tvdw0s3jn54khce6mua7l";
    const FACTORS: [u32; 5] = [
        0x3b6a_57b2,
        0x2650_8e6d,
        0x1ea1_19fa,
        0x3d42_33dd,
        0x2a14_62b3,
    ];
    let Some(data) = text.strip_prefix("age1pq1") else {
        return false;
    };
    let prefix = b"age1pq".iter().map(|letter| u32::from(letter >> 5));
    let prefix = prefix.chain([0]);
    let prefix = prefix.chain(b"age1pq".iter().map(|letter| u32::from(letter & 31)));
    let data = data.chars().map(|letter| {
        let value = LETTERS.find(letter);
        value.and_then(|value| u32::try_from(value).ok())
    });
    let Some(data) = data.collect::<Option<Vec<_>>>() else {
        return false;
    };
    let sum = prefix.chain(data).fold(1_u32, |sum, value| {
        let top = sum >> 25;
        let next = (sum & 0x01ff_ffff) << 5 ^ value;
        (FACTORS.iter().enumerate())
            .filter(|(bit, _)| top >> bit & 1 == 1)
            .fold(next, |next, (_, factor)| next ^ factor)
    });
    sum == 1
}

/// Whether the home node may sign it. It has to know all that it says.
pub(crate) fn check(object: &PassiveObject, roster: &Roster) -> Result<(), RosterError> {
    if object.kind.as_str() != KIND {
        return Err(RosterError::Outdated);
    }
    let key: BackupKey =
        serde_json::from_slice(&object.spec_json).map_err(|_| RosterError::Outdated)?;
    if serde_json::to_vec(&key).ok().as_ref() != Some(&object.spec_json) {
        return Err(RosterError::Outdated);
    }
    if !is_recipient(&key.recipient) {
        return Err(RosterError::Policy(PolicyError::Invalid {
            field: "recipient",
            reason: "it must be the public half of a key for backups, which begins with age1pq1",
        }));
    }
    match &key.project {
        Some(project) if !roster.policy().has(PolicyKind::Project, project) => {
            Err(RosterError::Unknown(format!("project {project}")))
        }
        _ => Ok(()),
    }
}

impl BackupKey {
    pub fn put(
        &self,
        name: Name,
        labels: Labels,
        managed_by: Option<Manager>,
    ) -> Result<RosterOp, RosterError> {
        let object = PassiveObject {
            kind: kind()?,
            name,
            labels,
            managed_by,
            spec_json: serde_json::to_vec(self).map_err(|_| RosterError::Outdated)?,
        };
        Ok(RosterOp::PutPassive(Box::new(object)))
    }

    pub fn delete(name: Name) -> Result<RosterOp, RosterError> {
        Ok(RosterOp::DropPassive {
            kind: kind()?,
            name,
        })
    }
}

impl Roster {
    /// Every recovery key that this version can read, by name.
    pub fn backup_keys(&self) -> impl Iterator<Item = (&Name, PolicyEntry<BackupKey>)> {
        let written = self
            .passive()
            .filter(|entry| entry.object.kind.as_str() == KIND);
        written.filter_map(|entry| Some((&entry.object.name, read(entry)?)))
    }
}

fn read(entry: &PassiveEntry) -> Option<PolicyEntry<BackupKey>> {
    let spec: BackupKey = serde_json::from_slice(&entry.object.spec_json).ok()?;
    is_recipient(&spec.recipient).then(|| PolicyEntry {
        spec,
        labels: entry.object.labels.clone(),
        managed_by: entry.object.managed_by.clone(),
        generation: entry.generation,
        created_at: entry.created_at,
        updated_at: entry.updated_at,
        revoked: false,
    })
}

#[cfg(test)]
mod tests {
    use roost_auth::{PolicySpec, ProjectSpec};
    use roost_types::ObjectId;

    use super::*;
    use crate::{
        Membership,
        testing::{ATTIC, HOME, Lab, NOW, name, node, put},
    };

    const RECIPIENT: &str = include_str!("recipient.txt");

    fn backup_key(project: Option<UniqueName>) -> BackupKey {
        BackupKey {
            recipient: RECIPIENT.to_owned(),
            project,
        }
    }

    fn op(called: &str, key: &BackupKey) -> RosterOp {
        key.put(name(called), Labels::default(), None).unwrap()
    }

    /// Every node has to read it in every later version, or it makes no backups.
    #[test]
    fn a_key_is_stored_like_this() {
        let project = UniqueName {
            name: name("ci"),
            id: ObjectId::new([7; 16]),
        };
        let json = format!(
            r#"{{"recipient":"{RECIPIENT}","project":{{"name":"ci","id":"{}"}}}}"#,
            project.id
        );
        let key = backup_key(Some(project));
        assert_eq!(serde_json::to_string(&key).unwrap(), json);
        assert_eq!(serde_json::from_str::<BackupKey>(&json).unwrap(), key);
        let RosterOp::PutPassive(object) = op("owner", &backup_key(None)) else {
            panic!("it gives nobody a right");
        };
        assert_eq!(object.kind.as_str(), "backup-key");
        let json = format!(r#"{{"recipient":"{RECIPIENT}"}}"#);
        assert_eq!(object.spec_json, json.as_bytes());
    }

    #[test]
    fn a_key_comes_and_goes() {
        let mut lab = Lab::new();
        lab.push(HOME, op("owner", &backup_key(None)));
        lab.push(HOME, op("owner", &backup_key(None)));
        let keys: Vec<_> = lab.roster().backup_keys().collect();
        let [(called, key)] = keys.as_slice() else {
            panic!("{keys:?}");
        };
        assert_eq!((called.as_str(), key.generation.0), ("owner", 2));
        assert_eq!(key.spec, backup_key(None));
        lab.push(HOME, BackupKey::delete(name("owner")).unwrap());
        assert_eq!(lab.roster().backup_keys().count(), 0);
    }

    #[test]
    fn the_home_signs_only_a_key_that_can_open_something() {
        let mut lab = Lab::new();
        lab.push(
            HOME,
            put("ci", &PolicySpec::Project(ProjectSpec::default())),
        );
        let ci = lab.project("ci");
        let check = |key: &BackupKey| lab.roster().check(&op("owner", key), NOW);
        assert_eq!(check(&backup_key(Some(ci.clone()))), Ok(()));
        let another = UniqueName {
            id: ObjectId::new([7; 16]),
            ..ci
        };
        assert!(check(&backup_key(Some(another))).is_err());
        let mut wrong = vec![String::new(), "age1pq1".to_owned()];
        // Each of these is what a careless copy would be.
        wrong.push(RECIPIENT[..RECIPIENT.len() - 1].to_owned());
        wrong.push(RECIPIENT.replacen("age1pq1", "age1", 1));
        wrong.push(RECIPIENT.replacen('q', "p", 5));
        wrong.push(format!("{RECIPIENT}\n"));
        for recipient in wrong {
            let key = BackupKey {
                recipient,
                project: None,
            };
            assert!(check(&key).is_err(), "{key:?}");
        }
    }

    #[test]
    fn what_a_newer_version_adds_is_passed_over_but_not_signed() {
        let mut lab = Lab::new();
        let RosterOp::PutPassive(mut object) = op("owner", &backup_key(None)) else {
            panic!("it gives nobody a right");
        };
        object.spec_json = format!(r#"{{"recipient":"{RECIPIENT}","later":1}}"#).into();
        let newer = RosterOp::PutPassive(object);
        assert_eq!(lab.roster().check(&newer, NOW), Err(RosterError::Outdated));
        lab.push(HOME, newer);
        let keys: Vec<_> = lab
            .roster()
            .backup_keys()
            .map(|(_, key)| key.spec)
            .collect();
        assert_eq!(keys, [backup_key(None)]);
    }

    #[test]
    fn a_node_that_left_is_remembered() {
        let mut lab = Lab::new();
        assert_eq!(lab.roster().membership(&node(ATTIC)), Membership::Member);
        lab.push(HOME, RosterOp::RemoveNode { node: node(ATTIC) });
        assert_eq!(
            lab.roster().membership(&node(ATTIC)),
            Membership::Left(Some(NOW))
        );
        assert_eq!(lab.roster().membership(&node(77)), Membership::Never);
    }
}
