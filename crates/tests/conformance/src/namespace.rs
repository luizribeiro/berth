use std::{ffi::OsStr, process::Command};

/// `program`, started by a script that is root of namespaces of its own. The script gets `args` and
/// then the program, which has to replace it.
pub fn namespace(options: &[&str], script: &str, args: &[&OsStr], program: &Command) -> Command {
    let mut command = Command::new("unshare");
    command
        .args(["--user", "--map-root-user"])
        .args(options)
        .args(["sh", "-c", script, "sh"])
        .args(args)
        .arg(program.get_program())
        .args(program.get_args());
    for (name, value) in program.get_envs() {
        command.envs(value.map(|value| (name, value)));
    }
    command
}
