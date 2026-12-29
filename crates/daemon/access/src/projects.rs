//! Finds out that nothing is left in a project before it is deleted. A VM that stayed behind would
//! belong to whoever makes the next project of that name.

use std::collections::BTreeSet;

use async_trait::async_trait;
use roost_api::{AskProject, Problem, ProblemCode, ProjectContents, ProjectStep, Volume, ops};
use roost_auth::{Permit, PolicyKind, Principal};
use roost_fleet_core::Roster;
use roost_service::{
    Deps,
    projects::{CLOSED_FOR, close_project, project_named, unknown},
};
use roost_types::{Millis, Name, NodeId, UniqueName, UnixMillis};

use crate::Access;

/// What the other services of this node have.
#[async_trait]
pub trait Holdings: Send + Sync {
    async fn vms(&self, project: &UniqueName) -> Result<u64, Problem>;
    async fn volumes(&self, project: &UniqueName) -> Result<u64, Problem>;
}

/// The services of this roostd.
pub struct Services(pub Deps);

#[async_trait]
impl Holdings for Services {
    async fn vms(&self, project: &UniqueName) -> Result<u64, Problem> {
        let vms = self.0.late.vms()?;
        // Activation replaces a reservation with a VM in one write. Counting it
        // twice can delay deletion, but missing it would let the project disappear.
        let mut count = vms.incoming_in(project).await?;
        for record in vms.records().await? {
            count += u64::from(record.peek_unverified()?.project == *project);
        }
        Ok(count)
    }

    async fn volumes(&self, project: &UniqueName) -> Result<u64, Problem> {
        // Lists are complete, whoever asks.
        let asking = Principal::Node {
            node: self.0.node.id,
        };
        let volumes = self.0.late.storage()?.volumes(&asking).await?;
        let within = |volume: &&Volume| volume.metadata.project_id == Some(project.id);
        Ok(volumes.iter().filter(within).count() as u64)
    }
}

/// An answer that is older says too little about now: a node may have opened the project again.
const ANSWERS_COUNT_FOR: Millis = Millis(CLOSED_FOR.0 / 2);

fn some(count: u64, what: &str) -> Option<String> {
    let plural = if count == 1 { "" } else { "s" };
    (count > 0).then(|| format!("{count} {what}{plural}"))
}

fn open(ask: &AskProject) -> AskProject {
    AskProject {
        step: ProjectStep::Open,
        ..ask.clone()
    }
}

/// What keeps a project from being deleted, on all nodes.
#[derive(Default)]
struct Obstacles {
    contents: Vec<String>,
    silent: Vec<String>,
}

impl Obstacles {
    fn add(&mut self, node: &Name, answer: Result<ProjectContents, Problem>) {
        match answer {
            Ok(ProjectContents { vms, volumes }) => {
                let found = [some(vms, "VM"), some(volumes, "volume")];
                let found: Vec<_> = found.into_iter().flatten().collect();
                if !found.is_empty() {
                    let found = found.join(" and ");
                    self.contents.push(format!("{found} on {node}"));
                }
            }
            Err(problem) => self.silent.push(format!("{node} ({})", problem.detail)),
        }
    }

    fn check(self, project: &Name) -> Result<(), Problem> {
        if !self.contents.is_empty() {
            let contents = self.contents.join(", ");
            let detail = format!("the project {project} still has {contents}");
            return Err(Problem::new(ProblemCode::Conflict, detail));
        }
        if !self.silent.is_empty() {
            let silent = self.silent.join(", ");
            let detail = format!("not every node says what it has in {project}: {silent}");
            return Err(Problem::new(ProblemCode::Unreachable, detail));
        }
        Ok(())
    }
}

/// No node that was asked has anything in the project.
pub struct Cleared {
    ask: AskProject,
    asked: BTreeSet<NodeId>,
}

impl Cleared {
    /// Whether the roster has the project that the nodes were asked about, and not a later one of
    /// the same name.
    fn is_in(&self, roster: &Roster) -> bool {
        (roster.policy()).has(PolicyKind::Project, &self.ask.project)
    }

    /// Refuses if the answers say too little by now. To be asked right before the project goes,
    /// because that waits for other changes, and meanwhile nodes join and time passes.
    pub fn check(&self, roster: &Roster, now: UnixMillis) -> Result<(), Problem> {
        let project = &self.ask.project;
        if !self.is_in(roster) {
            let detail = format!("the project {project} is another one by now; try again");
            return Err(Problem::new(ProblemCode::Conflict, detail));
        }
        if let Some(node) = roster.nodes().find(|node| !self.asked.contains(&node.id)) {
            let node = &node.name;
            let detail = format!("nobody asked {node}, which is new, what it has in {project}");
            return Err(Problem::new(ProblemCode::Unreachable, detail));
        }
        let asked_at = self.ask.asked_at;
        if now < asked_at || now >= asked_at.after(ANSWERS_COUNT_FOR) {
            let detail = "the nodes were asked too long ago, or the clock moved; try again";
            return Err(Problem::new(ProblemCode::Unavailable, detail));
        }
        Ok(())
    }
}

impl Access {
    /// What this node has in the project. It stays closed only if that is nothing.
    async fn look_into(&self, ask: &AskProject) -> Result<ProjectContents, Problem> {
        self.set_closed(ask).await?;
        let found = async {
            Ok(ProjectContents {
                // First, because a deleted VM leaves its disks as volumes before it is gone.
                vms: self.holdings.vms(&ask.project).await?,
                volumes: self.holdings.volumes(&ask.project).await?,
            })
        };
        let found = found.await;
        let is_empty = matches!(found, Ok(ProjectContents { vms: 0, volumes: 0 }));
        if ask.step == ProjectStep::Close && !is_empty {
            self.set_closed(&open(ask)).await?;
        }
        found
    }

    async fn set_closed(&self, ask: &AskProject) -> Result<(), Problem> {
        let (ask, now) = (ask.clone(), self.deps.clock.now());
        let written = self
            .deps
            .store
            .write(move |tx| close_project(tx, &ask, now));
        Ok(written.await?)
    }

    pub async fn answer(
        &self,
        permit: &Permit,
        ask: AskProject,
    ) -> Result<ProjectContents, Problem> {
        permit.require(ops::NODERPC_PROJECT.spec.id)?;
        let home = self.roster()?.home();
        if permit.principal() != Some(&Principal::Node { node: home }) {
            let detail = "only the home node deletes projects";
            return Err(Problem::new(ProblemCode::Forbidden, detail));
        }
        self.look_into(&ask).await
    }

    /// Makes sure that no node has anything in the project, and unless it is a dry run, that none
    /// gets anything before it hears of the deletion.
    pub async fn clear_project(&self, name: &Name, dry_run: bool) -> Result<Cleared, Problem> {
        let roster = self.roster()?;
        let project = project_named(roster.policy(), name)?;
        let made = roster.policy().projects.get(name);
        let ask = AskProject {
            project,
            created_at: made.ok_or_else(|| unknown(name))?.created_at,
            asked_at: self.deps.clock.now(),
            step: if dry_run {
                ProjectStep::Look
            } else {
                ProjectStep::Close
            },
        };
        match self.ask_everybody(&ask).await {
            Ok(asked) => Ok(Cleared { ask, asked }),
            Err(problem) => {
                self.reopen_project(&ask).await;
                Err(problem)
            }
        }
    }

    /// Returns which nodes were asked.
    async fn ask_everybody(&self, ask: &AskProject) -> Result<BTreeSet<NodeId>, Problem> {
        let mut obstacles = Obstacles::default();
        obstacles.add(&self.deps.node.name, self.look_into(ask).await);
        let fleet = self.deps.late.fleet()?;
        let answers = fleet.ask_project(ask.clone()).await?;
        let mut asked = BTreeSet::from([self.deps.node.id]);
        for answer in answers {
            asked.insert(answer.node);
            obstacles.add(&answer.name, answer.reply);
        }
        obstacles.check(&ask.project.name)?;
        Ok(asked)
    }

    /// Opens the project again if it is still there.
    pub async fn keep_project(&self, cleared: &Cleared) -> Result<(), Problem> {
        if cleared.is_in(&*self.roster()?) {
            self.reopen_project(&cleared.ask).await;
        }
        Ok(())
    }

    /// Nodes that do not hear it ask what became of the project, only later.
    async fn reopen_project(&self, asked: &AskProject) {
        if asked.step != ProjectStep::Close {
            return;
        }
        let ask = open(asked);
        let project = ask.project.clone();
        let own = self.set_closed(&ask).await;
        let others = match self.deps.late.fleet() {
            Ok(fleet) => fleet.ask_project(ask).await.map(drop),
            Err(problem) => Err(problem),
        };
        for problem in [own, others].into_iter().filter_map(Result::err) {
            tracing::warn!(%project, %problem, "a project stays closed for a while");
        }
    }
}

#[cfg(test)]
mod tests {
    use roost_auth::{PolicyKind, PolicySpec, Privilege, ProjectSpec, Target};
    use roost_fleet_core::RosterOp;
    use roost_service::{
        AccessService as _, FleetService as _, PolicyVerb, WriteOptions, projects::check_project,
    };

    use super::*;
    use crate::testing::{Setup, name, node, setup};
    use ProjectStep::{Close, Look, Open};

    const VM: ProjectContents = ProjectContents { vms: 1, volumes: 0 };
    const VOLUMES: ProjectContents = ProjectContents { vms: 0, volumes: 2 };

    async fn with_lab() -> Setup {
        let setup = setup().await;
        let project = PolicySpec::Project(ProjectSpec::default());
        setup.fleet.put("lab", &project);
        setup
    }

    impl Setup {
        /// Why nothing new may come into `lab` on this node.
        async fn refuses(&self) -> Option<ProblemCode> {
            let (roster, now) = (self.roster(), self.access.deps.clock.now());
            let check = move |tx: &roost_store::Tx<'_>| {
                let lab = project_named(roster.policy(), &name("lab"))?;
                check_project(tx, roster.policy(), &lab, now)
            };
            let checked = self.access.deps.store.read(check).await;
            checked.err().map(|error| Problem::from(error).code)
        }

        /// Nodes tell deletions apart by their time, so each has one of its own.
        async fn delete_lab(&self, dry_run: bool) -> Result<(), Problem> {
            self.clock.pass(Millis(1));
            let root = self.root();
            let kind = PolicyKind::Project;
            let permit = self.permit(&root, PolicyVerb::Delete, kind, "lab").await?;
            let options = WriteOptions {
                dry_run,
                ..WriteOptions::default()
            };
            self.access.delete(&permit, options).await
        }

        fn asked(&self) -> Vec<ProjectStep> {
            let mut asked = self.fleet.asked_projects.lock().unwrap();
            asked.drain(..).map(|ask| ask.step).collect()
        }
    }

    #[tokio::test]
    async fn a_project_goes_only_when_no_node_has_anything_in_it() {
        let setup = with_lab().await;
        let attic = setup.fleet.add_node("attic", 2);
        let answers = |contents| {
            setup.fleet.contents.lock().unwrap().insert(attic, contents);
        };
        let refused = async |code, says: &str| {
            for dry_run in [true, false] {
                let problem = setup.delete_lab(dry_run).await.unwrap_err();
                assert_eq!(problem.code, code);
                assert!(problem.detail.contains(says), "{}", problem.detail);
                assert!(setup.roster().policy().projects.contains_key(&name("lab")));
                assert_eq!(setup.refuses().await, None, "it stays open");
                let asked = if dry_run { &[Look][..] } else { &[Close, Open] };
                assert_eq!(setup.asked(), asked, "and the other nodes open it again");
            }
        };
        for (here, there, says) in [
            (VM, Some(VOLUMES), "1 VM on home, 2 volumes on attic"),
            (VOLUMES, None, "2 volumes on home"),
            (ProjectContents::default(), Some(VM), "1 VM on attic"),
        ] {
            *setup.holdings.lock().unwrap() = here;
            answers(there);
            refused(ProblemCode::Conflict, says).await;
        }
        *setup.holdings.lock().unwrap() = ProjectContents::default();
        // Nobody knows what is on a node that is away.
        answers(None);
        refused(ProblemCode::Unreachable, "attic").await;

        answers(Some(ProjectContents::default()));
        setup.delete_lab(true).await.unwrap();
        assert_eq!((setup.refuses().await, setup.asked()), (None, vec![Look]));
        setup.delete_lab(false).await.unwrap();
        assert_eq!(setup.asked(), [Close]);
        assert_eq!(setup.refuses().await, Some(ProblemCode::NotFound));
        // The next project of that name takes something from the start.
        let project = PolicySpec::Project(ProjectSpec::default());
        setup.clock.pass(Millis(1));
        setup.fleet.put("lab", &project);
        assert_eq!(setup.refuses().await, None);
    }

    /// Deletes `lab`, with a change of the fleet after all nodes have answered.
    async fn deleted_after(meanwhile: impl AsyncFnOnce(&Setup)) -> (Setup, Result<(), Problem>) {
        let setup = with_lab().await;
        setup.fleet.add_node("attic", 2);
        // Another change of the policy is still at work.
        let changing = setup.access.changing.lock().await;
        let interfere = async {
            while setup.fleet.asked_projects.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
            meanwhile(&setup).await;
            drop(changing);
        };
        let (deleted, ()) = tokio::join!(setup.delete_lab(false), interfere);
        (setup, deleted)
    }

    /// It could have something in the project, or take it now.
    #[tokio::test]
    async fn a_node_that_joins_during_a_deletion_keeps_the_project() {
        let (setup, deleted) = deleted_after(async |setup| {
            setup.fleet.add_node("cellar", 3);
        })
        .await;
        let refused = deleted.unwrap_err();
        assert_eq!(refused.code, ProblemCode::Unreachable);
        assert!(refused.detail.contains("cellar"), "{}", refused.detail);
        assert_eq!(setup.refuses().await, None);
        assert_eq!(setup.asked(), [Close, Open]);
        setup.delete_lab(false).await.unwrap();
    }

    #[tokio::test]
    async fn an_old_answer_deletes_no_project() {
        let (setup, deleted) = deleted_after(async |setup| {
            setup.clock.pass(ANSWERS_COUNT_FOR);
        })
        .await;
        assert_eq!(deleted.unwrap_err().code, ProblemCode::Unavailable);
        assert_eq!(setup.refuses().await, None);
        assert_eq!(setup.asked(), [Close, Open]);
    }

    /// The nodes would open the first one, which is gone, and some may still have it.
    #[tokio::test]
    async fn the_next_project_does_not_open_the_one_that_is_gone() {
        let setup = with_lab().await;
        let cleared = setup.access.clear_project(&name("lab"), false).await;
        let cleared = cleared.unwrap();
        setup.fleet.apply(RosterOp::DeletePolicy {
            kind: PolicyKind::Project,
            name: name("lab"),
        });
        setup.clock.pass(Millis(1));
        let project = PolicySpec::Project(ProjectSpec::default());
        setup.fleet.put("lab", &project);
        let now = setup.access.deps.clock.now();
        let refused = cleared.check(&setup.roster(), now).unwrap_err();
        assert_eq!(refused.code, ProblemCode::Conflict);
        setup.access.keep_project(&cleared).await.unwrap();
        assert_eq!(setup.asked(), [Close]);
    }

    #[tokio::test]
    async fn a_node_closes_a_project_only_for_the_home_and_only_if_it_is_empty() {
        let setup = with_lab().await;
        let attic = setup.fleet.add_node("attic", 2);
        let ask = |step| {
            setup.clock.pass(Millis(1));
            AskProject {
                project: project_named(setup.roster().policy(), &name("lab")).unwrap(),
                created_at: setup.roster().policy().projects[&name("lab")].created_at,
                asked_at: setup.access.deps.clock.now(),
                step,
            }
        };
        let answer = async |from, ask| {
            let nodes = setup.fleet.node_facts();
            let target = Target::node(node(&setup), &nodes);
            let by = Principal::Node { node: from };
            let permit = setup.permit_for(&by, "noderpc.project", Privilege::NodeRpc, &target);
            setup.access.answer_project(&permit.unwrap(), ask).await
        };
        let refused = answer(attic, ask(Close)).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::Forbidden);
        assert_eq!(setup.refuses().await, None);

        setup.fleet.move_home(attic);
        *setup.holdings.lock().unwrap() = VM;
        assert_eq!(answer(attic, ask(Close)).await, Ok(VM));
        assert_eq!(setup.refuses().await, None, "there is no reason to wait");
        *setup.holdings.lock().unwrap() = ProjectContents::default();
        let empty = Ok(ProjectContents::default());
        assert_eq!(answer(attic, ask(Look)).await, empty);
        assert_eq!(setup.refuses().await, None, "it only looked");
        assert_eq!(answer(attic, ask(Close)).await, empty);
        assert_eq!(setup.refuses().await, Some(ProblemCode::Conflict));
        assert_eq!(answer(attic, ask(Open)).await, empty);
        assert_eq!(setup.refuses().await, None);
    }
}
