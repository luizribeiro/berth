//! Runs as root in a guest and does what the host asks of it over vsock.

mod accounts;
mod activity;
mod connect;
mod control;
mod exec;
mod guest_api;
mod login;
mod metadata;
mod processes;
mod renewal;
mod report;
mod rules;
mod sockets;
mod stream;
mod system;
mod vsock;
mod wire;

use std::{future::Future, io, rc::Rc, time::Duration};

use anyhow::Context;
use tokio::{net::UnixStream, sync::watch, task::spawn_local, time::sleep};

use crate::{
    metadata::Metadata, renewal::Work, rules::Rules, sockets::Sockets, vsock::VsockListener,
};

fn main() -> anyhow::Result<()> {
    if std::env::args().any(|argument| argument == "--version") {
        println!("roost-agent {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    tokio::task::LocalSet::new().block_on(&runtime, run())
}

async fn run() -> anyhow::Result<()> {
    // First of all, because its own path cannot be learned any more once an update has replaced it.
    let rules = Rc::new(Rules::system());
    system::wait_for_files().await;
    let sockets = Sockets::open().context("opening the agent's sockets")?;
    let (booted, boot) = watch::channel(false);
    spawn_local(async move {
        system::wait_until_booted().await;
        booted.send_replace(true);
    });
    let metadata = Rc::new(Metadata::system());
    let (key, keys) = watch::channel(None);
    let withdraw_refused_keys = || {
        if rules.ssh_keys().is_err() {
            metadata.withdraw_ssh_keys();
        }
    };
    // Those of an agent that ran before.
    withdraw_refused_keys();
    let (streams, answers) = (Work::new(), Work::new());
    let serve_stream = |stream| {
        let (open, rules) = (streams.begin(), rules.clone());
        async move {
            let _open = open;
            stream::serve(stream, rules).await
        }
    };
    let serve_all = async {
        tokio::join!(
            serve(sockets.control, "control", |stream| control::serve(
                stream,
                boot.clone(),
                metadata.clone(),
                key.clone(),
                rules.clone(),
                answers.clone()
            )),
            serve(sockets.stream, "stream", serve_stream),
            guest_api::serve(sockets.guest_api, keys),
        );
    };
    tokio::select! {
        () = serve_all => Ok(()),
        ended = system::wait_until_ended(&answers) => ended.context("waiting for the end"),
        error = renewal::run(&streams, withdraw_refused_keys) => Err(error).context("replacing the agent"),
    }
}

async fn serve<F>(listener: VsockListener, name: &'static str, handle: impl Fn(UnixStream) -> F)
where
    F: Future<Output = io::Result<()>> + 'static,
{
    loop {
        match listener.accept().await {
            Ok(stream) => {
                let handled = handle(stream);
                spawn_local(async move {
                    if let Err(error) = handled.await {
                        eprintln!("{name} connection: {error}");
                    }
                });
            }
            Err(error) => back_off(name, &error).await,
        }
    }
}

/// Without a pause, an agent that is out of descriptors would spin.
async fn back_off(name: &str, error: &io::Error) {
    eprintln!("cannot accept on the {name} socket: {error}");
    sleep(Duration::from_millis(200)).await;
}
