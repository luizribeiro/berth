use std::{env, io, path::Path};

fn main() -> io::Result<()> {
    const GUEST: &str = "BERTH_IMAGE_WORKER_GUEST";

    println!("cargo:rustc-check-cfg=cfg(berth_image_worker_guest)");
    println!("cargo:rerun-if-env-changed={GUEST}");

    if env::var_os("CARGO_FEATURE_WASMI_IMAGE_WORKER").is_some()
        && let Some(path) = env::var_os(GUEST)
    {
        let path = Path::new(&path).canonicalize()?;
        if path.file_name().and_then(|name| name.to_str()) != Some("berth_image_codec_guest.wasm")
            || !path.is_file()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected the prebuilt berth_image_codec_guest.wasm",
            ));
        }
        let path = path
            .to_str()
            .filter(|path| !path.contains(['\n', '\r']))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid Wasm build path")
            })?;
        println!("cargo:rerun-if-changed={path}");
        println!("cargo:rustc-cfg=berth_image_worker_guest");
        println!("cargo:rustc-env={GUEST}={path}");
    }

    Ok(())
}
