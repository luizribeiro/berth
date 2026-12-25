//! Finds out that nothing is left in a project before it is deleted. A VM that stayed behind would
//! belong to whoever makes the next project of that name.

use async_trait::async_trait;
use berth_api::{AskProject, Problem, ProblemCode, ProjectContents, ProjectStep, Volume};
use berth_auth::{Permit, Principal};
use berth_service::{
    Deps,
    projects::{CLOSED_FOR, close_project, unknown},
};
use berth_types::{Millis, Name};

use crate::Access;

/// What the other services of this node have.
#[async_trait]
pub trait Holdings: Send + Sync {
    async fn vms(&self, project: &Name) -> Result<u64, Problem>;
    async fn volumes(&self, project: &Name) -> Result<u64, Problem>;
}

/// The services of this berthd.
pub struct Services(pub Deps);

#[async_trait]
impl Holdings for Services {
    async fn vms(&self, project: &Name) -> Result<u64, Problem> {
        let mut count = 0;
        for record in self.0.late.vms()?.records().await? {
            count += u64::from(record.peek_unverified()?.project == *project);
        }
        Ok(count)
    }

    async fn volumes(&self, project: &Name) -> Result<u64, Problem> {
        // Lists are complete, whoever asks.
        let asking = Principal::Node {
            node: self.0.node.id,
        };
        let volumes = self.0.late.storage()?.volumes(&asking).await?;
        let within = |volume: &&Volume| volume.metadata.project.as_ref() == Some(project);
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
        permit.require("noderpc.project")?;
        let home = self.roster()?.home();
        if permit.principal() != Some(&Principal::Node { node: home }) {
            let detail = "only the home node deletes projects";
            return Err(Problem::new(ProblemCode::Forbidden, detail));
        }
        self.look_into(&ask).await
    }

    /// Makes sure that no node has anything in the project, and unless it is a dry run, that none
    /// gets anything before it hears of the deletion. Returns what the nodes were asked.
    pub async fn clear_project(&self, name: &Name, dry_run: bool) -> Result<AskProject, Problem> {
        let roster = self.roster()?;
        let project = roster.policy().projects.get(name);
        let project = project.ok_or_else(|| unknown(name))?;
        let ask = AskProject {
            project: name.clone(),
            created_at: project.created_at,
            asked_at: self.deps.clock.now(),
            step: if dry_run {
                ProjectStep::Look
            } else {
                ProjectStep::Close
            },
        };
        let cleared = self.ask_everybody(&ask).await;
        if cleared.is_err() {
            self.reopen_project(&ask).await;
        }
        cleared.map(|()| ask)
    }

    async fn ask_everybody(&self, ask: &AskProject) -> Result<(), Problem> {
        let mut obstacles = Obstacles::default();
        obstacles.add(&self.deps.node.name, self.look_into(ask).await);
        let fleet = self.deps.late.fleet()?;
        let answers = fleet.ask_project(ask.clone()).await?;
        let asked: Vec<_> = answers.iter().map(|answer| answer.node).collect();
        for answer in answers {
            obstacles.add(&answer.name, answer.reply);
        }
        for node in fleet.roster().nodes() {
            if node.id != self.deps.node.id && !asked.contains(&node.id) {
                let joined = Problem::new(ProblemCode::Unreachable, "it was not asked");
                obstacles.add(&node.name, Err(joined));
            }
        }
        obstacles.check(&ask.project)?;
        let now = self.deps.clock.now();
        if now < ask.asked_at || now >= ask.asked_at.after(ANSWERS_COUNT_FOR) {
            let detail = "the clock moved while the nodes were asked; try again";
            return Err(Problem::new(ProblemCode::Unavailable, detail));
        }
        Ok(())
    }

    /// Nodes that do not hear it open the project by themselves, only later.
    pub async fn reopen_project(&self, asked: &AskProject) {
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
    use berth_auth::{PolicyKind, PolicySpec, Privilege, ProjectSpec, Target};
    use berth_service::{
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
            let check = move |tx: &berth_store::Tx<'_>| {
                check_project(tx, roster.policy(), &name("lab"), now)
            };
            let checked = self.access.deps.store.read(check).await;
            checked.err().map(|error| Problem::from(error).code)
        }

        async fn delete_lab(&self, dry_run: bool) -> Result<(), Problem> {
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
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        setup.fleet.put("lab", &project);
        assert_eq!(setup.refuses().await, None);
    }

    #[tokio::test]
    async fn a_node_closes_a_project_only_for_the_home_and_only_if_it_is_empty() {
        let setup = with_lab().await;
        let attic = setup.fleet.add_node("attic", 2);
        let ask = |step| AskProject {
            project: name("lab"),
            created_at: setup.roster().policy().projects[&name("lab")].created_at,
            asked_at: setup.access.deps.clock.now(),
            step,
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
