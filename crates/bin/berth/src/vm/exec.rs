use std::collections::BTreeMap;

use anyhow::Context as _;
use berth_api::{ExecQuery, ops};
use berth_client::{ClientError, StreamError};
use berth_types::{ExecRequest, PtySize};

use super::{
    Which,
    session::{End, Session, by_signal},
    starting::{Patience, Wait},
};
use crate::{
    app::App,
    exit::{Exit, usage},
    parse,
    terminal::{self, Escape, EscapeKey, RawTerminal},
};

/// For a command whose output goes to a file.
const USUAL_SIZE: PtySize = PtySize { cols: 80, rows: 24 };

#[derive(Debug, clap::Args)]
pub struct Exec {
    #[command(flatten)]
    which: Which,
    /// Give the command a terminal, for a shell or an editor.
    #[arg(long, short)]
    tty: bool,
    /// Give the command no input.
    #[arg(long, conflicts_with = "tty")]
    no_stdin: bool,
    /// Run the command as this user of the guest.
    #[arg(long)]
    user: Option<String>,
    /// Run the command in this directory.
    #[arg(long, value_name = "DIRECTORY")]
    cwd: Option<String>,
    /// Set an environment variable.
    #[arg(long, value_name = "NAME=VALUE", value_parser = parse::pair::<String, String>)]
    env: Vec<(String, String)>,
    #[command(flatten)]
    wait: Wait,
    /// The command and its arguments. No shell is involved.
    #[arg(trailing_var_arg = true, required = true, value_name = "COMMAND")]
    argv: Vec<String>,
}

pub async fn exec(app: &App, options: Exec) -> anyhow::Result<()> {
    if options.tty && !terminal::is_interactive() {
        return Err(usage("--tty needs a terminal as standard input"));
    }
    let request = ExecRequest {
        argv: options.argv,
        env: options.env.into_iter().collect::<BTreeMap<_, _>>(),
        cwd: options.cwd,
        user: options.user,
        pty: options.tty.then(|| terminal::size().unwrap_or(USUAL_SIZE)),
    };
    let which = &options.which;
    let query = ExecQuery {
        project: which.project.clone(),
        request: serde_json::to_string(&request)?,
    };
    let client = app.client().await?;
    let mut patience = Patience::new(options.wait.limit(app));
    let stream = loop {
        match (client.stream(&ops::VM_EXEC, which.path(), query.clone())).await {
            Ok(stream) => break stream,
            Err(error) => patience.forgives(error).await?,
        }
    };
    let session = Session {
        // A shell has its own way out.
        escape: Escape::new(EscapeKey::None),
        input: !options.no_stdin,
        command: true,
        terminal: options
            .tty
            .then(RawTerminal::enter)
            .transpose()
            .context("taking over the terminal")?,
    };
    let end = session.run(stream).await.map_err(|error| {
        let is_cut = error.is::<StreamError>()
            || matches!(error.downcast_ref(), Some(ClientError::Stream(_)));
        if !is_cut {
            return error;
        }
        let why = format!("{error:#}, and the command may still run");
        anyhow::Error::from(ClientError::UnknownOutcome).context(why)
    });
    match end? {
        End::Exited(0) => Ok(()),
        End::Exited(code) => Err(Exit(code).into()),
        End::Signal(signal) => Err(Exit(u8::try_from(by_signal(signal))?).into()),
        End::Closed | End::Left => Err(anyhow::Error::from(ClientError::UnknownOutcome)
            .context("the stream ended before the command")),
    }
}
