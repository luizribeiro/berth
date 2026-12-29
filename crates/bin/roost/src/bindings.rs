//! Which operations each command is for.
//!
//! A command with the name of an operation is for that one, and has to say nothing. Every other
//! command has a row in `bindings` of the module that declares it. A test writes them all to
//! `commands.json`, from which `just features` knows what a command is for. The tests with a fake
//! node fail for a command that changes anything else, or that ends well without any of its
//! operations.

use std::{collections::BTreeMap, fmt::Display};

use clap::{Arg, Command};
use roost_api::{Collection, OPS, Op};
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

fn runnable<'a>(command: &'a Command, prefix: &str, found: &mut BTreeMap<String, &'a Command>) {
    for command in command.get_subcommands().filter(|sub| !sub.is_hide_set()) {
        let name = format!("{prefix}{}", command.get_name());
        runnable(command, &format!("{name}."), found);
        if !command.is_subcommand_required_set() {
            found.insert(name, command);
        }
    }
}

/// The arguments of a command as people write them, such as `--output -o table|json`.
fn arguments(command: &Command) -> Vec<String> {
    let spell = |arg: &Arg| {
        let mut words = Vec::from_iter(arg.get_long().map(|long| format!("--{long}")));
        words.extend(arg.get_short().map(|short| format!("-{short}")));
        if arg.is_positional() {
            let names = arg.get_value_names().unwrap_or_default();
            let name = names
                .first()
                .map_or(arg.get_id().as_str(), |name| name.as_str());
            words.push(format!("<{name}>"));
        }
        let choices = arg.get_possible_values();
        if arg.get_action().takes_values() && !choices.is_empty() {
            let choices = choices.iter().map(|choice| choice.get_name());
            words.push(Vec::from_iter(choices).join("|"));
        }
        words.join(" ")
    };
    let seen = command.get_arguments().filter(|arg| !arg.is_hide_set());
    seen.map(spell).collect()
}

/// What `commands.json` has to say, or what is wrong with the bindings.
pub fn inventory(root: &Command, bindings: &[Binding]) -> Result<String, String> {
    let mut commands = BTreeMap::new();
    runnable(root, "", &mut commands);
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
    for (name, command) in &commands {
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
        let aliases: Vec<_> = command.get_all_aliases().collect();
        entries.push(object(&[
            ("path", &json!(name)),
            ("aliases", &json!(aliases)),
            ("operations", &json!(operations)),
            ("reason", &json!(reason)),
            ("args", &json!(arguments(command))),
        ]));
    }
    // A line for each entry, so that a difference shows only what changed.
    let commands = entries.join(",\n");
    let args = json!(arguments(root));
    Ok(format!(
        "{{\n\"args\": {args},\n\"commands\": [\n{commands}\n]\n}}\n"
    ))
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
        let vm = vm.subcommand(Command::new("try"));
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
    fn a_binding_is_about_one_command() {
        let known = bind("vm.try", &VM_GET);
        let unknown = [known.clone(), bind("vm.tried", &VM_GET)];
        assert_eq!(problem(&unknown), "vm.tried: there is no such command");
        let twice = [known.clone(), known];
        assert_eq!(problem(&twice), "vm.try: bound twice");
    }

    #[test]
    fn a_command_with_the_name_of_an_operation_is_for_it() {
        let root = Command::new("roost").subcommand(Command::new("vm.start"));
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
        let start = Command::new("start").alias("boot");
        let start = start.arg(clap::arg!(no_wait: -n --"no-wait"));
        let start = start.arg(clap::arg!(<to> "").value_parser(["on", "off"]));
        let vm = Command::new("vm").subcommand_required(true);
        let vm = vm.subcommands([start, Command::new("help"), Command::new("old").hide(true)]);
        let expected = r#"{
"args": [],
"commands": [
{"path":"vm.help","reason":"why"},
{"path":"vm.start","aliases":["boot"],"operations":["vm.start"],"args":["--no-wait -n","<to> on|off"]}
]
}
"#;
        let root = Command::new("roost").subcommand(vm);
        let found = inventory(&root, &[local("vm.help", "why")]);
        assert_eq!(found.as_deref(), Ok(expected));
    }
}
