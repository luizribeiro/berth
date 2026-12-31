//! Named steps at which a test can stop or kill roostd. Without the feature `failpoints` they
//! compile to nothing.

/// Every step that [`crate::failpoint!`] may name.
pub const NAMES: &[&str] = &[
    "create.after_reserve",
    "create.after_commit",
    "create.after_image",
    "create.after_volumes",
    "create.after_apply",
    "create.after_start",
    "stop.after_ask",
    "stop.after_shutdown",
    "backup.after_stop",
    "backup.after_read",
    "backup.after_start",
    "backup.after_check",
    "restore.after_volumes",
    "restore.after_write",
    "restore.after_apply",
    "restore.after_keep",
    "move.after_block",
    "move.after_reserve",
    "move.after_piece",
    "move.after_verified",
    "move.after_surrender",
    "move.after_activate",
    "place.after_decide",
    "place.after_reserve",
    "place.after_commit",
    "noderpc.after_reserve",
    "converge.after_create",
];

/// Refuses other names at compile time, so a test cannot wait for a step that has gone.
#[doc(hidden)]
pub const fn known(name: &'static str) -> &'static str {
    let mut i = 0;
    while i < NAMES.len() {
        if same(NAMES[i].as_bytes(), name.as_bytes()) {
            return name;
        }
        i += 1;
    }
    panic!("not in roost_service::failpoint::NAMES")
}

const fn same(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Marks a step in an async function: `failpoint!("create.after_reserve")`.
#[cfg(feature = "failpoints")]
#[macro_export]
macro_rules! failpoint {
    ($name:literal) => {
        $crate::failpoint::reached(const { $crate::failpoint::known($name) }).await
    };
}

/// Marks a step in an async function: `failpoint!("create.after_reserve")`.
#[cfg(not(feature = "failpoints"))]
#[macro_export]
macro_rules! failpoint {
    ($name:literal) => {{
        const _: &str = $crate::failpoint::known($name);
    }};
}

#[cfg(feature = "failpoints")]
pub use active::{Action, Failpoints, install, reached};

#[cfg(feature = "failpoints")]
mod active {
    use std::{
        collections::BTreeMap,
        fs, io,
        path::{Path, PathBuf},
        process,
        sync::OnceLock,
        time::Duration,
    };

    use super::NAMES;

    static INSTALLED: OnceLock<Failpoints> = OnceLock::new();

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Action {
        Abort,
        /// Create the file `<state>/failpoints/<name>`, and go on once it is gone.
        Pause,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Failpoints {
        actions: BTreeMap<&'static str, Action>,
        dir: PathBuf,
    }

    impl Failpoints {
        /// Reads `<name>=abort|pause[,…]`.
        pub fn parse(spec: &str, state: &Path) -> Result<Self, String> {
            let mut actions = BTreeMap::new();
            for entry in spec.split(',').filter(|entry| !entry.is_empty()) {
                let (name, action) = entry.split_once('=').unwrap_or((entry, ""));
                let name = NAMES.iter().find(|known| **known == name);
                let name = name.ok_or_else(|| format!("no such fail point: {entry}"))?;
                let action = match action {
                    "abort" => Action::Abort,
                    "pause" => Action::Pause,
                    _ => return Err(format!("neither abort nor pause: {entry}")),
                };
                actions.insert(*name, action);
            }
            let dir = state.join("failpoints");
            Ok(Self { actions, dir })
        }

        async fn reached(&self, name: &'static str) -> io::Result<()> {
            match self.actions.get(name) {
                None => Ok(()),
                Some(Action::Abort) => process::abort(),
                Some(Action::Pause) => {
                    let file = self.dir.join(name);
                    fs::create_dir_all(&self.dir)?;
                    fs::write(&file, "")?;
                    while file.try_exists()? {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Ok(())
                }
            }
        }
    }

    /// Reads `ROOST_FAILPOINTS`. roostd calls this once, before it starts its services.
    pub fn install(state: &Path) -> Result<(), String> {
        let spec = std::env::var("ROOST_FAILPOINTS").unwrap_or_default();
        let failpoints = Failpoints::parse(&spec, state)?;
        INSTALLED
            .set(failpoints)
            .map_err(|_| "the fail points are installed already".to_owned())
    }

    #[doc(hidden)]
    pub async fn reached(name: &'static str) {
        if let Some(failpoints) = INSTALLED.get()
            && let Err(error) = failpoints.reached(name).await
        {
            // A test that asked for a pause must not go on as if it had one.
            eprintln!("roostd: fail point {name}: {error}");
            process::abort();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_known_steps_and_actions_are_accepted() {
            let parse = |spec| Failpoints::parse(spec, Path::new("/state"));
            let failpoints = parse("create.after_reserve=pause,place.after_commit=abort").unwrap();
            assert_eq!(failpoints.actions["create.after_reserve"], Action::Pause);
            assert_eq!(failpoints.actions["place.after_commit"], Action::Abort);
            assert!(parse("").unwrap().actions.is_empty());
            for bad in [
                "create.after_lunch=abort",
                "create.after_reserve",
                "create.after_reserve=x",
            ] {
                assert!(parse(bad).is_err(), "{bad}");
            }
        }

        #[tokio::test]
        async fn a_pause_ends_when_the_file_is_removed() {
            let state = tempfile::tempdir().unwrap();
            let name = "create.after_image";
            let failpoints = Failpoints::parse(&format!("{name}=pause"), state.path()).unwrap();
            failpoints.reached("create.after_apply").await.unwrap();

            let file = state.path().join("failpoints").join(name);
            let paused = tokio::spawn(async move { failpoints.reached(name).await });
            while !file.exists() {
                tokio::task::yield_now().await;
            }
            assert!(!paused.is_finished());
            fs::remove_file(&file).unwrap();
            paused.await.unwrap().unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_step_that_no_test_asked_for_does_nothing() {
        crate::failpoint!("create.after_reserve");
        assert_eq!(known("stop.after_shutdown"), "stop.after_shutdown");
    }

    #[test]
    #[should_panic(expected = "NAMES")]
    fn unknown_steps_are_refused() {
        known("create.after_lunch");
    }
}
