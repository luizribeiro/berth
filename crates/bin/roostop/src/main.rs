mod charts;
mod demo;
mod feed;
mod metrics;
mod model;
mod rows;
mod style;
mod ui;

use anyhow::Context as _;
use clap::Parser;
use iocraft::prelude::*;
use roost_client::{
    CONTEXT_VAR, Choice, Client, ContextStore, Destination, INSTANCE_VAR, Selection,
    SelectionInput, Selector, select,
};
use roost_types::{InstanceName, Name};
use std::{
    io::{IsTerminal, stdout},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::sync::watch;

use crate::{model::Fleet, rows::Page, style::Line, ui::Ui};

#[derive(Parser)]
#[command(
    name = "roostop",
    bin_name = "roostop",
    version,
    about = "Live terminal dashboard for a Roost fleet"
)]
struct Args {
    /// Select a logged-in fleet, or `@local` or `@system` on this machine.
    #[arg(long)]
    context: Option<Destination>,
    /// Connect to a local user node.
    #[arg(long, conflicts_with = "context")]
    instance: Option<InstanceName>,
    /// Only connect through fleet relays.
    #[arg(long, env = "ROOST_RELAY_ONLY", value_parser = clap::builder::FalseyValueParser::new())]
    relay_only: bool,
    /// Restrict VM inventory and operations to a project.
    #[arg(long)]
    project: Option<Name>,
    /// Show one node by name or ID.
    #[arg(long)]
    node: Option<String>,
    /// Show one VM by name or ID.
    #[arg(long)]
    vm: Option<String>,
    /// Initial view.
    #[arg(long, value_enum, default_value_t = Page::Overview)]
    view: Page,
    /// Print a snapshot and exit. Implied when stdout is redirected.
    #[doc(alias = "roostop.once")]
    #[arg(long)]
    once: bool,
    /// Explore a simulated fleet offline.
    #[doc(alias = "roostop.demo")]
    #[arg(long, conflicts_with_all = ["context", "instance", "node", "vm", "project"])]
    demo: bool,
}

impl Args {
    fn place(
        &self,
        env: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> anyhow::Result<(Option<Destination>, Option<InstanceName>)> {
        if self.context.is_some() || self.instance.is_some() {
            return Ok((self.context.clone(), self.instance.clone()));
        }
        Selector::Environment {
            context: env(CONTEXT_VAR),
            instance: env(INSTANCE_VAR),
        }
        .resolve()
        .map_err(anyhow::Error::msg)
    }

    fn choose(
        &self,
        env: impl Fn(&str) -> Option<std::ffi::OsString>,
        store: &ContextStore,
    ) -> anyhow::Result<Choice> {
        let (context, instance) = self.place(env)?;
        let mut input = SelectionInput::detect(context, instance, store)?;
        input.is_typed = self.context.is_some() || self.instance.is_some();
        Ok(select(&input)?)
    }

    async fn connect(&self) -> anyhow::Result<(String, Client)> {
        let dir = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::home_dir().map(|p| p.join(".config")))
            .context("No configuration directory")?;
        let store = ContextStore::new(dir.join("roost"));
        let selection = self.choose(|key| std::env::var_os(key), &store)?.selection;
        if selection == Selection::Guest {
            anyhow::bail!("Choose a fleet context to monitor hosts from a guest");
        }
        Ok((
            selection.label(),
            Client::connect(
                &selection,
                &store,
                roost_client::ConnectOptions {
                    relay_only: self.relay_only,
                    ..Default::default()
                },
            )
            .await?,
        ))
    }
}

#[derive(Props)]
struct DashboardProps {
    label: String,
    page: Page,
    demo: bool,
    frames: watch::Receiver<Arc<Fleet>>,
    requests: watch::Sender<model::Inspection>,
}

impl Default for DashboardProps {
    fn default() -> Self {
        Self {
            label: String::new(),
            page: Page::default(),
            demo: false,
            frames: watch::channel(Arc::default()).1,
            requests: watch::channel(model::Inspection::Off).0,
        }
    }
}

fn panel(lines: Vec<Line>, width: u16) -> impl Into<AnyElement<'static>> {
    element! {
        View(flex_direction:FlexDirection::Column, width:width) {
            #(lines.into_iter().map(|l| element!{
                View(height:1,width:width){
                    MixedText(contents:l.parts,wrap:TextWrap::NoWrap)
                }
            }))
        }
    }
}

#[component]
fn Dashboard(mut hooks: Hooks, props: &DashboardProps) -> impl Into<AnyElement<'static>> {
    let (width, height) = hooks.use_terminal_size();
    let system = hooks.use_context::<SystemContext>();
    let mut ui = hooks.use_state(|| Ui::new(props.label.clone(), props.page, props.demo));
    let mut frames = props.frames.clone();
    hooks.use_future(async move {
        loop {
            ui.write().update(frames.borrow_and_update().clone());
            if frames.changed().await.is_err() {
                break;
            }
        }
    });

    hooks.use_terminal_events(move |e| {
        if let TerminalEvent::Key(k) = e
            && k.kind != KeyEventKind::Release
        {
            ui.write().key(k.code);
        }
    });
    let view = ui.read();
    let inspection = view.inspection();
    props.requests.send_if_modified(|current| {
        if *current == inspection {
            return false;
        }
        *current = inspection;
        true
    });
    if view.exit {
        system.exit();
    }
    panel(view.screen(width as usize, height as usize), width)
}

async fn snapshot(
    label: String,
    page: Page,
    mut frames: watch::Receiver<Arc<Fleet>>,
    demo: bool,
) -> anyhow::Result<()> {
    let mut ui = Ui::new(label, page, demo);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(7);
    let mut samples = 0;
    loop {
        ui.update(frames.borrow_and_update().clone());
        if !ui.fleet.hosts.is_empty() {
            samples += 1;
            if demo || samples >= 3 {
                break;
            }
        }
        if !matches!(
            tokio::time::timeout_at(deadline, frames.changed()).await,
            Ok(Ok(()))
        ) {
            break;
        }
    }
    let dim = |key, default| {
        std::env::var(key)
            .ok()
            .and_then(|n| n.parse::<u16>().ok())
            .unwrap_or(default)
            .clamp(10, 500)
    };
    let (w, h) = (dim("COLUMNS", 120), dim("LINES", 32));
    let lines = ui.screen(w.into(), h.into());
    let mut element: AnyElement = panel(lines, w).into();
    if stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() {
        element.render(None).write_ansi(stdout())?;
    } else {
        print!("{}", element.to_string());
    }
    if ui.fleet.hosts.is_empty() {
        anyhow::bail!(
            "{}",
            style::clean(ui.fleet.problem.as_deref().unwrap_or("No host answered"))
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let (tx, frames) = watch::channel(Arc::new(Fleet {
        problem: Some("Connecting…".into()),
        ..Fleet::default()
    }));
    let (requests, interest) = watch::channel(if args.view == Page::Processes {
        model::Inspection::Fleet
    } else {
        model::Inspection::Off
    });
    let (label, task) = if args.demo {
        let task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            for t in metrics::WINDOW as u64.. {
                interval.tick().await;
                if tx.send(Arc::new(demo::frame(t))).is_err() {
                    break;
                }
            }
        });
        ("homelab".into(), task)
    } else {
        let (label, client) = args.connect().await?;
        let task = tokio::spawn(feed::run(
            client,
            args.project,
            args.node,
            args.vm,
            interest,
            tx,
        ));
        (label, task)
    };
    let result = if args.once || !stdout().is_terminal() {
        snapshot(label, args.view, frames, args.demo).await
    } else {
        element! {Dashboard(label: label, page: args.view, demo: args.demo, frames: frames, requests: requests)}
            .fullscreen()
            .disable_mouse_capture()
            .await
            .map_err(Into::into)
    };
    task.abort();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use iocraft::prelude::KeyCode::*;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn catalogue_commands() {
        use clap::CommandFactory as _;

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("commands.json");
        roost_forms::commands::check(path, &Args::command());
    }

    #[test]
    fn executable_advertises_roostop() {
        let output = |flag| {
            Args::try_parse_from(["roostop", flag])
                .err()
                .unwrap()
                .to_string()
        };
        let help = output("--help");
        assert!(help.contains("Roost fleet"));
        assert!(help.contains("Usage: roostop"));
        assert_eq!(
            output("--version").trim(),
            concat!("roostop ", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn roostop_titles_the_dashboard_and_resize_prompt() {
        let ui = fixture();
        for (width, height) in [(120, 32), (52, 10), (40, 8)] {
            let mut dashboard: AnyElement = panel(ui.screen(width, height), width as u16).into();
            assert!(
                dashboard
                    .to_string()
                    .lines()
                    .next()
                    .unwrap()
                    .contains("Roostop")
            );
        }
    }

    #[test]
    fn explicit_locations_override_environment_and_empty_variables_are_absent() {
        let args = Args::try_parse_from(["roostop", "--instance", "test"]).unwrap();
        let (context, instance) = args.place(|_| Some("prod".into())).unwrap();
        assert!(context.is_none());
        assert_eq!(instance.unwrap().as_str(), "test");
        let args = Args::try_parse_from(["roostop", "--relay-only"]).unwrap();
        assert!(args.relay_only);
        assert_eq!(
            args.place(|_| Some(Default::default())).unwrap(),
            (None, None)
        );
        let place = |context: &str| {
            args.place(|key| match key {
                "ROOST_CONTEXT" => Some(context.into()),
                "ROOST_INSTANCE" => Some("dev".into()),
                _ => None,
            })
            .unwrap()
        };
        let prod = Destination::Fleet("prod".parse().unwrap());
        assert_eq!(place("prod"), (Some(prod), None));
        assert_eq!(place(""), (None, Some("dev".parse().unwrap())));
    }

    #[test]
    fn a_context_of_this_machine_and_its_instance_are_the_same_place() {
        let dir = tempfile::tempdir().unwrap();
        let store = ContextStore::new(dir.path());
        let choose = |args: &[&str]| {
            let args = Args::try_parse_from([&["roostop"], args].concat()).unwrap();
            // The runtime directory is the one of whoever runs the test, so it may fail.
            args.choose(|_| None, &store)
                .map(|choice| choice.selection)
                .map_err(|error| error.to_string())
        };
        let instance = choose(&["--instance", "default"]);
        for context in ["local", "@local"] {
            assert_eq!(choose(&["--context", context]), instance);
        }
    }

    #[test]
    fn malformed_context_is_rejected() {
        use std::os::unix::ffi::OsStringExt as _;
        let args = Args::try_parse_from(["roostop"]).unwrap();
        let place = args.place(|key| match key {
            "ROOST_CONTEXT" => Some(std::ffi::OsString::from_vec(vec![0xff])),
            _ => None,
        });
        assert!(place.unwrap_err().to_string().contains("ROOST_CONTEXT"));
    }

    fn fixture() -> Ui {
        let mut ui = Ui::new("lab".into(), Page::Overview, false);
        ui.update(Arc::new(demo::frame(122)));
        ui
    }

    #[test]
    fn all_views_fit_small_and_wide_terminals() {
        let mut ui = fixture();
        for key in '1'..='6' {
            ui.key(Char(key));
            for (width, height) in [(52, 10), (72, 20), (80, 24), (120, 32), (201, 45)] {
                let lines = ui.screen(width, height);
                assert_eq!(lines.len(), height);
                for line in lines {
                    let s: String = line.parts.into_iter().map(|t| t.text).collect();
                    assert!(s.width() <= width, "{width} {s}");
                }
            }
        }
    }

    #[test]
    fn moving_the_cursor_only_changes_the_gutter_and_detail_line() {
        for keys in ["1", "1t", "2", "3", "3t", "4", "4t", "5", "6"] {
            let mut ui = fixture();
            for key in keys.chars() {
                ui.key(Char(key));
            }
            let rows = |ui: &Ui| {
                let mut screen = ui.screen(132, 42);
                screen.truncate(40);
                let index = screen
                    .iter()
                    .position(|line| line.parts.first().is_some_and(|p| p.text == "▌"))
                    .unwrap();
                screen[index].parts[0].text = " ".into();
                let body: Vec<_> = screen
                    .into_iter()
                    .flat_map(|line| line.parts)
                    .map(|p| (p.text, p.color, p.weight))
                    .collect();
                (index, body)
            };
            let (first, before) = rows(&ui);
            ui.key(Down);
            let (second, after) = rows(&ui);
            assert_eq!(second, first + 1);
            assert_eq!(before, after);
        }
    }

    #[test]
    fn missing_inventory_counts_against_coverage_even_on_hold() {
        let mut ui = fixture();
        ui.key(Char(' '));
        let mut partial = demo::frame(123);
        partial.missing = 1;
        ui.update(Arc::new(partial));
        assert!(!ui.paused);
        let mut dashboard: AnyElement = panel(ui.screen(120, 32), 120).into();
        let screen = dashboard.to_string();
        assert!(screen.contains("4/6 nodes"));
        assert_eq!(screen.matches("4/6").count(), 4);
        assert!(screen.contains("2/6"));
    }

    /// shows roostop.overview on any
    #[test]
    fn fleet_charts_and_their_time_window_only_appear_on_overview() {
        let mut ui = Ui::new("lab".into(), Page::Overview, true);
        ui.update(Arc::new(demo::frame(122)));
        for key in '1'..='6' {
            ui.key(Char(key));
            let mut dashboard: AnyElement = panel(ui.screen(121, 36), 121).into();
            let screen = dashboard.to_string();
            assert_eq!(screen.contains("DISK"), key == '1');
            assert_eq!(screen.contains("Last  27 samples"), key == '1');
            if key == '1' {
                let bottom = screen.lines().nth(7).unwrap();
                for chart in bottom.split('│') {
                    assert_eq!(chart.trim().chars().count(), 27);
                }
            }
        }
    }

    #[test]
    fn terminal_palette_and_default_background_survive_selection_and_charts() {
        let mut ui = fixture();
        for key in ['1', '4'] {
            ui.key(Char(key));
            let mut dashboard: AnyElement = panel(ui.screen(120, 32), 120).into();
            let mut bytes = Vec::new();
            dashboard.render(None).write_ansi(&mut bytes).unwrap();
            let ansi = String::from_utf8(bytes).unwrap();
            assert!(!ansi.contains("[48;") && !ansi.contains("[38;2;"));
            if key == '1' {
                assert!(ansi.contains('█') && !ansi.contains('▒'));
            } else {
                assert!(ansi.contains("rustc"));
            }
        }
    }

    #[test]
    fn navigation_drills_into_one_guest_and_discarded_data_cannot_stay_frozen() {
        let mut ui = fixture();
        ui.key(Char('2'));
        ui.key(Enter);
        assert_eq!(ui.inspection(), model::Inspection::Off);
        ui.key(Enter);
        assert!(matches!(ui.inspection(), model::Inspection::Guest { .. }));
        ui.key(Char(' '));
        ui.update(Arc::default());
        assert!(!ui.paused);
        assert!(ui.fleet.hosts.is_empty());
        assert_eq!(ui.inspection(), model::Inspection::Off);
    }

    #[test]
    fn search_and_sort_work_across_guests_without_terminal_control_characters() {
        let mut ui = fixture();
        ui.key(Char('4'));
        for ch in "/RUSTC".chars() {
            ui.key(Char(ch))
        }
        ui.key(Enter);
        ui.key(Char('m'));
        let visible = |ui: &Ui| {
            ui.screen(80, 24)
                .into_iter()
                .flat_map(|l| l.parts)
                .map(|p| p.text)
                .collect::<String>()
        };
        assert!(visible(&ui).contains("rustc"));
        assert!(!visible(&ui).contains("ffmpeg"));
        ui.key(Esc);
        assert!(visible(&ui).contains("ffmpeg"));
        assert_eq!(style::clean("guest\x1b[2J\n"), "guest�[2J�");
    }
}
