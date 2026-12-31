use std::collections::BTreeSet;

use roost_api::{AuthKind, IfMatch, OPS, OpSpec, openapi};
use serde_json::Value;

fn references<'a>(value: &'a Value, found: &mut BTreeSet<&'a str>) {
    match value {
        Value::Object(fields) => {
            if let Some(reference) = fields.get("$ref").and_then(Value::as_str) {
                found.insert(reference);
            }
            fields.values().for_each(|field| references(field, found));
        }
        Value::Array(items) => items.iter().for_each(|item| references(item, found)),
        _ => {}
    }
}

fn documented(op: &OpSpec) -> &'static Value {
    &openapi()["paths"][op.path][op.method.key().to_ascii_lowercase()]
}

#[test]
fn a_version_is_required_exactly_where_the_declaration_says_so() {
    for op in OPS.iter() {
        let parameters = documented(op)["parameters"].as_array().unwrap();
        let version = parameters.iter().find(|given| given["name"] == "if-match");
        let is_required = version.map(|version| &version["required"]);
        match op.version {
            IfMatch::Never => assert_eq!(is_required, None, "{op:?}"),
            IfMatch::Optional => assert_eq!(is_required, Some(&Value::Null), "{op:?}"),
            IfMatch::Required(_) => assert_eq!(is_required, Some(&Value::Bool(true)), "{op:?}"),
        }
    }
}

#[test]
fn rights_are_in_the_order_of_the_checks() {
    for (id, expected) in [
        ("volume.put", &["storage.use", "volume.read"][..]),
        ("vm.rename", &["vm.create", "vm.read"]),
        // The storage service asks for the last two, once it has the permit.
        (
            "image.put",
            &["storage.use", "image.read", "image.use", "storage.modify"],
        ),
    ] {
        let op = roost_api::find(id).unwrap();
        let listed = &documented(op)["x-roost-uses"];
        assert_eq!(*listed, serde_json::json!(expected), "{id}");
    }
}

#[test]
fn exporting_image_bytes_requires_a_pin_and_permission_to_use_the_image() {
    let document = openapi();
    let export = &document["paths"]["/v1/images/{image}/content"]["get"];
    assert_eq!(export["operationId"], "image.export");
    assert_eq!(export["x-roost-privilege"], "image.read");
    assert_eq!(export["x-roost-guest"], "never");
    assert_eq!(export["parameters"][1]["name"], "sha256");
    assert_eq!(export["parameters"][1]["required"], true);
    let op = roost_api::find("image.export").unwrap();
    assert_eq!(op.uses(), [roost_auth::Privilege::ImageUse]);
    assert_eq!(op.auth, AuthKind::Principal);
    let content = roost_api::find("image.content").unwrap();
    assert_eq!(content.auth, AuthKind::Node);
}

#[test]
fn every_operation_is_in_the_document() {
    let document = openapi();
    let mut ids = BTreeSet::new();
    for op in OPS.iter() {
        let operation = &document["paths"][op.path][op.method.key().to_ascii_lowercase()];
        assert_eq!(operation["operationId"], op.id);
        assert!(operation["responses"][op.success.to_string()].is_object());
        assert_eq!(
            operation["requestBody"].is_object(),
            op.body != roost_api::PayloadKind::Empty,
            "{op:?}"
        );
        ids.insert(op.id);
    }
    let documented: usize = document["paths"]
        .as_object()
        .unwrap()
        .values()
        .map(|item| item.as_object().unwrap().len())
        .sum();
    assert_eq!(documented, ids.len());
}

#[test]
fn every_reference_resolves_and_every_schema_is_used() {
    let document = openapi();
    let mut found = BTreeSet::new();
    references(document, &mut found);
    for reference in &found {
        let pointer = reference.strip_prefix('#').unwrap();
        assert!(document.pointer(pointer).is_some(), "{reference}");
    }
    for name in document["components"]["schemas"]
        .as_object()
        .unwrap()
        .keys()
    {
        let reference = format!("#/components/schemas/{name}");
        assert!(found.contains(reference.as_str()), "{name} is unused");
    }
}

#[test]
fn parameters_come_from_the_path_and_the_query_type() {
    let document = openapi();
    let put = &document["paths"]["/v1/vms/{vm}"]["put"];
    let parameters: Vec<_> = put["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .map(|parameter| {
            let text = |field: &str| parameter[field].as_str().unwrap();
            format!("{} {}", text("in"), text("name"))
        })
        .collect();
    assert_eq!(
        parameters,
        [
            "path vm",
            "query adopt",
            "query dryRun",
            "query force",
            "query project",
            "query release",
            "header roost-manager",
            "header if-match",
        ]
    );
    assert_eq!(put["x-roost-privilege"], "vm.configure");
}

/// Where the VM may run depends on whether it stays.
#[test]
fn a_plan_takes_the_same_manager_as_the_create() {
    let document = openapi();
    let [create, plan] = ["/v1/vms", "/v1/placement/plan"].map(|path| {
        let parameters = document["paths"][path]["post"]["parameters"].as_array();
        let mut parameters = parameters.unwrap().iter();
        let manager = parameters.find(|parameter| parameter["name"] == "roost-manager");
        manager.unwrap()
    });
    assert_eq!(plan, create);
    let text = create["description"].as_str().unwrap();
    assert!(text.contains("persistent"), "{text}");
}
