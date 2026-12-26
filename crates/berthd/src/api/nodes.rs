use berth_api::{
    Applied, DeleteQuery, List, ListQuery, NoBody, NoPath, NoQuery, Node, NodePath, NodeSettings,
    NodeSettingsObject, NodeSpec, Problem, ProjectQuery, PutQuery, PutRequest, SystemAction, ops,
};
use berth_auth::Target;
use berth_privd_proto::HostMode;
use berth_spec::{FieldError, code};

use super::{
    call::{Also, Call, validated},
    routes::Routes,
};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::NODE_LIST, list);
    routes.add(&ops::NODE_GET, get);
    routes.add(&ops::NODE_PUT, put);
    routes.add(&ops::NODE_DELETE, delete);
    routes.add(&ops::NODE_SETTINGS_GET, settings);
    routes.add(&ops::NODE_SETTINGS_PUT, put_settings);
    routes.add(&ops::NODE_SYSTEM, system);
}

async fn list(call: Call, _: NoPath, query: ListQuery, _: NoBody) -> Result<List<Node>, Problem> {
    call.audit_list().await?;
    let fleet = call.deps().late.fleet()?;
    let nodes = fleet.node_facts();
    let local = query.local || call.caller()?.local_only;
    let mut items = fleet.nodes(call.principal()?, local).await?;
    items.retain(|node| call.may(&Target::node(node.status.id, &nodes)));
    // What a node says about itself is newer than what this one heard of it.
    let mut own = Vec::new();
    let is_from = |node: &Node, from| node.status.id == from;
    let unreachable = call.ask_others(query.local, &mut own, is_from).await?;
    for node in own {
        let heard = items
            .iter_mut()
            .find(|item| item.status.id == node.status.id);
        if let Some(heard) = heard {
            // Each node says that it reaches itself without a network.
            let path = heard.status.path.take();
            *heard = node;
            heard.status.path = path;
        }
    }
    Ok(List { items, unreachable })
}

async fn get(call: Call, path: NodePath, _: ProjectQuery, _: NoBody) -> Result<Node, Problem> {
    let target = call.node(&path.node).await?;
    let permit = call.permit(&target, Also::NOTHING).await?;
    call.deps().late.fleet()?.node(&permit).await
}

async fn put(
    call: Call,
    path: NodePath,
    query: PutQuery,
    node: PutRequest<NodeSpec>,
) -> Result<Applied<Node>, Problem> {
    validated(&node)?;
    let target = call.node(&path.node).await?;
    let permit = call.permit(&target, Also::NOTHING).await?;
    let options = call.put_options(&query)?;
    let fleet = call.deps().late.fleet()?;
    fleet.put_node(&permit, node, options).await
}

async fn delete(
    call: Call,
    path: NodePath,
    query: DeleteQuery,
    _: NoBody,
) -> Result<NoBody, Problem> {
    let target = call.node(&path.node).await?;
    let permit = call.permit(&target, Also::NOTHING).await?;
    let options = call.delete_options(query.dry_run, query.force)?;
    call.deps()
        .late
        .fleet()?
        .remove_node(&permit, options)
        .await?;
    Ok(NoBody)
}

async fn settings(
    call: Call,
    _: NodePath,
    _: NoQuery,
    _: NoBody,
) -> Result<NodeSettingsObject, Problem> {
    let permit = call.permit_found().await?;
    call.deps().late.fleet()?.settings(&permit).await
}

async fn put_settings(
    call: Call,
    _: NodePath,
    query: PutQuery,
    settings: PutRequest<NodeSettings>,
) -> Result<Applied<NodeSettingsObject>, Problem> {
    validated(&settings)?;
    let permit = call.permit_found().await?;
    let is_user = call.deps().host.paths().mode() == HostMode::User;
    if is_user && settings.spec.shutdown_timeout_seconds.is_some() {
        return Err(Problem::unprocessable(vec![FieldError {
            path: "shutdownTimeoutSeconds".to_owned(),
            code: code::UNSUPPORTED.to_owned(),
            message: "this node runs as services of a user, and the host decides how long those \
                      may take to stop"
                .to_owned(),
        }]));
    }
    let options = call.put_options(&query)?;
    let fleet = call.deps().late.fleet()?;
    fleet.put_settings(&permit, settings, options).await
}

async fn system(
    call: Call,
    _: NodePath,
    _: NoQuery,
    action: SystemAction,
) -> Result<NoBody, Problem> {
    let permit = call.permit_found().await?;
    let fleet = call.deps().late.fleet()?;
    fleet.change_system(&permit, action).await?;
    Ok(NoBody)
}
