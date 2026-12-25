//! Which projects new objects may come into. The home node deletes a project only when no node has
//! anything in it, and until a node hears of the deletion, it knows from here that one is coming.

use berth_api::{AskProject, Problem, ProblemCode, ProjectStep};
use berth_auth::Policy;
use berth_store::{Expect, Record, StoreError, Tx};
use berth_types::{Millis, Name, UnixMillis};
use serde::{Deserialize, Serialize};

use crate::Deps;

/// How long a project is closed without a question. Nodes hear of a deletion within seconds, so a
/// node that has heard nothing by then asks the home node what became of it.
pub const CLOSED_FOR: Millis = Millis(10 * 60 * 1_000);

/// Closes every project of the name up to the one that was made at `created_at`. It stays for good,
/// because a roster that is behind may still have one that is gone.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosedProject {
    project: Name,
    created_at: UnixMillis,
    asked_at: UnixMillis,
    until: UnixMillis,
}

impl ClosedProject {
    /// Whether the home node still counts on it. The clock may have been set back a little since. An
    /// end that is further away says that it was wrong when the project closed.
    fn is_new(&self, now: UnixMillis) -> bool {
        now < self.until && self.until <= now.after(Millis(2 * CLOSED_FOR.0))
    }

    /// When the project was made that this closes, if the policy has one. A later one of the same
    /// name is open.
    fn closes(&self, policy: &Policy) -> Option<UnixMillis> {
        let project = policy.projects.get(&self.project)?;
        (project.created_at <= self.created_at).then_some(project.created_at)
    }
}

impl Record for ClosedProject {
    const KIND: &'static str = "closed_project";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.project.to_string()
    }
}

/// Closes the project or opens it again, if that was asked for. Whoever closes it must look at what
/// is in it afterwards: then it sees everything that was stored before, and nothing comes later.
pub fn close_project(tx: &mut Tx<'_>, ask: &AskProject, now: UnixMillis) -> Result<(), StoreError> {
    if ask.step == ProjectStep::Look {
        return Ok(());
    }
    let closed = tx.get::<ClosedProject>(ask.project.as_str())?;
    let closed = closed.map(|closed| closed.record);
    if let Some(closed) = &closed {
        // The clock of the home node may have been set back since, which must not end deletions.
        let counts = closed.is_new(now) || ask.step == ProjectStep::Open;
        if counts && closed.asked_at > ask.asked_at {
            let detail = "the home node has asked about this project again since";
            return Err(Problem::new(ProblemCode::Conflict, detail).into());
        }
    }
    let (created_at, until) = match ask.step {
        ProjectStep::Close => (ask.created_at, now.after(CLOSED_FOR)),
        // The home node has the project that it names, so every earlier one is gone. It waits for
        // nothing any more, whatever the clock says later.
        _ if closed.is_some() => (
            UnixMillis(ask.created_at.0.saturating_sub(1)),
            UnixMillis(0),
        ),
        _ => return Ok(()),
    };
    let closed = ClosedProject {
        project: ask.project.clone(),
        created_at,
        asked_at: ask.asked_at,
        until,
    };
    tx.put(&closed, Expect::Any)?;
    Ok(())
}

/// Opens a project that closed long ago, if the home node has it still, so that a deletion that came
/// to nothing does not close it for good. To be called before the roster is read for
/// [`check_project`].
pub async fn hear_of_project(deps: &Deps, name: &Name) -> Result<(), Problem> {
    let (key, now) = (name.to_string(), deps.clock.now());
    let closed = deps.store.read(move |tx| tx.get::<ClosedProject>(&key));
    let Some(closed) = closed.await?.map(|closed| closed.record) else {
        return Ok(());
    };
    let fleet = deps.late.fleet()?;
    let made = || closed.closes(fleet.roster().policy());
    if closed.is_new(now) || made().is_none() {
        return Ok(());
    }
    if now < closed.until {
        // The clock was set back, and nobody knows how long ago the project closed. The home node
        // may be deleting it right now, so this waits as if it had closed just now.
        let again = deps.store.write(move |tx| {
            let stored = tx.get::<ClosedProject>(&closed.key())?;
            if let Some(mut stored) = stored.map(|stored| stored.record)
                && stored.until == closed.until
            {
                stored.until = now.after(CLOSED_FOR);
                tx.put(&stored, Expect::Any)?;
            }
            Ok(())
        });
        return Ok(again.await?);
    }
    if fleet.roster().home() != deps.node.id && fleet.catch_up().await.is_err() {
        // `check_project` says so to whoever wants something in the project.
        return Ok(());
    }
    let Some(created_at) = made() else {
        return Ok(());
    };
    let open = AskProject {
        project: name.clone(),
        created_at,
        asked_at: closed.asked_at,
        step: ProjectStep::Open,
    };
    let opened = deps.store.write(move |tx| {
        let stored = tx.get::<ClosedProject>(open.project.as_str())?;
        // The home node may have asked again meanwhile.
        if stored.is_some_and(|stored| stored.record.asked_at == open.asked_at) {
            close_project(tx, &open, now)?;
        }
        Ok(())
    });
    Ok(opened.await?)
}

/// Refuses a project that does not exist or is being deleted. It has to be asked in the transaction
/// that stores the new object, because the project may close at any time before.
pub fn check_project(
    tx: &Tx<'_>,
    policy: &Policy,
    name: &Name,
    now: UnixMillis,
) -> Result<(), StoreError> {
    if !policy.projects.contains_key(name) {
        return Err(unknown(name).into());
    }
    let closed = tx.get::<ClosedProject>(name.as_str())?;
    let closed = closed.map(|closed| closed.record);
    let Some(closed) = closed.filter(|closed| closed.closes(policy).is_some()) else {
        return Ok(());
    };
    let problem = if closed.is_new(now) {
        let detail = format!("the project {name} is being deleted");
        Problem::new(ProblemCode::Conflict, detail)
    } else {
        // A VM that this node took now could outlive the project and belong to the next one.
        let detail = format!(
            "the project {name} was about to be deleted, and the home node does not say whether it is"
        );
        Problem::new(ProblemCode::Unavailable, detail)
    };
    Err(problem.into())
}

pub fn unknown(name: &Name) -> Problem {
    Problem::new(ProblemCode::NotFound, format!("there is no project {name}"))
}

#[cfg(test)]
mod tests {
    use berth_auth::{PolicyKind, PolicyObject, PolicySpec, ProjectSpec};
    use berth_store::Store;
    use berth_types::{Blake3, Labels, ObjectId};

    use super::*;
    use ProjectStep::{Close, Look, Open};

    fn lab() -> Name {
        "lab".parse().unwrap()
    }

    fn put_lab(policy: &mut Policy, at: u64) {
        let spec = PolicySpec::Project(ProjectSpec::default());
        let object = PolicyObject::new(lab(), Labels::default(), None, &spec).unwrap();
        let id = ObjectId::from_digest(&Blake3::of(&at.to_le_bytes()));
        policy.put(&object, spec, id, UnixMillis(at));
    }

    async fn check(store: &Store, policy: &Policy, now: u64) -> Option<ProblemCode> {
        let policy = policy.clone();
        let checked = store.read(move |tx| check_project(tx, &policy, &lab(), UnixMillis(now)));
        checked.await.err().map(|error| Problem::from(error).code)
    }

    async fn ask(store: &Store, created_at: u64, step: ProjectStep, now: u64) {
        ask_late(store, created_at, step, now, now).await.unwrap();
    }

    async fn ask_late(
        store: &Store,
        created_at: u64,
        step: ProjectStep,
        asked_at: u64,
        now: u64,
    ) -> Result<(), StoreError> {
        let ask = AskProject {
            project: lab(),
            created_at: UnixMillis(created_at),
            asked_at: UnixMillis(asked_at),
            step,
        };
        let closed = store.write(move |tx| close_project(tx, &ask, UnixMillis(now)));
        closed.await
    }

    #[tokio::test]
    async fn a_closed_project_takes_nothing_until_it_opens() {
        let store = Store::in_memory().unwrap();
        let mut policy = Policy::default();
        assert_eq!(check(&store, &policy, 0).await, Some(ProblemCode::NotFound));
        put_lab(&mut policy, 10);
        assert_eq!(check(&store, &policy, 20).await, None);

        ask(&store, 10, Close, 20).await;
        assert_eq!(
            check(&store, &policy, 21).await,
            Some(ProblemCode::Conflict)
        );
        // A change of the project does not open it.
        put_lab(&mut policy, 30);
        assert_eq!(
            check(&store, &policy, 31).await,
            Some(ProblemCode::Conflict)
        );
        // Neither does a look at it, nor what the home node said before it closed it.
        ask(&store, 10, Look, 32).await;
        for step in [Open, Close] {
            let late = ask_late(&store, 10, step, 19, 33).await;
            assert!(matches!(late, Err(StoreError::Refused(_))));
        }
        assert_eq!(
            check(&store, &policy, 34).await,
            Some(ProblemCode::Conflict)
        );
        ask(&store, 10, Open, 40).await;
        assert_eq!(check(&store, &policy, 41).await, None);

        // Time alone does not open it.
        ask(&store, 10, Close, 50).await;
        let end = 50 + CLOSED_FOR.0;
        assert_eq!(
            check(&store, &policy, end - 1).await,
            Some(ProblemCode::Conflict)
        );
        assert_eq!(
            check(&store, &policy, end).await,
            Some(ProblemCode::Unavailable)
        );
        // An answer to an earlier question that arrives only now does not either, but the home node
        // can ask again, even if its clock was set back.
        let late = ask_late(&store, 10, Open, 49, end).await;
        assert!(matches!(late, Err(StoreError::Refused(_))));
        ask_late(&store, 10, Close, 49, end).await.unwrap();
        assert_eq!(
            check(&store, &policy, end).await,
            Some(ProblemCode::Conflict)
        );
    }

    #[tokio::test]
    async fn the_next_project_of_the_same_name_is_open() {
        let store = Store::in_memory().unwrap();
        let mut policy = Policy::default();
        put_lab(&mut policy, 10);
        ask(&store, 10, Close, 20).await;
        policy.delete(PolicyKind::Project, &lab());
        assert_eq!(
            check(&store, &policy, 21).await,
            Some(ProblemCode::NotFound)
        );
        put_lab(&mut policy, 22);
        assert_eq!(check(&store, &policy, 23).await, None);
        // A node that has not heard of the first one's end yet, and is asked about the second.
        ask(&store, 22, Close, 30).await;
        let mut behind = Policy::default();
        put_lab(&mut behind, 10);
        assert_eq!(
            check(&store, &behind, 31).await,
            Some(ProblemCode::Conflict)
        );
        // The second one stays, which says nothing about the first.
        ask(&store, 22, Open, 32).await;
        assert_eq!(check(&store, &policy, 33).await, None);
        assert_eq!(
            check(&store, &behind, 33).await,
            Some(ProblemCode::Unavailable)
        );
    }

    #[tokio::test]
    async fn a_wrong_clock_does_not_close_a_project_for_long() {
        let store = Store::in_memory().unwrap();
        let mut policy = Policy::default();
        put_lab(&mut policy, 10);
        let day = 24 * 60 * 60 * 1_000;
        ask_late(&store, 10, Close, 20, 20 + day).await.unwrap();
        assert_eq!(
            check(&store, &policy, 21).await,
            Some(ProblemCode::Unavailable),
            "the node asks the home node"
        );
        // An opened project can be closed again, also if the clock is set back.
        ask_late(&store, 10, Open, 21, 21).await.unwrap();
        ask_late(&store, 10, Close, 15, 15).await.unwrap();
        // A clock that is only set right ends no deletion.
        ask_late(&store, 10, Close, 22, day).await.unwrap();
        assert_eq!(
            check(&store, &policy, day - 5_000).await,
            Some(ProblemCode::Conflict)
        );
    }
}
