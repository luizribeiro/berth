//! What logind knows about whether somebody needs the guest.

use std::{path::Path, process::Stdio, time::Duration};

use roost_agent_proto::{AgentError, AgentErrorCode, GuestActivity};
use tokio::{process::Command, time::timeout};

use crate::wire::agent_error;

/// It speaks to logind, and is there wherever logind is.
const LOGINCTL: &str = "loginctl";
/// For all questions together. The rest of the report waits for them, and so does whatever the host
/// asks next.
const PATIENCE: Duration = Duration::from_secs(2);

/// `None` if nobody can tell, because the guest has no logind or it does not answer.
pub async fn gather() -> Option<GuestActivity> {
    ask(LOGINCTL.as_ref()).await
}

/// Whether the guest may go down for want of anybody who uses it.
pub fn nobody_needs_it(activity: Option<GuestActivity>) -> Result<(), AgentError> {
    let why = match activity {
        None => "cannot tell whether somebody is logged in",
        Some(GuestActivity {
            logged_in: true, ..
        }) => "somebody is logged in",
        Some(GuestActivity {
            inhibited: true, ..
        }) => "something in the guest inhibits it",
        Some(_) => return Ok(()),
    };
    Err(agent_error(AgentErrorCode::InUse, why))
}

async fn ask(loginctl: &Path) -> Option<GuestActivity> {
    let answers = async {
        let sessions = run(loginctl, &["list-sessions", "--no-legend"]).await?;
        Some(GuestActivity {
            logged_in: is_logged_in(loginctl, &sessions).await?,
            inhibited: is_inhibited(&show(loginctl, INHIBITED, &[]).await?)?,
        })
    };
    timeout(PATIENCE, answers).await.ok()?
}

const SESSION: &[&str] = &["Class", "State", "TTY"];
/// The second is what newer versions have for inhibitors that a privileged request may pass over.
const INHIBITED: &[&str] = &["BlockInhibited", "BlockWeakInhibited"];

/// A session that ends between the two questions makes the second one fail. The next report tells.
async fn is_logged_in(loginctl: &Path, sessions: &str) -> Option<bool> {
    let ids: Vec<_> = sessions
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    if ids.is_empty() {
        return Some(false);
    }
    let sessions = show(loginctl, SESSION, &ids).await?;
    let sessions: Option<Vec<_>> = sessions.split("\n\n").map(is_somebody).collect();
    Some(sessions?.contains(&true))
}

/// Without sessions, loginctl shows logind itself.
async fn show(loginctl: &Path, properties: &[&str], sessions: &[&str]) -> Option<String> {
    // By default it leaves out what is empty, which would look as if logind did not know it.
    let mut args = vec!["show-session", "--all"];
    args.extend(
        properties
            .iter()
            .flat_map(|property| ["--property", property]),
    );
    args.extend(sessions);
    run(loginctl, &args).await
}

async fn run(loginctl: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new(loginctl)
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    output.status.success().then_some(text)
}

fn property<'a>(shown: &'a str, name: &str) -> Option<&'a str> {
    shown
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
}

/// Whether a person has this session, and it is not one that only waits for its processes to end.
fn is_somebody(session: &str) -> Option<bool> {
    let class = property(session, "Class")?;
    let state = property(session, "State")?;
    let tty = property(session, "TTY")?;
    // Newer versions have classes of their own for root and for sessions without a service manager,
    // which all begin like this.
    let is_person = class == "user" || class.starts_with("user-");
    // Any other state is one of a session that opens, is open, or that this program does not know.
    Some(is_person && state != "closing" && !is_serial(tty))
}

/// Of the machines that Roost makes, and whatever the kernel takes for the console.
fn is_serial(tty: &str) -> bool {
    tty == "console"
        || ["ttyS", "ttyAMA", "hvc"]
            .iter()
            .any(|kind| tty.starts_with(kind))
}

fn is_inhibited(logind: &str) -> Option<bool> {
    let holds = |what: &str| {
        what.split(':')
            .any(|what| matches!(what, "idle" | "shutdown"))
    };
    let weakly = property(logind, INHIBITED[1]).unwrap_or_default();
    Some(holds(property(logind, INHIBITED[0])?) || holds(weakly))
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, time::Instant};

    use tempfile::TempDir;

    use super::*;

    /// A shell script in the place of loginctl, for as long as the directory exists.
    fn loginctl(script: &str) -> (TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("loginctl");
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        (directory, path)
    }

    /// One that lists `list`, shows `sessions` if it is asked for exactly these `ids`, and says
    /// `inhibited` of itself.
    async fn asked(
        list: &str,
        ids: &str,
        sessions: &str,
        inhibited: &str,
    ) -> Option<GuestActivity> {
        let (_directory, path) = loginctl(&format!(
            "case \"$*\" in\n\
             'list-sessions --no-legend') printf '%s' '{list}' ;;\n\
             'show-session --all --property BlockInhibited --property BlockWeakInhibited') \
             printf '%s' '{inhibited}' ;;\n\
             'show-session --all --property Class --property State --property TTY {ids}') \
             printf '%s' '{sessions}' ;;\n\
             *) echo \"$*\" >&2; exit 1 ;;\n\
             esac"
        ));
        ask(&path).await
    }

    const NOTHING: &str = "BlockInhibited=\nBlockWeakInhibited=\n";
    const IDLE: Option<GuestActivity> = Some(GuestActivity {
        logged_in: false,
        inhibited: false,
    });
    const LOGGED_IN: Option<GuestActivity> = Some(GuestActivity {
        logged_in: true,
        inhibited: false,
    });

    /// shows agent.activity on any
    #[tokio::test(flavor = "current_thread")]
    async fn one_session_of_a_person_is_enough() {
        assert_eq!(asked("", "", "", NOTHING).await, IDLE);

        // As systemd 260 and 252 write them.
        const MANAGER: &str = "TTY=\nClass=manager\nState=active\n";
        const PERSON: &str = "TTY=pts/3\nClass=user\nState=active\n";
        let list =
            " 1 1000 ana -     812 manager -     no -\n10 1000 ana -     901 user    pts/3 no -\n";
        let both = format!("{MANAGER}\n{PERSON}");
        assert_eq!(asked(list, "1 10", &both, NOTHING).await, LOGGED_IN);
        assert_eq!(asked(list, "1 10", MANAGER, NOTHING).await, IDLE);
        let list = "     c1    0 root seat0 tty1\n";
        assert_eq!(
            asked(list, "c1", PERSON, "BlockInhibited=\n").await,
            LOGGED_IN
        );
    }

    /// shows agent.activity on any
    #[tokio::test(flavor = "current_thread")]
    async fn an_inhibitor_counts_if_it_blocks_an_idle_stop_or_a_shutdown() {
        for (inhibited, expected) in [
            ("BlockInhibited=idle\nBlockWeakInhibited=\n", true),
            ("BlockInhibited=sleep:shutdown\n", true),
            ("BlockInhibited=\nBlockWeakInhibited=idle\n", true),
            ("BlockInhibited=sleep:handle-power-key\n", false),
        ] {
            let activity = asked("", "", "", inhibited).await.unwrap();
            assert_eq!(activity.inhibited, expected, "{inhibited}");
            assert!(!activity.logged_in);
        }
    }

    #[test]
    fn a_guest_goes_down_for_want_of_use_only_if_it_knows_that_nobody_needs_it() {
        for (logged_in, inhibited, expected) in [
            (false, false, None),
            (true, false, Some("somebody is logged in")),
            (true, true, Some("somebody is logged in")),
            (false, true, Some("something in the guest inhibits it")),
        ] {
            let activity = GuestActivity {
                logged_in,
                inhibited,
            };
            let refused = nobody_needs_it(Some(activity)).err();
            assert_eq!(refused.map(|error| error.message).as_deref(), expected);
        }
        let blind = nobody_needs_it(None).unwrap_err();
        assert_eq!(blind.code, AgentErrorCode::InUse);
    }

    #[test]
    fn sessions_differ_in_whose_they_are() {
        for (class, state, tty, expected) in [
            ("user", "active", "pts/0", true),
            // Without a terminal, or with a screen that is in the background.
            ("user", "active", "", true),
            ("user", "online", "tty2", true),
            ("user", "opening", "pts/0", true),
            ("user", "of a later version", "pts/0", true),
            // What root gets since systemd 256.
            ("user-early", "active", "pts/0", true),
            ("user-light", "active", "pts/0", true),
            // The person has gone and left something behind.
            ("user", "closing", "pts/0", false),
            ("user", "active", "ttyS0", false),
            ("user-early", "active", "ttyAMA0", false),
            ("user", "active", "hvc0", false),
            ("user", "active", "console", false),
            ("manager", "active", "", false),
            ("background", "active", "", false),
            ("greeter", "active", "tty1", false),
        ] {
            let session = format!("Class={class}\nTTY={tty}\nState={state}\n");
            assert_eq!(is_somebody(&session), Some(expected), "{session}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_answer_that_is_missing_is_not_nobody() {
        assert_eq!(ask(Path::new("/nonexistent/loginctl")).await, None);
        // As it ends without a bus or without logind.
        let (_directory, fails) = loginctl("exit 1");
        assert_eq!(ask(&fails).await, None);
        // A session that ended meanwhile, and answers that leave something out.
        let list = "1 1000 ana - pts/3\n";
        assert_eq!(asked(list, "2", "", NOTHING).await, None);
        let session = "Class=manager\nState=active\n";
        assert_eq!(asked(list, "1", session, NOTHING).await, None);
        assert_eq!(asked("", "", "", "BlockWeakInhibited=\n").await, None);
    }

    /// The host would take the agent for dead after ten seconds.
    #[tokio::test(flavor = "current_thread")]
    async fn a_logind_that_hangs_does_not_hold_up_the_report() {
        let (_directory, hangs) = loginctl("while :; do :; done");
        let start = Instant::now();
        assert_eq!(ask(&hangs).await, None);
        assert!(start.elapsed() < 2 * PATIENCE);
    }
}
