//! The rules that writes of images, volumes and storage pools share.

use berth_api::{Applied, EventAction, Kind, Metadata, Problem, ProblemCode, Resource};
use berth_service::WriteOptions;
use berth_store::{Expect, NewEvent, Record, Store, StoreError, Tx, Version, Versioned};
use berth_types::{Generation, Labels, Manager, Name, UniqueName, UnixMillis};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    pub labels: Labels,
    pub generation: Generation,
    pub managed_by: Option<Manager>,
    pub created_at: UnixMillis,
}

pub trait Object: Record + Clone + PartialEq {
    const API_KIND: Kind;

    fn meta(&self) -> &Meta;
    fn name(&self) -> &Name;

    fn id(&self) -> String {
        self.name().to_string()
    }

    fn project(&self) -> Option<&UniqueName> {
        None
    }

    /// The object that is there before anybody writes it.
    fn built_in(_key: &str) -> Option<Self> {
        None
    }
}

/// Never given out by the store.
const BUILT_IN: Version = Version(0);

pub fn built_in<R: Object>(key: &str) -> Option<Versioned<R>> {
    let version = BUILT_IN;
    R::built_in(key).map(|record| Versioned { version, record })
}

fn current<R: Object>(tx: &Tx<'_>, key: &str) -> Result<Option<Versioned<R>>, StoreError> {
    Ok(tx.get(key)?.or_else(|| built_in(key)))
}

pub fn missing(kind: Kind) -> Problem {
    Problem::new(ProblemCode::NotFound, format!("there is no such {kind}"))
}

fn check_version(current: Option<Version>, options: &WriteOptions) -> Result<(), Problem> {
    match &options.if_match {
        Some(expected)
            if current.map(|version| version.0.to_string()).as_ref() != Some(expected) =>
        {
            Err(StoreError::Stale.into())
        }
        _ => Ok(()),
    }
}

fn check_manager(current: &Meta, options: &WriteOptions) -> Result<(), Problem> {
    match (&current.managed_by, &options.manager) {
        (Some(manager), caller)
            if caller.as_ref() != Some(manager) && !options.overrides(manager) =>
        {
            let detail = format!("{manager} manages this object");
            Err(Problem::new(ProblemCode::ManagedByOther, detail))
        }
        (None, Some(manager)) if !options.adopt => {
            let detail = format!("the object exists, and {manager} did not make it");
            Err(Problem::new(ProblemCode::ExistsUnmanaged, detail))
        }
        _ => Ok(()),
    }
}

/// Refuses a write that the conditions of the request do not allow.
pub fn check<R: Object>(
    current: Option<&Versioned<R>>,
    options: &WriteOptions,
) -> Result<(), Problem> {
    check_version(current.map(|current| current.version), options)?;
    match current {
        Some(current) => check_manager(current.record.meta(), options),
        None if options.release => Err(missing(R::API_KIND)),
        None => Ok(()),
    }
}

impl Meta {
    /// What a write leaves behind. The generation counts changes of the spec.
    pub fn next(
        current: Option<&Self>,
        labels: Labels,
        same_spec: bool,
        options: &WriteOptions,
        now: UnixMillis,
    ) -> Self {
        let Some(current) = current else {
            return Self {
                labels,
                generation: Generation(1),
                managed_by: options.manager.clone(),
                created_at: now,
            };
        };
        let manager = options.manager.as_ref().or(current.managed_by.as_ref());
        Self {
            labels,
            generation: Generation(current.generation.0 + u64::from(!same_spec)),
            managed_by: manager.cloned(),
            created_at: current.created_at,
        }
    }

    fn released(&self) -> Self {
        Self {
            managed_by: None,
            ..self.clone()
        }
    }
}

/// Gives an object its new meta data.
pub trait WithMeta: Object {
    fn with_meta(self, meta: Meta) -> Self;
}

pub fn event<R: Object>(record: &R, action: EventAction, now: UnixMillis) -> NewEvent {
    NewEvent {
        at: now,
        kind: R::API_KIND,
        action,
        id: record.id(),
        name: Some(record.name().clone()),
        project: record.project().cloned(),
        message: action.to_string(),
    }
}

/// Replaces the object `key` with what `next` makes of it, or only says what would happen.
///
/// The conditions of the request are checked in the same transaction, so nobody can get in between.
pub async fn put<R: WithMeta>(
    store: &Store,
    key: String,
    options: WriteOptions,
    now: UnixMillis,
    next: impl FnOnce(&Tx<'_>, Option<&R>) -> Result<R, StoreError> + Send + 'static,
) -> Result<Applied<Versioned<R>>, Problem> {
    let dry_run = options.dry_run;
    let decide = move |tx: &Tx<'_>| {
        let current = current::<R>(tx, &key)?;
        check(current.as_ref(), &options)?;
        let next = match &current {
            Some(current) if options.release => {
                let meta = current.record.meta().released();
                current.record.clone().with_meta(meta)
            }
            current => next(tx, current.as_ref().map(|current| &current.record))?,
        };
        Ok::<_, StoreError>((current, next))
    };
    let applied = |changed, version, record| Applied {
        changed,
        object: Versioned { version, record },
    };
    if dry_run {
        let (current, next) = store.read(decide).await?;
        let changed = current
            .as_ref()
            .is_none_or(|current| current.record != next);
        let version = current.map_or(BUILT_IN, |current| current.version);
        return Ok(applied(changed, version, next));
    }
    let written = store.write(move |tx| {
        let (current, next) = decide(tx)?;
        let (expect, action) = match current {
            Some(current) if current.record == next => {
                return Ok(applied(false, current.version, next));
            }
            Some(current) if current.version == BUILT_IN => (Expect::Absent, EventAction::Updated),
            Some(current) => (Expect::Version(current.version), EventAction::Updated),
            None => (Expect::Absent, EventAction::Created),
        };
        let version = tx.put(&next, expect)?;
        tx.append_event(event(&next, action, now))?;
        Ok(applied(true, version, next))
    });
    Ok(written.await?)
}

pub async fn find<R: Object>(store: &Store, key: String) -> Result<Option<Versioned<R>>, Problem> {
    Ok(store.read(move |tx| current(tx, &key)).await?)
}

pub async fn get<R: Object>(store: &Store, key: String) -> Result<Versioned<R>, Problem> {
    let found = find(store, key).await?;
    found.ok_or_else(|| missing(R::API_KIND))
}

/// Forgets the object, if it still is the one that the caller looked at.
pub async fn delete<R: Object>(
    store: &Store,
    current: Versioned<R>,
    now: UnixMillis,
) -> Result<(), Problem> {
    let deleted = store.write(move |tx| {
        tx.use_reserve();
        let expect = Expect::Version(current.version);
        tx.delete::<R>(&current.record.key(), expect)?;
        tx.append_event(event(&current.record, EventAction::Deleted, now))?;
        Ok(())
    });
    Ok(deleted.await?)
}

pub fn resource<R: Object, S, T>(stored: &Versioned<R>, spec: S, status: T) -> Resource<S, T> {
    let (record, meta) = (&stored.record, stored.record.meta());
    Resource {
        kind: R::API_KIND,
        metadata: Metadata {
            id: record.id(),
            name: record.name().clone(),
            project: record.project().map(|project| project.name.clone()),
            project_id: record.project().map(|project| project.id),
            labels: meta.labels.clone(),
            generation: meta.generation,
            resource_version: stored.version.0.to_string(),
            managed_by: meta.managed_by.clone(),
            created_at: meta.created_at,
            owner: None,
            partial: false,
        },
        spec,
        status,
    }
}

/// The names of a few objects, and how many more there are.
pub fn some_of(names: impl ExactSizeIterator<Item = Name>) -> String {
    const SHOWN: usize = 5;
    let more = names.len().saturating_sub(SHOWN);
    let names: Vec<_> = names.take(SHOWN).map(|name| name.to_string()).collect();
    let names = names.join(", ");
    match more {
        0 => names,
        more => format!("{names} and {more} more"),
    }
}
