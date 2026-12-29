//! Reads what a newer release of roost wrote. What a caller sends stays strict, because there a
//! field that nobody knows is a mistake.

use std::collections::{BTreeMap, BTreeSet};

use schemars::{JsonSchema, SchemaGenerator};
use serde::{Deserialize as _, Deserializer, de::DeserializeOwned};
use serde_json::{Map, Value};

/// A value and what had to be left out of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Read<T> {
    pub value: T,
    /// Dotted paths of fields and values that this release does not know. What is unknown in a set
    /// is in brackets, as in `privileges[vm.migrate]`.
    pub unknown: BTreeSet<String>,
}

/// Reads a value whose type refuses unknown fields. Those, and unknown values of enums, are left
/// out and named. It fails on values that are wrong, and where something unknown is required.
#[doc(alias = "cli.compatibility")]
pub fn read<T: DeserializeOwned + JsonSchema>(value: Value) -> serde_json::Result<Read<T>> {
    if let Ok(value) = T::deserialize(&value) {
        let unknown = BTreeSet::new();
        return Ok(Read { value, unknown });
    }
    let (value, unknown) = prune::<T>(value);
    Ok(Read {
        value: T::deserialize(value)?,
        unknown,
    })
}

/// For `#[serde(deserialize_with)]`: reads a list or a set and leaves out the members that this
/// release cannot read.
pub fn items<'de, C, D>(deserializer: D) -> Result<C, D::Error>
where
    C: IntoIterator<Item: DeserializeOwned> + FromIterator<C::Item>,
    D: Deserializer<'de>,
{
    let items = Vec::<Value>::deserialize(deserializer)?;
    let known = items
        .into_iter()
        .filter_map(|item| C::Item::deserialize(item).ok());
    Ok(known.collect())
}

/// Like [`items`], for a map: leaves out an entry if its key or its value cannot be read.
pub fn entries<'de, K, V, D>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
where
    K: DeserializeOwned + Ord,
    V: DeserializeOwned,
    D: Deserializer<'de>,
{
    let entries = Map::deserialize(deserializer)?.into_iter();
    let known = entries.filter_map(|(key, value)| {
        let key = K::deserialize(Value::String(key)).ok()?;
        Some((key, V::deserialize(value).ok()?))
    });
    Ok(known.collect())
}

/// For something that only people read: `None` if this release cannot read it, so that the rest still
/// counts.
pub fn or_none<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: DeserializeOwned,
    D: Deserializer<'de>,
{
    Ok(T::deserialize(Value::deserialize(deserializer)?).ok())
}

/// For a value whose type refuses unknown fields: leaves those out, and all of it if the rest cannot
/// be read either.
pub fn or_default<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
    T: DeserializeOwned + JsonSchema + Default,
    D: Deserializer<'de>,
{
    let read = read(Value::deserialize(deserializer)?);
    Ok(read.map_or_else(|_| T::default(), |read| read.value))
}

/// Removes what the schema of `T` does not have, and names it.
pub fn prune<T: JsonSchema>(mut value: Value) -> (Value, BTreeSet<String>) {
    let schema = SchemaGenerator::default().into_root_schema_for::<T>();
    let root = schema.as_value();
    let mut pruner = Pruner {
        root,
        unknown: BTreeSet::new(),
    };
    pruner.prune(&mut value, root, "");
    (value, pruner.unknown)
}

struct Pruner<'a> {
    root: &'a Value,
    unknown: BTreeSet<String>,
}

fn below(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_owned()
    } else {
        format!("{path}.{name}")
    }
}

fn listed<'a>(schema: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    schema[key].as_array().into_iter().flatten()
}

impl<'a> Pruner<'a> {
    fn definition(&self, schema: &Value) -> Option<&'a Value> {
        let path = schema["$ref"].as_str()?.strip_prefix('#')?;
        self.root.pointer(path)
    }

    fn prune(&mut self, value: &mut Value, schema: &Value, path: &str) {
        if let Some(definition) = self.definition(schema) {
            self.prune(value, definition, path);
        }
        let variants = listed(schema, "oneOf").filter(|variant| is_variant(value, variant));
        let others = listed(schema, "anyOf").filter(|other| self.knows(value, other));
        let fitting: Vec<_> = variants.chain(others).collect();
        for alternative in fitting {
            self.prune(value, alternative, path);
        }
        match value {
            Value::Object(fields) => self.prune_fields(fields, schema, path),
            Value::Array(items) => {
                let schema = &schema["items"];
                items.retain(|item| {
                    let known = self.knows(item, schema);
                    if !known {
                        self.unknown.insert(format!("{path}[{}]", name_of(item)));
                    }
                    known
                });
                for (index, item) in items.iter_mut().enumerate() {
                    self.prune(item, schema, &below(path, &index.to_string()));
                }
            }
            _ => {}
        }
    }

    fn prune_fields(&mut self, fields: &mut Map<String, Value>, schema: &Value, path: &str) {
        let known = schema["properties"].as_object();
        // A map whose keys have a pattern. Parsing checks the keys, so pruning need not.
        let entries = schema["patternProperties"]
            .as_object()
            .and_then(|patterns| patterns.values().next());
        let others = entries.unwrap_or(&schema["additionalProperties"]);
        fields.retain(|name, field| {
            let schema = known.and_then(|known| known.get(name));
            let keep = match schema {
                None if *others == Value::Bool(false) => false,
                schema => self.knows(field, schema.unwrap_or(others)),
            };
            if !keep {
                self.unknown.insert(below(path, name));
            }
            keep
        });
        for (name, field) in fields {
            let schema = known.and_then(|known| known.get(name)).unwrap_or(others);
            self.prune(field, schema, &below(path, name));
        }
    }

    /// False for a variant of an enum that the schema does not have. Every other mistake is left to
    /// the parser, which has a better message for it.
    fn knows(&self, value: &Value, schema: &Value) -> bool {
        if let Some(definition) = self.definition(schema) {
            return self.knows(value, definition);
        }
        if schema["oneOf"].is_array() {
            return listed(schema, "oneOf").any(|variant| is_variant(value, variant));
        }
        if schema["anyOf"].is_array() {
            return listed(schema, "anyOf").any(|other| self.knows(value, other));
        }
        match value {
            Value::String(word) => is_word_of(word, schema).unwrap_or(true),
            Value::Object(_) => schema["type"] != "null",
            _ => true,
        }
    }
}

/// Whether an enum has the word, if the schema is one.
fn is_word_of(word: &str, schema: &Value) -> Option<bool> {
    if let Some(known) = schema["const"].as_str() {
        return Some(known == word);
    }
    let words = schema["enum"].as_array()?;
    Some(words.iter().any(|known| known == word))
}

/// Whether the value is this variant: its name, or an object with its name as the only field.
fn is_variant(value: &Value, variant: &Value) -> bool {
    match value {
        Value::String(word) => is_word_of(word, variant) == Some(true),
        Value::Object(fields) => {
            variant["type"] == "object"
                && listed(variant, "required")
                    .filter_map(Value::as_str)
                    .all(|name| fields.contains_key(name))
        }
        _ => true,
    }
}

/// The name of a variant that nobody knows.
fn name_of(item: &Value) -> String {
    match item {
        Value::String(word) => word.clone(),
        Value::Object(fields) => fields.keys().next().cloned().unwrap_or_default(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};
    use serde_json::json;

    use super::*;
    use crate::{AclSpec, GrantSpec, RoleSpec};

    fn paths<T: JsonSchema + DeserializeOwned>(value: Value) -> Vec<String> {
        let read = read::<T>(value).unwrap();
        read.unknown.into_iter().collect()
    }

    #[test]
    fn what_is_unknown_is_left_out_and_named() {
        let role = json!({
            "description": "x",
            "privileges": ["vm.read", "vm.migrate", "vm.power"],
            "condition": { "office": true },
        });
        assert_eq!(
            paths::<RoleSpec>(role.clone()),
            ["condition", "privileges[vm.migrate]"]
        );
        let role = read::<RoleSpec>(role).unwrap().value;
        assert_eq!(role.privileges.len(), 2);

        let grant = json!({
            "project": "lab",
            "ceilings": { "maxVms": 3, "maxGpus": 1, "nodes": { "racks": ["a"] } },
        });
        assert_eq!(
            paths::<GrantSpec>(grant),
            ["ceilings.maxGpus", "ceilings.nodes"]
        );
    }

    #[test]
    fn a_wrong_value_and_an_unknown_one_that_is_needed_are_errors() {
        let acl = |subject: Value| json!({ "path": "/", "role": "viewer", "subject": subject });
        assert!(read::<AclSpec>(acl(json!({ "user": "bob" }))).is_ok());
        for bad in [
            json!({ "robot": "r2" }),
            json!({ "service": { "name": "nix" } }),
            json!(7),
        ] {
            assert!(read::<AclSpec>(acl(bad.clone())).is_err(), "{bad}");
        }
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    enum Shape {
        Plain,
        Sized { size: u8 },
        Many(Vec<Leaf>),
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields, default)]
    struct Leaf {
        flag: bool,
        shape: Option<Shape>,
        next: Option<Box<Leaf>>,
        named: std::collections::BTreeMap<roost_types::Name, Leaf>,
    }

    impl Default for Leaf {
        fn default() -> Self {
            Self {
                flag: true,
                shape: None,
                next: None,
                named: [].into(),
            }
        }
    }

    fn leaf() -> impl Strategy<Value = Leaf> {
        let end = (any::<bool>(), prop::option::of(any::<u8>())).prop_map(|(flag, size)| Leaf {
            flag,
            shape: Some(size.map_or(Shape::Plain, |size| Shape::Sized { size })),
            ..Leaf::default()
        });
        end.prop_recursive(4, 24, 3, |inner| {
            let named = prop::collection::btree_map("[a-c]", inner.clone(), 0..3);
            let many = prop::option::of(prop::collection::vec(inner.clone(), 0..3));
            (prop::option::of(inner), named, many).prop_map(|(next, named, many)| Leaf {
                next: next.map(Box::new),
                shape: many.map(Shape::Many),
                named: (named.into_iter())
                    .map(|(name, leaf)| (name.parse().unwrap(), leaf))
                    .collect(),
                ..Leaf::default()
            })
        })
    }

    /// Adds a field that nobody knows to every struct, and counts them.
    fn add_fields(value: &mut Value, added: &mut usize) {
        match value {
            Value::Object(fields) => {
                fields
                    .values_mut()
                    .for_each(|field| add_fields(field, added));
                if fields.contains_key("flag") {
                    fields.insert("later".into(), json!({ "a": [1] }));
                    *added += 1;
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| add_fields(item, added)),
            _ => {}
        }
    }

    proptest! {
        /// Nothing that is known gets lost, and nothing that is unknown stays unnamed.
        #[test]
        fn only_what_is_unknown_is_left_out(leaf in leaf()) {
            let mut value = serde_json::to_value(&leaf).unwrap();
            prop_assert_eq!(prune::<Leaf>(value.clone()), (value.clone(), BTreeSet::new()));

            let mut added = 0;
            add_fields(&mut value, &mut added);
            let read = read::<Leaf>(value).unwrap();
            prop_assert_eq!(read.value, leaf);
            prop_assert_eq!(read.unknown.len(), added);
            prop_assert!(read.unknown.iter().all(|path| path.ends_with("later")));
        }

        #[test]
        fn hostile_json_never_panics(text in "[\\[\\]{}\",:a-z0-9]{0,60}") {
            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                let _ = read::<Leaf>(value.clone());
                let _ = read::<GrantSpec>(value);
            }
        }
    }
}
