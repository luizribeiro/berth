use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use berth_hostfx::{Bundle, Paths, ProcessEnv, Programs, render_tmpfiles, render_units};
use berth_privd_proto::HostMode;
use berth_types::InstanceName;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// `system` or `user`.
    #[arg(long, default_value = "system", value_parser = mode)]
    mode: HostMode,
    #[arg(long)]
    instance: Option<InstanceName>,
    /// Which programs VMs run with from now on.
    #[arg(long, env = berth_hostfx::bundle_variable(&ProcessEnv))]
    bundle: PathBuf,
    /// The directory with berth's own programs. The one of this program unless given.
    #[arg(long)]
    programs: Option<PathBuf>,
    /// Gets `lib/systemd` and `lib/tmpfiles.d`, as a package has them.
    out: PathBuf,
}

fn mode(text: &str) -> anyhow::Result<HostMode> {
    match text {
        "system" => Ok(HostMode::System),
        "user" => Ok(HostMode::User),
        _ => bail!("must be `system` or `user`"),
    }
}

pub fn run(args: &Args) -> anyhow::Result<()> {
    let paths = Paths::new(args.mode, args.instance.as_ref(), &ProcessEnv)?;
    let bundle = Bundle::load(&args.bundle)?;
    let programs = match &args.programs {
        Some(directory) => Programs::new(directory.clone()),
        None => Programs::beside_current()?,
    };
    let kind = match args.mode {
        HostMode::System => "system",
        HostMode::User => "user",
    };
    let units = args.out.join("lib/systemd").join(kind);
    for (name, text) in render_units(&paths, &bundle, &programs)? {
        write(&units.join(name), &text)?;
    }
    if args.mode == HostMode::System {
        let name = format!("{}.conf", paths.unit_prefix());
        let file = args.out.join("lib/tmpfiles.d").join(name);
        write(&file, &render_tmpfiles(&paths)?)?;
    }
    Ok(())
}

fn write(path: &Path, text: &str) -> anyhow::Result<()> {
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)
            .with_context(|| format!("creating {}", directory.display()))?;
    }
    fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    #[test]
    fn a_package_gets_units_and_directories() {
        let directory = tempfile::tempdir().unwrap();
        let (bundle, out) = (
            directory.path().join("bundle"),
            directory.path().join("out"),
        );
        fs::create_dir(&bundle).unwrap();
        Bundle::placeholder(&bundle).unwrap();
        let bundle = bundle.join("bundle.toml");
        let cli = Cli::parse_from([
            "render-units".as_ref(),
            "--bundle".as_ref(),
            bundle.as_os_str(),
            "--programs=/opt/berth".as_ref(),
            out.as_os_str(),
        ]);
        run(&cli.args).unwrap();
        let unit = out.join("lib/systemd/system/berth-vm@.service");
        let unit = fs::read_to_string(unit).unwrap();
        assert!(unit.contains("ExecStart=/opt/berth/berth-launch --role vmm %i\n"));
        assert!(out.join("lib/tmpfiles.d/berth.conf").exists());
        assert!(Cli::try_parse_from(["render-units", "--mode=both", "out"]).is_err());
    }
}
