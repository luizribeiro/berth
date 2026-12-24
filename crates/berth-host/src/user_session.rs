//! `berthd user`: runs berth from a user's own systemd, with nothing installed.

use berth_types::InstanceName;

#[derive(Debug, clap::Args)]
pub struct UserArgs {
    #[command(subcommand)]
    pub command: UserCommand,
}

#[derive(Debug, clap::Subcommand)]
pub enum UserCommand {
    /// Start berthd as a user unit.
    Up {
        #[arg(long, env = "BERTH_INSTANCE", default_value = "default")]
        instance: InstanceName,
    },
    /// Stop berthd. VMs keep running unless asked otherwise.
    Down {
        #[arg(long, env = "BERTH_INSTANCE", default_value = "default")]
        instance: InstanceName,
        #[arg(long)]
        stop_vms: bool,
        /// Remove everything that belongs to this instance.
        #[arg(long)]
        purge: bool,
    },
    Status {
        #[arg(long, env = "BERTH_INSTANCE", default_value = "default")]
        instance: InstanceName,
    },
}

pub fn main(_args: UserArgs) -> anyhow::Result<()> {
    anyhow::bail!("berthd user is not implemented yet")
}
