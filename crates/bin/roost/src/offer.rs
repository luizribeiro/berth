//! Offers a node to somebody whose first command finds none.

use std::io::{self, BufRead, IsTerminal as _, Write};

use anyhow::Context as _;
use roost_client::{Choice, ChosenBy, Client, Destination, Selection};
use rustix::termios::{QueueSelector, tcflush};

use crate::{app::App, local, output};

#[derive(Debug, PartialEq, Eq)]
enum Offer {
    /// The selected local node again.
    Restart,
    /// A node for a device that knows no place yet.
    First,
}

/// Whether somebody can answer, and a node on this machine could serve the command.
fn can_ask(app: &App, is_terminal: bool) -> bool {
    let needs_fleet = app.global.via.is_some() || app.global.relay_only;
    app.may_offer && is_terminal && !app.is_json() && !needs_fleet
}

fn decide(choice: &Choice, is_first: impl FnOnce() -> bool) -> Option<Offer> {
    match choice.by {
        ChosenBy::Saved => choice.selection.is_local().then_some(Offer::Restart),
        ChosenBy::Default => is_first().then_some(Offer::First),
        ChosenBy::ContextFlag
        | ChosenBy::ContextVariable
        | ChosenBy::InstanceFlag
        | ChosenBy::InstanceVariable
        | ChosenBy::Guest => None,
    }
}

/// Only a socket known to have no listener is safe to offer to start. Keep the client with its
/// selection because another command could switch contexts while we wait.
pub async fn offer(app: &App, choice: &Choice) -> anyhow::Result<Option<(Selection, Client)>> {
    let is_terminal =
        io::stdin().is_terminal() && io::stdout().is_terminal() && io::stderr().is_terminal();
    if !can_ask(app, is_terminal) {
        return Ok(None);
    }
    let is_first = || app.is_first_destination().unwrap_or(false);
    let Some(offer) = decide(choice, is_first) else {
        return Ok(None);
    };
    let (node, running) = if choice.selection.is_local() {
        (choice.selection.clone(), None)
    } else {
        // The platform default can lead past a running local node.
        let Ok(node) = app.selection_of(Destination::Local) else {
            return Ok(None);
        };
        let Ok(running) = app.probe(&node).await else {
            return Ok(None);
        };
        (node, running)
    };
    if running.is_none() && local::roostd().is_none() {
        return Ok(None);
    }
    let Selection::Instance { name, .. } = &node else {
        return Ok(None);
    };
    let question = question(&offer, running.is_some());
    // A trailing newline from pasting the command must not accept the offer.
    tcflush(io::stdin(), QueueSelector::IFlush)?;
    if !ask(question, &mut io::stdin().lock(), &mut io::stderr())? {
        return Ok(None);
    }
    let client = match running {
        Some(client) => client,
        None => {
            local::start(name, &[], true)?;
            app.probe(&node).await?.context(
                "the local node did not answer after startup. Check `roost local status`",
            )?
        }
    };
    if app.contexts.current()?.is_none() {
        app.contexts.set_current(&Destination::Local)?;
        output::note("commands now use your local node");
    }
    Ok(Some((node, client)))
}

fn question(offer: &Offer, is_running: bool) -> &'static str {
    match (offer, is_running) {
        (Offer::Restart, _) => "Your local node isn't running. Start it?",
        (Offer::First, true) => "Your local node is running, but not selected. Use it?",
        (Offer::First, false) => "Start a Roost node on this computer under your account?",
    }
}

/// Enter says yes. The end of the input says no, because nobody pressed anything.
fn ask(question: &str, input: &mut impl BufRead, output: &mut impl Write) -> io::Result<bool> {
    write!(output, "{question} [Y/n] ")?;
    output.flush()?;
    let mut answer = String::new();
    if input.read_line(&mut answer)? == 0 {
        writeln!(output)?;
        return Ok(false);
    }
    let answer = answer.trim().to_ascii_lowercase();
    Ok(["", "y", "yes"].contains(&answer.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cli;

    fn instance(name: &str) -> Selection {
        Selection::Instance {
            name: name.parse().unwrap(),
            socket: "/run/api.sock".into(),
        }
    }

    fn decide(selection: Selection, by: ChosenBy, is_first: bool) -> Option<Offer> {
        super::decide(&Choice { selection, by }, || is_first)
    }

    #[test]
    fn a_node_is_offered_to_a_newcomer_and_to_whoever_selected_it() {
        // The defaults of Linux and of macOS.
        for selection in [Selection::System, instance("default")] {
            let offer = decide(selection.clone(), ChosenBy::Default, true);
            assert_eq!(offer, Some(Offer::First));
            assert_eq!(decide(selection, ChosenBy::Default, false), None);
        }
        let offer = decide(instance("default"), ChosenBy::Saved, false);
        assert_eq!(offer, Some(Offer::Restart));
    }

    #[test]
    fn nobody_is_asked_who_cannot_answer_or_wants_a_fleet() {
        let can_ask = |line: &str, is_terminal| {
            let args = ["roost"].into_iter().chain(line.split(' '));
            let cli = Cli::from_args(args).unwrap();
            let may_offer = cli.may_offer();
            super::can_ask(&App::new(cli.global, may_offer).unwrap(), is_terminal)
        };
        assert!(can_ask("vm list", true));
        assert!(!can_ask("vm list", false));
        for line in [
            "vm list --output json",
            "vm list --via node-a",
            "vm list --relay-only",
            "apply --file -",
            "version",
        ] {
            assert!(!can_ask(line, true), "{line}");
        }
    }

    #[test]
    fn nothing_is_offered_in_the_place_of_another_choice() {
        for by in [
            ChosenBy::ContextFlag,
            ChosenBy::ContextVariable,
            ChosenBy::InstanceFlag,
            ChosenBy::InstanceVariable,
            ChosenBy::Guest,
        ] {
            assert_eq!(decide(instance("default"), by, true), None, "{by}");
        }
        for selection in [
            Selection::System,
            Selection::Guest,
            Selection::Context("home".parse().unwrap()),
            instance("dev"),
            instance("local"),
        ] {
            let offer = decide(selection.clone(), ChosenBy::Saved, true);
            assert_eq!(offer, None, "{selection:?}");
        }
    }

    #[test]
    fn commands_that_need_the_terminal_or_choose_a_node_cannot_wait() {
        let may_offer = |line: &str| {
            let args = ["roost"].into_iter().chain(line.split(' '));
            Cli::from_args(args).unwrap().may_offer()
        };
        for line in [
            "vm list",
            "vm create web --image debian-13",
            "image list",
            "sandbox run debian-13",
            "fleet init",
            "whoami",
        ] {
            assert!(may_offer(line), "{line}");
        }
        for line in [
            "vm console web",
            "vm exec web ls",
            "vm connect web 22",
            "vm ssh web",
            "fleet join -",
            "login -",
            "logout home",
            "context list",
            "local status",
            "version",
            "completions zsh",
        ] {
            assert!(!may_offer(line), "{line}");
        }
    }

    #[test]
    fn enter_agrees_and_the_end_of_the_input_does_not() {
        for (answer, agrees) in [
            ("\n", true),
            ("y\n", true),
            ("Yes\r\n", true),
            ("n\n", false),
            ("no\n", false),
            ("what\n", false),
            ("", false),
        ] {
            let mut shown = Vec::new();
            let agreed = ask("Start it?", &mut answer.as_bytes(), &mut shown).unwrap();
            assert_eq!(agreed, agrees, "{answer:?}");
            assert!(shown.starts_with(b"Start it? [Y/n] "));
        }
    }

    #[test]
    fn only_the_first_line_is_taken() {
        let mut input = &b"y\nno\n"[..];
        assert!(ask("Start it?", &mut input, &mut Vec::new()).unwrap());
        assert_eq!(input, b"no\n");
    }
}
