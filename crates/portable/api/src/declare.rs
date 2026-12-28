//! How the modules of [`crate::resources`] declare their operations.

use crate::{AuthKind, InManifest, Method, OpSpec};

/// Declares the operations of one family as typed constants in a module `ops`, which
/// [`crate::ops`] exports.
///
/// The family says on what its operations act, where they run and whether guests may call them. A row
/// that differs says so itself. `requires` has no default, so nobody can forget it: `Nothing` lets in
/// everybody who proves what `caller` asks for.
///
/// A module that has others below it names them in `with`, and hands their operations on. One that
/// declares none of its own uses [`families!`].
macro_rules! ops {
    (
        $(with: [$($child:ident),* $(,)?],)?
        target: $target:ident, runs_on: $scope:ident, guests: $guest:ident;
        $(
            $(#[doc = $summary:literal])+
            $name:ident: $id:literal $method:ident $path:literal
                ($params:ty, $query:ty, $body:ty) -> $reply:ty
                { requires: $privilege:ident $(, $field:ident: $value:tt)* $(,)? }
        )*
    ) => {
        pub(crate) mod ops {
            #[allow(unused_imports, reason = "a family can have only types of its own")]
            use super::*;

            $($(pub use super::$child::ops::*;)*)?

            $(
                $(#[doc = $summary])+
                pub const $name: $crate::Op<$params, $query, $body, $reply> = $crate::Op::new(const {
                    &{
                        // The last of two values would win, and a list of checks would be gone.
                        #[allow(dead_code, non_snake_case)]
                        struct Once {
                            $($field: (),)*
                        }

                        #[allow(unused_mut, reason = "most operations are like their family")]
                        let mut spec = $crate::OpSpec {
                            id: $id,
                            path: $path,
                            summary: $crate::rule::text_of(concat!($($summary),+)),
                            privilege: $crate::declare::privilege!($privilege),
                            target: ::roost_auth::TargetKind::$target,
                            scope: $crate::OpScope::$scope,
                            guest: ::roost_auth::GuestExposure::$guest,
                            ..$crate::OpSpec::of::<$params, $query, $body, $reply>(
                                $crate::Method::$method,
                            )
                        };
                        $($crate::declare::set!(spec, $field $value);)*
                        $crate::declare::complete(&spec);
                        spec
                    }
                });
            )*

            pub(crate) const ALL: &[&$crate::OpSpec] = $crate::declare::join![
                &[$($name.spec),*],
                $($(super::$child::ops::ALL),*)?
            ];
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
        $spec.auth = $crate::AuthKind::$caller;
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
    ($spec:ident, shown_by $read:ident) => {
        $spec.shown_by = Some($read.spec);
    };
    ($spec:ident, manifest $property:literal) => {
        $spec.manifest = $crate::InManifest::Under($property);
    };
    ($spec:ident, not_in_manifest $why:tt) => {
        $spec.manifest = $crate::InManifest::Never($why);
    };
    ($spec:ident, uses [$($rule:ident $about:tt),* $(,)?]) => {
        $spec.rules = const { &[$($crate::declare::rule!($rule $about)),*] };
    };
    ($spec:ident, listed_first [$($privilege:ident),* $(,)?]) => {
        $spec.listed_first = &[$(::roost_auth::Privilege::$privilege),*];
    };
}

macro_rules! rule {
    (OnTarget ($privilege:ident)) => {
        $crate::Rule::OnTarget(::roost_auth::Privilege::$privilege)
    };
    (One ($family:ident::$touched:ident, $privilege:ident)) => {
        $crate::Rule::One(
            $family::$touched.as_touched(),
            ::roost_auth::Privilege::$privilege,
        )
    };
    (Each ($family:ident::$touched:ident, $privilege:ident)) => {
        $crate::Rule::Each(
            $family::$touched.as_touched(),
            ::roost_auth::Privilege::$privilege,
        )
    };
    (Spec ($named:ident)) => {
        $crate::Rule::Spec($crate::Named::$named)
    };
    (InService ($privilege:ident, $owner:ident)) => {
        $crate::Rule::InService(::roost_auth::Privilege::$privilege, $crate::Owner::$owner)
    };
}

/// Binds four operations to the resource that they list, show, write and delete.
macro_rules! collected {
    (
        $resource:ident($spec:ty, $path:ty, $query:ty, $body:ident) in $entries:ident as $property:expr,
        [$list:ident, $get:ident, $put:ident, $delete:ident]
    ) => {
        impl $crate::Collection for $resource {
            const KIND: $crate::Kind = $crate::Kind::$resource;
            const PROPERTY: &'static str = $property;

            type Spec = $spec;
            type Path = $path;
            type Query = $query;
            type Body = $crate::$body<$spec>;

            const LIST: $crate::Op<
                $crate::NoPath,
                $crate::ListQuery,
                $crate::NoBody,
                $crate::List<Self>,
            > = $list;
            const GET: $crate::Op<$path, $query, $crate::NoBody, Self> = $get;
            const PUT: $crate::Op<$path, $crate::PutQuery, Self::Body, $crate::Applied<Self>> =
                $put;
            const DELETE: $crate::Op<$path, $crate::DeleteQuery, $crate::NoBody, $crate::NoBody> =
                $delete;

            fn entries(
                manifest: &$crate::Manifest,
            ) -> &::std::collections::BTreeMap<::roost_types::Name, impl $crate::Entry<Self::Body>>
            {
                &manifest.$entries
            }
        }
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
        spec.privilege.is_some() || (spec.rules.is_empty() && spec.shown_by.is_none()),
        "nothing is decided about an operation that requires `Nothing`, so nobody would check `uses` \
         or `shown_by`"
    );
    let is_by_people = !is_read && !matches!(spec.auth, AuthKind::Node);
    assert!(
        is_by_people != matches!(spec.manifest, InManifest::Unrelated),
        "a change by people needs `manifest` or `not_in_manifest`, and nothing else has them"
    );
}

pub(crate) const fn count(lists: &[&[&OpSpec]]) -> usize {
    let (mut at, mut count) = (0, 0);
    while at < lists.len() {
        count += lists[at].len();
        at += 1;
    }
    count
}

pub(crate) const fn joined<const N: usize>(lists: &[&[&'static OpSpec]]) -> [&'static OpSpec; N] {
    const NOTHING: &OpSpec =
        &OpSpec::of::<crate::NoPath, crate::NoQuery, crate::NoBody, crate::NoBody>(Method::Get);
    let mut all = [NOTHING; N];
    let (mut list, mut at) = (0, 0);
    while list < lists.len() {
        let mut row = 0;
        while row < lists[list].len() {
            all[at] = lists[list][row];
            at += 1;
            row += 1;
        }
        list += 1;
    }
    all
}

/// One list of operations out of several.
macro_rules! join {
    ($($list:expr),* $(,)?) => {
        const {
            const LISTS: &[&[&$crate::OpSpec]] = &[$($list),*];
            &$crate::declare::joined::<{ $crate::declare::count(LISTS) }>(LISTS)
        }
    };
}

/// The operations of modules that belong together.
macro_rules! families {
    ($($family:ident),* $(,)?) => {
        pub(crate) mod ops {
            $(pub use super::$family::ops::*;)*

            pub(crate) const ALL: &[&$crate::OpSpec] =
                $crate::declare::join![$(super::$family::ops::ALL),*];
        }
    };
}

pub(crate) use {collected, families, join, ops, privilege, rule, set};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Applied, IfMatch, NoBody, NoPath, NoQuery, Rule, SpecUse, Vm};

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
            target: Vm, runs_on: Host, guests: Never;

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
                    InService(GrantBind, Handout),
                    One(SpecUse::Image, ImageUse),
                    OnTarget(VmPower),
                ],
                listed_first: [VmPower],
            }

            /// Ask
            ASK: "it.ask" Get "/ask" (NoPath, NoQuery, NoBody) -> NoBody { requires: Nothing }
        }

        #[test]
        fn a_row_can_differ_from_its_family() {
            let [show, change, ask] = ops::ALL else {
                panic!("three rows are three operations");
            };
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
                (change.auth, change.scope),
                (AuthKind::LocalAdmin, crate::OpScope::Home)
            );
            assert_eq!(change.rules.len(), 4);
            assert_eq!(change.rules[3], Rule::OnTarget(Privilege::VmPower));
            assert_eq!(
                change.uses(),
                [
                    Privilege::VmPower,
                    Privilege::StorageUse,
                    Privilege::NetworkUse,
                    Privilege::NetworkExpose,
                    Privilege::VmNest,
                    Privilege::GrantBind,
                    Privilege::ImageUse,
                ]
            );
        }
    }

    #[test]
    fn lists_are_joined_in_their_order() {
        const ALL: &[&OpSpec] = join![&[&LOOK], &[], &[&CHANGE, &LOOK]];
        let methods: Vec<_> = ALL.iter().map(|op| op.method).collect();
        assert_eq!(methods, [Method::Get, Method::Put, Method::Get]);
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
