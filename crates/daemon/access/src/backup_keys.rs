//! Recovery keys give nobody a right. What they open is a file, which whoever can read the disk has.

use roost_api::{
    Applied, BackupKeySpec, Kind, Metadata, NoStatus, Problem, ProblemCode, PutRequest, ops,
};
use roost_auth::{Permit, PolicyEntry};
use roost_fleet_core::{BackupKey, Roster, is_recipient};
use roost_service::{WriteOptions, projects::project_named};
use roost_types::{Generation, Name};

use crate::{Access, internal, invalid};

type Entry = PolicyEntry<BackupKey>;

fn unknown(name: &Name) -> Problem {
    let detail = format!("there is no recovery key {name}");
    Problem::new(ProblemCode::NotFound, detail)
}

fn version(entry: &Entry) -> String {
    format!("{}-{}", entry.generation.0, entry.updated_at.0)
}

fn show(name: &Name, entry: Entry) -> roost_api::BackupKey {
    roost_api::BackupKey {
        kind: Kind::BackupKey,
        metadata: Metadata {
            id: name.to_string(),
            name: name.clone(),
            project: None,
            project_id: None,
            resource_version: version(&entry),
            labels: entry.labels,
            generation: entry.generation,
            managed_by: entry.managed_by,
            created_at: entry.created_at,
            owner: None,
            partial: false,
        },
        spec: BackupKeySpec {
            recipient: entry.spec.recipient,
            project: entry.spec.project.map(|project| project.name),
        },
        status: NoStatus {},
    }
}

fn find(roster: &Roster, name: &Name) -> Option<Entry> {
    let mut keys = roster.backup_keys();
    keys.find_map(|(found, entry)| (found == name).then_some(entry))
}

impl Access {
    pub fn all_backup_keys(&self) -> Result<Vec<roost_api::BackupKey>, Problem> {
        let roster = self.roster()?;
        let keys = roster.backup_keys().map(|(name, entry)| show(name, entry));
        Ok(keys.collect())
    }

    pub async fn write_backup_key(
        &self,
        permit: &Permit,
        name: Name,
        key: PutRequest<BackupKeySpec>,
        options: WriteOptions,
    ) -> Result<Applied<roost_api::BackupKey>, Problem> {
        permit.require(ops::BACKUP_KEY_PUT.spec.id)?;
        let _changing = self.changing.lock().await;
        let roster = self.roster()?;
        let current = find(&roster, &name);
        options.check_version(current.as_ref().map(version).as_deref())?;
        let manager = (current.as_ref()).map(|current| current.managed_by.as_ref());
        let managed_by = options.manager_after(manager)?;
        let (labels, spec) = match &current {
            Some(current) if options.release => (current.labels.clone(), current.spec.clone()),
            _ => {
                let project = key.spec.project.as_ref();
                let project = project.map(|project| project_named(roster.policy(), project));
                let spec = BackupKey {
                    recipient: key.spec.recipient,
                    project: project.transpose()?,
                };
                (key.labels, spec)
            }
        };
        if !is_recipient(&spec.recipient) {
            let detail = "the recipient is not the public half of a recovery key, which begins with \
                          age1pq1; maybe a part of it is missing";
            return Err(invalid(detail));
        }
        if let Some(current) = &current
            && (&current.spec, &current.labels, &current.managed_by)
                == (&spec, &labels, &managed_by)
        {
            return Ok(Applied {
                object: show(&name, current.clone()),
                changed: false,
            });
        }
        let after = if options.dry_run {
            let now = self.deps.clock.now();
            Entry {
                spec,
                labels,
                managed_by,
                generation: current.as_ref().map_or(Generation(1), |current| {
                    Generation(current.generation.0 + 1)
                }),
                created_at: current.map_or(now, |current| current.created_at),
                updated_at: now,
                revoked: false,
            }
        } else {
            let op = spec.put(name.clone(), labels, managed_by);
            self.submit(permit, op.map_err(internal)?, &options).await?;
            find(&*self.roster()?, &name)
                .ok_or_else(|| internal("the change is not in the roster"))?
        };
        Ok(Applied {
            object: show(&name, after),
            changed: true,
        })
    }

    pub async fn remove_backup_key(
        &self,
        permit: &Permit,
        name: &Name,
        options: WriteOptions,
    ) -> Result<(), Problem> {
        permit.require(ops::BACKUP_KEY_DELETE.spec.id)?;
        let _changing = self.changing.lock().await;
        let current = find(&*self.roster()?, name).ok_or_else(|| unknown(name))?;
        options.check_version(Some(&version(&current)))?;
        // Whoever deletes an object need not take it over first.
        let deletes = WriteOptions {
            adopt: true,
            ..options.clone()
        };
        deletes.manager_after(Some(current.managed_by.as_ref()))?;
        if !options.dry_run {
            let op = BackupKey::delete(name.clone()).map_err(internal)?;
            self.submit(permit, op, &options).await?;
        }
        Ok(())
    }
}
