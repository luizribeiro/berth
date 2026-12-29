use roost_types::Arch;

/// QEMU's targets are known by accelerator. Other backends can use the same accelerator.
pub fn target_id(backend: &str, accelerator: Option<&str>, arch: Arch) -> String {
    let arch = match arch {
        Arch::X86_64 => "x86_64",
        Arch::Aarch64 => "arm64",
    };
    match (backend, accelerator) {
        ("qemu", Some(accelerator)) => format!("{accelerator}-{arch}"),
        (backend, Some(accelerator)) => format!("{backend}-{accelerator}-{arch}"),
        (backend, None) => format!("{backend}-{arch}"),
    }
}
