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

crate::declare::families![
    project, user, group, role, acl, token, device, key, rights, audit
];
