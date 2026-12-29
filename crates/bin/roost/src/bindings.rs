//! Which operations each command is for.
//!
//! A command with the name of an operation is for that one, and has to say nothing. Every other
//! command has a row in `bindings` of the module that declares it. A test writes them all to
//! `commands.json`, from which `just features` knows what a command is for. The tests with a fake
//! node fail for a command that changes anything else, or that ends well without any of its
//! operations.

use std::{collections::BTreeMap, fmt::Display};

use clap::Command;
use roost_api::{Collection, OPS, Op};
use roost_forms::commands::{Invocation, arguments, document, runnable};
use serde_json::json;

#[derive(Clone, Debug)]
pub struct Binding {
    /// With a dot between levels.
    name: String,
    pub operations: Vec<&'static str>,
    reason: Option<&'static str>,
}

pub fn bind<P, Q, B, R>(name: &str, op: &Op<P, Q, B, R>) -> Binding {
    Binding {
        name: name.into(),
        operations: vec![op.spec.id],
        reason: None,
    }
}

/// A command that asks no node, and why it can do without.
pub fn local(name: &str, reason: &'static str) -> Binding {
    Binding {
        name: name.into(),
        operations: Vec::new(),
        reason: Some(reason),
    }
}

/// The commands that every kind of object has.
pub fn objects<R: Collection>(parent: &str) -> Vec<Binding> {
    vec![
        bind(&format!("{parent}.list"), &R::LIST),
        bind(&format!("{parent}.show"), &R::GET),
        bind(&format!("{parent}.set"), &R::PUT),
        bind(&format!("{parent}.delete"), &R::DELETE),
    ]
}

impl Binding {
    pub fn and<P, Q, B, R>(mut self, op: &Op<P, Q, B, R>) -> Self {
        self.operations.push(op.spec.id);
        self
    }

    /// What the operations alone do not tell about the command.
    pub fn note(mut self, reason: &'static str) -> Self {
        self.reason = Some(reason);
        self
    }
}

/// What `commands.json` has to say, or what is wrong with the bindings.
pub fn inventory(root: &Command, bindings: &[Binding]) -> Result<String, String> {
    let commands = runnable(root);
    let mut bound = BTreeMap::new();
    for binding in bindings {
        let name = &binding.name;
        if !commands.contains_key(name) {
            return Err(format!("{name}: there is no such command"));
        }
        if bound.insert(name, binding).is_some() {
            return Err(format!("{name}: bound twice"));
        }
    }
    let mut entries = Vec::new();
    for (name, Invocation { command, aliases }) in &commands {
        let named = OPS.iter().map(|op| op.id).find(|id| id == name);
        let (operations, reason) = match bound.get(name) {
            Some(row) => (row.operations.clone(), row.reason),
            None => (Vec::from_iter(named), None),
        };
        if operations.is_empty() && reason.is_none() {
            return Err(format!(
                "{name}: add a row for it to `bindings()` in the module that declares the command, \
                 such as `bind(\"{name}\", &ops::VM_GET)`"
            ));
        }
        // The catalogue would take the command and the operation for one feature.
        if named.is_some_and(|named| !operations.contains(&named)) {
            return Err(format!("{name}: it is not for the operation of its name"));
        }
        let about = command
            .get_about()
            .map(ToString::to_string)
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| format!("{name}: add a command description"))?;
        entries.push(object(&[
            ("path", &json!(name)),
            ("about", &json!(about)),
            ("aliases", &json!(aliases)),
            ("operations", &json!(operations)),
            ("reason", &json!(reason)),
            ("args", &json!(arguments(command))),
        ]));
    }
    Ok(document(root, &entries))
}

/// The members of a JSON object that say something.
fn object(members: &[(&str, &dyn Display)]) -> String {
    let mut said = Vec::new();
    for (name, value) in members {
        let value = value.to_string();
        if !["null", "[]"].contains(&value.as_str()) {
            said.push(format!("\"{name}\":{value}"));
        }
    }
    format!("{{{}}}", said.join(","))
}

mod tests {
    use roost_api::ops::{VM_GET, VM_START};

    use super::*;

    /// What is wrong with the bindings of `vm try`.
    fn problem(bindings: &[Binding]) -> String {
        let vm = Command::new("vm").subcommand_required(true);
        let vm = vm.subcommand(Command::new("try").about("Description"));
        let root = Command::new("roost").subcommand(vm);
        inventory(&root, bindings).err().unwrap_or_default()
    }

    #[test]
    fn a_command_has_to_say_what_it_is_for() {
        assert!(problem(&[]).starts_with("vm.try: add a row for it to `bindings()`"));
        assert_eq!(problem(&[bind("vm.try", &VM_GET)]), "");
        assert_eq!(problem(&[local("vm.try", "why")]), "");
    }

    #[test]
    fn the_catalogue_needs_a_description() {
        let root = Command::new("roost").subcommand(Command::new("vm.start"));
        assert_eq!(
            inventory(&root, &[]).unwrap_err(),
            "vm.start: add a command description"
        );
    }

    #[test]
    fn a_binding_is_about_one_command() {
        let known = bind("vm.try", &VM_GET);
        let unknown = [known.clone(), bind("vm.tried", &VM_GET)];
        assert_eq!(problem(&unknown), "vm.tried: there is no such command");
        let twice = [known.clone(), known];
        assert_eq!(problem(&twice), "vm.try: bound twice");
    }

    #[test]
    fn a_command_with_the_name_of_an_operation_is_for_it() {
        let root = Command::new("roost").subcommand(Command::new("vm.start").about("Description"));
        let problem = |rows: &[Binding]| inventory(&root, rows).err().unwrap_or_default();
        assert_eq!(problem(&[]), "");
        assert_eq!(problem(&[bind("vm.start", &VM_START)]), "");
        let other = "vm.start: it is not for the operation of its name";
        assert_eq!(problem(&[bind("vm.start", &VM_GET)]), other);
        assert_eq!(problem(&[local("vm.start", "why")]), other);
        assert_eq!(problem(&[bind("vm.start", &VM_GET).and(&VM_START)]), "");
    }

    #[test]
    fn the_inventory_has_a_line_for_each_command() {
        let start = Command::new("start").alias("boot").about("Start a VM");
        let start = start.arg(clap::arg!(no_wait: -n --"no-wait"));
        let start = start.arg(clap::arg!(<to> "").value_parser(["on", "off"]));
        let vm = Command::new("vm").subcommand_required(true);
        let vm = vm.subcommands([
            start,
            Command::new("help").about("Description"),
            Command::new("old").hide(true),
        ]);
        let expected = r#"{
"args": [],
"commands": [
{"path":"vm.help","about":"Description","reason":"why"},
{"path":"vm.start","about":"Start a VM","aliases":["vm.boot"],"operations":["vm.start"],"args":["--no-wait","-n","<to> on","<to> off","<to>"]}
]
}
"#;
        let root = Command::new("roost").subcommand(vm);
        let found = inventory(&root, &[local("vm.help", "why")]);
        assert_eq!(found.as_deref(), Ok(expected));
    }
}
