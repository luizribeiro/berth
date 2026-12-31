use std::time::Duration;

use anyhow::Context as _;
use roost_api::{CreateVm, NoPath, NoQuery, PlanReply, PlanRequest, VmCreated, VmPath, ops};
use roost_client::{Client, ClientError};
use roost_spec::{FieldError, ImageRef, VmSpec, code};
use roost_types::{Name, VmId, VmRef};

use super::{
    lifetime,
    spec::{LifetimeOptions, SpecOptions},
};
use crate::{
    app::App,
    exit::{failed, usage},
    output::{self, Row},
    parse::LabelOptions,
};

#[derive(Debug, clap::Args)]
pub struct Create {
    /// A name is made up when you give none.
    #[arg(value_name = "NAME")]
    positional: Option<Name>,
    #[arg(long, value_name = "NAME", conflicts_with = "positional")]
    name: Option<Name>,
    #[arg(long)]
    project: Option<Name>,
    /// Start the root disk from this image: a name, or sha256:DIGEST.
    #[arg(long)]
    image: Option<ImageRef>,
    #[command(flatten)]
    lifetime: LifetimeOptions,
    #[command(flatten)]
    spec: SpecOptions,
    /// Authorize every public key now in your SSH agent. Access persists after you unload a key.
    #[arg(long, conflicts_with = "user_data")]
    authorize_agent_keys: bool,
    #[command(flatten)]
    labels: LabelOptions,
    /// The id that an earlier command said when it did not hear whether it created the VM. Finds
    /// that VM, and creates it only if there is none.
    #[arg(long, value_name = "ID")]
    id: Option<VmId>,
    /// Show where the VM would run, and why, and how long it would live. Create nothing.
    #[arg(long)]
    dry_run: bool,
    /// Return as soon as a node has accepted the VM.
    #[arg(long)]
    no_wait: bool,
}

/// Unlikely to be taken, and easy to type.
fn made_up_name() -> anyhow::Result<Name> {
    const LETTERS: &[u8] = b"bcdfghjkmnpqrstvwxz23456789";
    let random = rand::random::<[u8; 6]>();
    let suffix = random.map(|byte| char::from(LETTERS[usize::from(byte) % LETTERS.len()]));
    let suffix: String = suffix.iter().collect();
    (format!("vm-{suffix}").parse()).context("a name that Roost made up")
}

pub async fn create(app: &App, options: Create) -> anyhow::Result<()> {
    let given = options.positional.or(options.name);
    if options.id.is_some() && given.is_none() {
        return Err(usage("--id needs the name of the earlier command too"));
    }
    let name = given.clone().map_or_else(made_up_name, Ok)?;
    let mut spec = options.spec.spec(options.image)?;
    if options.authorize_agent_keys {
        let cloud = spec.cloud_init.get_or_insert_default();
        if cloud.user_data.is_some() {
            return Err(usage(
                "--authorize-agent-keys conflicts with cloudInit.userData",
            ));
        }
        let keys = super::agent_keys::public_keys().await?;
        super::parts::append_keys(&mut cloud.ssh_authorized_keys, &keys);
    }
    options.lifetime.add_to(&mut spec);
    let body = CreateVm {
        id: options.id,
        name,
        project: options.project.unwrap_or_else(Name::default_project),
        labels: options.labels.labels(),
        spec,
        // The client fills them in from the plan that it makes before it signs the request.
        pins: [].into(),
    };
    let client = app.client().await?;
    let has_end = has_end(&body.spec);
    if options.dry_run {
        let request = PlanRequest {
            id: body.id,
            project: body.project,
            spec: body.spec,
        };
        return plan(app, &client, given, request).await;
    }
    let name = body.name.clone();
    let created = client.call(&ops::VM_CREATE, NoPath {}, NoQuery {}, body);
    let created = created.await.map_err(|error| {
        let error = explain(error, has_end);
        let may_exist = error.leaves_outcome_open();
        let error = anyhow::Error::from(error);
        if may_exist {
            // It may be one that Roost made up.
            error.context(format!("the VM {name} may exist"))
        } else {
            error
        }
    })?;
    let wait = (!options.no_wait).then_some(Duration::ZERO);
    created_vm(app, &client, created, wait).await
}

fn has_end(spec: &VmSpec) -> bool {
    spec.ttl_seconds.is_some() || spec.delete_after_seconds.is_some()
}

/// Names the options for what the API asks for in its own words.
fn explain(error: ClientError, has_end: bool) -> ClientError {
    let hint = |field: &FieldError| match (&*field.path, &*field.code) {
        ("ttlSeconds", code::OVER_LIMIT) if !has_end => {
            Some("`--stop-after` or `--delete-after` gives the VM an end")
        }
        ("deleteAfterSeconds", code::OVER_LIMIT) if !has_end => {
            Some("`--delete-after` gives the VM an end")
        }
        ("persistent", code::OVER_LIMIT) => Some("`--ephemeral` makes one that does not stay"),
        // It says so only if that is allowed, and not under a limit.
        ("protected", _) if field.message.contains("`persistent: true`") => {
            Some("`--persistent` makes one that stays and can be protected")
        }
        _ => None,
    };
    let ClientError::Api(problem) = error else {
        return error;
    };
    match problem.fields.iter().find_map(hint) {
        Some(hint) => problem.with_hint(hint).into(),
        None => ClientError::Api(problem),
    }
}

/// Prints a new VM. First waits for it if there is a `wait`, which is how much longer it takes at most
/// than other things do.
pub async fn created_vm(
    app: &App,
    client: &Client,
    created: VmCreated,
    wait: Option<Duration>,
) -> anyhow::Result<()> {
    let Some(more) = wait else {
        lifetime::tell(&created.vm);
        return super::print(app, &created.vm);
    };
    let metadata = &created.vm.metadata;
    output::note(format!("creating {} ({})", metadata.name, metadata.id));
    let is_unread = lifetime::is_unread(&created.vm);
    if is_unread {
        // The node may refuse to say how the operation goes, too.
        lifetime::tell(&created.vm);
    }
    let done = app.finish_operation_within(client, &created.operation, more);
    done.await?;
    if is_unread {
        return super::print(app, &created.vm);
    }
    let id = created.vm.metadata.id.parse();
    let path = VmPath {
        vm: VmRef::Id(id.context("the id of the new VM")?),
    };
    let vm = super::get(client, path, None).await?;
    lifetime::tell(&vm);
    super::print(app, &vm)
}

struct Offer([String; 9]);

impl Row for Offer {
    const HEADER: &'static [&'static str] = &[
        "NODE", "BACKEND", "SCORE", "HEADROOM", "CACHED", "NEAR", "HISTORY", "WISHES", "WHY NOT",
    ];

    fn cells(&self) -> Vec<String> {
        self.0.to_vec()
    }
}

fn offers(plan: &PlanReply) -> Vec<Offer> {
    let chosen = plan.decision.chosen.iter().map(|node| {
        let scores = [
            node.total,
            node.headroom,
            node.cached,
            node.near,
            node.history,
            node.wishes,
        ];
        let [total, headroom, cached, near, history, wishes] =
            scores.map(|score| score.to_string());
        let name = node.name.to_string();
        Offer([
            name,
            node.backend
                .as_ref()
                .map_or_else(|| "-".into(), ToString::to_string),
            total,
            headroom,
            cached,
            near,
            history,
            wishes,
            String::new(),
        ])
    });
    let rejected = plan.decision.rejected.iter().map(|node| {
        let empty = String::new;
        Offer([
            node.name.to_string(),
            "-".into(),
            "-".into(),
            empty(),
            empty(),
            empty(),
            empty(),
            empty(),
            node.reasons.join("; "),
        ])
    });
    chosen.chain(rejected).collect()
}

/// `given` is the name that the person chose.
async fn plan(
    app: &App,
    client: &Client,
    given: Option<Name>,
    request: PlanRequest,
) -> anyhow::Result<()> {
    let mut there = None;
    if let Some(name) = given {
        let path = VmPath {
            vm: VmRef::Name(name.clone()),
        };
        let project = &request.project;
        // Whoever may create VMs need not be allowed to see them, so a refusal says nothing.
        there = super::get(client, path, Some(project.clone())).await.ok();
        let wanted = request.id.map(|id| id.to_string());
        let found = there.as_ref().map(|vm| &vm.metadata.id);
        if found.is_some() && found != wanted.as_ref() {
            anyhow::bail!("there already is a VM {name} in the project {project}");
        }
    }
    let has_end = has_end(&request.spec);
    let asked = request.spec.clone();
    let plan = client.call(&ops::PLACEMENT_PLAN, NoPath {}, NoQuery {}, request);
    let plan = plan.await.map_err(|error| explain(error, has_end))?;
    if app.is_json() {
        output::json(&plan)?;
    } else {
        output::rows(&offers(&plan))?;
        for (image, digest) in &plan.pins {
            output::line(format!("image {image} is sha256:{digest}"))?;
        }
        if let Some(best) = plan.decision.chosen.first() {
            output::line(format!("the VM would run on {}", best.name))?;
        }
    }
    if plan.decision.chosen.is_empty() {
        output::warn("no node can take this VM");
        return Err(failed());
    }
    match there {
        Some(vm) => lifetime::tell_of(&vm),
        None => lifetime::tell_of_plan(&asked, plan.lifetime),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use roost_fleet_core::{Decision, RejectedNode, ScoredNode};
    use roost_types::NodeId;

    use super::*;

    #[test]
    fn a_made_up_name_is_a_name() {
        let names = [(); 50].map(|()| made_up_name().unwrap());
        assert_ne!(names[0], names[1]);
    }

    #[test]
    fn a_plan_says_why_a_node_was_not_chosen() {
        let node = NodeId::new([1; 16]);
        let plan = PlanReply {
            decision: Decision {
                chosen: vec![ScoredNode {
                    backend: Some("vz".parse().unwrap()),
                    node,
                    name: "attic".parse().unwrap(),
                    total: 900,
                    headroom: 800,
                    cached: 1000,
                    near: 0,
                    history: 1000,
                    wishes: 500,
                }],
                rejected: vec![RejectedNode {
                    node,
                    name: "cellar".parse().unwrap(),
                    reasons: vec!["needs 2 GiB more".into(), "wrong pool".into()],
                    unsupported: Vec::new(),
                    excluded: true,
                }],
            },
            pins: [].into(),
            lifetime: None,
        };
        let table = output::table(Offer::HEADER, offers(&plan).iter().map(Row::cells));
        assert_eq!(
            table.lines().collect::<Vec<_>>(),
            [
                "NODE    BACKEND  SCORE  HEADROOM  CACHED  NEAR  HISTORY  WISHES  WHY NOT",
                "attic   vz       900    800       1000    0     1000     500",
                "cellar  -        -                                               needs 2 GiB more; wrong pool",
            ]
        );
    }
}
