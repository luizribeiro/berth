use std::path::Path;

use anyhow::bail;
use roost_client::{
    Choice, ChosenBy, Client, ClientError, Context, DEFAULT_INSTANCE, Destination, GUEST_SOCKET,
    KeyKind, Selection, has_system_service,
};
use roost_fleet_core::NodeAddr;
use roost_types::{InstanceName, Name};
use serde::Serialize;
use serde_json::json;

use crate::{
    app::{App, uses_default_node},
    exit::{NoDaemon, not_found, usage},
    output::{self, Format, Row},
};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// List where commands can go: the fleets that this device knows, and this machine.
    List,
    /// Send commands there from now on.
    Use {
        /// A fleet by its name, `local` for your own node on this machine, or `system` for the
        /// system service of this machine.
        name: Destination,
    },
    /// Show what this device knows about a context. The current one when you give no name.
    Show { name: Option<Destination> },
}

#[cfg(test)]
pub fn bindings() -> Vec<crate::bindings::Binding> {
    use crate::bindings::{bind, local};
    vec![
        local("context.list", "reads the contexts of this device"),
        local("context.show", "reads a context of this device"),
        bind("context.use", &roost_api::ops::ROSTER_GET)
            .note("asks only if the saved context has no address that leads to the fleet"),
    ]
}

/// What tells one place from all others. A fleet can have the name of an instance.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Place {
    Context(Destination),
    Instance(InstanceName),
    Guest,
}

impl From<&Selection> for Place {
    fn from(selection: &Selection) -> Self {
        match selection {
            Selection::Context(name) => Self::Context(Destination::Fleet(name.clone())),
            Selection::Instance { .. } if selection.is_local() => Self::Context(Destination::Local),
            Selection::Instance { name, .. } => Self::Instance(name.clone()),
            Selection::System => Self::Context(Destination::System),
            Selection::Guest => Self::Guest,
        }
    }
}

impl Place {
    fn kind(&self) -> &'static str {
        match self {
            Self::Context(Destination::Fleet(_)) => "fleet",
            Self::Context(Destination::Local) => "local",
            Self::Context(Destination::System) => "system",
            Self::Instance(_) => "instance",
            Self::Guest => "guest",
        }
    }

    fn name(&self, app: &App) -> String {
        match self {
            Self::Context(context) => typed(app, context),
            Self::Instance(name) => name.to_string(),
            Self::Guest => "guest".to_owned(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Shown {
    /// Whether this command would go there, for whatever reason.
    current: bool,
    /// Whether commands go there that nothing else leads away.
    saved: bool,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    selected_by: Option<ChosenBy>,
    #[serde(flatten)]
    details: Details,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Details {
    /// The signing key is a path. What is in the file is never shown.
    Fleet(Box<Context>),
    Here {
        name: String,
    },
}

impl Row for Shown {
    const HEADER: &'static [&'static str] = &["CURRENT", "NAME", "KIND", "USER", "NODES", "FLEET"];

    fn cells(&self) -> Vec<String> {
        let mut cells = vec![
            if self.current { "*" } else { "" }.to_owned(),
            self.name().to_owned(),
            self.kind.to_owned(),
        ];
        if let Details::Fleet(context) = &self.details {
            cells.extend([
                context.user.to_string(),
                context.nodes.len().to_string(),
                context.fleet.to_string(),
            ]);
        }
        cells
    }
}

impl Shown {
    fn name(&self) -> &str {
        match &self.details {
            Details::Fleet(context) => context.name.as_str(),
            Details::Here { name } => name,
        }
    }
}

/// What is chosen for this command, and what is saved for all of them.
struct Chosen {
    current: Option<Place>,
    saved: Option<Place>,
}

impl Chosen {
    fn find(choice: Option<&Choice>, saved: Option<&Destination>) -> Self {
        Self {
            current: choice.map(|choice| (&choice.selection).into()),
            saved: saved.cloned().map(Place::Context),
        }
    }

    fn fleet(&self, context: Context) -> Shown {
        let place = Place::Context(Destination::Fleet(context.name.clone()));
        self.shown(&place, Details::Fleet(Box::new(context)))
    }

    fn here(&self, app: &App, place: &Place) -> Shown {
        let name = place.name(app);
        self.shown(place, Details::Here { name })
    }

    fn shown(&self, place: &Place, details: Details) -> Shown {
        Shown {
            current: self.current.as_ref() == Some(place),
            saved: self.saved.as_ref() == Some(place),
            kind: place.kind(),
            selected_by: None,
            details,
        }
    }
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    match command {
        Command::List => list(app),
        Command::Use { name } => select(app, name).await,
        Command::Show { name } => show(app, name),
    }
}

fn list(app: &App) -> anyhow::Result<()> {
    let saved = app.contexts.current()?;
    let fleets = app.contexts.list()?;
    // Whoever cannot go anywhere needs the list to see what else there is.
    let choice = app.choice_in_use();
    let in_use = choice.as_ref().ok().and_then(Option::as_ref);
    let chosen = Chosen::find(in_use, saved.as_ref());

    let mut here = vec![Place::Context(Destination::Local)];
    if has_system_service() || saved == Some(Destination::System) {
        here.push(Place::Context(Destination::System));
    }
    let is_fleet = |place: &Place| matches!(place, Place::Context(Destination::Fleet(_)));
    let other = (chosen.current.clone()).filter(|place| !is_fleet(place) && !here.contains(place));
    here.extend(other);
    let here: Vec<_> = here.iter().map(|place| chosen.here(app, place)).collect();

    let is_gone = |name: &Name| !fleets.iter().any(|context| context.name == *name);
    if let Some(Destination::Fleet(name)) = &saved
        && is_gone(name)
    {
        output::note(format!(
            "the saved context {name} is gone; `roost context use NAME` chooses another"
        ));
    }
    match &choice {
        Err(error) => output::warn(error),
        Ok(None) => output::note(format!("no context is in use; {}", app.first_steps())),
        Ok(Some(choice)) => match &choice.selection {
            Selection::Context(name) if is_gone(name) && choice.by != ChosenBy::Saved => {
                output::note(format!("{} names {name}, which is not here", choice.by));
            }
            _ => say_why(app, choice, saved.as_ref()),
        },
    }

    let selected_by = in_use.map(|choice| choice.by);
    let fleets = fleets.into_iter().map(|context| chosen.fleet(context));
    let items: Vec<_> = fleets.chain(here).collect();
    match app.format() {
        Format::Json => output::json(&json!({ "items": items, "selectedBy": selected_by })),
        Format::Table => output::rows(&items),
    }
}

async fn select(app: &App, asked: Destination) -> anyhow::Result<()> {
    let context = app.contexts.resolve(asked)?;
    if let Destination::Fleet(name) = &context {
        must_exist(app, name)?;
        if leads_nowhere(&app.contexts.get(name)?) {
            // Whoever made the fleet on this machine did so before anybody could reach it.
            let _ = catch_up(app, name).await;
        }
        if leads_nowhere(&app.contexts.get(name)?) {
            bail!(
                "nobody can reach the fleet of {name} from elsewhere yet: no node listens on an \
                 address, and there is no relay"
            );
        }
    }
    app.contexts.set_current(&context)?;
    let is_unused = say_if_unused(app, &context);
    if !matches!(context, Destination::Fleet(_)) {
        say_if_silent(app, &context).await;
    }
    if app.is_json() {
        return output::json(&shown(app, &Place::Context(context))?);
    }
    let name = typed(app, &context);
    let state = if is_unused { "saved" } else { "current" };
    output::line(format!("the {state} context is {name}"))
}

/// One place, whether or not it is the one in use.
fn shown(app: &App, place: &Place) -> anyhow::Result<Shown> {
    let choice = app.choice_in_use().ok().flatten();
    let chosen = Chosen::find(choice.as_ref(), app.contexts.current()?.as_ref());
    let mut shown = match place {
        Place::Context(Destination::Fleet(name)) => chosen.fleet(app.contexts.get(name)?),
        _ => chosen.here(app, place),
    };
    shown.selected_by = choice.filter(|_| shown.current).map(|choice| choice.by);
    Ok(shown)
}

fn show(app: &App, asked: Option<Destination>) -> anyhow::Result<()> {
    let place = match asked {
        Some(asked) => {
            let context = app.contexts.resolve(asked)?;
            if let Destination::Fleet(name) = &context {
                must_exist(app, name)?;
            }
            Place::Context(context)
        }
        None => {
            let none = || usage("no context is in use; see `roost context list`");
            let choice = app.choice_in_use()?.ok_or_else(none)?;
            if let Some(saved) = app.contexts.current()? {
                say_if_unused(app, &saved);
            }
            Place::from(&choice.selection)
        }
    };
    let shown = shown(app, &place)?;
    if app.is_json() {
        return output::json(&shown);
    }
    print(&shown)
}

/// What `--context` would take this for.
fn meaning(app: &App, text: &str) -> Option<Destination> {
    app.contexts.resolve(text.parse().ok()?).ok()
}

/// The shortest way to write a context. The bare word can mean a fleet, or have meant one.
pub fn typed(app: &App, context: &Destination) -> String {
    let full = context.to_string();
    let bare = full.trim_start_matches('@');
    if meaning(app, bare).as_ref() == Some(context) {
        bare.to_owned()
    } else {
        full
    }
}

fn leads_nowhere(context: &Context) -> bool {
    let has_way = |node: &NodeAddr| !(node.direct.is_empty() && node.relays.is_empty());
    context.relays.is_empty() && !context.nodes.iter().any(has_way)
}

async fn catch_up(app: &App, name: &Name) -> Result<(), ClientError> {
    let roster = app.node_here().await?.roster().await?;
    app.contexts.refresh(name, &roster)
}

/// Selects a fleet that this device has just got to know, unless commands go somewhere else already.
/// Returns whether they go to the fleet.
pub fn select_new(app: &App, name: &Name) -> anyhow::Result<bool> {
    let new = Destination::Fleet(name.clone());
    let saved = app.contexts.current()?;
    if saved.is_none() && uses_default_node() {
        output::note(format!(
            "commands still go to the node on this machine; `roost context use {name}` switches \
             to {name}"
        ));
        return Ok(false);
    }
    // Also a fleet that is gone stays selected, so that a logout never leads commands elsewhere.
    let Some(kept) = saved.filter(|saved| *saved != new) else {
        app.contexts.set_current(&new)?;
        return Ok(!say_if_unused(app, &new));
    };
    output::note(format!(
        "the current context is still {}; `roost context use {name}` switches to {name}",
        typed(app, &kept)
    ));
    say_if_unused(app, &kept);
    Ok(false)
}

/// A variable goes before the saved context, and may have been set long ago. So does the node of a
/// guest. Returns whether something does.
fn say_if_unused(app: &App, saved: &Destination) -> bool {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let is_saved = |text: Option<&str>| {
        let meant = text.and_then(|text| meaning(app, text));
        meant.as_ref() == Some(saved)
    };
    let variable = match (set(crate::CONTEXT_VAR), set(crate::INSTANCE_VAR)) {
        (Some(context), _) if is_saved(context.to_str()) => return false,
        (Some(_), _) => crate::CONTEXT_VAR,
        (None, _) if Path::new(GUEST_SOCKET).exists() => {
            output::note(format!(
                "commands in this VM go to its node; `--context {}` goes before that",
                typed(app, saved)
            ));
            return true;
        }
        (None, Some(name)) if *saved == Destination::Local && name == DEFAULT_INSTANCE => {
            return false;
        }
        (None, Some(_)) => crate::INSTANCE_VAR,
        (None, None) => return false,
    };
    output::note(format!(
        "{variable} is set. Clear all context and instance environment variables to use the saved \
         context {} by default.",
        typed(app, saved)
    ));
    true
}

/// Says what decided about this command, if that was not the saved context.
fn say_why(app: &App, choice: &Choice, saved: Option<&Destination>) {
    let is_said = saved.is_some_and(|saved| say_if_unused(app, saved));
    let place = Place::from(&choice.selection);
    if saved.is_some_and(|saved| Place::Context(saved.clone()) == place) {
        return;
    }
    let why = match choice.by {
        ChosenBy::Saved => return,
        ChosenBy::ContextVariable | ChosenBy::InstanceVariable | ChosenBy::Guest if is_said => {
            return;
        }
        ChosenBy::ContextFlag
        | ChosenBy::ContextVariable
        | ChosenBy::InstanceFlag
        | ChosenBy::InstanceVariable => format!("{} names it", choice.by),
        ChosenBy::Guest => "this is a VM that may talk to its node".to_owned(),
        ChosenBy::Default => "nothing else is selected".to_owned(),
    };
    output::note(format!("{} is current because {why}", place.name(app)));
}

/// A node need not run to be selected, and whoever selects it should not be surprised later.
async fn say_if_silent(app: &App, context: &Destination) {
    let Ok(selection) = app.selection_of(context.clone()) else {
        return;
    };
    let connected = Client::connect(&selection, &app.contexts, app.options()).await;
    if connected.is_err_and(|error| error.nobody_listens())
        && let Some(NoDaemon { said, hint }) = NoDaemon::at(&selection)
    {
        output::note(format!("{said}; {hint}"));
    }
}

/// For a command that is about the context. Elsewhere a script would take this failure for that of
/// the object that it asked for.
pub fn must_exist(app: &App, name: &Name) -> anyhow::Result<()> {
    if app.contexts.names()?.contains(name) {
        return Ok(());
    }
    Err(not_found(format!("there is no context {name}")))
}

fn print(shown: &Shown) -> anyhow::Result<()> {
    let mut lines = vec![
        ("name", shown.name().to_owned()),
        ("kind", shown.kind.to_owned()),
        ("current", output::yes(shown.current)),
        ("saved", output::yes(shown.saved)),
    ];
    if let Some(by) = shown.selected_by {
        lines.push(("selected by", by.to_string()));
    }
    if let Details::Fleet(context) = &shown.details {
        let kind = match context.signer.kind {
            KeyKind::Device => "device",
            KeyKind::Token => "token",
        };
        lines.extend([
            ("fleet", context.fleet.to_string()),
            ("user", context.user.to_string()),
            ("key", format!("{} ({kind})", context.signer.file.display())),
        ]);
        for authority in &context.authorities {
            lines.push(("authority", authority.to_string()));
        }
        for node in &context.nodes {
            let addresses = output::joined(&node.direct);
            lines.push(("node", format!("{} {addresses}", node.node)));
        }
        for relay in &context.relays {
            lines.push(("relay", format!("{} {}", relay.name, relay.url)));
        }
    }
    output::fields(&lines)
}

#[cfg(test)]
mod tests {
    use roost_client::ContextStore;
    use roost_types::FleetId;
    use tempfile::TempDir;

    use super::*;
    use crate::{Cli, keys};

    fn app() -> (TempDir, App) {
        let dir = tempfile::tempdir().unwrap();
        let global = Cli::from_args(["roost", "version"]).unwrap().global;
        let mut app = App::new(global).unwrap();
        app.contexts = ContextStore::new(dir.path());
        (dir, app)
    }

    fn save(app: &App, name: &str) -> Name {
        let name: Name = name.parse().unwrap();
        let fleet = FleetId::new([1; 16]);
        let user = "ana".parse().unwrap();
        let context = keys::context(name.clone(), fleet, user, KeyKind::Device, "/k".into());
        app.contexts.put(&context).unwrap();
        name
    }

    #[test]
    fn a_new_fleet_does_not_take_the_place_of_what_is_selected() {
        let (_dir, app) = app();
        let current = || app.contexts.current().unwrap();
        let [home, work] = ["home", "work"].map(|name| save(&app, name));
        app.contexts.set_current(&Destination::Local).unwrap();
        assert!(!select_new(&app, &work).unwrap());
        assert_eq!(current(), Some(Destination::Local));

        let selected = Destination::Fleet(home.clone());
        app.contexts.set_current(&selected).unwrap();
        assert!(!select_new(&app, &work).unwrap());
        assert_eq!(current(), Some(selected.clone()));
        app.contexts.delete(&home).unwrap();
        assert!(!select_new(&app, &work).unwrap());
        assert_eq!(current(), Some(selected));
    }

    #[test]
    fn this_machine_has_its_bare_name_until_a_fleet_has_had_it() {
        let (_dir, app) = app();
        assert_eq!(typed(&app, &Destination::Local), "local");
        let name = save(&app, "local");
        let fleet = Destination::Fleet(name.clone());
        assert_eq!(typed(&app, &Destination::Local), "@local");
        assert_eq!(typed(&app, &fleet), "local");
        app.contexts.delete(&name).unwrap();
        assert_eq!(typed(&app, &Destination::Local), "@local");
    }

    #[test]
    fn a_place_is_not_taken_for_another_one_of_its_name() {
        let (_dir, app) = app();
        let instance = |name: &str| Selection::Instance {
            name: name.parse().unwrap(),
            socket: "/run/api.sock".into(),
        };
        let places = [
            Selection::Context("local".parse().unwrap()),
            instance("default"),
            instance("local"),
        ];
        for selection in &places {
            let choice = Choice {
                selection: selection.clone(),
                by: ChosenBy::ContextFlag,
            };
            let chosen = Chosen::find(Some(&choice), Some(&Destination::Local));
            for other in &places {
                let shown = chosen.here(&app, &other.into());
                assert_eq!(shown.current, other == selection, "{other:?}");
                assert_eq!(shown.saved, *other == places[1], "{other:?}");
            }
        }
    }

    #[test]
    fn a_fleet_keeps_its_fields_beside_the_new_ones() {
        let (_dir, app) = app();
        let context = app.contexts.get(&save(&app, "home")).unwrap();
        let saved = Destination::Fleet(context.name.clone());
        let mut expected = serde_json::to_value(&context).unwrap();
        for (name, value) in [
            ("current", json!(false)),
            ("saved", json!(true)),
            ("kind", json!("fleet")),
        ] {
            expected[name] = value;
        }
        let shown = Chosen::find(None, Some(&saved)).fleet(context);
        assert_eq!(serde_json::to_value(&shown).unwrap(), expected);
        assert_eq!(shown.cells()[..3], ["", "home", "fleet"]);

        let local = Chosen::find(None, None).here(&app, &Place::Context(Destination::Local));
        assert_eq!(
            serde_json::to_value(&local).unwrap(),
            json!({ "current": false, "saved": false, "kind": "local", "name": "local" })
        );
    }
}
