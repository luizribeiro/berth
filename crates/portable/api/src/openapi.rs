use std::sync::LazyLock;

use roost_auth::GuestExposure;
use schemars::{Schema, SchemaGenerator, generate::SchemaSettings};
use serde_json::{Map, Value, json};

use crate::{
    AuthKind, MANAGER_HEADER, OPS, OpScope, OpSpec, PROOF_HEADER, PayloadKind, Problem, ops,
    payload::json_schema,
};

static DOCUMENT: LazyLock<Value> = LazyLock::new(assemble);

/// The OpenAPI 3.1 document, assembled from [`OPS`]. What an operation requires is in extensions
/// that start with `x-roost-`.
///
/// Assembling it takes milliseconds, and roostd answers with it to whoever asks.
pub fn openapi() -> &'static Value {
    &DOCUMENT
}

fn assemble() -> Value {
    let mut settings = SchemaSettings::draft2020_12();
    settings.definitions_path = "/components/schemas".into();
    let mut generator = settings.into_generator();

    let problem = json_schema::<Problem>(&mut generator);
    let mut paths = Map::new();
    for op in OPS.iter() {
        let item = paths
            .entry(op.path.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        item[op.method.key().to_ascii_lowercase()] = operation(op, &mut generator);
    }
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Roost",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Names are unique within a project; `{vm}` also accepts an id. \
                Requests to a node are signed by a device, a token or another node, or come over \
                the node's own socket.",
        },
        "paths": paths,
        "components": {
            "schemas": generator.take_definitions(true),
            "responses": {
                "Problem": {
                    "description": "The request failed. `code` says why.",
                    "content": { "application/problem+json": { "schema": problem } },
                },
            },
            "securitySchemes": {
                "proof": {
                    "type": "apiKey",
                    "in": "header",
                    "name": PROOF_HEADER,
                    "description": "A signed request proof. Not needed on the local socket.",
                },
            },
        },
        "security": [{ "proof": [] }, {}],
    })
}

fn operation(op: &OpSpec, generator: &mut SchemaGenerator) -> Value {
    let (group, _) = op.id.split_once('.').unwrap_or((op.id, ""));
    let mut operation = json!({
        "operationId": op.id,
        "summary": op.summary,
        "tags": [group],
        "parameters": parameters(op, generator),
        "responses": {
            op.success.to_string(): response(op, generator),
            "default": { "$ref": "#/components/responses/Problem" },
        },
        "x-roost-auth": auth(op),
        "x-roost-privilege": op.privilege,
        "x-roost-target": op.target,
        "x-roost-guest": match op.guest {
            GuestExposure::Never => "never",
            GuestExposure::SelfOnly => "self",
            GuestExposure::Granted => "granted",
        },
        "x-roost-runs-on": match op.scope {
            OpScope::Local => "any",
            OpScope::Home => "home",
            OpScope::Host => "host",
            OpScope::Place => "chosen",
            OpScope::Fanout => "all",
        },
    });
    let uses = op.asks_for();
    if !uses.is_empty() {
        operation["x-roost-uses"] = json!(uses);
    }
    if let Some((target, privilege)) = op.alternate {
        operation["x-roost-alternate"] = json!({ "target": target, "privilege": privilege });
    }
    if op.auth == AuthKind::Public {
        operation["security"] = json!([]);
    }
    if let Some(content) = content(op.body, (op.request_schema)(generator)) {
        operation["requestBody"] = json!({ "required": true, "content": content });
    }
    operation
}

fn auth(op: &OpSpec) -> &'static str {
    match op.auth {
        AuthKind::Public => "public",
        AuthKind::Invite => "invite",
        AuthKind::Authority => "authority",
        AuthKind::LocalAdmin => "localAdmin",
        AuthKind::Node => "node",
        AuthKind::Principal => "principal",
    }
}

fn response(op: &OpSpec, generator: &mut SchemaGenerator) -> Value {
    let description = match op.reply {
        PayloadKind::Empty => "Done",
        PayloadKind::Upgrade => "The connection becomes a WebSocket",
        PayloadKind::Ndjson => "One JSON document per line",
        PayloadKind::Json | PayloadKind::Bytes => "The result",
    };
    let mut response = json!({ "description": description });
    if let Some(content) = content(op.reply, (op.response_schema)(generator)) {
        response["content"] = content;
    }
    response
}

fn content(kind: PayloadKind, schema: Option<Schema>) -> Option<Value> {
    let media = match kind {
        PayloadKind::Empty | PayloadKind::Upgrade => return None,
        PayloadKind::Json => "application/json",
        PayloadKind::Ndjson => "application/x-ndjson",
        PayloadKind::Bytes => "application/octet-stream",
    };
    let schema = schema.map_or_else(|| json!({}), |schema| json!({ "schema": schema }));
    Some(json!({ media: schema }))
}

fn parameters(op: &OpSpec, generator: &mut SchemaGenerator) -> Vec<Value> {
    let mut parameters: Vec<_> = (op.path_schemas)(generator)
        .into_iter()
        .map(|(name, schema)| {
            json!({ "name": name, "in": "path", "required": true, "schema": schema })
        })
        .collect();

    parameters.extend(query(op));

    let header = |name: &str, description: &str| {
        json!({
            "name": name,
            "in": "header",
            "description": description,
            "schema": { "type": "string" },
        })
    };
    let nix = "`nix` is the configuration of the node on whose socket the request comes, and \
               `nix@<id>` that of another one.";
    if op.guards_manager() && op.scope == OpScope::Home {
        let text = "Whoever manages the object, such as `nix`";
        parameters.push(header(MANAGER_HEADER, text));
    } else if op.guards_manager() {
        let text = format!("Whoever manages the object, such as `tofu`. {nix}");
        parameters.push(header(MANAGER_HEADER, &text));
    } else if [ops::VM_CREATE.spec.id, ops::PLACEMENT_PLAN.spec.id].contains(&op.id) {
        let text = format!(
            "Whoever will manage the VM, such as `tofu`. {nix} The VM is persistent if nothing \
             else is said about its lifetime, whatever the defaults are."
        );
        parameters.push(header(MANAGER_HEADER, &text));
    }
    if op.takes_version() {
        let mut version = header("if-match", "Refuse if the object has another version");
        if op.requires_version() {
            version["required"] = json!(true);
        }
        parameters.push(version);
    }
    parameters
}

/// The query is one struct in Rust and one parameter per field in OpenAPI.
fn query(op: &OpSpec) -> Vec<Value> {
    let mut settings = SchemaSettings::draft2020_12();
    settings.inline_subschemas = true;
    let schema = (op.query_schema)(&mut settings.into_generator());
    let required = schema
        .as_ref()
        .and_then(|schema| schema.get("required")?.as_array());
    let fields = schema
        .as_ref()
        .and_then(|schema| schema.get("properties")?.as_object());
    fields
        .into_iter()
        .flatten()
        .map(|(name, field)| {
            let mut field = field.clone();
            let description = field
                .as_object_mut()
                .and_then(|field| field.remove("description"));
            let mut parameter = json!({ "name": name, "in": "query", "schema": field });
            if required.is_some_and(|names| names.iter().any(|field| field == name)) {
                parameter["required"] = json!(true);
            }
            if let Some(description) = description {
                parameter["description"] = description;
            }
            parameter
        })
        .collect()
}
