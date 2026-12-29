//! Every route of the API. A route that is not here does not exist.

use std::sync::LazyLock;

use crate::{CollectionSpec, OpSpec};

pub use crate::resources::ops::*;

pub static OPS: LazyLock<Vec<&OpSpec>> = LazyLock::new(crate::resources::ops::all);

pub static COLLECTIONS: LazyLock<Vec<&CollectionSpec>> =
    LazyLock::new(crate::resources::ops::collections);
