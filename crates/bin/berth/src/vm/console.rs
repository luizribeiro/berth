use anyhow::Context as _;
use berth_api::{ConsoleQuery, ops};

use super::{
    Which,
    session::{End, Session, by_signal},
};
use crate::{
    app::App,
    exit::Exit,
    output,
    terminal::{self, Escape, EscapeKey, RawTerminal},
};

#[derive(Debug, clap::Args)]
pub struct Console {
    #[command(flatten)]
    which: Which,
    /// The key that, with a dot after it, leaves the console. Twice sends it to the guest. `none`
    /// switches it off.
    #[arg(long, value_name = "KEY", default_value = "^]")]
    escape: EscapeKey,
    /// Show this many bytes of earlier output first.
    #[arg(long, value_name = "BYTES")]
    replay: Option<u32>,
}

pub async fn console(app: &App, options: Console) -> anyhow::Result<()> {
    let which = &options.which;
    let query = ConsoleQuery {
        project: which.project.clone(),
        replay_bytes: options.replay,
    };
    let client = app.client().await?;
    let stream = client.stream(&ops::VM_CONSOLE, which.path(), query).await?;
    let interactive = terminal::is_interactive();
    if interactive && options.escape != EscapeKey::None {
        let key = options.escape;
        output::note(format!(
            "connected to {}; press {key} and then . to leave",
            which.vm
        ));
    }
    let session = Session {
        // A script that pipes data in means every byte of it.
        escape: Escape::new(if interactive {
            options.escape
        } else {
            EscapeKey::None
        }),
        input: true,
        command: false,
        terminal: interactive
            .then(RawTerminal::enter)
            .transpose()
            .context("taking over the terminal")?,
    };
    match session.run(stream).await? {
        End::Signal(signal) => Err(Exit(u8::try_from(by_signal(signal))?).into()),
        End::Left if interactive => {
            output::explain(format!("\nleft the console of {}", which.vm));
            Ok(())
        }
        End::Closed => {
            output::note(format!("the console of {} was closed", which.vm));
            Ok(())
        }
        End::Left | End::Exited(_) => Ok(()),
    }
}
