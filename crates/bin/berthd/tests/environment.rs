use std::process::Command;

#[test]
fn user_subcommands_respect_instance_aliases_and_supervised_jobs() {
    for supervised in [false, true] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_berthd"));
        command
            .env_clear()
            .env("BERTH_INSTANCE", "invalid/legacy")
            .env("ROOST_INSTANCE", "invalid/current")
            .args(["user", "status"]);
        if supervised {
            command.env("BERTH_MODE", "user");
        }
        let output = command.output().unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(2));
        let refused = if supervised {
            "invalid/legacy"
        } else {
            "invalid/current"
        };
        assert!(error.contains(refused), "{error}");
    }
}
