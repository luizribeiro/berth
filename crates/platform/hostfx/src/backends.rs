use roost_privd_proto::HostMode;

use crate::HostError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Qemu,
    CloudHypervisor,
    Vz,
    /// Runs no guests.
    Fake,
}

impl Backend {
    pub const ALL: [Self; 4] = [Self::Vz, Self::Qemu, Self::CloudHypervisor, Self::Fake];

    pub fn supervisable(self) -> bool {
        matches!(self, Self::Vz | Self::Qemu)
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Qemu => "qemu",
            Self::CloudHypervisor => "ch",
            Self::Vz => "vz",
            Self::Fake => "fake",
        }
    }
}

/// Order chooses between backends that are equally suitable for a guest.
#[derive(Debug, PartialEq, Eq)]
pub struct BackendSelection(Vec<Backend>);

impl BackendSelection {
    pub fn new(mode: HostMode, backends: Vec<Backend>) -> Result<Self, HostError> {
        let apple = cfg!(all(target_os = "macos", target_arch = "aarch64"));
        let darwin = cfg!(target_os = "macos");
        if backends.is_empty() {
            return Err(HostError::Invalid("enable at least one backend".into()));
        }
        if backends.len() > 1 && backends.contains(&Backend::Fake) {
            return Err(HostError::Invalid(
                "the fake backend uses a simulated host and must run alone".into(),
            ));
        }
        for (index, backend) in backends.iter().enumerate() {
            if backends[..index].contains(backend) {
                return Err(HostError::Invalid(
                    "each backend may be enabled only once".into(),
                ));
            }
            let reason = match backend {
                Backend::Vz if !apple || mode != HostMode::User => {
                    "vz requires Apple Silicon macOS in user mode"
                }
                Backend::Qemu if darwin && (!apple || mode != HostMode::User) => {
                    "QEMU on macOS requires Apple Silicon in user mode"
                }
                Backend::Fake if mode != HostMode::User => "the fake backend is only for user mode",
                Backend::CloudHypervisor => "the Cloud Hypervisor backend is not implemented",
                _ => continue,
            };
            return Err(HostError::Invalid(reason.into()));
        }
        Ok(Self(backends))
    }

    pub fn into_backends(self) -> Vec<Backend> {
        self.0
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn contains(&self, backend: Backend) -> bool {
        self.0.contains(&backend)
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn supervised(&self) -> Result<String, HostError> {
        if let Some(backend) = self.0.iter().find(|backend| !backend.supervisable()) {
            return Err(HostError::Invalid(format!(
                "{} cannot run under launchd",
                backend.key()
            )));
        }
        Ok(self
            .0
            .iter()
            .map(|backend| backend.key())
            .collect::<Vec<_>>()
            .join(","))
    }
}

#[cfg(test)]
mod tests {
    use super::{Backend::*, *};

    #[test]
    fn invalid_backend_combinations_are_refused_before_opening_a_host() {
        for backends in [
            vec![],
            vec![Fake, Qemu],
            vec![Qemu, Fake],
            vec![Qemu, Qemu],
            vec![CloudHypervisor],
        ] {
            assert!(BackendSelection::new(HostMode::User, backends).is_err());
        }
        let fake = BackendSelection::new(HostMode::User, vec![Fake]).unwrap();
        assert!(fake.supervised().is_err());
        assert_eq!(fake.into_backends(), [Fake]);
        assert!(BackendSelection::new(HostMode::System, vec![Fake]).is_err());
    }

    #[test]
    fn vz_requires_an_apple_silicon_user_session() {
        assert!(BackendSelection::new(HostMode::System, vec![Vz]).is_err());
        let user = BackendSelection::new(HostMode::User, vec![Qemu, Vz]);
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(user.unwrap().into_backends(), [Qemu, Vz]);
        } else {
            assert!(user.is_err());
        }
    }

    #[test]
    fn qemu_system_mode_requires_linux() {
        let system = BackendSelection::new(HostMode::System, vec![Qemu]);
        assert_eq!(system.is_err(), cfg!(target_os = "macos"));
    }

    #[test]
    fn launchd_uses_the_configured_backend_order() {
        for (order, expected) in [
            (vec![Vz], "vz"),
            (vec![Qemu], "qemu"),
            (vec![Qemu, Vz], "qemu,vz"),
            (vec![Vz, Qemu], "vz,qemu"),
        ] {
            let selection = BackendSelection(order);
            assert_eq!(selection.contains(Qemu), expected.contains("qemu"));
            assert_eq!(selection.supervised().unwrap(), expected);
        }
    }
}
