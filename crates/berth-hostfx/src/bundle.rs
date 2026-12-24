use std::path::{Path, PathBuf};

use berth_privd_proto::BundleProgram;
use serde::Deserialize;

use crate::HostError;

/// The programs and firmware that berth was built with, listed in `bundle.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Bundle {
    qemu: PathBuf,
    qemu_img: PathBuf,
    cloud_hypervisor: Option<PathBuf>,
    vhost_device_vsock: PathBuf,
    passt: PathBuf,
    vmm_proxy: PathBuf,
    ovmf_code: PathBuf,
    ovmf_vars: PathBuf,
    systemctl: PathBuf,
}

impl Bundle {
    /// Every path must be absolute and exist.
    pub fn load(_path: &Path) -> Result<Self, HostError> {
        todo!()
    }

    /// `None` when the bundle was built without it.
    pub fn program(&self, program: BundleProgram) -> Option<&Path> {
        match program {
            BundleProgram::Qemu => Some(&self.qemu),
            BundleProgram::CloudHypervisor => self.cloud_hypervisor.as_deref(),
            BundleProgram::VhostDeviceVsock => Some(&self.vhost_device_vsock),
            BundleProgram::Passt => Some(&self.passt),
            BundleProgram::VmmProxy => Some(&self.vmm_proxy),
        }
    }

    pub fn qemu_img(&self) -> &Path {
        &self.qemu_img
    }

    pub fn ovmf_code(&self) -> &Path {
        &self.ovmf_code
    }

    pub fn ovmf_vars(&self) -> &Path {
        &self.ovmf_vars
    }

    pub fn systemctl(&self) -> &Path {
        &self.systemctl
    }
}
