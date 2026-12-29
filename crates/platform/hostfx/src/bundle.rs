use std::path::{Path, PathBuf};

use roost_privd_proto::BundleProgram;
use roost_types::{Blake3, RuntimeId};
use serde::Deserialize;

use crate::{HostError, error::Context, files};

/// The programs and firmware that roost was built with, listed in `bundle.toml`.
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
    guest_agent: Option<PathBuf>,
    kernel: Option<PathBuf>,
    initrd: Option<PathBuf>,
    qemu: Option<PathBuf>,
    ovmf_code: Option<PathBuf>,
    ovmf_vars: Option<PathBuf>,
}

#[cfg(target_os = "macos")]
pub struct Hvf<'a> {
    pub qemu: &'a Path,
    pub ovmf_code: &'a Path,
    pub ovmf_vars: &'a Path,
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
impl crate::Programs {
    pub fn archive_worker(&self) -> Result<PathBuf, HostError> {
        use rustix::fs::{Access, access};

        let binary = self.path("roost-archive");
        if !binary.is_absolute() || !binary.is_file() {
            return Err(HostError::Missing(format!(
                "archive worker {}",
                binary.display()
            )));
        }
        access(&binary, Access::EXEC_OK).context("checking", binary.display())?;
        Ok(binary)
    }
}

#[cfg(target_os = "macos")]
impl Vz {
    pub fn from_pinned(path: &Path, text: String, runtime: &RuntimeId) -> Result<Self, HostError> {
        if RuntimeId(Blake3::of(text.as_bytes())) != *runtime {
            return Err(HostError::Invalid(format!("{} is damaged", path.display())));
        }
        Bundle::from_text(path.to_owned(), text)?.vz().cloned()
    }

    pub fn archive_worker(&self) -> Result<PathBuf, HostError> {
        let directory = self
            .vmm_proxy
            .parent()
            .ok_or_else(|| HostError::Invalid("the VMM proxy has no directory".into()))?;
        crate::Programs::new(directory.to_owned()).archive_worker()
    }

    pub fn direct_boot(&self) -> Result<(&Path, &Path), HostError> {
        self.kernel
            .as_deref()
            .zip(self.initrd.as_deref())
            .ok_or_else(|| {
                HostError::Invalid(
                    "direct Linux boot needs both kernel and initrd in the bundle".into(),
                )
            })
    }

    pub fn hvf(&self) -> Result<Hvf<'_>, HostError> {
        match (&self.qemu, &self.ovmf_code, &self.ovmf_vars) {
            (Some(qemu), Some(ovmf_code), Some(ovmf_vars)) => Ok(Hvf {
                qemu,
                ovmf_code,
                ovmf_vars,
            }),
            _ => Err(HostError::Invalid(
                "QEMU/HVF needs qemu, ovmf-code and ovmf-vars in the bundle".into(),
            )),
        }
    }

    fn files(&self) -> impl Iterator<Item = &Path> {
        [&self.vz, &self.vmm_proxy]
            .into_iter()
            .chain(&self.kernel)
            .chain(&self.initrd)
            .chain(&self.qemu)
            .chain(&self.ovmf_code)
            .chain(&self.ovmf_vars)
            .map(PathBuf::as_path)
    }

    pub fn check(&self) -> Result<(), HostError> {
        use rustix::fs::{Access, access};
        use std::os::unix::fs::FileExt;
        for path in self.files() {
            if !path.is_file() {
                return Err(HostError::Invalid(format!(
                    "{} must be a regular file",
                    path.display()
                )));
            }
        }
        for program in [&self.vz, &self.vmm_proxy].into_iter().chain(&self.qemu) {
            access(program, Access::EXEC_OK).context("executing", program.display())?;
        }
        if self.kernel.is_some() || self.initrd.is_some() {
            let (kernel, initrd) = self.direct_boot()?;
            access(initrd, Access::READ_OK).context("reading", initrd.display())?;
            let mut magic = [0; 4];
            std::fs::File::open(kernel)
                .and_then(|file| file.read_exact_at(&mut magic, 56))
                .context("checking ARM64 Linux Image", kernel.display())?;
            if &magic != b"ARMd" {
                return Err(HostError::Invalid(
                    "VZ needs an uncompressed ARM64 Linux Image".into(),
                ));
            }
        }
        if self.qemu.is_some() || self.ovmf_code.is_some() || self.ovmf_vars.is_some() {
            use roost_types::ARM_VIRT_FLASH_BANK_BYTES;
            let hvf = self.hvf()?;
            for path in [hvf.ovmf_code, hvf.ovmf_vars] {
                access(path, Access::READ_OK).context("reading", path.display())?;
                if path.metadata().context("reading", path.display())?.len()
                    != ARM_VIRT_FLASH_BANK_BYTES
                {
                    return Err(HostError::Invalid(format!(
                        "QEMU/HVF requires a {} MiB flash image at {}",
                        ARM_VIRT_FLASH_BANK_BYTES >> 20,
                        path.display()
                    )));
                }
            }
        }
        Ok(())
    }
}

impl Bundle {
    #[cfg(target_os = "macos")]
    pub fn for_macos_daemon() -> Result<Self, HostError> {
        Self::load_macos_daemon(
            std::env::var_os(crate::BUNDLE_VAR)
                .as_deref()
                .map(Path::new),
            std::env::current_exe,
        )
    }

    #[cfg(target_os = "macos")]
    fn load_macos_daemon(
        explicit: Option<&Path>,
        executable: impl FnOnce() -> std::io::Result<PathBuf>,
    ) -> Result<Self, HostError> {
        if let Some(path) = explicit {
            return Self::load(path);
        }

        let executable = executable()
            .and_then(|path| path.canonicalize())
            .context("finding", "the running daemon")?;
        let package = executable
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| HostError::Invalid("the daemon has no package directory".into()))?;
        let path = package.join("libexec/roost/bundle.toml");
        match Self::load(&path) {
            Err(HostError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                Err(HostError::Missing(format!(
                    "the packaged runtime at {}; set ROOST_BUNDLE to a macOS runtime file",
                    path.display()
                )))
            }
            result => result,
        }
    }

    /// Every path must be absolute and exist.
    pub fn load(path: &Path) -> Result<Self, HostError> {
        let source = path.canonicalize().context("finding", path.display())?;
        let text = files::read_text(&source)?
            .ok_or_else(|| HostError::Missing(source.display().to_string()))?;
        Self::from_text(source, text)
    }

    fn from_text(source: PathBuf, text: String) -> Result<Self, HostError> {
        let programs: Programs = toml::from_str(&text)
            .map_err(|error| HostError::Invalid(format!("{}: {error}", source.display())))?;
        let bundle = Self {
            source,
            text,
            programs,
        };
        for file in bundle.files().into_iter().chain(bundle.guest_agent()) {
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
        if let Some(agent) = bundle.guest_agent()
            && !agent.is_dir()
        {
            return Err(HostError::Invalid(format!(
                "{} must be a directory",
                agent.display()
            )));
        }
        Ok(bundle)
    }

    #[cfg(target_os = "macos")]
    pub fn vz(&self) -> Result<&Vz, HostError> {
        match &self.programs {
            Programs::Vz(vz) => Ok(vz),
            _ => Err(HostError::Invalid(
                "VZ needs a bundle with vz and vmm-proxy".into(),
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
            Programs::Vz(v) => v.files().collect(),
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
                BundleProgram::Qemu => vz.hvf().ok().map(|hvf| hvf.qemu),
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
        #[cfg(target_os = "macos")]
        if let Programs::Vz(vz) = &self.programs {
            return Ok(vz.hvf()?.ovmf_vars);
        }
        Ok(&self.linux()?.ovmf_vars)
    }

    pub fn systemctl(&self) -> Result<&Path, HostError> {
        Ok(&self.linux()?.systemctl)
    }

    /// A directory with the packages of the guest agent and the script that installs one of them.
    /// `None` when the bundle was built without it.
    pub fn guest_agent(&self) -> Option<&Path> {
        match &self.programs {
            Programs::Linux(programs) => programs.guest_agent.as_deref(),
            #[cfg(target_os = "macos")]
            Programs::Vz(programs) => programs.guest_agent.as_deref(),
        }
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
    fn mac_daemon_finds_the_bundle_beside_its_real_installation() {
        let directory = tempfile::tempdir().unwrap();
        let package = directory.path().join("node");
        let daemon = package.join("bin/roostd");
        let helper = std::env::current_exe().unwrap();
        std::fs::create_dir_all(daemon.parent().unwrap()).unwrap();
        std::fs::write(&daemon, "").unwrap();
        let entry = directory.path().join("roostd");
        std::os::unix::fs::symlink(&daemon, &entry).unwrap();
        let discover = || Bundle::load_macos_daemon(None, || Ok(entry.clone()));
        assert!(discover().unwrap_err().to_string().contains("ROOST_BUNDLE"));

        let manifest = package.join("libexec/roost/bundle.toml");
        std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        let programs = format!("vz={helper:?}\nvmm-proxy={helper:?}\n");
        let agent = package.join("setup");
        std::fs::write(&manifest, format!("{programs}guest-agent={agent:?}\n")).unwrap();
        assert!(discover().is_err());
        std::fs::create_dir(&agent).unwrap();
        let found = discover().unwrap();
        assert_eq!(found.source(), manifest.canonicalize().unwrap());
        assert_eq!(found.guest_agent(), Some(agent.as_path()));
        let runtime = found.vz().unwrap();
        runtime.check().unwrap();
        assert!(runtime.direct_boot().is_err());
        assert!(runtime.hvf().is_err());

        let custom = directory.path().join("custom.toml");
        let explicit = || Bundle::load_macos_daemon(Some(&custom), || panic!("explicit bundle"));
        assert!(explicit().is_err());
        std::fs::write(&custom, programs).unwrap();
        let found = explicit().unwrap();
        assert_eq!(found.source(), custom.canonicalize().unwrap());
        assert!(found.guest_agent().is_none());
    }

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
    #[cfg(target_os = "macos")]
    fn mac_bundles_need_complete_boot_inputs_for_each_enabled_mode() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bundle.toml");
        let tool = std::env::current_exe().unwrap();
        let code = directory.path().join("code.fd");
        let vars = directory.path().join("vars.fd");
        let code_file = std::fs::File::create(&code).unwrap();
        let vars_file = std::fs::File::create(&vars).unwrap();
        let load = |extra: &str| {
            std::fs::write(&path, format!("vz={tool:?}\nvmm-proxy={tool:?}\n{extra}")).unwrap();
            Bundle::load(&path).unwrap()
        };
        let efi = load("");
        efi.vz().unwrap().check().unwrap();
        assert!(efi.vz().unwrap().direct_boot().is_err());
        assert!(efi.vz().unwrap().hvf().is_err());
        assert!(efi.ovmf_vars().is_err());
        for input in ["kernel", "initrd", "qemu", "ovmf-code", "ovmf-vars"] {
            assert!(
                load(&format!("{input}={tool:?}"))
                    .vz()
                    .unwrap()
                    .check()
                    .is_err()
            );
        }
        let mixed = load(&format!(
            "qemu={tool:?}\novmf-code={code:?}\novmf-vars={vars:?}"
        ));
        let runtime = mixed.vz().unwrap();
        assert!(runtime.check().is_err());
        code_file.set_len(64 << 20).unwrap();
        vars_file.set_len(128 << 10).unwrap();
        assert!(runtime.check().is_err());
        vars_file.set_len(64 << 20).unwrap();
        runtime.check().unwrap();
        assert_eq!(runtime.hvf().unwrap().ovmf_code, code);
        assert_eq!(mixed.ovmf_vars().unwrap(), vars);
        assert_eq!(mixed.program(BundleProgram::Qemu), Some(tool.as_path()));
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
        std::fs::write(&agent, "").unwrap();
        Bundle::load(&path).unwrap_err();
        std::fs::remove_file(&agent).unwrap();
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
