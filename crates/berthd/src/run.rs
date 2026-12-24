use berth_types::InstanceName;
use clap::ValueEnum;

#[derive(Debug, clap::Args)]
pub struct RunArgs {
    #[arg(long, value_enum, default_value_t = Mode::User)]
    pub mode: Mode,
    /// Separates daemons of the same user. System mode has only one.
    #[arg(long, env = "BERTH_INSTANCE")]
    pub instance: Option<InstanceName>,
    #[arg(long, value_enum, default_value_t = BackendArg::Qemu)]
    pub backend: BackendArg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    User,
    System,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum BackendArg {
    Qemu,
    Ch,
    /// Runs no guests. For tests.
    Fake,
}

impl From<BackendArg> for berth_service::Backend {
    fn from(backend: BackendArg) -> Self {
        match backend {
            BackendArg::Qemu => Self::Qemu,
            BackendArg::Ch => Self::CloudHypervisor,
            BackendArg::Fake => Self::Fake,
        }
    }
}

pub fn main(_args: RunArgs) -> anyhow::Result<()> {
    anyhow::bail!("berthd run is not implemented yet")
}
