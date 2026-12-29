//! What an operation checks besides its own privilege.

use roost_auth::Privilege;

/// A right that a request takes besides that of its operation. The order of the rules is the order of
/// the checks, and whoever is refused hears about the first that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    /// On the object that the operation is about, whatever the request says.
    OnTarget(Privilege),
    /// On the one object that every request touches in this way.
    One(Touched, Privilege),
    /// On every object that the request touches in this way. There can be none, so an object that is
    /// always there takes [`Self::One`].
    Each(Touched, Privilege),
    /// On whatever a spec names, in the order in which it names it.
    Spec(Named),
    /// Not in the permit, because only its owner knows what the request comes down to.
    InService(Privilege, Owner),
}

/// Who checks a right that no permit has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    /// The rule that nobody hands out what they do not hold, see [`roost_auth::check_policy_change`].
    Handout,
}

impl Rule {
    /// Every privilege that the rule can ask for.
    pub fn privileges(&self) -> Vec<Privilege> {
        match self {
            Self::OnTarget(privilege)
            | Self::One(_, privilege)
            | Self::Each(_, privilege)
            | Self::InService(privilege, _) => vec![*privilege],
            Self::Spec(named) => named.uses().map(SpecUse::privilege).collect(),
        }
    }
}

/// One way in which a request touches objects besides its target, without its type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Touched {
    pub(crate) family: &'static str,
    pub(crate) name: &'static str,
    /// Which objects, and when. Continues a sentence such as "`storage.use` on ...".
    pub about: &'static str,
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

/// Every way in which the requests of some operations touch objects besides their target. The daemon
/// finds the objects with an exhaustive match, so a new way does not compile until it does.
pub trait Touches: Copy + 'static {
    const ALL: &'static [Self];

    fn touched(self) -> Touched;
}

/// For operations whose rules are only about their target or about a spec.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NothingElse {}

impl Touches for NothingElse {
    const ALL: &'static [Self] = &[];

    fn touched(self) -> Touched {
        match self {}
    }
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

macro_rules! touches {
    ($(#[$meta:meta])* $name:ident { $($(#[doc = $about:literal])+ $variant:ident,)* }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name {
            $($(#[doc = $about])+ $variant,)*
        }

        impl $name {
            pub(crate) const fn as_touched(self) -> $crate::Touched {
                match self {
                    $(Self::$variant => $crate::Touched {
                        family: concat!(module_path!(), "::", stringify!($name)),
                        name: stringify!($variant),
                        about: $crate::rule::text_of(concat!($($about),+)),
                    },)*
                }
            }
        }

        impl $crate::Touches for $name {
            const ALL: &'static [Self] = &[$(Self::$variant),*];

            fn touched(self) -> $crate::Touched {
                self.as_touched()
            }
        }
    };
}
pub(crate) use touches;

touches! {
    /// What a spec can name, each of which takes a right of its own. The reference lists them in this
    /// order. The checks follow the spec.
    SpecUse {
        /// each image that the spec names
        Image,
        /// all images, when the spec names one by its digest
        AnyImage,
        /// each volume that the spec names
        Volume,
        /// each storage pool that gets a disk
        Pool,
        /// the network of the project, when the VM has an interface
        Network,
        /// the network of the project, when the guest reaches services of the host or a port is open on
        /// more than the loopback address
        OpenNetwork,
        /// the project, when the VM may run VMs of its own
        Nested,
        /// each node that may run the VM, when the spec says where it should
        Node,
    }
}

impl SpecUse {
    pub const fn privilege(self) -> Privilege {
        match self {
            Self::Image | Self::AnyImage => Privilege::ImageUse,
            Self::Volume => Privilege::VolumeUse,
            Self::Pool => Privilege::StorageUse,
            Self::Network => Privilege::NetworkUse,
            Self::OpenNetwork => Privilege::NetworkExpose,
            Self::Nested => Privilege::VmNest,
            Self::Node => Privilege::NodeTarget,
        }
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
    /// VM may run VMs of its own is asked about the VM itself, because a right on one VM is enough for
    /// that VM.
    ByChange,
}

impl Named {
    pub const fn includes(self, named: SpecUse) -> bool {
        match (self, named) {
            (Self::Everything, _) => true,
            (
                Self::ByCopy,
                SpecUse::Image | SpecUse::AnyImage | SpecUse::Volume | SpecUse::Node,
            ) => false,
            (
                Self::ByCopy,
                SpecUse::Pool | SpecUse::Network | SpecUse::OpenNetwork | SpecUse::Nested,
            ) => true,
            (Self::ByChange, SpecUse::Nested) => false,
            (
                Self::ByChange,
                SpecUse::Image
                | SpecUse::AnyImage
                | SpecUse::Volume
                | SpecUse::Pool
                | SpecUse::Network
                | SpecUse::OpenNetwork
                | SpecUse::Node,
            ) => true,
        }
    }

    pub fn uses(self) -> impl Iterator<Item = SpecUse> {
        let all = SpecUse::ALL.iter().copied();
        all.filter(move |named| self.includes(*named))
    }
}
