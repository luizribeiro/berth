use std::path::{Path, PathBuf};

use berth_privd_proto::BundleProgram;
use berth_types::{Blake3, RuntimeId};
use serde::Deserialize;

use crate::{HostError, error::Context, files};

/// The programs and firmware that berth was built with, listed in `bundle.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bundle {
    source: PathBuf,
    text: String,
    programs: Programs,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
enum Programs {
    Linux(Linux),
    #[cfg(target_os = "macos")]
    Vz(Vz),
}

#[cfg(target_os = "macos")]
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Vz {
    pub vz: PathBuf,
    pub vmm_proxy: PathBuf,
    pub kernel: PathBuf,
    pub initrd: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Linux {
    qemu: PathBuf,
    cloud_hypervisor: Option<PathBuf>,
    vhost_device_vsock: PathBuf,
    passt: PathBuf,
    vmm_proxy: PathBuf,
    ovmf_code: PathBuf,
    ovmf_vars: PathBuf,
    systemctl: PathBuf,
    guest_agent: Option<PathBuf>,
}

#[cfg(target_os = "macos")]
impl Vz {
    pub fn direct_boot(&self) -> Result<(&Path, &Path), HostError> {
        Ok((&self.kernel, &self.initrd))
    }

    pub fn check(&self) -> Result<(), HostError> {
        use rustix::fs::{Access, access};
        use std::os::unix::fs::FileExt;
        for path in [&self.vz, &self.vmm_proxy, &self.initrd, &self.kernel] {
            if !path.is_file() {
                return Err(HostError::Invalid(format!(
                    "{} must be a regular file",
                    path.display()
                )));
            }
        }
        for program in [&self.vz, &self.vmm_proxy] {
            access(program, Access::EXEC_OK).context("executing", program.display())?;
        }
        access(&self.initrd, Access::READ_OK).context("reading", self.initrd.display())?;
        let mut magic = [0; 4];
        std::fs::File::open(&self.kernel)
            .and_then(|file| file.read_exact_at(&mut magic, 56))
            .context("checking ARM64 Linux Image", self.kernel.display())?;
        if &magic != b"ARMd" {
            return Err(HostError::Invalid(
                "VZ needs an uncompressed ARM64 Linux Image".into(),
            ));
        }
        Ok(())
    }
}

impl Bundle {
    /// Every path must be absolute and exist.
    pub fn load(path: &Path) -> Result<Self, HostError> {
        let source = path.canonicalize().context("finding", path.display())?;
        let text = files::read_text(&source)?
            .ok_or_else(|| HostError::Missing(source.display().to_string()))?;
        let programs: Programs = toml::from_str(&text)
            .map_err(|error| HostError::Invalid(format!("{}: {error}", source.display())))?;
        let bundle = Self {
            source,
            text,
            programs,
        };
        for file in bundle.files() {
            if !file.is_absolute() {
                return Err(HostError::Invalid(format!(
                    "{} is not an absolute path",
                    file.display()
                )));
            }
            if !file.exists() {
                return Err(HostError::Missing(file.display().to_string()));
            }
        }
        Ok(bundle)
    }

    #[cfg(target_os = "macos")]
    pub fn vz(&self) -> Result<&Vz, HostError> {
        match &self.programs {
            Programs::Vz(vz) => Ok(vz),
            _ => Err(HostError::Invalid(
                "VZ needs a bundle with vz, vmm-proxy, kernel and initrd".into(),
            )),
        }
    }

    fn linux(&self) -> Result<&Linux, HostError> {
        match &self.programs {
            Programs::Linux(programs) => Ok(programs),
            #[cfg(target_os = "macos")]
            Programs::Vz(_) => Err(HostError::Invalid(
                "a VZ runtime has no systemd or UEFI firmware".into(),
            )),
        }
    }

    fn files(&self) -> Vec<&Path> {
        match &self.programs {
            #[cfg(target_os = "macos")]
            Programs::Vz(v) => vec![&v.vz, &v.vmm_proxy, &v.kernel, &v.initrd],
            Programs::Linux(programs) => [
                &programs.qemu,
                &programs.vhost_device_vsock,
                &programs.passt,
                &programs.vmm_proxy,
                &programs.ovmf_code,
                &programs.ovmf_vars,
                &programs.systemctl,
            ]
            .into_iter()
            .chain(&programs.cloud_hypervisor)
            .chain(&programs.guest_agent)
            .map(PathBuf::as_path)
            .collect(),
        }
    }

    pub fn id(&self) -> RuntimeId {
        RuntimeId(Blake3::of(self.text.as_bytes()))
    }

    /// The file this was read from, without links.
    pub fn source(&self) -> &Path {
        &self.source
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// `None` when the bundle was built without it.
    pub fn program(&self, program: BundleProgram) -> Option<&Path> {
        #[cfg(target_os = "macos")]
        if let Programs::Vz(vz) = &self.programs {
            return match program {
                BundleProgram::Vz => Some(&vz.vz),
                BundleProgram::VmmProxy => Some(&vz.vmm_proxy),
                _ => None,
            };
        }
        let programs = self.linux().ok()?;
        match program {
            BundleProgram::Vz => None,
            BundleProgram::Qemu => Some(&programs.qemu),
            BundleProgram::CloudHypervisor => programs.cloud_hypervisor.as_deref(),
            BundleProgram::VhostDeviceVsock => Some(&programs.vhost_device_vsock),
            BundleProgram::Passt => Some(&programs.passt),
            BundleProgram::VmmProxy => Some(&programs.vmm_proxy),
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn ovmf_code(&self) -> &Path {
        let Programs::Linux(linux) = &self.programs;
        &linux.ovmf_code
    }

    pub fn ovmf_vars(&self) -> Result<&Path, HostError> {
        Ok(&self.linux()?.ovmf_vars)
    }

    pub fn systemctl(&self) -> Result<&Path, HostError> {
        Ok(&self.linux()?.systemctl)
    }

    /// A directory with the packages of the guest agent and the script that installs one of them.
    /// `None` when the bundle was built without it.
    pub fn guest_agent(&self) -> Option<&Path> {
        self.linux().ok()?.guest_agent.as_deref()
    }

    /// A bundle of empty files in `directory`, for hosts that run no guests.
    pub fn placeholder(directory: &Path) -> Result<Self, HostError> {
        let text: String = [
            "qemu",
            "vhost-device-vsock",
            "passt",
            "vmm-proxy",
            "ovmf-code",
            "ovmf-vars",
            "systemctl",
        ]
        .into_iter()
        .map(|name| {
            let file = directory.join(name);
            files::write_if_changed(&file, name.as_bytes(), 0o600)?;
            Ok(format!("{name} = {file:?}\n"))
        })
        .collect::<Result<_, HostError>>()?;
        let path = directory.join("bundle.toml");
        files::write_if_changed(&path, text.as_bytes(), 0o600)?;
        Self::load(&path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn a_vz_bundle_exposes_only_its_runner_and_signed_helper() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bundle.toml");
        let image = directory.path().join("Image");
        let binary = std::env::current_exe().unwrap();
        std::fs::write(
            &path,
            format!("vz={binary:?}\nvmm-proxy={binary:?}\nkernel={image:?}\ninitrd={image:?}\n"),
        )
        .unwrap();
        assert!(Bundle::load(&path).is_err());
        std::fs::write(&image, [0; 64]).unwrap();
        let bundle = Bundle::load(&path).unwrap();
        assert_eq!(bundle.program(BundleProgram::Qemu), None);
        assert_eq!(bundle.program(BundleProgram::Vz), Some(binary.as_path()));
        assert!(bundle.systemctl().is_err());
        let vz = bundle.vz().unwrap();
        assert!(vz.check().is_err());
        let mut data = [0; 64];
        data[56..60].copy_from_slice(b"ARMd");
        std::fs::write(&image, data).unwrap();
        vz.check().unwrap();
        let mut bad = vz.clone();
        bad.vmm_proxy = image;
        assert!(bad.check().is_err());
    }

    #[test]
    fn a_bundle_is_known_by_its_content() {
        let directory = tempfile::tempdir().unwrap();
        let bundle = Bundle::placeholder(directory.path()).unwrap();
        assert_eq!(bundle.program(BundleProgram::CloudHypervisor), None);
        assert_eq!(
            bundle.program(BundleProgram::VmmProxy),
            Some(directory.path().join("vmm-proxy").as_path())
        );

        assert_eq!(bundle.guest_agent(), None);

        let copy = directory.path().join("copy.toml");
        std::fs::write(&copy, bundle.text()).unwrap();
        assert_eq!(Bundle::load(&copy).unwrap().id(), bundle.id());
        std::fs::write(&copy, format!("{}# changed\n", bundle.text())).unwrap();
        assert_ne!(Bundle::load(&copy).unwrap().id(), bundle.id());
    }

    #[test]
    fn a_guest_agent_must_exist_if_there_is_one() {
        let directory = tempfile::tempdir().unwrap();
        let bundle = Bundle::placeholder(directory.path()).unwrap();
        let path = directory.path().join("with-agent.toml");
        let agent = directory.path().join("agent");
        std::fs::write(&path, format!("{}guest-agent = {agent:?}\n", bundle.text())).unwrap();
        Bundle::load(&path).unwrap_err();
        std::fs::create_dir(&agent).unwrap();
        assert_eq!(
            Bundle::load(&path).unwrap().guest_agent(),
            Some(agent.as_path())
        );
    }

    #[test]
    fn missing_and_relative_programs_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let bundle = Bundle::placeholder(directory.path()).unwrap();
        let path = directory.path().join("bad.toml");
        let passt = directory.path().join("passt");
        for (from, to) in [
            (passt.to_str().unwrap(), "/nonexistent/passt"),
            (passt.to_str().unwrap(), "passt"),
            ("passt = ", "other = "),
        ] {
            std::fs::write(&path, bundle.text().replace(from, to)).unwrap();
            Bundle::load(&path).unwrap_err();
        }
    }
}
