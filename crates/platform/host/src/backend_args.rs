use std::{env::consts::OS, error::Error};

use clap::builder::{PossibleValue, PossibleValuesParser, TypedValueParser};
use roost_hostfx::Backend;

/// Parsed without being offered, so that its refusal can give the reason.
const CLOUD_HYPERVISOR: &str = "ch";

fn backend_names(supervised: bool) -> impl TypedValueParser<Value = Backend> {
    let names = Backend::ALL
        .iter()
        .copied()
        .filter(move |backend| !supervised || backend.supervisable())
        .map(|backend| {
            let value = PossibleValue::new(backend.key());
            match backend {
                Backend::Vz => {
                    value.help("ARM64 Linux with Virtualization.framework on Apple Silicon")
                }
                Backend::Fake => value.help("Runs no guests. For tests."),
                Backend::Qemu => value,
            }
        })
        .chain([PossibleValue::new(CLOUD_HYPERVISOR).hide(true)]);
    PossibleValuesParser::new(names).try_map(|name| parse_backend(&name))
}

fn parse_backend(name: &str) -> Result<Backend, Box<dyn Error + Send + Sync>> {
    match name {
        CLOUD_HYPERVISOR => Err("the Cloud Hypervisor backend is not implemented".into()),
        _ => Ok(name.parse()?),
    }
}

#[derive(Debug, clap::Args)]
pub struct BackendArgs<const SUPERVISED: bool = false> {
    /// Repeat or use a comma-separated list. Earlier backends win a tie.
    #[arg(
        long = "backend",
        value_name = "BACKEND",
        value_parser = backend_names(SUPERVISED),
        value_delimiter = ',',
        default_value = Backend::default_on(OS).key(),
    )]
    pub order: Vec<Backend>,
}

#[cfg(test)]
mod tests {
    use clap::{Args as _, Command, Parser, error::ErrorKind};

    use super::{
        Backend::{Qemu, Vz},
        *,
    };

    #[derive(Parser)]
    struct Up {
        #[command(flatten)]
        backend: BackendArgs<true>,
    }

    fn plain_and_supervised() -> [Command; 2] {
        let command = Command::new("roostd");
        [
            BackendArgs::<false>::augment_args(command.clone()),
            BackendArgs::<true>::augment_args(command),
        ]
    }

    #[test]
    fn supervised_selection_accepts_both_forms_of_the_flag() {
        let default = Up::try_parse_from(["up"]).unwrap();
        assert_eq!(default.backend.order, [Backend::default_on(OS)]);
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

    #[test]
    fn cloud_hypervisor_is_refused_as_not_implemented() {
        for mut command in plain_and_supervised() {
            for names in ["ch", "vz,ch", "ch,qemu"] {
                let args = ["roostd", "--backend", names];
                let error = command.try_get_matches_from_mut(args).unwrap_err();
                assert_eq!(error.kind(), ErrorKind::ValueValidation, "{names}");
                let said = error.to_string();
                let reason = "the Cloud Hypervisor backend is not implemented";
                assert!(said.contains(reason), "{said}");
            }
        }
    }

    #[test]
    fn cloud_hypervisor_is_never_offered_as_a_choice() {
        for mut command in plain_and_supervised() {
            let args = ["roostd", "--backend", "other"];
            let unknown = command.try_get_matches_from_mut(args).unwrap_err();
            assert_eq!(unknown.kind(), ErrorKind::InvalidValue);
            for said in [
                unknown.to_string(),
                command.render_help().to_string(),
                command.render_long_help().to_string(),
            ] {
                let words: Vec<_> = said.split(|c: char| !c.is_alphanumeric()).collect();
                assert!(words.contains(&"qemu"), "{said}");
                assert!(!words.contains(&"ch"), "{said}");
            }
        }
    }
}
