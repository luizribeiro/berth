//! Who may do what, with which key, and what came of it.

mod acl;
mod audit;
mod device;
mod group;
mod key;
mod project;
mod rights;
mod role;
mod token;
mod user;

pub use acl::*;
pub use audit::*;
pub use device::*;
pub use group::*;
pub use key::*;
pub use project::*;
pub use rights::*;
pub use role::*;
pub use token::*;
pub use user::*;

crate::declare::families![
    project, user, group, role, acl, token, device, key, rights, audit
];
