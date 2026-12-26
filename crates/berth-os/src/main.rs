//! What the root scripts of the appliance ask about files that somebody else wrote. The scripts move
//! bytes between disks. Everything that has to be parsed first is parsed here.

mod seed;

use std::{path::Path, process::ExitCode};

const USAGE: &str = "usage: berth-os seed FILE DIRECTORY";

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let words: Vec<_> = args.iter().map(|arg| arg.to_str()).collect();
    let done = match words[..] {
        [Some("seed"), Some(file), Some(directory)] => {
            seed::split(Path::new(file), Path::new(directory))
        }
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
