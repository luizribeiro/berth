//! What an operation checks besides its own privilege.

use roost_auth::Privilege;

/// What a request takes besides the right of its operation. The order of the rules is the order of
/// the checks, and whoever is refused hears about the first that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    /// On the object that the operation is about, whatever the request says.
    OnTarget(Privilege),
    /// On these objects, with every right that each of them takes.
    Objects(&'static [ObjectRights]),
    /// On whatever a spec names, in the order of [`SpecUse`].
    Spec(Named),
    /// Not in the permit, because only the handler or the service finds out what the request comes down
    /// to.
    Outside(Asked),
}

/// What is asked for outside the permit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked {
    /// The text says on what and when. It continues a sentence such as "`node.read` on ...".
    Right(Privilege, &'static str),
    /// The rule that nobody hands out what they do not hold, see [`roost_auth::check_policy_change`]
    /// and [`roost_auth::check_node_change`]. It can come down to any right on any object.
    Handout,
}

impl Rule {
    /// Every privilege that the rule names. A handout can come down to any other.
    pub fn privileges(&self) -> Vec<Privilege> {
        match self {
            Self::OnTarget(privilege) | Self::Outside(Asked::Right(privilege, _)) => {
                vec![*privilege]
            }
            Self::Outside(Asked::Handout) => Vec::new(),
            Self::Objects(all) => all
                .iter()
                .flat_map(|object| object.rights)
                .copied()
                .collect(),
            Self::Spec(named) => named.uses().map(SpecUse::privilege).collect(),
        }
    }
}

/// The rights that an object of an [`ObjectFamily`] takes, without the type of the family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectRights {
    pub(crate) family: &'static str,
    pub(crate) name: &'static str,
    pub count: Count,
    /// In the order of the checks.
    pub rights: &'static [Privilege],
    /// Which objects, and when. Continues a sentence such as "`storage.use` on ...".
    pub about: &'static str,
}

/// How many targets one object of a family stands for in a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Count {
    One,
    /// There can be none, so an object that is always there is [`Self::One`].
    Any,
    /// The target of the operation, under a condition. Without one that is [`Rule::OnTarget`].
    Itself,
}

/// How the operation relates to a manifest, which says what should be and not what to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InManifest {
    /// It changes nothing, or no person calls it.
    Unrelated,
    /// The property that declares what it does.
    Under(&'static str),
    /// What keeps it out.
    Never(&'static str),
}

/// The objects that the requests of some operations touch, each of which takes rights of its own. The
/// daemon finds their targets with an exhaustive match, so it does not compile without those of a new
/// object.
pub trait ObjectFamily: Copy + 'static {
    const ALL: &'static [Self];
    /// What each of them takes, in the same order.
    const RIGHTS: &'static [ObjectRights];
}

/// For operations without a rule about an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NothingElse {}

impl ObjectFamily for NothingElse {
    const ALL: &'static [Self] = &[];
    const RIGHTS: &'static [ObjectRights] = &[];
}

/// `///` leaves a space before the text.
pub(crate) const fn text_of(doc: &'static str) -> &'static str {
    match doc.as_bytes() {
        [b' ', text @ ..] => match str::from_utf8(text) {
            Ok(text) => text,
            Err(_) => doc,
        },
        _ => doc,
    }
}

macro_rules! object_family {
    ($(#[$meta:meta])* $name:ident {
        $($(#[doc = $about:literal])+ $count:ident $variant:ident: [$($right:ident),+],)*
    }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name {
            $($(#[doc = $about])+ $variant,)*
        }

        impl $name {
            pub(crate) const fn with_rights(self) -> $crate::ObjectRights {
                match self {
                    $(Self::$variant => $crate::ObjectRights {
                        family: concat!(module_path!(), "::", stringify!($name)),
                        name: stringify!($variant),
                        count: $crate::Count::$count,
                        rights: &[$(::roost_auth::Privilege::$right),+],
                        about: $crate::rule::text_of(concat!($($about),+)),
                    },)*
                }
            }
        }

        impl $crate::ObjectFamily for $name {
            const ALL: &'static [Self] = &[$(Self::$variant),*];
            const RIGHTS: &'static [$crate::ObjectRights] = &[$(Self::$variant.with_rights()),*];
        }
    };
}
pub(crate) use object_family;

object_family! {
    /// What a spec can name, each of which takes a right of its own. They are asked for in this order,
    /// except that digests and volumes follow the order of the disks.
    SpecUse {
        /// all images, when the spec names one by its digest
        Any AnyImage: [ImageUse],
        /// each volume that the spec names
        Any Volume: [VolumeUse],
        /// each image that the spec names
        Any Image: [ImageUse],
        /// each storage pool that gets a disk
        Any Pool: [StorageUse],
        /// the network of the project, when the VM has an interface
        Any Network: [NetworkUse],
        /// the network of the project, when the guest reaches services of the host or a port is open on
        /// more than the loopback address
        Any OpenNetwork: [NetworkExpose],
        /// the project of the VM, when it may run VMs of its own
        Any Nested: [VmNest],
        /// the project of the VM, when it is persistent
        Any Persistent: [VmPersist],
        /// each node that may run the VM, when the spec says where it should
        Any Node: [NodeTarget],
    }
}

impl SpecUse {
    pub const fn privilege(self) -> Privilege {
        let [right] = self.with_rights().rights else {
            panic!("everything that a spec names takes one right")
        };
        *right
    }
}

/// Which part of a spec a rule is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Named {
    /// For a new VM. What it takes of its node is compared with the ceilings of a grant as well.
    Everything,
    /// A copy takes its data and its node from the source, and not from what the source was made of and
    /// how its node was chosen.
    ByCopy,
    /// Of what a change adds. No guest may change a VM, so no size is compared with a grant. Whether the
    /// VM may run VMs of its own, and whether it is persistent, is asked about the VM itself, because a
    /// right on one VM is enough for that VM.
    ByChange,
    /// For a move, at the destination. It takes `storage.use` on the pool of each disk, `network.use` on
    /// the network of the project when the VM has an interface, `network.expose` on that when the guest
    /// reaches services of the host or a port is open on more than the loopback address, and `vm.nest`
    /// in the project when the VM may run VMs of its own.
    ///
    /// `vm.persist` is not in it, because a move makes no VM persistent.
    ///
    /// Images and volumes are not in it. A move brings the contents of the disks along, and the image
    /// that the VM began with can be gone. A VM with a volume cannot move at all. The pool of that disk
    /// is asked for all the same, so whoever may not use it hears that first.
    ///
    /// Neither are the nodes that the spec asks for, because the request names the destination, and
    /// that takes `node.target` by a rule of its own.
    ByMove,
}

impl Named {
    pub const fn includes(self, named: SpecUse) -> bool {
        match named {
            SpecUse::Pool | SpecUse::Network | SpecUse::OpenNetwork => true,
            SpecUse::Image | SpecUse::AnyImage | SpecUse::Volume | SpecUse::Node => match self {
                Self::Everything | Self::ByChange => true,
                Self::ByCopy | Self::ByMove => false,
            },
            SpecUse::Nested => match self {
                Self::Everything | Self::ByCopy | Self::ByMove => true,
                Self::ByChange => false,
            },
            SpecUse::Persistent => match self {
                Self::Everything | Self::ByCopy => true,
                Self::ByChange | Self::ByMove => false,
            },
        }
    }

    pub fn uses(self) -> impl Iterator<Item = SpecUse> {
        let all = SpecUse::ALL.iter().copied();
        all.filter(move |named| self.includes(*named))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BackupObject, ChangeObject, CopyObject, MoveObject, OPS, RenameObject, SnapshotObject,
        StoredObject,
    };

    /// Without a rule nobody would ask for the rights of an object.
    #[test]
    fn a_rule_names_every_object() {
        let mut declared: Vec<_> = [
            BackupObject::RIGHTS,
            ChangeObject::RIGHTS,
            CopyObject::RIGHTS,
            MoveObject::RIGHTS,
            RenameObject::RIGHTS,
            SnapshotObject::RIGHTS,
            StoredObject::RIGHTS,
        ]
        .concat();
        let mut ruled = Vec::new();
        for rule in OPS.iter().flat_map(|op| op.rules) {
            if let Rule::Objects(all) = rule {
                ruled.extend_from_slice(all);
            }
        }
        for all in [&mut declared, &mut ruled] {
            all.sort_by_key(|object| (object.family, object.name));
            all.dedup();
        }
        assert_eq!(
            ruled, declared,
            "an object without a rule, or a family that is missing in the list above"
        );
    }
}
