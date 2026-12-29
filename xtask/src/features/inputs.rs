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
    for name in ["roost", "roostop", "roostd"] {
        let program = read(&format!("crates/bin/{name}/commands.json"))?;
        commands(name, &program, &mut found)?;
    }
    Ok(found)
}

/// Each command spelling accepts the same arguments. Globals belong to the binary.
fn commands(binary: &str, program: &Value, found: &mut BTreeSet<String>) -> Result<()> {
    let commands = program["commands"].as_array().context("no commands")?;
    let mut add = |name: String, command: &Value| -> Result<()> {
        for argument in command["args"].as_array().into_iter().flatten() {
            let argument = argument.as_str().context("no argument")?;
            found.insert(format!("{name} {argument}"));
        }
        found.insert(name);
        Ok(())
    };
    add(binary.into(), program)?;
    for command in commands {
        let aliases = command["aliases"].as_array().into_iter().flatten();
        for path in std::iter::once(&command["path"]).chain(aliases) {
            let path = path.as_str().context("no command name")?.replace('.', " ");
            add(format!("{binary} {path}"), command)?;
        }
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
            let name = format!("{id} {} {}", text("in")?, text("name")?);
            fields(types, &[], &name, &parameter["schema"], found);
            found.insert(name);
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
            "$defs" | "default" | "examples" | "example" | "not" => {}
            "const" | "enum" => {
                let choices = match part {
                    Value::Array(choices) if word == "enum" => choices.as_slice(),
                    _ => std::slice::from_ref(part),
                };
                for choice in choices {
                    if choice.is_string() {
                        found.insert(format!("{at}={choice}"));
                    }
                }
            }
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
    fn only_literal_string_choices_are_inputs() -> Result<()> {
        let schema = json!({
            "$defs": {},
            "properties": {
                "mode": {
                    "enum": ["on", "off", null],
                    "examples": [{"const": "arbitrary"}],
                    "not": {"const": "invalid"},
                },
                "pair": {"const": ["first", "second"]},
            },
        });
        let mut found = BTreeSet::new();
        document("config", &schema, &mut found)?;
        assert_eq!(
            Vec::from_iter(found),
            [
                "config mode",
                r#"config mode="off""#,
                r#"config mode="on""#,
                "config pair"
            ]
        );
        Ok(())
    }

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
                "parameters": [
                    {"in": "query", "name": "dryRun"},
                    {"in": "query", "name": "arch", "schema": named("Arch")},
                ],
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
            "args": ["--output", "-o", "-o json"],
            "commands": [{"path": "vm.move", "aliases": ["vm.mv"], "args": ["<VM>", "--to"]}],
        });

        let mut found = BTreeSet::new();
        operations(&api, &mut found)?;
        document("manifest", &manifest, &mut found)?;
        commands("roost", &program, &mut found)?;
        let expected = [
            "manifest vms",
            "manifest vms.*.behind",
            "roost",
            "roost --output",
            "roost -o",
            "roost -o json",
            "roost vm move",
            "roost vm move --to",
            "roost vm move <VM>",
            "roost vm mv",
            "roost vm mv --to",
            "roost vm mv <VM>",
            "vm.create arch",
            r#"vm.create arch="arm64""#,
            "vm.create disks",
            "vm.create disks.*.size",
            "vm.create nics",
            "vm.create nics.*.behind",
            "vm.create query arch",
            r#"vm.create query arch="arm64""#,
            "vm.create query dryRun",
            "vm.create source",
            "vm.create source.url",
            r#"vm.create source="blank""#,
        ];
        assert_eq!(Vec::from_iter(found), expected);
        Ok(())
    }
}
