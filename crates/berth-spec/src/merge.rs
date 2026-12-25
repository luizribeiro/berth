use serde_json::{Map, Value};

/// How a patch changes one part of a spec.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rule {
    /// Field by field.
    Fields,
    /// As a whole, because the value is one choice of several. Of two, merging would make a value
    /// with both, which means nothing.
    Whole,
    /// Field by field, but `{}` says that there are none.
    NoneIfEmpty,
}

const CHOICES: [&[&str]; 2] = [&["disks", "*", "source"], &["placement", "target"]];
const MAPS_THAT_CAN_BE_EMPTY: [&[&str]; 1] = [&["nics"]];

fn rule(path: &[String]) -> Rule {
    let is = |pattern: &&[&str]| {
        pattern.len() == path.len()
            && (pattern.iter().zip(path)).all(|(want, have)| *want == "*" || want == have)
    };
    if CHOICES.iter().any(is) {
        Rule::Whole
    } else if MAPS_THAT_CAN_BE_EMPTY.iter().any(is) {
        Rule::NoneIfEmpty
    } else {
        Rule::Fields
    }
}

/// Changes the JSON form of a [`crate::VmSpec`] by a JSON merge patch (RFC 7396), with two
/// exceptions: where a spec has one choice of several, like the source of a disk, the patch
/// replaces all of it, and `{"nics": {}}` takes all networks away.
pub fn merge(target: &mut Value, patch: Value) {
    merge_at(target, patch, &mut Vec::new());
}

fn merge_at(target: &mut Value, patch: Value, path: &mut Vec<String>) {
    let rule = rule(path);
    let patch = match patch {
        Value::Object(patch) if rule == Rule::NoneIfEmpty && patch.is_empty() => {
            *target = Value::Object(patch);
            return;
        }
        Value::Object(patch) => patch,
        other => {
            *target = other;
            return;
        }
    };
    if rule == Rule::Whole || !target.is_object() {
        *target = Value::Object(Map::new());
    }
    let Value::Object(target) = target else {
        return;
    };
    for (name, value) in patch {
        if value.is_null() {
            target.remove(&name);
            continue;
        }
        path.push(name.clone());
        merge_at(target.entry(name).or_insert(Value::Null), value, path);
        path.pop();
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    fn merged(mut target: Value, patch: Value) -> Value {
        merge(&mut target, patch);
        target
    }

    #[test]
    fn the_examples_of_rfc_7396() {
        let table = [
            (json!({"a": "b"}), json!({"a": "c"}), json!({"a": "c"})),
            (
                json!({"a": "b"}),
                json!({"b": "c"}),
                json!({"a": "b", "b": "c"}),
            ),
            (json!({"a": "b"}), json!({"a": null}), json!({})),
            (
                json!({"a": "b", "b": "c"}),
                json!({"a": null}),
                json!({"b": "c"}),
            ),
            (json!({"a": ["b"]}), json!({"a": "c"}), json!({"a": "c"})),
            (json!({"a": "c"}), json!({"a": ["b"]}), json!({"a": ["b"]})),
            (
                json!({"a": {"b": "c"}}),
                json!({"a": {"b": "d", "c": null}}),
                json!({"a": {"b": "d"}}),
            ),
            (
                json!({"a": [{"b": "c"}]}),
                json!({"a": [1]}),
                json!({"a": [1]}),
            ),
            (json!(["a", "b"]), json!(["c", "d"]), json!(["c", "d"])),
            (json!({"a": "b"}), json!(["c"]), json!(["c"])),
            (json!({"a": "foo"}), json!(null), json!(null)),
            (json!({"a": "foo"}), json!("bar"), json!("bar")),
            (
                json!({"e": null}),
                json!({"a": 1}),
                json!({"e": null, "a": 1}),
            ),
            (
                json!([1, 2]),
                json!({"a": "b", "c": null}),
                json!({"a": "b"}),
            ),
            (
                json!({}),
                json!({"a": {"bb": {"ccc": null}}}),
                json!({"a": {"bb": {}}}),
            ),
        ];
        for (target, patch, expected) in table {
            assert_eq!(
                merged(target.clone(), patch.clone()),
                expected,
                "{target} {patch}"
            );
        }
    }

    #[test]
    fn a_choice_is_replaced_and_the_rest_of_the_disk_stays() {
        let spec = json!({
            "disks": {"root": {"sizeGib": 9, "source": {"volume": "old"}}},
            "placement": {"target": {"node": "attic"}, "spread": true},
        });
        let patch = json!({
            "disks": {"root": {"source": {"image": "debian"}}},
            "placement": {"target": {"pool": "rack"}},
        });
        let expected = json!({
            "disks": {"root": {"sizeGib": 9, "source": {"image": "debian"}}},
            "placement": {"target": {"pool": "rack"}, "spread": true},
        });
        assert_eq!(merged(spec, patch), expected);
    }

    #[test]
    fn no_network_is_not_the_same_as_no_change() {
        let spec = json!({"nics": {"lan": {"network": "user"}}});
        let with = |patch| merged(spec.clone(), patch);
        assert_eq!(with(json!({"nics": {}})), json!({"nics": {}}));
        assert_eq!(with(json!({"nics": null})), json!({}));
        assert_eq!(with(json!({})), spec);
        assert_eq!(
            with(json!({"nics": {"lan": {"mac": "x"}}})),
            json!({"nics": {"lan": {"network": "user", "mac": "x"}}})
        );
        // Only the networks of a VM can be said to be none.
        let disks = json!({"disks": {"root": {}}});
        assert_eq!(merged(disks.clone(), json!({"disks": {}})), disks);
    }

    /// The patch that turns one value into another, as in RFC 7396.
    fn difference(from: &Value, to: &Value) -> Value {
        let (Value::Object(from), Value::Object(to)) = (from, to) else {
            return to.clone();
        };
        let gone = from.keys().filter(|name| !to.contains_key(*name));
        let mut patch: Map<_, _> = gone.map(|name| (name.clone(), Value::Null)).collect();
        for (name, value) in to {
            match from.get(name) {
                Some(old) if old == value => {}
                Some(old) => drop(patch.insert(name.clone(), difference(old, value))),
                None => drop(patch.insert(name.clone(), value.clone())),
            }
        }
        Value::Object(patch)
    }

    fn value() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            any::<bool>().prop_map(Value::from),
            any::<u8>().prop_map(Value::from),
            "[a-c]{0,2}".prop_map(Value::from),
        ];
        leaf.prop_recursive(4, 24, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..3).prop_map(Value::from),
                prop::collection::btree_map("[a-d]", inner, 0..4)
                    .prop_map(|fields| Value::Object(fields.into_iter().collect())),
            ]
        })
    }

    proptest! {
        #[test]
        fn merging_the_difference_gives_the_target(from in value(), to in value()) {
            prop_assert_eq!(merged(from.clone(), difference(&from, &to)), to);
        }

        /// Sending a patch twice changes nothing more.
        #[test]
        fn a_patch_can_be_repeated(target in value(), patch in value(), choice in any::<bool>()) {
            let patch = if choice { json!({"nics": patch}) } else { patch };
            let once = merged(target, patch.clone());
            prop_assert_eq!(merged(once.clone(), patch), once);
        }
    }
}
