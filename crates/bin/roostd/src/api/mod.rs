//! Every request takes the same way: who asks, which operation, about what, may they, and only
//! then a service. Services want a [`roost_auth::Permit`], which only `Call::permit` hands out.

mod access;
mod authenticate;
mod backups;
mod budget;
mod call;
mod create;
mod events;
mod fleet;
mod floor;
mod guests;
mod manifest;
mod meta;
mod move_auth;
mod moving;
mod nodes;
mod remote;
mod reply;
mod resolve;
mod routes;
mod settings;
mod storage;
mod streams;
mod telemetry;
mod trace;
mod vms;

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::Bytes;
use http::{Request, request::Parts};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::body::Incoming;
use roost_api::{AuthKind, MAX_JSON_BODY, OPS, OpSpec, PayloadKind, Problem, ProblemCode, Verdict};
use roost_auth::{GuestExposure, ReplayCache};
use roost_fleet_core::Admitted;
use roost_service::Deps;
use roost_transport::PeerIdentity;
use roost_types::{Name, VmRef};
use tokio::time::timeout;

use authenticate::Caller;
use budget::Budget;
use call::Call;
use floor::Floor;
use manifest::ManifestFile;
use routes::Routes;

pub use budget::Spender;
pub use reply::Reply;

/// How long a JSON document may take to arrive.
const BODY_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Api {
    deps: Deps,
    routes: Routes,
    floor: Floor,
    replay: Mutex<ReplayCache>,
    budget: Arc<Budget>,
    manifest: ManifestFile,
    moves: moving::Transfers,
    telemetry: telemetry::Sampler,
}

fn handlers() -> Routes {
    let mut routes = Routes::default();
    meta::add(&mut routes);
    vms::add(&mut routes);
    backups::add(&mut routes);
    create::add(&mut routes);
    streams::add(&mut routes);
    events::add(&mut routes);
    telemetry::add(&mut routes);
    storage::add(&mut routes);
    nodes::add(&mut routes);
    fleet::add(&mut routes);
    access::add(&mut routes);
    settings::add(&mut routes);
    guests::add(&mut routes);
    remote::add(&mut routes);
    moving::add(&mut routes);
    routes
}

impl Api {
    pub async fn new(deps: Deps) -> Result<Self, Problem> {
        Ok(Self {
            floor: Floor::load(deps.clone()).await?,
            replay: Mutex::default(),
            budget: Arc::default(),
            moves: moving::Transfers::new(&deps),
            telemetry: telemetry::Sampler::default(),
            manifest: ManifestFile::new(&deps),
            routes: handlers(),
            deps,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_manifest_fixture(mut self, root: &std::path::Path) -> Self {
        self.manifest = self.manifest.with_fixture_root(root);
        self
    }

    pub async fn respond(self: Arc<Self>, request: Request<Incoming>) -> Reply {
        let id = format!("{:016x}", rand::random::<u64>());
        let what = format!("{} {}", request.method(), request.uri().path());
        // A caller who hangs up must not stop a change halfway, so it runs on its own.
        let handled = tokio::spawn(self.handle(request, id.clone())).await;
        let handled = handled.unwrap_or_else(|_| {
            let detail = "roostd panicked, and its log says where";
            Err(Problem::new(ProblemCode::Internal, detail))
        });
        match handled {
            Ok(reply) => reply,
            Err(mut problem) => {
                if problem.code == ProblemCode::Internal {
                    tracing::error!(request = id, what, detail = problem.detail, "failed");
                }
                problem.request_id = id;
                reply::refusal(&problem)
            }
        }
    }

    async fn handle(
        self: Arc<Self>,
        request: Request<Incoming>,
        id: String,
    ) -> Result<Reply, Problem> {
        let peer = request.extensions().get::<PeerIdentity>().copied();
        let peer = peer.ok_or_else(|| {
            Problem::new(ProblemCode::Internal, "a connection without a known peer")
        })?;
        let (parts, body) = request.into_parts();
        let (spec, params) = find(parts.method.as_str(), parts.uri.path())?;
        if let Err((verdict, problem)) = check_peer(spec, &peer) {
            self.audit_early(spec, &parts, &id, None, verdict).await?;
            return Err(problem);
        }
        let now = self.deps.clock.monotonic();
        let spender = Spender::peer(&peer);
        let arriving = self.budget.enter(spender.clone(), now);
        let arriving = self
            .within_budget(spec, &parts, &id, None, arriving)
            .await?;
        // Uploads are for a handler that can check them while it reads.
        let (body, upload) = match spec.body {
            PayloadKind::Bytes => (None, Some(body)),
            _ => (Some(read(body).await?), None),
        };
        let (caller, slot) = match spec.auth {
            // Nobody has shown who asks, so whoever is at the other end pays.
            AuthKind::Public | AuthKind::Invite | AuthKind::Authority => {
                self.budget.charge(&spender, now);
                (None, arriving)
            }
            AuthKind::LocalAdmin | AuthKind::Principal => {
                let caller = self.authenticate(&parts, body.as_deref(), &peer).await;
                // What goes wrong in here says nothing about the caller.
                if let Err(problem) = caller.as_ref()
                    && problem.status < 500
                {
                    self.budget.charge(&spender, now);
                    let reason = problem.detail.clone();
                    let verdict = Verdict::Unauthenticated { reason };
                    self.audit_early(spec, &parts, &id, None, verdict).await?;
                }
                let caller = caller?;
                let slot = match Spender::of(&caller.principal, self.deps.node.id) {
                    Some(spender) => {
                        // The request has arrived, so it is the caller's from now on.
                        drop(arriving);
                        let slot = self.budget.spend(spender, now);
                        self.within_budget(spec, &parts, &id, Some(&caller), slot)
                            .await?
                    }
                    None => arriving,
                };
                (Some(caller), slot)
            }
        };
        let hint = forgotten_project(&params, &parts);
        let call = Call {
            api: self.clone(),
            spec,
            caller,
            params,
            parts,
            body: body.unwrap_or_default(),
            upload,
            id,
            found: None,
            trail: Arc::default(),
            slot,
        };
        (self.routes.run(call).await).map_err(|problem| match hint {
            Some(hint) if problem.code == ProblemCode::Forbidden && problem.hint.is_none() => {
                problem.with_hint(hint)
            }
            _ => problem,
        })
    }

    async fn within_budget<T>(
        &self,
        spec: &OpSpec,
        parts: &Parts,
        id: &str,
        caller: Option<&Caller>,
        spent: Result<T, Problem>,
    ) -> Result<T, Problem> {
        if spent.is_err() {
            let reason = "over budget".to_owned();
            let verdict = Verdict::Refused { reason };
            self.audit_early(spec, parts, id, caller, verdict).await?;
        }
        spent
    }
}

/// Whoever has rights in one project only, and gives the name of a VM without it, is refused for
/// another one. This tells the caller nothing but what the request said.
fn forgotten_project(params: &Params, parts: &Parts) -> Option<String> {
    let vm = params.get("vm")?;
    let Ok(VmRef::Name(vm)) = vm.parse() else {
        return None;
    };
    let query = parts.uri.query().unwrap_or_default();
    let has_project = query.split('&').any(|pair| pair.starts_with("project="));
    let project = Name::default_project();
    (!has_project).then(|| {
        format!("this is about {vm} in the project {project}; `--project` names another one")
    })
}

/// What some peers may never call, for the operations that nobody asks who calls.
fn check_peer(spec: &OpSpec, peer: &PeerIdentity) -> Result<(), (Verdict, Problem)> {
    let asks_who = matches!(spec.auth, AuthKind::Principal | AuthKind::LocalAdmin);
    let detail = match peer {
        PeerIdentity::Guest { .. } if spec.guest == GuestExposure::Never && !asks_who => {
            format!("no guest may call {}", spec.id)
        }
        // An invite is for joining. Whoever joined comes back with its own key.
        PeerIdentity::Endpoint {
            admitted: Admitted::Invite(_),
            ..
        } if !matches!(spec.auth, AuthKind::Public | AuthKind::Invite) => {
            format!("an invite does not allow {}", spec.id)
        }
        _ => return Ok(()),
    };
    let verdict = Verdict::Refused {
        reason: detail.clone(),
    };
    Err((verdict, Problem::new(ProblemCode::Forbidden, detail)))
}

/// Reads no more than a JSON document may take, in space and in time.
async fn read(body: Incoming) -> Result<Bytes, Problem> {
    let body = timeout(BODY_TIMEOUT, Limited::new(body, MAX_JSON_BODY).collect());
    let Ok(body) = body.await else {
        let detail = "the request took too long to arrive";
        return Err(Problem::new(ProblemCode::Invalid, detail));
    };
    let body = body.map_err(|error| {
        if error.is::<LengthLimitError>() {
            let detail = format!("a request may have {MAX_JSON_BODY} bytes");
            Problem::new(ProblemCode::TooLarge, detail)
        } else {
            Problem::new(ProblemCode::Invalid, "the request ended early")
        }
    })?;
    Ok(body.to_bytes())
}

type Params = BTreeMap<&'static str, String>;

fn find(method: &str, path: &str) -> Result<(&'static OpSpec, Params), Problem> {
    let mut known = false;
    for spec in OPS.iter().copied() {
        let Some(params) = matches(spec.path, path) else {
            continue;
        };
        if spec.method.key() == method {
            return Ok((spec, params));
        }
        known = true;
    }
    Err(if known {
        let detail = format!("{path} does not answer to {method}");
        Problem::new(ProblemCode::MethodNotAllowed, detail)
    } else {
        Problem::new(ProblemCode::NotFound, "there is no such path")
    })
}

fn matches(template: &'static str, path: &str) -> Option<Params> {
    let mut params = Params::new();
    let mut parts = path.split('/');
    for wanted in template.split('/') {
        let part = parts.next()?;
        let name = wanted
            .strip_prefix('{')
            .and_then(|name| name.strip_suffix('}'));
        match name {
            Some(_) if part.is_empty() => return None,
            Some(name) => {
                params.insert(name, part.to_owned());
            }
            None if wanted == part => {}
            None => return None,
        }
    }
    parts.next().is_none().then_some(params)
}

#[cfg(test)]
mod tests {
    use roost_api::Method;

    use super::*;

    #[test]
    fn rows_of_every_version_can_be_read() {
        roost_forms::check_rows!(floor::FloorRow, manifest::Disposable);
    }

    #[test]
    fn every_operation_is_found_by_its_own_path() {
        for spec in OPS {
            let path = spec.path.replace(['{', '}'], "");
            let (found, params) = find(spec.method.key(), &path).unwrap();
            assert_eq!(found.id, spec.id);
            assert!(params.keys().copied().eq({
                let mut names = spec.path_params.to_vec();
                names.sort_unstable();
                names
            }));
        }
    }

    #[test]
    fn other_paths_and_methods_are_refused() {
        let code = |method, path| find(method, path).unwrap_err().code;
        assert_eq!(code("GET", "/v1/vm"), ProblemCode::NotFound);
        assert_eq!(code("GET", "/v1/vms/"), ProblemCode::NotFound);
        assert_eq!(code("GET", "/v1/vms/a/b"), ProblemCode::NotFound);
        let put = Method::Put.key();
        assert_eq!(code(put, "/v1/vms"), ProblemCode::MethodNotAllowed);
    }
}
