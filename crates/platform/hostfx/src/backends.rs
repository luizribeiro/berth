#![expect(
    unexpected_cfgs,
    reason = "keyed_enum asks for the feature `schema`, which a crate without schemas lacks"
)]

use std::env::consts::{ARCH, OS};

use roost_privd_proto::{BundleProgram, HostMode};

use crate::HostError;

roost_types::keyed_enum!(
    /// Command lines list the names in this order.
    Backend {
        Vz => "vz",
        Qemu => "qemu",
        CloudHypervisor => "ch",
        /// Runs no guests.
        Fake => "fake",
    }
);

impl Backend {
    /// What launchd starts for a VM: the program and the name under which the VMM proxy knows it.
    pub const fn runner(self) -> Option<(BundleProgram, &'static str)> {
        match self {
            Self::Vz => Some((BundleProgram::Vz, "vz")),
            Self::Qemu => Some((BundleProgram::Qemu, "hvf")),
            Self::CloudHypervisor | Self::Fake => None,
        }
    }

    /// Whether the firmware keeps its variables in the format of Virtualization.framework, and not in
    /// that of EDK II.
    pub const fn vz_nvram(self) -> bool {
        match self {
            Self::Vz => true,
            Self::Qemu | Self::CloudHypervisor | Self::Fake => false,
        }
    }

    pub fn of_runner(name: &str) -> Option<Self> {
        let mut all = Self::ALL.iter().copied();
        all.find(|backend| backend.runner().is_some_and(|(_, own)| own == name))
    }

    pub const fn supervisable(self) -> bool {
        self.runner().is_some()
    }

    /// Why a daemon in this mode cannot use the backend on such a host.
    pub fn refused(self, os: &str, arch: &str, mode: HostMode) -> Option<&'static str> {
        let darwin = os == "macos";
        let apple_session = darwin && arch == "aarch64" && mode == HostMode::User;
        match self {
            Self::Vz => (!apple_session).then_some("vz requires Apple Silicon macOS in user mode"),
            Self::Qemu => (darwin && !apple_session)
                .then_some("QEMU on macOS requires Apple Silicon in user mode"),
            Self::CloudHypervisor => Some("the Cloud Hypervisor backend is not implemented"),
            Self::Fake => {
                (mode != HostMode::User).then_some("the fake backend is only for user mode")
            }
        }
    }
}

/// Order chooses between backends that are equally suitable for a guest.
#[derive(Debug, PartialEq, Eq)]
pub struct BackendSelection(Vec<Backend>);

impl BackendSelection {
    pub fn new(mode: HostMode, backends: Vec<Backend>) -> Result<Self, HostError> {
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
            if let Some(reason) = backend.refused(OS, ARCH, mode) {
                return Err(HostError::Invalid(reason.into()));
            }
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
    fn every_backend_says_on_which_hosts_it_runs() {
        for (os, arch, user, system) in [
            ("linux", "x86_64", &[Qemu, Fake][..], &[Qemu][..]),
            ("linux", "aarch64", &[Qemu, Fake], &[Qemu]),
            ("macos", "aarch64", &[Vz, Qemu, Fake], &[]),
            ("macos", "x86_64", &[Fake], &[]),
        ] {
            for (mode, expected) in [(HostMode::User, user), (HostMode::System, system)] {
                let mut usable = Backend::ALL.to_vec();
                usable.retain(|backend| backend.refused(os, arch, mode).is_none());
                assert_eq!(usable, expected, "{os} {arch} {mode:?}");
            }
        }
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
    fn the_proxy_can_tell_every_runner_apart() {
        for &backend in Backend::ALL {
            let name = backend.runner().map(|(_, name)| name);
            assert_eq!(name.and_then(Backend::of_runner), name.map(|_| backend));
        }
        assert_eq!(Backend::of_runner("hvf-exec"), None);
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
