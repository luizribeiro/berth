use anyhow::bail;
use roost_client::{ClientError, Context, KeyKind};
use roost_fleet_core::NodeAddr;
use roost_types::Name;
use serde::Serialize;
use serde_json::json;

use crate::{
    app::App,
    exit::{not_found, usage},
    output::{self, Format, Row},
};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// List the fleets that this device knows.
    List,
    /// Talk to this fleet from now on.
    Use { name: Name },
    /// Show what this device trusts. The current context when you give no name.
    Show { name: Option<Name> },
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

/// The signing key is a path. What is in the file is never shown.
#[derive(Serialize)]
struct Shown {
    current: bool,
    #[serde(flatten)]
    context: Context,
}

impl Row for Shown {
    const HEADER: &'static [&'static str] = &["CURRENT", "NAME", "USER", "NODES", "FLEET"];

    fn cells(&self) -> Vec<String> {
        vec![
            if self.current { "*" } else { "" }.to_owned(),
            self.context.name.to_string(),
            self.context.user.to_string(),
            self.context.nodes.len().to_string(),
            self.context.fleet.to_string(),
        ]
    }
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    let current = app.contexts.current()?;
    let shown = |context: Context| Shown {
        current: current.as_ref() == Some(&context.name),
        context,
    };
    match command {
        Command::List => {
            let contexts: Vec<_> = app.contexts.list()?.into_iter().map(shown).collect();
            if let Some(current) = &current {
                say_if_unused(current);
            }
            match app.format() {
                Format::Json => output::json(&json!({ "items": contexts })),
                Format::Table => output::rows(&contexts),
            }
        }
        Command::Use { name } => {
            must_exist(app, &name)?;
            if leads_nowhere(&app.contexts.get(&name)?) {
                // Whoever made the fleet on this machine did so before anybody could reach it.
                let _ = catch_up(app, &name).await;
            }
            if leads_nowhere(&app.contexts.get(&name)?) {
                bail!(
                    "nobody can reach the fleet of {name} from elsewhere yet: no node listens on an \
                     address, and there is no relay"
                );
            }
            app.contexts.set_current(&name)?;
            say_if_unused(&name);
            if app.is_json() {
                let current = true;
                let context = app.contexts.get(&name)?;
                return output::json(&Shown { current, context });
            }
            output::line(format!("the current context is {name}"))
        }
        Command::Show { name } => {
            let none = || usage("no context is in use; see `roost context list`");
            if let Some(name) = &name {
                must_exist(app, name)?;
            }
            let name = name.or(app.global.context.clone()).or(current.clone());
            let shown = shown(app.contexts.get(&name.ok_or_else(none)?)?);
            if app.is_json() {
                return output::json(&shown);
            }
            show(&shown)
        }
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

/// A variable goes before the current context, and may have been set long ago.
pub fn say_if_unused(current: &Name) {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let variable = match (set(crate::CONTEXT_VAR), set(crate::INSTANCE_VAR)) {
        (Some(context), _) if context == current.as_str() => return,
        (Some(_), _) => crate::CONTEXT_VAR,
        (None, Some(_)) => crate::INSTANCE_VAR,
        (None, None) => return,
    };
    output::note(format!(
        "{variable} is set. Clear all context and instance environment variables to use the saved \
         context {current} by default."
    ));
}

/// For a command that is about the context. Elsewhere a script would take this failure for that of
/// the object that it asked for.
pub fn must_exist(app: &App, name: &Name) -> anyhow::Result<()> {
    if app.contexts.names()?.contains(name) {
        return Ok(());
    }
    Err(not_found(format!("there is no context {name}")))
}

fn show(shown: &Shown) -> anyhow::Result<()> {
    let context = &shown.context;
    let kind = match context.signer.kind {
        KeyKind::Device => "device",
        KeyKind::Token => "token",
    };
    let mut lines = vec![
        ("name", context.name.to_string()),
        ("current", output::yes(shown.current)),
        ("fleet", context.fleet.to_string()),
        ("user", context.user.to_string()),
        ("key", format!("{} ({kind})", context.signer.file.display())),
    ];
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
    output::fields(&lines)
}
