#[cfg(target_os = "macos")]
mod darwin;
#[cfg(target_os = "linux")]
mod linux;

use berth_api::{NoBody, NoPath, Problem, ProjectQuery, Telemetry, ops};
use berth_auth::{Privilege, Target};
#[cfg(target_os = "macos")]
use darwin::sample;
#[cfg(target_os = "linux")]
use linux::sample;
use tokio::sync::Mutex;

use super::{call::Call, routes::Routes, vms::internal};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::TELEMETRY_LIST, list);
}

/// Simultaneous dashboards share the expensive reads. Rights and project
/// filters can change between requests, so they are applied outside the cache.
#[derive(Default)]
pub(super) struct Sampler(Mutex<Option<Telemetry>>);

async fn list(call: Call, _: NoPath, query: ProjectQuery, _: NoBody) -> Result<Telemetry, Problem> {
    call.audit_list().await?;
    let deps = call.deps();
    let targets = deps.late.vms()?.targets().await?;
    let mut latest = call.api.telemetry.0.lock().await;
    let now = deps.clock.monotonic();
    if latest
        .as_ref()
        .is_none_or(|old| now.0.saturating_sub(old.sampled_at.0) >= 750)
    {
        let paths = deps.host.paths().clone();
        let ids: Vec<_> = targets.keys().copied().collect();
        let (host, vms) = tokio::task::spawn_blocking(move || sample(&paths, &ids))
            .await
            .map_err(internal)?;
        *latest = Some(Telemetry {
            node: call.me(),
            sampled_at: now,
            host: Some(host),
            vms,
        });
    }
    let mut result = latest.as_ref().expect("sample present").clone();
    drop(latest);
    let node = Target::node(call.me(), &deps.late.fleet()?.node_facts());
    if !call.has(Privilege::NodeRead, &node) {
        result.host = None;
    }
    result.vms.retain(|id, _| {
        targets.get(id).is_some_and(|target| {
            (query.project.is_none() || target.project == query.project) && call.may(target)
        })
    });
    Ok(result)
}
