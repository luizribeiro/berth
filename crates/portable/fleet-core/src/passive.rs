use roost_types::{Generation, ObjectId, UnixMillis};

use crate::PassiveObject;

/// An object of the chain that this version may not be able to read, with what every object has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PassiveEntry {
    pub object: PassiveObject,
    pub id: ObjectId,
    pub generation: Generation,
    pub created_at: UnixMillis,
    pub updated_at: UnixMillis,
}

impl PassiveEntry {
    pub fn next(
        before: Option<&Self>,
        object: PassiveObject,
        id: ObjectId,
        at: UnixMillis,
    ) -> Self {
        Self {
            object,
            id: before.map_or(id, |before| before.id),
            generation: Generation(before.map_or(1, |before| before.generation.0 + 1)),
            created_at: before.map_or(at, |before| before.created_at),
            updated_at: at,
        }
    }
}
