//! The bundled guest never owns a file or calls a host API other than its two imports.

#[cfg(any(all(target_arch = "wasm32", target_os = "unknown"), test))]
mod transfer;

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod guest;
