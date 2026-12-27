//! Which projects new objects may come into. The home node deletes a project only when no node has
//! anything in it, and until a node hears of the deletion, it knows from here that one is coming.

use std::collections::BTreeSet;

use berth_api::{AskProject, Problem, ProblemCode, ProjectStep};
use berth_auth::{Policy, PolicyKind};
use berth_store::{Expect, Record, StoreError, Tx};
use berth_types::{Millis, Name, UniqueName, UnixMillis};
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
    let closed = tx.get::<ClosedProject>(ask.project.name.as_str())?;
    let closed = closed.map(|closed| closed.record);
    if let Some(closed) = &closed {
        // The clock of the home node may have been set back since, which must not end deletions.
        let counts = closed.is_new(now) || ask.step == ProjectStep::Open;
        // A deletion closes a project first and opens it last, whatever order that arrives in.
        let is_open_again = closed.until == UnixMillis(0) && closed.asked_at == ask.asked_at;
        let is_late = is_open_again && ask.step == ProjectStep::Close;
        if is_late || counts && closed.asked_at > ask.asked_at {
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
        project: ask.project.name.clone(),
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
    let roster = fleet.roster();
    let project = roster.policy().unique(PolicyKind::Project, name);
    let (Some(project), Some(created_at)) = (project, closed.closes(roster.policy())) else {
        return Ok(());
    };
    let open = AskProject {
        project,
        created_at,
        asked_at: closed.asked_at,
        step: ProjectStep::Open,
    };
    let opened = deps.store.write(move |tx| {
        let stored = tx.get::<ClosedProject>(open.project.name.as_str())?;
        // The home node may have asked again meanwhile.
        if stored.is_some_and(|stored| stored.record.asked_at == open.asked_at) {
            close_project(tx, &open, now)?;
        }
        Ok(())
    });
    Ok(opened.await?)
}

/// The project that has the name now, for what is to be made in it.
pub fn project_named(policy: &Policy, name: &Name) -> Result<UniqueName, Problem> {
    let found = policy.unique(PolicyKind::Project, name);
    found.ok_or_else(|| unknown(name))
}

/// Refuses a project that does not exist or is being deleted. It has to be asked in the transaction
/// that stores the new object, because the project may close at any time before.
pub fn check_project(
    tx: &Tx<'_>,
    policy: &Policy,
    project: &UniqueName,
    now: UnixMillis,
) -> Result<(), StoreError> {
    let name = &project.name;
    if !policy.has(PolicyKind::Project, project) {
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

/// Finds the projects of what a node has again in the fleet that it joins: they are the ones with
/// the same names. What an earlier project left behind stays with that one.
pub struct ProjectsAfterJoin<'a> {
    before: &'a Policy,
    after: &'a Policy,
    missing: BTreeSet<Name>,
    seen: BTreeSet<(&'static str, UniqueName, Name)>,
    /// What the node would have twice.
    twice: BTreeSet<String>,
}

impl<'a> ProjectsAfterJoin<'a> {
    pub fn new(before: &'a Policy, after: &'a Policy) -> Self {
        Self {
            before,
            after,
            missing: BTreeSet::new(),
            seen: BTreeSet::new(),
            twice: BTreeSet::new(),
        }
    }

    /// For what only tells of something that was there. It may be in a project that is gone.
    pub fn of_history(&self, project: &UniqueName) -> UniqueName {
        let same_name = self.after.unique(PolicyKind::Project, &project.name);
        let same_name = same_name.filter(|_| self.is_there(project));
        same_name.unwrap_or_else(|| project.clone())
    }

    /// For a VM or a volume. Each has to be told here, also one that stays where it is, because
    /// nobody could tell two apart that have the same name in the same project.
    pub fn of(&mut self, what: &'static str, name: &Name, project: &UniqueName) -> UniqueName {
        let found = self.of_history(project);
        if self.is_there(project) && !self.after.has(PolicyKind::Project, &found) {
            self.missing.insert(project.name.clone());
        }
        if !self.seen.insert((what, found.clone(), name.clone())) {
            let twice = format!("two {what}s {name} in the project {}", found.name);
            self.twice.insert(twice);
        }
        found
    }

    fn is_there(&self, project: &UniqueName) -> bool {
        self.before.has(PolicyKind::Project, project)
    }

    /// Whether the node may join. Without its project a VM would be out of reach for all but the
    /// administrators, also after somebody makes a project of that name there.
    pub fn check(self) -> Result<(), Problem> {
        if !self.missing.is_empty() {
            let missing: Vec<_> = self.missing.iter().map(Name::as_str).collect();
            let detail = format!(
                "this node has VMs or volumes in projects that the fleet does not have: {}",
                missing.join(", ")
            );
            let hint = "make them there with `berth access project set`, and join again with the \
                        same invite";
            return Err(Problem::new(ProblemCode::Conflict, detail).with_hint(hint));
        }
        if !self.twice.is_empty() {
            let twice: Vec<_> = self.twice.into_iter().collect();
            let detail = format!("this node would have {}", twice.join(", and "));
            let hint = "delete one of each by its id, and join again with the same invite";
            return Err(Problem::new(ProblemCode::Conflict, detail).with_hint(hint));
        }
        Ok(())
    }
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

    #[test]
    fn rows_of_every_version_can_be_read() {
        use crate::moving::depart::Departure;
        use crate::moving::{Current, Issued, Journal, Release};
        berth_forms::check_rows!(ClosedProject, Current, Issued, Journal, Release, Departure);
    }

    fn lab() -> Name {
        "lab".parse().unwrap()
    }

    fn id(at: u64) -> ObjectId {
        ObjectId::from_digest(&Blake3::of(&at.to_le_bytes()))
    }

    fn put_lab(policy: &mut Policy, at: u64) {
        let spec = PolicySpec::Project(ProjectSpec::default());
        let object = PolicyObject::new(lab(), Labels::default(), None, &spec).unwrap();
        policy.put(&object, spec, id(at), UnixMillis(at));
    }

    /// The one that was made then.
    fn lab_of(at: u64) -> UniqueName {
        UniqueName {
            name: lab(),
            id: id(at),
        }
    }

    async fn check(store: &Store, policy: &Policy, now: u64) -> Option<ProblemCode> {
        let policy = policy.clone();
        let checked = store.read(move |tx| {
            let project = project_named(&policy, &lab())?;
            check_project(tx, &policy, &project, UnixMillis(now))
        });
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
            project: lab_of(created_at),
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
        // The request that closed it can arrive once more.
        ask(&store, 10, Close, 42).await;
        ask_late(&store, 10, Open, 42, 43).await.unwrap();
        let late = ask_late(&store, 10, Close, 42, 44).await;
        assert!(matches!(late, Err(StoreError::Refused(_))));
        assert_eq!(check(&store, &policy, 45).await, None);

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
        // What was to be made in the first one is not made in the second.
        let (first, now) = (lab_of(10), policy.clone());
        let meant = store.read(move |tx| check_project(tx, &now, &first, UnixMillis(23)));
        let refused = Problem::from(meant.await.unwrap_err()).code;
        assert_eq!(refused, ProblemCode::NotFound);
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

    #[test]
    fn a_project_is_found_again_in_another_fleet() {
        let of = |at: Option<u64>| {
            let mut policy = Policy::default();
            at.into_iter().for_each(|at| put_lab(&mut policy, at));
            policy
        };
        let web: Name = "web".parse().unwrap();
        for (before, after, expected, may_join) in [
            (Some(1), Some(2), 2, true),
            (Some(1), None, 1, false),
            // An earlier project left it behind.
            (Some(3), Some(2), 1, true),
            (None, Some(2), 1, true),
        ] {
            let case = format!("{before:?} {after:?}");
            let (before, after) = (of(before), of(after));
            let mut projects = ProjectsAfterJoin::new(&before, &after);
            assert_eq!(projects.of_history(&lab_of(1)), lab_of(expected), "{case}");
            assert_eq!(projects.of("VM", &web, &lab_of(1)), lab_of(expected));
            assert_eq!(projects.check().is_ok(), may_join, "{case}");
        }

        // The last operation of a VM that is gone does not keep its node from joining.
        let (before, after) = (of(Some(1)), of(None));
        let projects = ProjectsAfterJoin::new(&before, &after);
        projects.of_history(&lab_of(1));
        projects.check().unwrap();
    }

    #[test]
    fn nothing_gets_the_name_of_what_is_there_already() {
        let (mut before, mut after) = (Policy::default(), Policy::default());
        put_lab(&mut before, 2);
        put_lab(&mut after, 1);
        let web: Name = "web".parse().unwrap();
        let mut projects = ProjectsAfterJoin::new(&before, &after);
        for (what, project) in [("VM", 1), ("volume", 2), ("VM", 2)] {
            assert_eq!(projects.of(what, &web, &lab_of(project)), lab_of(1));
        }
        let refused = projects.check().unwrap_err();
        assert_eq!(
            refused.detail,
            "this node would have two VMs web in the project lab"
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
