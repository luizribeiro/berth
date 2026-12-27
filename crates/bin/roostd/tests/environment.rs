use std::process::Command;

#[test]
fn user_subcommands_respect_instance_in_supervised_jobs() {
    for supervised in [false, true] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_roostd"));
        command
            .env_clear()
            .env("ROOST_INSTANCE", "invalid/current")
            .args(["user", "status"]);
        if supervised {
            command.env("ROOST_MODE", "user");
        }
        let output = command.output().unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(error.contains("invalid/current"), "{error}");
    }
}
