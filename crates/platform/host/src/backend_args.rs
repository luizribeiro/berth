use clap::builder::{PossibleValue, PossibleValuesParser, TypedValueParser};
use roost_hostfx::Backend;

const DEFAULT_BACKEND: Backend = if cfg!(target_os = "macos") {
    Backend::Vz
} else {
    Backend::Qemu
};

fn backend_names(supervised: bool) -> impl TypedValueParser<Value = Backend> {
    let names = Backend::ALL
        .into_iter()
        .filter(move |backend| !supervised || backend.supervisable())
        .map(|backend| {
            let value = PossibleValue::new(backend.key());
            match backend {
                Backend::Vz => {
                    value.help("ARM64 Linux with Virtualization.framework on Apple Silicon")
                }
                Backend::Fake => value.help("Runs no guests. For tests."),
                _ => value,
            }
        });
    PossibleValuesParser::new(names).map(|name| {
        Backend::ALL
            .into_iter()
            .find(|backend| backend.key() == name)
            .expect("the parser accepts only known backend names")
    })
}

#[derive(Debug, clap::Args)]
pub struct BackendArgs<const SUPERVISED: bool = false> {
    /// Repeat or use a comma-separated list. Earlier backends win a tie.
    #[arg(
        long = "backend",
        value_name = "BACKEND",
        value_parser = backend_names(SUPERVISED),
        value_delimiter = ',',
        default_value = DEFAULT_BACKEND.key(),
    )]
    pub order: Vec<Backend>,
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{
        Backend::{Qemu, Vz},
        *,
    };

    #[derive(Parser)]
    struct Up {
        #[command(flatten)]
        backend: BackendArgs<true>,
    }

    #[test]
    fn supervised_selection_accepts_both_forms_of_the_flag() {
        let default = Up::try_parse_from(["up"]).unwrap();
        assert_eq!(default.backend.order, [DEFAULT_BACKEND]);
        let together = Up::try_parse_from(["up", "--backend", "vz,qemu"]).unwrap();
        assert_eq!(together.backend.order, [Vz, Qemu]);
        let repeated = Up::try_parse_from(["up", "--backend", "qemu", "--backend", "vz"]).unwrap();
        assert_eq!(repeated.backend.order, [Qemu, Vz]);
    }

    #[test]
    fn supervised_selection_rejects_unknown_and_foreground_only_names() {
        for name in ["", "vz,", ",qemu", "fake", "fake,vz", "ch", "other"] {
            assert!(Up::try_parse_from(["up", "--backend", name]).is_err());
        }
    }
}
