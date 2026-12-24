//! Serde glue for values that are text in human-readable formats and raw bytes otherwise.

use std::{fmt, marker::PhantomData, str::FromStr};

use serde::{
    Deserializer, Serializer,
    de::{Error, SeqAccess, Visitor},
};

pub fn serialize<S: Serializer>(
    text: &impl fmt::Display,
    bytes: &[u8],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if serializer.is_human_readable() {
        serializer.collect_str(text)
    } else {
        serializer.serialize_bytes(bytes)
    }
}

pub fn deserialize<'de, T, E, D>(
    deserializer: D,
    from_bytes: fn(&[u8]) -> Result<T, E>,
) -> Result<T, D::Error>
where
    T: FromStr<Err = E>,
    E: fmt::Display,
    D: Deserializer<'de>,
{
    let human_readable = deserializer.is_human_readable();
    let visitor = TextOrBytes {
        from_bytes,
        _value: PhantomData,
    };
    if human_readable {
        deserializer.deserialize_str(visitor)
    } else {
        deserializer.deserialize_bytes(visitor)
    }
}

struct TextOrBytes<T, E> {
    from_bytes: fn(&[u8]) -> Result<T, E>,
    _value: PhantomData<T>,
}

impl<'de, T, E> Visitor<'de> for TextOrBytes<T, E>
where
    T: FromStr<Err = E>,
    E: fmt::Display,
{
    type Value = T;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a string or a byte string")
    }

    fn visit_str<Err: Error>(self, value: &str) -> Result<T, Err> {
        value.parse().map_err(Err::custom)
    }

    fn visit_bytes<Err: Error>(self, value: &[u8]) -> Result<T, Err> {
        (self.from_bytes)(value).map_err(Err::custom)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<T, A::Error> {
        let mut bytes = Vec::new();
        while let Some(byte) = seq.next_element()? {
            bytes.push(byte);
        }
        self.visit_bytes(&bytes)
    }
}

/// Serde and, with the `schema` feature, JSON Schema for a type whose only wire form is its text.
#[macro_export]
macro_rules! text_serde {
    ($type:ty, $schema:literal, $pattern:literal) => {
        impl ::serde::Serialize for $type {
            fn serialize<S: ::serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $type {
            fn deserialize<D: ::serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let text = <String as ::serde::Deserialize>::deserialize(d)?;
                text.parse().map_err(::serde::de::Error::custom)
            }
        }

        $crate::string_schema!($type, $schema, $pattern);
    };
}

/// Serde and schema for a type that is text in JSON and bytes in postcard.
#[macro_export]
macro_rules! bytes_serde {
    ($type:ty, $schema:literal, $pattern:literal, $from_bytes:expr) => {
        impl ::serde::Serialize for $type {
            fn serialize<S: ::serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                $crate::text::serialize(self, self.as_bytes(), s)
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $type {
            fn deserialize<D: ::serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                $crate::text::deserialize(d, $from_bytes)
            }
        }

        $crate::string_schema!($type, $schema, $pattern);
    };
}

#[macro_export]
macro_rules! string_schema {
    ($type:ty, $schema:literal, $pattern:literal) => {
        #[cfg(feature = "schema")]
        impl ::schemars::JsonSchema for $type {
            fn schema_name() -> ::std::borrow::Cow<'static, str> {
                $schema.into()
            }

            fn json_schema(_: &mut ::schemars::SchemaGenerator) -> ::schemars::Schema {
                ::schemars::json_schema!({ "type": "string", "pattern": $pattern })
            }
        }
    };
}
