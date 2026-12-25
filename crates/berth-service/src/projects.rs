//! Which projects new objects may come into. The home node deletes a project only when no node has
//! anything in it, and until a node hears of the deletion, it knows from here that one is coming.

use berth_api::{AskProject, Problem, ProblemCode, ProjectStep};
use berth_auth::Policy;
use berth_store::{Expect, Record, StoreError, Tx};
use berth_types::{Millis, Name, UnixMillis};
use serde::{Deserialize, Serialize};

/// How long a project stays closed without news from the home node. Nodes hear of a deletion within
/// seconds; one that is cut off just then has this long to come back. If the home node fails in
/// between, the project opens again by itself.
pub const CLOSED_FOR: Millis = Millis(10 * 60 * 1_000);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosedProject {
    project: Name,
    created_at: UnixMillis,
    asked_at: UnixMillis,
    until: UnixMillis,
}

impl Record for ClosedProject {
    const KIND: &'static str = "closed_project";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.project.to_string()
    }
}

/// Closes the project or opens it again, if that was asked for. Whoever closes it must look at what is in it afterwards:
/// then it sees everything that was stored before, and nothing comes later.
pub fn close_project(tx: &mut Tx<'_>, ask: &AskProject, now: UnixMillis) -> Result<(), StoreError> {
    if ask.step == ProjectStep::Look {
        return Ok(());
    }
    for closed in tx.list::<ClosedProject>()? {
        let closed = closed.record;
        if closed.until > now && closed.project == ask.project && closed.asked_at > ask.asked_at {
            let detail = "the home node has asked about this project again since";
            return Err(Problem::new(ProblemCode::Conflict, detail).into());
        }
        if closed.until <= now || closed.project == ask.project {
            tx.delete::<ClosedProject>(&closed.key(), Expect::Any)?;
        }
    }
    if ask.step == ProjectStep::Close {
        let closed = ClosedProject {
            project: ask.project.clone(),
            created_at: ask.created_at,
            asked_at: ask.asked_at,
            until: now.after(CLOSED_FOR),
        };
        tx.put(&closed, Expect::Absent)?;
    }
    Ok(())
}

/// Refuses a project that does not exist or is being deleted. It has to be asked in the transaction
/// that stores the new object, because the project may close at any time before.
pub fn check_project(
    tx: &Tx<'_>,
    policy: &Policy,
    name: &Name,
    now: UnixMillis,
) -> Result<(), StoreError> {
    let project = policy.projects.get(name).ok_or_else(|| unknown(name))?;
    let closed = tx.get::<ClosedProject>(name.as_str())?;
    let is_closed = closed.is_some_and(|closed| {
        let closed = closed.record;
        now < closed.until && project.created_at <= closed.created_at
    });
    if is_closed {
        let detail = format!("the project {name} is being deleted");
        return Err(Problem::new(ProblemCode::Conflict, detail).into());
    }
    Ok(())
}

pub fn unknown(name: &Name) -> Problem {
    Problem::new(ProblemCode::NotFound, format!("there is no project {name}"))
}

#[cfg(test)]
mod tests {
    use berth_auth::{PolicyKind, PolicyObject, PolicySpec, ProjectSpec};
    use berth_store::Store;
    use berth_types::Labels;

    use super::*;
    use ProjectStep::{Close, Look, Open};

    fn lab() -> Name {
        "lab".parse().unwrap()
    }

    fn put_lab(policy: &mut Policy, at: u64) {
        let spec = PolicySpec::Project(ProjectSpec::default());
        let object = PolicyObject::new(lab(), Labels::default(), None, &spec).unwrap();
        policy.put(&object, spec, UnixMillis(at));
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

        // Nobody has to come back for it.
        ask(&store, 10, Close, 50).await;
        let end = 50 + CLOSED_FOR.0;
        assert_eq!(
            check(&store, &policy, end - 1).await,
            Some(ProblemCode::Conflict)
        );
        assert_eq!(check(&store, &policy, end).await, None);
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
    }
}
