use std::{env, fs, io, path::Path};

fn main() -> io::Result<()> {
    const GUEST: &str = "ROOST_IMAGE_WORKER_GUEST";

    println!("cargo:rerun-if-env-changed={GUEST}");

    let guest = if let Some(path) = env::var_os(GUEST) {
        let path = Path::new(&path).canonicalize()?;
        if path.file_name().and_then(|name| name.to_str()) != Some("roost_image_codec_guest.wasm")
            || !path.is_file()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected the prebuilt roost_image_codec_guest.wasm",
            ));
        }
        let watched = path
            .to_str()
            .filter(|path| !path.contains(['\n', '\r']))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid Wasm build path")
            })?;
        println!("cargo:rerun-if-changed={watched}");
        fs::read(&path)?
    } else {
        Vec::new()
    };

    let out = env::var_os("OUT_DIR").ok_or(io::ErrorKind::NotFound)?;
    fs::write(Path::new(&out).join("guest.wasm"), guest)
}
