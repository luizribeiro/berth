//! What counts for the VMs of a project, and why.

use berth_api::{
    NamePath, NoBody, NodeSummary, Problem, ProblemCode, SettingInForce, SettingsInForce,
    SettingsQuery, UnknownSetting, ops,
};
use berth_auth::{Permit, Policy, PolicyKind, Target};
use berth_service::settings::{Here, levels};
use berth_spec::{InForce, in_force};
use berth_types::{Manager, Name, SettingOrigin};

use super::{
    call::{Also, Call},
    routes::Routes,
};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::SETTINGS_SHOW, show);
}

async fn show(
    call: Call,
    path: NamePath,
    query: SettingsQuery,
    _: NoBody,
) -> Result<SettingsInForce, Problem> {
    let project = path.name;
    call.permit(&Target::project(project.clone()), Also::NOTHING)
        .await?;
    let here = Here::now(call.deps())?;
    let policy = here.roster.policy();
    let Some(known) = policy.projects.get(&project) else {
        let detail = format!("there is no project {project}");
        return Err(Problem::new(ProblemCode::NotFound, detail));
    };
    let node = match &query.node {
        Some(_) => Some(call.permit_to_see_settings(call.found()?).await?),
        None => None,
    };
    let settings = match &node {
        Some(_) => in_force(&here.levels(&project)),
        None => in_force(&levels(policy, &project)),
    };
    let of_node = async |permit: &Permit| {
        let settings = call.deps().late.fleet()?.settings(permit).await?;
        Ok::<_, Problem>(settings.metadata.managed_by)
    };
    let mut shown = Vec::new();
    for setting in settings {
        let from = (setting.default.as_ref()).map(|(_, origin)| origin.from);
        let managed_by = match (from, &node) {
            (Some(SettingOrigin::Project), _) => known.managed_by.clone(),
            (Some(SettingOrigin::Fleet), _) => policy
                .fleet_settings()
                .and_then(|fleet| fleet.managed_by.clone()),
            (Some(SettingOrigin::Node), Some(permit)) => of_node(permit).await?,
            _ => None,
        };
        shown.push(view(setting, managed_by));
    }
    let nodes = here.roster.facts();
    let me = nodes.get(&call.me()).map(|facts| NodeSummary {
        id: facts.id,
        name: facts.name.clone(),
    });
    Ok(SettingsInForce {
        settings: shown,
        unknown: unknown(policy, &project),
        node: node.and(me),
        project,
    })
}

fn view(setting: InForce, managed_by: Option<Manager>) -> SettingInForce {
    let (value, origin) = setting.default.unzip();
    let (limit, limit_from) = setting.limit.unzip();
    SettingInForce {
        path: setting.path.to_owned(),
        value,
        from: origin.map(|origin| origin.from),
        cut_by: origin.and_then(|origin| origin.cut_by),
        managed_by,
        limit,
        limit_from,
    }
}

fn unknown(policy: &Policy, project: &Name) -> Vec<UnknownSetting> {
    let unknown = policy
        .unknown_about(project)
        .map(|(kind, path)| UnknownSetting {
            from: match kind {
                PolicyKind::Project => SettingOrigin::Project,
                _ => SettingOrigin::Fleet,
            },
            path: path.to_owned(),
        });
    unknown.collect()
}
