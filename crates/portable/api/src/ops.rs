//! Every route of the API. A route that is not here does not exist.

use crate::{CollectionSpec, OpSpec};

pub use crate::resources::ops::*;

pub static OPS: &[&OpSpec] = crate::resources::ops::ALL;

pub static COLLECTIONS: &[&CollectionSpec] = crate::resources::ops::COLLECTIONS;
