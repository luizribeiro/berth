//! How the modules of [`crate::resources`] declare their operations.

use crate::{AuthKind, Collection, InManifest, Method, OpSpec, Rule};

/// Declares the operations of one family as typed constants in a module `ops`, which
/// [`crate::ops`] exports.
///
/// The family says on what its operations act, where they run and whether guests may call them. `caller`
/// says what a caller must prove, and without it any authenticated principal will do. A row that differs
/// says so itself. `requires` has no default, so nobody can forget it: `Nothing` lets in everybody who
/// proves what `caller` asks for.
///
/// A module that has others below it names them in `with`, which re-exports them and their operations.
/// One that declares none of its own uses [`families!`]. `collection` binds four of the rows to the
/// resource that they list, show, write and delete, with the types of its spec, path, query and body and
/// the field of the manifest that has its entries. `enrolled` says that the objects joined or logged in,
/// rather than being declared. The row that deletes them can say `removes` with the resource, and what
/// a manifest does with it follows from that. [`collection!`] writes such rows itself.
macro_rules! ops {
    (
        $(with: [$($child:ident),* $(,)?],)?
        $(collection: $resource:ident($spec:ty, $path:ty, $query:ty, $body:ident) in $entries:ident
            [$list:ident, $get:ident, $put:ident, $delete:ident],
            $(enrolled: $enrolled:literal,)?)?
        target: $target:ident, runs_on: $scope:ident, guests: $guest:ident
            $(, caller: $caller:ident)?;
        $(
            $(#[doc = $summary:literal])+
            $name:ident: $($id:literal)+ $method:ident $($at:literal)+
                ($params:ty, $asks:ty, $sends:ty) -> $reply:ty
                { requires: $privilege:ident $(, $field:ident: $value:tt)* $(,)? }
        )*
    ) => {
        $($(pub use $child::*;)*)?

        pub(crate) mod ops {
            use super::*;

            $($(pub use super::$child::ops::*;)*)?

            const CALLER: $crate::AuthKind = $crate::declare::caller!($($caller)?);

            $(
                $(#[doc = $summary])+
                pub const $name: $crate::Op<$params, $asks, $sends, $reply> = $crate::Op::new(const {
                    &{
                        // The last of two values would win, and a list of checks would be gone.
                        #[allow(dead_code, non_snake_case)]
                        struct Once {
                            $($field: (),)*
                        }

                        #[allow(unused_mut, reason = "most operations are like their family")]
                        let mut spec = $crate::OpSpec {
                            id: concat!($($id),+),
                            path: concat!($($at),+),
                            summary: $crate::rule::text_of(concat!($($summary),+)),
                            privilege: $crate::declare::privilege!($privilege),
                            target: ::roost_auth::TargetKind::$target,
                            scope: $crate::OpScope::$scope,
                            guest: ::roost_auth::GuestExposure::$guest,
                            auth: CALLER,
                            ..$crate::OpSpec::of::<$params, $asks, $sends, $reply>(
                                $crate::Method::$method,
                            )
                        };
                        $($crate::declare::set!(spec, $field $value);)*
                        $crate::declare::complete(&spec);
                        spec
                    }
                });
            )*

            pub(crate) fn all() -> Vec<&'static $crate::OpSpec> {
                [vec![$($name.spec),*], $($(super::$child::ops::all()),*)?].concat()
            }

            $(impl $crate::Collection for $resource {
                const KIND: $crate::Kind = $crate::Kind::$resource;
                const PROPERTY: &'static str = $crate::declare::property($put.spec);
                $(const ENROLLED: bool = $enrolled;)?

                type Spec = $spec;
                type Path = $path;
                type Query = $query;
                type Body = $crate::$body<$spec>;

                const LIST: $crate::ListOp<Self> = $list;
                const GET: $crate::GetOp<Self> = $get;
                const PUT: $crate::PutOp<Self> = $put;
                const DELETE: $crate::DeleteOp<Self> = $delete;

                fn entries(
                    manifest: &$crate::Manifest,
                ) -> &::std::collections::BTreeMap<
                    ::roost_types::Name,
                    impl $crate::Entry<Self::Body>,
                > {
                    &manifest.$entries
                }
            })?

            pub(crate) fn collections() -> Vec<&'static $crate::CollectionSpec> {
                [
                    vec![$(const { &$crate::CollectionSpec::of::<$resource>() })?],
                    $($(super::$child::ops::collections()),*)?
                ]
                .concat()
            }
        }
    };
}

/// Declares a resource whose objects are listed and shown to whoever may `read` them, and written and
/// deleted by whoever may `write` them, each with the node that answers and with the further checks that
/// it `uses`. `path` is that of the list, and an object is below it by its name. `manifest` is the field
/// of [`crate::Manifest`] with its entries, as Rust and as JSON call it. The operations come last, with
/// their summaries.
///
/// Whatever has another rule, path or condition for one of the four has rows of its own in [`ops!`].
macro_rules! collection {
    (
        $resource:ident($spec:ty, $body:ident),
        id: $id:literal, path: $path:literal, manifest: $entries:ident as $property:literal,
        target: $target:ident, guests: $guest:ident,
        $(enrolled: $enrolled:literal,)?
        read: ($read:ident, $reads_on:ident),
        write: ($write:ident, $writes_on:ident $(, uses: $uses:tt)?),
        $list:ident: $listed:literal,
        $get:ident: $shown:literal,
        $put:ident: $written:literal,
        $delete:ident: $deleted:literal $(,)?
    ) => {
        $crate::declare::ops! {
            collection: $resource($spec, $crate::NamePath, $crate::NoQuery, $body) in $entries
                [$list, $get, $put, $delete],
            $(enrolled: $enrolled,)?
            target: $target, runs_on: $writes_on, guests: $guest;

            #[doc = $listed]
            $list: $id ".list" Get $path
                ($crate::NoPath, $crate::ListQuery, $crate::NoBody) -> $crate::List<$resource>
                { requires: $read, runs_on: $reads_on }

            #[doc = $shown]
            $get: $id ".get" Get $path "/{name}"
                ($crate::NamePath, $crate::NoQuery, $crate::NoBody) -> $resource
                { requires: $read, runs_on: $reads_on }

            #[doc = $written]
            $put: $id ".put" Put $path "/{name}"
                ($crate::NamePath, $crate::PutQuery, $crate::$body<$spec>) -> $crate::Applied<$resource>
                { requires: $write, $(uses: $uses,)? shown_by: $get, manifest: $property }

            #[doc = $deleted]
            $delete: $id ".delete" Delete $path "/{name}"
                ($crate::NamePath, $crate::DeleteQuery, $crate::NoBody) -> $crate::NoBody
                { requires: $write, $(uses: $uses,)? success: 204, removes: $resource }
        }
    };
}

macro_rules! privilege {
    (Nothing) => {
        None
    };
    ($privilege:ident) => {
        Some(::roost_auth::Privilege::$privilege)
    };
}

macro_rules! caller {
    () => {
        $crate::AuthKind::Principal
    };
    ($caller:ident) => {
        $crate::AuthKind::$caller
    };
}

/// What a row can say that its family does not.
macro_rules! set {
    ($spec:ident, target $target:ident) => {
        $spec.target = ::roost_auth::TargetKind::$target;
    };
    ($spec:ident, runs_on $scope:ident) => {
        $spec.scope = $crate::OpScope::$scope;
    };
    ($spec:ident, guests $guest:ident) => {
        $spec.guest = ::roost_auth::GuestExposure::$guest;
    };
    ($spec:ident, caller $caller:ident) => {
        $spec.auth = $crate::declare::caller!($caller);
    };
    ($spec:ident, or ($privilege:ident on $target:ident)) => {
        $spec.alternate = Some((
            ::roost_auth::TargetKind::$target,
            ::roost_auth::Privilege::$privilege,
        ));
    };
    ($spec:ident, success $status:literal) => {
        $spec.success = $status;
    };
    ($spec:ident, version $version:ident) => {
        $spec.version = $crate::IfMatch::$version;
    };
    ($spec:ident, version (Required, $missing:ident)) => {
        $spec.version = $crate::IfMatch::Required($missing);
    };
    ($spec:ident, shown_by $read:ident) => {
        $spec.shown_by = Some($read.spec);
    };
    ($spec:ident, manifest $property:literal) => {
        $spec.manifest = $crate::InManifest::Under($property);
    };
    ($spec:ident, not_in_manifest $why:tt) => {
        $spec.manifest = $crate::InManifest::Never($why);
    };
    ($spec:ident, removes $resource:ident) => {
        $spec.manifest = $crate::declare::removal::<$resource>();
    };
    ($spec:ident, uses [$($rule:ident $about:tt),* $(,)?]) => {
        $spec.rules = const { &[$($crate::declare::rule!($rule $about)),*] };
    };
}

macro_rules! rule {
    (OnTarget ($privilege:ident)) => {
        $crate::Rule::OnTarget(::roost_auth::Privilege::$privilege)
    };
    (On ($family:ident::$object:ident)) => {
        $crate::Rule::Objects(&[$family::$object.with_rights()])
    };
    (Every ($family:ident)) => {
        $crate::Rule::Objects(<$family as $crate::ObjectFamily>::RIGHTS)
    };
    (Spec ($named:ident)) => {
        $crate::Rule::Spec($crate::Named::$named)
    };
    (Outside (Handout)) => {
        $crate::Rule::Outside($crate::Asked::Handout)
    };
    (Outside ($privilege:ident on $about:literal)) => {
        $crate::Rule::Outside($crate::Asked::Right(
            ::roost_auth::Privilege::$privilege,
            $about,
        ))
    };
}

/// Fails the build when a row leaves out what only its author can know.
pub(crate) const fn complete(spec: &OpSpec) {
    let is_read = matches!(spec.method, Method::Get);
    match spec.shown_by {
        Some(look) => assert!(
            !is_read
                && spec.shows_object
                && matches!(look.method, Method::Get)
                && look.shows_object
                && look.privilege.is_some(),
            "`shown_by` is for a change whose answer has the whole object, and names what shows that \
             object to whoever may read it"
        ),
        None => assert!(
            is_read || !spec.shows_object,
            "the answer has the whole object: name the operation that shows it in `shown_by`"
        ),
    }
    assert!(
        spec.privilege.is_some() || (are_outside(spec.rules) && spec.shown_by.is_none()),
        "nothing is decided about an operation that requires `Nothing`, so nobody would check \
         `shown_by`, or a rule that is not `Outside`"
    );
    let is_by_people = !is_read && !matches!(spec.auth, AuthKind::Node);
    assert!(
        is_by_people != matches!(spec.manifest, InManifest::Unrelated),
        "a change by people needs `manifest` or `not_in_manifest`, and nothing else has them"
    );
}

const fn are_outside(rules: &[Rule]) -> bool {
    let mut at = 0;
    while at < rules.len() {
        if !matches!(rules[at], Rule::Outside(_)) {
            return false;
        }
        at += 1;
    }
    true
}

/// Where a manifest has the objects that a PUT writes.
pub(crate) const fn property(put: &OpSpec) -> &'static str {
    match put.manifest {
        InManifest::Under(property) => property,
        InManifest::Unrelated | InManifest::Never(_) => {
            panic!("a manifest has the objects of every collection: name the property in the PUT")
        }
    }
}

/// How the DELETE of a collection relates to a manifest that no longer names an object.
pub(crate) const fn removal<C: Collection>() -> InManifest {
    if C::ENROLLED {
        InManifest::Never(
            "Pruning releases management of an enrolled object. Removing it would revoke its enrollment.",
        )
    } else {
        InManifest::Under(C::PROPERTY)
    }
}

/// Fails the build when a row of its own contradicts what [`removal`] says.
pub(crate) const fn fits_enrollment(delete: &OpSpec, is_enrolled: bool) {
    let is_in_manifest = matches!(delete.manifest, InManifest::Under(_));
    assert!(
        !is_enrolled || !is_in_manifest,
        "the collection is `enrolled`, so a manifest releases its objects and never deletes one: say \
         `removes` with the resource in the DELETE instead of `manifest`"
    );
    assert!(
        is_enrolled || is_in_manifest,
        "a manifest deletes the objects of a collection that is not `enrolled`: say `removes` with \
         the resource in the DELETE, or `enrolled: true` if they joined or logged in"
    );
}

/// Re-exports modules that belong together, and gathers their operations in a module `ops`.
macro_rules! families {
    ($($family:ident),* $(,)?) => {
        $(pub use $family::*;)*

        pub(crate) mod ops {
            $(pub use super::$family::ops::*;)*

            pub(crate) fn all() -> Vec<&'static $crate::OpSpec> {
                [$(super::$family::ops::all()),*].concat()
            }

            pub(crate) fn collections() -> Vec<&'static $crate::CollectionSpec> {
                [$(super::$family::ops::collections()),*].concat()
            }
        }
    };
}

pub(crate) use {caller, collection, families, ops, privilege, rule, set};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Applied, Device, IfMatch, NoBody, NoPath, NoQuery, Node, Rule, SpecUse, User, Vm, Volume,
    };

    const LOOK: OpSpec = OpSpec {
        privilege: Some(roost_auth::Privilege::VmRead),
        ..OpSpec::of::<NoPath, NoQuery, NoBody, Vm>(Method::Get)
    };

    const CHANGE: OpSpec = OpSpec {
        privilege: Some(roost_auth::Privilege::VmConfigure),
        manifest: InManifest::Under("vms"),
        ..OpSpec::of::<NoPath, NoQuery, NoBody, Applied<Vm>>(Method::Put)
    };

    mod family {
        use roost_auth::Privilege;

        use super::*;

        crate::declare::ops! {
            target: Vm, runs_on: Host, guests: Never, caller: Node;

            /// Show it
            SHOW: "it.show" Get "/it" (NoPath, NoQuery, NoBody) -> Vm { requires: VmRead }

            /// Change
            /// it
            CHANGE: "it.change" Post "/it" (NoPath, NoQuery, NoBody) -> Applied<Vm> {
                requires: VmConfigure,
                target: Image,
                runs_on: Home,
                guests: Granted,
                caller: LocalAdmin,
                or: (KeyManage on Key),
                success: 201,
                version: Optional,
                shown_by: SHOW,
                manifest: "vms",
                uses: [
                    Spec(ByCopy),
                    Outside(GrantBind on "a VM"),
                    On(SpecUse::Image),
                    OnTarget(VmPower),
                ],
            }

            /// Ask
            ASK: "it.ask" Get "/ask" (NoPath, NoQuery, NoBody) -> NoBody { requires: Nothing }
        }

        #[test]
        fn a_row_can_differ_from_its_family() {
            let [show, change, ask] = ops::all()[..] else {
                panic!("three rows are three operations");
            };
            assert!(ops::collections().is_empty());
            assert_eq!(
                (show.version, change.version),
                (IfMatch::Never, IfMatch::Optional)
            );
            assert_eq!((show.summary, change.summary), ("Show it", "Change it"));
            assert_eq!(change.privilege, Some(Privilege::VmConfigure));
            assert_eq!((ask.privilege, change.success), (None, 201));
            assert_eq!(change.reads(), Some(Privilege::VmRead));
            assert_eq!(
                change.privilege_for(roost_auth::TargetKind::Key),
                Some(Privilege::KeyManage)
            );
            assert_eq!(
                (show.auth, change.auth),
                (AuthKind::Node, AuthKind::LocalAdmin)
            );
            assert_eq!(change.scope, crate::OpScope::Home);
            assert_eq!(change.rules.len(), 4);
            assert_eq!(change.rules[3], Rule::OnTarget(Privilege::VmPower));
            assert_eq!(
                change.uses(),
                [
                    Privilege::StorageUse,
                    Privilege::NetworkUse,
                    Privilege::NetworkExpose,
                    Privilege::VmNest,
                    Privilege::VmPersist,
                    Privilege::GrantBind,
                    Privilege::ImageUse,
                    Privilege::VmPower,
                ]
            );
        }
    }

    #[test]
    fn a_change_that_shows_its_object_says_who_may_see_that() {
        complete(&LOOK);
        complete(&OpSpec {
            shown_by: Some(&LOOK),
            ..CHANGE
        });
    }

    #[test]
    #[should_panic(expected = "name the operation that shows it")]
    fn a_change_that_hides_what_it_shows_does_not_compile() {
        complete(&CHANGE);
    }

    #[test]
    #[should_panic(expected = "to whoever may read it")]
    fn what_shows_the_object_needs_a_privilege_itself() {
        const OPEN: OpSpec = OpSpec {
            privilege: None,
            ..LOOK
        };
        complete(&OpSpec {
            shown_by: Some(&OPEN),
            ..CHANGE
        });
    }

    #[test]
    #[should_panic(expected = "nobody would check")]
    fn an_operation_that_requires_nothing_has_no_rules() {
        let rules = &[Rule::OnTarget(roost_auth::Privilege::VmPower)];
        complete(&OpSpec {
            privilege: None,
            rules,
            ..LOOK
        });
    }

    #[test]
    #[should_panic(expected = "name the property in the PUT")]
    fn a_collection_is_in_a_manifest() {
        assert_eq!(property(&CHANGE), "vms");
        property(&OpSpec {
            manifest: InManifest::Never("a secret"),
            ..CHANGE
        });
    }

    fn delete(manifest: InManifest) -> OpSpec {
        OpSpec {
            manifest,
            ..OpSpec::of::<NoPath, NoQuery, NoBody, NoBody>(Method::Delete)
        }
    }

    #[test]
    fn a_manifest_deletes_what_it_declared_and_releases_what_was_enrolled() {
        for (removal, property) in [
            (removal::<User>(), "users"),
            (removal::<Volume>(), "volumes"),
        ] {
            assert_eq!(removal, InManifest::Under(property));
            fits_enrollment(&delete(removal), false);
        }
        for removal in [removal::<Device>(), removal::<Node>()] {
            assert!(matches!(removal, InManifest::Never(_)), "{removal:?}");
            fits_enrollment(&delete(removal), true);
        }
    }

    #[test]
    #[should_panic(expected = "releases its objects and never deletes one")]
    fn an_enrolled_object_that_a_manifest_deletes_does_not_compile() {
        fits_enrollment(&delete(InManifest::Under("nodes")), true);
    }

    #[test]
    #[should_panic(expected = "or `enrolled: true` if they joined")]
    fn a_declared_object_that_no_manifest_deletes_does_not_compile() {
        fits_enrollment(&delete(InManifest::Never("a secret")), false);
    }

    #[test]
    #[should_panic(expected = "a change by people needs")]
    fn a_change_says_what_it_is_in_a_manifest() {
        let manifest = InManifest::Unrelated;
        complete(&OpSpec {
            shown_by: Some(&LOOK),
            manifest,
            ..CHANGE
        });
    }
}
