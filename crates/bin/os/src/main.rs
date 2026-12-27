//! What the root scripts of the appliance ask about files that somebody else wrote. The scripts move
//! bytes between disks. Everything that has to be parsed or verified first is parsed and verified
//! here.

mod release;
mod seed;

use std::{
    io::Read as _,
    path::Path,
    process::ExitCode,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, bail};
use roost_types::UnixMillis;

const USAGE: &str = "usage: roost-os seed FILE DIRECTORY | roost-os release KEYS NEWEST \
                     SOURCES NODE < RELEASE";

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let words: Vec<_> = args.iter().map(|arg| arg.to_str()).collect();
    let done = match words[..] {
        [Some("seed"), Some(file), Some(directory)] => {
            seed::split(Path::new(file), Path::new(directory))
        }
        [
            Some("release"),
            Some(keys),
            Some(newest),
            Some(sources),
            Some(node),
        ] => check_release([keys, newest, sources, node].map(Path::new)),
        _ => Err(anyhow::anyhow!(USAGE)),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

fn check_release(files: [&Path; 4]) -> anyhow::Result<()> {
    let mut token = String::new();
    let mut input = std::io::stdin().take(release::MAX_LEN + 1);
    input
        .read_to_string(&mut token)
        .context("reading the release")?;
    if token.len() as u64 > release::MAX_LEN {
        bail!("it is too long");
    }
    let [keys, newest, sources, node] = files.map(read_or_empty);
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let known = release::Known {
        keys: &keys?,
        newest: &newest?,
        sources: &sources?,
        node: &node?,
        arch: std::env::consts::ARCH,
        now: UnixMillis(now.try_into()?),
    };
    let release = release::verify(&token, known)?;
    print!("{}", release::for_shell(&release));
    Ok(())
}

fn read_or_empty(path: &Path) -> anyhow::Result<String> {
    match std::fs::read_to_string(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        text => text.with_context(|| format!("reading {}", path.display())),
    }
}
