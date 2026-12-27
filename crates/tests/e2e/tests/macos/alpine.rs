use super::*;

pub(super) fn alpine_boot(
    lab: &Lab,
    name: &str,
    backend: &str,
    serial: &str,
    prior: &str,
) -> String {
    alpine_boot_via(lab, &[], name, backend, serial, prior)
}

pub(super) fn alpine_boot_via(
    lab: &Lab,
    prefix: &[&str],
    name: &str,
    backend: &str,
    serial: &str,
    prior: &str,
) -> String {
    let vm = |args: &[&str]| lab.cli(&[prefix, &["vm"], args].concat());
    let log = || {
        let out = lab.output(&[prefix, &["vm", "log", name]].concat(), None);
        out.status
            .success()
            .then(|| serde_json::from_slice::<Value>(&out.stdout).unwrap())
    };
    let last = log();
    vm(&["start", name]);
    let saved = wait_for(|| {
        let now = log()?;
        if last
            .as_ref()
            .is_some_and(|old| old["incarnation"] == now["incarnation"])
        {
            return None;
        }
        let text = now["text"].as_str()?;
        let (_, suffix) =
            text.split_once("ROOST_ALPINE=3.25.1 ARCH=aarch64 EFI=1 CONSOLE=/dev/hvc0 SERIAL=")?;
        let (line, _) = suffix.split_once('\n')?;
        let (identity, saved) = line.trim_end().split_once(" SAVED=").unwrap();
        assert_eq!(identity, format!("{serial} PRIOR={prior}"), "{backend}");
        assert_ne!(saved, prior);
        assert_eq!(uuid::Uuid::parse_str(saved).unwrap().to_string(), saved);
        Some(saved.to_owned())
    });
    let stopped = || {
        let report = vm(&["show", name]);
        let s = &report["status"];
        (s["phase"] == "stopped" && s["lock"].is_null()).then_some(())
    };
    wait_for(stopped);
    // Guest poweroff leaves desired power set to running.
    vm(&["stop", name, "--grace", "10s"]);
    wait_for(stopped);
    saved
}
