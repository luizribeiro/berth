use std::{fmt, str::FromStr};

use berth_types::{Name, NodeId, ParseError, VmId, VolumeRef};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NodeRef {
    Id(NodeId),
    Name(Name),
}

impl fmt::Display for NodeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(id) => id.fmt(f),
            Self::Name(name) => name.fmt(f),
        }
    }
}

impl FromStr for NodeRef {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, ParseError> {
        text.parse()
            .map(Self::Id)
            .or_else(|_| text.parse().map(Self::Name))
    }
}

berth_types::text_serde!(
    NodeRef,
    "NodeRef",
    "^(n_[a-z2-7]{26}|[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?)$"
);

/// The place in the resource tree that an ACL entry covers.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ScopePath {
    Root,
    Project(Name),
    /// A pool of nodes: its members and what they host.
    Pool(Name),
    Storage(Name),
    Node(NodeRef),
    Vm(VmId),
    Images,
    Image(Name),
    Volume(VolumeRef),
    Access,
    Fleet,
}

impl fmt::Display for ScopePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Root => f.write_str("/"),
            Self::Project(name) => write!(f, "/projects/{name}"),
            Self::Pool(name) => write!(f, "/pools/{name}"),
            Self::Storage(name) => write!(f, "/storage/{name}"),
            Self::Node(node) => write!(f, "/nodes/{node}"),
            Self::Vm(id) => write!(f, "/vms/{id}"),
            Self::Images => f.write_str("/images"),
            Self::Image(name) => write!(f, "/images/{name}"),
            Self::Volume(volume) => write!(f, "/volumes/{volume}"),
            Self::Access => f.write_str("/access"),
            Self::Fleet => f.write_str("/fleet"),
        }
    }
}

impl FromStr for ScopePath {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, ParseError> {
        const UNKNOWN: ParseError = ParseError::new(
            "ScopePath",
            "it is /, /images, /access, /fleet, or a name below /projects, /pools, /storage, /nodes, \
             /vms, /images or /volumes, such as /projects/lab",
        );
        let rest = text.strip_prefix('/').ok_or(UNKNOWN)?;
        match rest.split_once('/') {
            None => match rest {
                "" => Ok(Self::Root),
                "images" => Ok(Self::Images),
                "access" => Ok(Self::Access),
                "fleet" => Ok(Self::Fleet),
                _ => Err(UNKNOWN),
            },
            Some(("projects", name)) => name.parse().map(Self::Project),
            Some(("pools", name)) => name.parse().map(Self::Pool),
            Some(("storage", name)) => name.parse().map(Self::Storage),
            Some(("nodes", node)) => node.parse().map(Self::Node),
            Some(("vms", id)) => id.parse().map(Self::Vm),
            Some(("images", name)) => name.parse().map(Self::Image),
            Some(("volumes", volume)) => volume.parse().map(Self::Volume),
            Some(_) => Err(UNKNOWN),
        }
    }
}

berth_types::text_serde!(
    ScopePath,
    "ScopePath",
    "^/(|images|access|fleet|(projects|pools|storage|nodes|vms|images|volumes)/[a-z0-9_-]+)$"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_parse_back_from_their_text() {
        for text in [
            "/",
            "/projects/lab",
            "/pools/rack-1",
            "/storage/default",
            "/nodes/attic",
            "/nodes/n_aaaaaaaaaaaaaaaaaaaaaaaaaa",
            "/vms/01890a5d-ac96-774b-bcce-b302099a8057",
            "/images",
            "/images/debian-13",
            "/volumes/data",
            "/access",
            "/fleet",
        ] {
            let path: ScopePath = text.parse().unwrap();
            assert_eq!(path.to_string(), text);
        }
    }

    #[test]
    fn malformed_paths_are_refused() {
        for text in [
            "",
            "projects/lab",
            "//",
            "/projects",
            "/projects/",
            "/projects/a/b",
            "/vms/web",
            "/images/",
            "/secrets",
            "/projects/../x",
        ] {
            assert!(text.parse::<ScopePath>().is_err(), "{text:?}");
        }
    }
}
