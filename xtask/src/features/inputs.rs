//! The names of all inputs. Whoever removes one breaks what somebody has written, and the list shows it.

use std::{collections::BTreeSet, fs, path::Path};

use anyhow::{Context as _, Result};
use serde_json::{Map, Value};

use crate::schema::{MANIFEST, OPENAPI};

/// Reads the generated files that say what Roost takes.
pub(super) fn read(root: &Path) -> Result<BTreeSet<String>> {
    let read = |path: &str| -> Result<Value> {
        let text = fs::read(root.join(path)).with_context(|| path.to_owned())?;
        Ok(serde_json::from_slice(&text)?)
    };
    let mut found = BTreeSet::new();
    operations(&read(OPENAPI)?, &mut found)?;
    document("manifest", &read(MANIFEST)?, &mut found)?;
    let config = read("crates/daemon/service/config.schema.json")?;
    document("node.toml", &config, &mut found)?;
    commands(&read("crates/bin/roost/commands.json")?, &mut found)?;
    Ok(found)
}

/// Every command of `roost` with its arguments, and the global ones without a command.
fn commands(program: &Value, found: &mut BTreeSet<String>) -> Result<()> {
    let commands = program["commands"].as_array().context("no commands")?;
    for command in commands.iter().chain([program]) {
        let path = command["path"].as_str();
        let name = path.map_or("roost".into(), |path| {
            format!("roost {}", path.replace('.', " "))
        });
        for argument in command["args"].as_array().into_iter().flatten() {
            let argument = argument.as_str().and_then(|text| text.split(' ').next());
            found.insert(format!("{name} {}", argument.context("no name")?));
        }
        found.insert(name);
    }
    Ok(())
}

/// The parameters and bodies of all operations that a client can use.
fn operations(api: &Value, found: &mut BTreeSet<String>) -> Result<()> {
    let types = &api["components"]["schemas"];
    let types = types.as_object().context("no types")?;
    let paths = api["paths"].as_object().context("no paths")?;
    let operations = paths.values().filter_map(Value::as_object);
    let operations = operations.flat_map(Map::values);
    for operation in operations.filter(|operation| operation["x-roost-auth"] != "node") {
        let id = operation["operationId"].as_str().context("no name")?;
        for parameter in operation["parameters"].as_array().into_iter().flatten() {
            let text = |k: &str| parameter[k].as_str().context("no name");
            found.insert(format!("{id} {} {}", text("in")?, text("name")?));
        }
        fields(types, &[], id, &operation["requestBody"], found);
    }
    Ok(())
}

fn document(name: &str, schema: &Value, found: &mut BTreeSet<String>) -> Result<()> {
    let types = schema["$defs"].as_object().context("no types")?;
    fields(types, &[], name, schema, found);
    Ok(())
}

/// Adds the fields in a schema. `at` is the input so far, and `way` has the types around it.
fn fields(
    types: &Map<String, Value>,
    way: &[&str],
    at: &str,
    schema: &Value,
    found: &mut BTreeSet<String>,
) {
    for part in schema.as_array().into_iter().flatten() {
        fields(types, way, at, part, found);
    }
    for (word, part) in schema.as_object().into_iter().flatten() {
        let parts = part.as_object().into_iter().flatten();
        let each = format!("{at}.*");
        match word.as_str() {
            "$defs" | "const" | "default" | "enum" | "examples" => {}
            "$ref" => {
                let path = part.as_str().unwrap_or_default();
                let name = path.rsplit('/').next().unwrap_or_default();
                if !way.contains(&name) {
                    let way = [way, &[name]].concat();
                    fields(types, &way, at, &types[name], found);
                }
            }
            "properties" => {
                for (name, part) in parts {
                    let dot = if at.contains(' ') { '.' } else { ' ' };
                    let input = format!("{at}{dot}{name}");
                    fields(types, way, &input, part, found);
                    found.insert(input);
                }
            }
            "patternProperties" => {
                parts.for_each(|(_, part)| fields(types, way, &each, part, found));
            }
            "additionalProperties" | "items" => fields(types, way, &each, part, found),
            _ => fields(types, way, at, part, found),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_input_has_the_name_of_what_takes_it_and_the_way_to_it() -> Result<()> {
        let named = |name: &str| json!({"$ref": format!("#/components/schemas/{name}")});
        let object = |fields: Value| json!({"type": "object", "properties": fields});
        let types = json!({
            "Spec": object(json!({
                "arch": named("Arch"),
                "disks": {"type": "array", "items": object(json!({"size": {"type": "integer"}}))},
                "nics": {"patternProperties": {"^n": named("Nic")}},
                "source": {"oneOf": [{"const": "blank"}, object(json!({"url": {}}))]},
            })),
            "Nic": object(json!({"behind": named("Nic")})),
            "Arch": {"enum": ["arm64"], "default": {"properties": {"no": {}}}},
        });
        let operation = |id: &str, auth: &str| {
            json!({
                "operationId": id,
                "x-roost-auth": auth,
                "parameters": [{"in": "query", "name": "dryRun"}],
                "requestBody": {"content": {"application/json": {"schema": named("Spec")}}},
            })
        };
        let api = json!({
            "paths": {"/vms": {
                "post": operation("vm.create", "principal"),
                "put": operation("noderpc.lease", "node"),
            }},
            "components": {"schemas": types},
        });
        let vms = json!({"additionalProperties": named("Nic")});
        let manifest = json!({"$defs": types, "properties": {"vms": vms}});
        let program = json!({
            "args": ["--output"],
            "commands": [{"path": "vm.move", "args": ["<VM>", "--to <NODE>"]}],
        });

        let mut found = BTreeSet::new();
        operations(&api, &mut found)?;
        document("manifest", &manifest, &mut found)?;
        commands(&program, &mut found)?;
        let expected = [
            "manifest vms",
            "manifest vms.*.behind",
            "roost",
            "roost --output",
            "roost vm move",
            "roost vm move --to",
            "roost vm move <VM>",
            "vm.create arch",
            "vm.create disks",
            "vm.create disks.*.size",
            "vm.create nics",
            "vm.create nics.*.behind",
            "vm.create query dryRun",
            "vm.create source",
            "vm.create source.url",
        ];
        assert_eq!(Vec::from_iter(found), expected);
        Ok(())
    }
}
