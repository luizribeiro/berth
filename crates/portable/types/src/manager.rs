use std::{fmt, str::FromStr};

use crate::{Name, NodeId, ParseError};

/// Who looks after an object: a name that a tool gives itself, or a service of one node. As text
/// `tofu` or `nix@n_…`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Manager {
    pub name: Name,
    /// The node whose service it is. None for what the whole fleet shares, which stays the same
    /// service's when another node becomes the home.
    pub node: Option<NodeId>,
}

impl Manager {
    pub const fn on(name: Name, node: NodeId) -> Self {
        Self {
            name,
            node: Some(node),
        }
    }
}

impl From<Name> for Manager {
    fn from(name: Name) -> Self {
        Self { name, node: None }
    }
}

impl fmt::Display for Manager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.node {
            None => self.name.fmt(f),
            Some(node) => f.pad(&format!("{}@{node}", self.name)),
        }
    }
}

impl fmt::Debug for Manager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Manager({self})")
    }
}

impl FromStr for Manager {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, ParseError> {
        let (name, node) = match text.split_once('@') {
            Some((name, node)) => (name, Some(node.parse()?)),
            None => (text, None),
        };
        Ok(Self {
            name: name.parse()?,
            node,
        })
    }
}

crate::text_serde!(
    Manager,
    "Manager",
    "^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?(@n_[a-z2-7]{26})?$"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manager_is_one_text() {
        let nix: Name = "nix".parse().unwrap();
        let of_node = Manager::on(nix.clone(), NodeId::new([7; 16]));
        for (manager, text) in [
            (Manager::from(nix), "nix"),
            (of_node, "nix@n_a4dqobyha4dqobyha4dqobyha4"),
        ] {
            assert_eq!(manager.to_string(), text);
            assert_eq!(text.parse::<Manager>().unwrap(), manager);
            let json = serde_json::to_string(&manager).unwrap();
            assert_eq!(json, format!("{text:?}"));
            // The same bytes as those of the text, so a manager can take the place of a name.
            let bytes = postcard::to_stdvec(&manager).unwrap();
            assert_eq!(bytes, postcard::to_stdvec(text).unwrap());
            assert_eq!(postcard::from_bytes::<Manager>(&bytes).unwrap(), manager);
        }
        for bad in [
            "",
            "@",
            "nix@",
            "nix@attic",
            "@n_a4dqobyha4dqobyha4dqobyha4",
            "Nix",
        ] {
            bad.parse::<Manager>().unwrap_err();
        }
    }
}
