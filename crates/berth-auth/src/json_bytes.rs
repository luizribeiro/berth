//! Serde for a part of a signed message that has to be able to grow. Postcard writes the fields of a
//! struct one after the other, so a message with one more could not be read by anybody else. As
//! JSON in a byte string, a new field says its name, and is absent where nobody uses it.

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeOwned, Error as _},
    ser::Error as _,
};

pub fn serialize<T: Serialize, S: Serializer>(value: &T, serializer: S) -> Result<S::Ok, S::Error> {
    if serializer.is_human_readable() {
        return value.serialize(serializer);
    }
    let json = serde_json::to_vec(value).map_err(S::Error::custom)?;
    json.serialize(serializer)
}

pub fn deserialize<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
    T: DeserializeOwned,
    D: Deserializer<'de>,
{
    if deserializer.is_human_readable() {
        return T::deserialize(deserializer);
    }
    let json = Vec::<u8>::deserialize(deserializer)?;
    serde_json::from_slice(&json).map_err(D::Error::custom)
}
