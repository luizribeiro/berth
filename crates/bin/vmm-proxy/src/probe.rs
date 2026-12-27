use std::{path::Path, process::Command};

use anyhow::{Context, ensure};
use berth_hostfx::Bundle;

pub fn vz() -> anyhow::Result<()> {
    let source = std::env::var_os(berth_hostfx::bundle_variable(&berth_hostfx::ProcessEnv))
        .context("ROOST_BUNDLE is not set")?;
    let bundle = Bundle::load(Path::new(&source))?;
    let runtime = bundle.vz()?;
    runtime.check()?;
    let helper = Command::new(&runtime.vz)
        .arg("probe")
        .output()
        .with_context(|| format!("probing {}", runtime.vz.display()))?;
    ensure!(
        helper.status.success(),
        "VZ probe failed with {}: {}",
        helper.status,
        String::from_utf8_lossy(&helper.stderr).trim()
    );
    let mut facts: serde_json::Value = serde_json::from_slice(&helper.stdout)?;
    let object = facts
        .as_object_mut()
        .context("expected a VZ probe object")?;
    object.insert("directKernel".into(), runtime.direct_boot().is_ok().into());
    serde_json::to_writer(std::io::stdout().lock(), &facts)?;
    Ok(())
}
