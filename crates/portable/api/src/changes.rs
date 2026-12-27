use serde_json::Value;

/// Only field names may appear in a change report, since the values can be secrets.
/// A missing optional field is equivalent to null. An array is replaced as a unit.
pub fn changed_fields(before: &Value, after: &Value, path: &str, found: &mut Vec<String>) {
    let (Value::Object(old), Value::Object(new)) = (before, after) else {
        if before != after {
            found.push(path.to_owned());
        }
        return;
    };
    let added = new.keys().filter(|key| !old.contains_key(*key));
    for key in old.keys().chain(added) {
        let field = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        changed_fields(
            old.get(key).unwrap_or(&Value::Null),
            new.get(key).unwrap_or(&Value::Null),
            &field,
            found,
        );
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn changes_are_relative_to_the_resource_and_keep_each_array_whole() {
        let before = json!({"cpu": {"count": 1}, "model": null, "disks": [{"serial": "old"}]});
        let after = json!({"cpu": {"count": 2}, "disks": [{"serial": "new"}], "seed": null});
        let mut fields = Vec::new();
        changed_fields(&before, &after, "spec", &mut fields);
        assert_eq!(fields, ["spec.cpu.count", "spec.disks"]);
    }
}
