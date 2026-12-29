//! Kinds of objects with the same list, get, put and delete operations everywhere.

use std::collections::BTreeMap;

use roost_spec::Issues;
use roost_types::Name;
use schemars::{JsonSchema, Schema, schema_for};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{
    Applied, COLLECTIONS, DeleteQuery, Entry, Kind, List, ListQuery, Manifest, NoBody, NoPath, Op,
    OpSpec, PathParams, PutKey, PutQuery, PutRequest, Validate, declare::fits_enrollment,
    manifest::Data, ops, validate::prefixed,
};

/// A resource that the CLI, the daemon and manifests treat like all others.
pub trait Collection: Sized + 'static {
    const KIND: Kind;
    /// Its property in a manifest.
    const PROPERTY: &'static str;
    /// Whether its objects are in a project, as their entries say.
    const IN_PROJECT: bool = in_project(Self::entries);
    /// Whether they have data that nobody can make again, as their entries say.
    const HAS_DATA: bool = has_data(Self::entries);
    /// Whether they joined or logged in, rather than being declared: such an object is there before
    /// its entry, and it outlives it.
    const ENROLLED: bool = false;

    type Spec: Serialize + JsonSchema;
    type Path: PathParams;
    type Query;
    type Body: From<PutRequest<Self::Spec>> + Into<PutKey<Self::Spec>> + DeserializeOwned + Validate;

    const LIST: ListOp<Self>;
    const GET: GetOp<Self>;
    const PUT: PutOp<Self>;
    const DELETE: DeleteOp<Self>;

    fn entries(manifest: &Manifest) -> &BTreeMap<Name, impl Entry<Self::Body>>;
}

type Entries<E> = fn(&'static Manifest) -> &'static BTreeMap<Name, E>;

const fn in_project<B, E: Entry<B>>(_: Entries<E>) -> bool {
    E::PROJECT.is_some()
}

const fn has_data<B, E: Entry<B>>(_: Entries<E>) -> bool {
    E::ON_REMOVE.is_some()
}

pub(crate) type ListOp<C> = Op<NoPath, ListQuery, NoBody, List<C>>;
pub(crate) type GetOp<C> = Op<<C as Collection>::Path, <C as Collection>::Query, NoBody, C>;
pub(crate) type PutOp<C> =
    Op<<C as Collection>::Path, PutQuery, <C as Collection>::Body, Applied<C>>;
pub(crate) type DeleteOp<C> = Op<<C as Collection>::Path, DeleteQuery, NoBody, NoBody>;

/// A [`Collection`] without its types, for what looks at objects of every kind.
#[derive(Clone, Copy)]
pub struct CollectionSpec {
    pub kind: Kind,
    pub property: &'static str,
    pub in_project: bool,
    pub has_data: bool,
    pub enrolled: bool,
    pub list: &'static OpSpec,
    pub get: &'static OpSpec,
    pub put: &'static OpSpec,
    pub delete: &'static OpSpec,
    pub spec_schema: fn() -> Schema,
    pub(crate) entry: fn(&Manifest, &Name) -> Option<PlainEntry>,
    pub(crate) data: fn(&Manifest) -> Data,
    /// Checks what a PUT of each entry would send.
    pub(crate) check: fn(&Manifest, &mut Issues),
    /// What the body of a PUT asks for, as [`PlainEntry::put`].
    pub(crate) asked: fn(&[u8]) -> Result<Value, serde_json::Error>,
}

/// What an entry of a manifest says about its object.
pub(crate) struct PlainEntry {
    pub project: Option<Name>,
    pub adopt: bool,
    /// A [`PutRequest`] as JSON, so every kind can be compared in the same way. A key's binding is not
    /// in it: that is an approval, which the home node checks.
    pub put: Value,
}

fn plain<S: Serialize>(body: impl Into<PutKey<S>>) -> Result<Value, serde_json::Error> {
    let PutKey { labels, spec, .. } = body.into();
    serde_json::to_value(PutRequest { labels, spec })
}

impl CollectionSpec {
    pub(crate) const fn of<C: Collection>() -> Self {
        assert!(
            C::IN_PROJECT || !C::HAS_DATA,
            "whoever remembers which data may go knows it by its project and its name"
        );
        assert!(
            matches!(C::KIND, Kind::Volume) || !C::HAS_DATA,
            "only volumes have a place in the ledger of the converger, which remembers whether the \
             data of an object may go"
        );
        fits_enrollment(C::DELETE.spec, C::ENROLLED);
        Self {
            kind: C::KIND,
            property: C::PROPERTY,
            in_project: C::IN_PROJECT,
            has_data: C::HAS_DATA,
            enrolled: C::ENROLLED,
            list: C::LIST.spec,
            get: C::GET.spec,
            put: C::PUT.spec,
            delete: C::DELETE.spec,
            spec_schema: || schema_for!(C::Spec),
            entry: |manifest, name| {
                let entry = C::entries(manifest).get(name)?;
                Some(PlainEntry {
                    project: entry.project().cloned(),
                    adopt: entry.adopt(),
                    put: plain::<C::Spec>(entry.put()).ok()?,
                })
            },
            data: |manifest| {
                let data = C::entries(manifest).iter().filter_map(|(name, entry)| {
                    let object = (C::KIND, entry.project()?.clone(), name.clone());
                    Some((object, entry.on_remove()?))
                });
                data.collect()
            },
            check: |manifest, issues| {
                for (name, entry) in C::entries(manifest) {
                    let path = format!("{}.{name}", C::PROPERTY);
                    prefixed(issues, &path, entry.put().validate());
                }
            },
            // The same defaults and strict parsing as in the handler of the PUT.
            asked: |body| plain::<C::Spec>(serde_json::from_slice::<C::Body>(body)?),
        }
    }
}

/// `None` for a kind whose objects are not all listed, written and deleted alike, such as a VM.
pub fn collection(kind: Kind) -> Option<&'static CollectionSpec> {
    COLLECTIONS.iter().copied().find(|found| found.kind == kind)
}

impl OpSpec {
    /// The kind of object that this replaces or deletes as a whole. [`Self::manifest`] says which of
    /// these writes a manifest makes: `node.delete` has a kind too, and is none of them.
    pub fn manifest_kind(&self) -> Option<Kind> {
        let is = |op: &OpSpec| op.id == self.id;
        if let Some(found) = (COLLECTIONS.iter()).find(|found| is(found.put) || is(found.delete)) {
            Some(found.kind)
        } else if is(ops::VM_PUT.spec) || is(ops::VM_DELETE.spec) {
            Some(Kind::Vm)
        } else if is(ops::NODE_SETTINGS_PUT.spec) {
            Some(Kind::NodeSettings)
        } else if is(ops::FLEET_SETTINGS_PUT.spec) {
            Some(Kind::FleetSettings)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn each_collection_writes_and_deletes_at_its_own_path() {
        // Several collections accept exactly the same delete parameters.
        for found in COLLECTIONS.iter() {
            let path = found.get.path;
            assert_eq!((found.put.path, found.delete.path), (path, path));
            assert_eq!(path.rsplit_once('/').unwrap().0, found.list.path);
            // What no manifest deletes by leaving it out has to be there without one as well.
            let is_declared = found.delete.manifest == found.put.manifest;
            assert_eq!(is_declared, !found.enrolled, "{path}");
        }
        assert_eq!(ops::VM_DELETE.spec.manifest, ops::VM_PUT.spec.manifest);
    }

    #[test]
    fn each_kind_and_each_property_belongs_to_one_collection() {
        let kinds: BTreeSet<_> = COLLECTIONS.iter().map(|found| found.kind).collect();
        let properties: BTreeSet<_> = COLLECTIONS.iter().map(|found| found.property).collect();
        let all = COLLECTIONS.len();
        assert_eq!((kinds.len(), properties.len()), (all, all));
    }
}
