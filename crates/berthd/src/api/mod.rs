//! Every request takes the same way: who asks, which operation, about what, may they, and only
//! then a service. Services want a [`berth_auth::Permit`], which only `Call::permit` hands out.

mod authenticate;
mod call;
mod meta;
mod routes;
mod vms;

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use berth_api::{AuthKind, MAX_JSON_BODY, OPS, OpSpec, PayloadKind, Problem, ProblemCode};
use berth_auth::ReplayCache;
use berth_service::Deps;
use berth_transport::PeerIdentity;
use berth_types::UnixMillis;
use bytes::Bytes;
use http::{
    HeaderValue, Request, Response, StatusCode,
    header::{CONTENT_TYPE, ETAG},
};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Incoming;
use serde_json::Value;

use call::Call;
use routes::Routes;

pub type Reply = Response<Full<Bytes>>;

pub struct Api {
    deps: Deps,
    routes: Routes,
    /// Proofs that were signed earlier may have been used before the replay cache was empty.
    started: UnixMillis,
    replay: Mutex<ReplayCache>,
}

impl Api {
    pub fn new(deps: Deps) -> Self {
        let mut routes = Routes::default();
        meta::add(&mut routes);
        vms::add(&mut routes);
        Self {
            started: deps.clock.now(),
            replay: Mutex::default(),
            routes,
            deps,
        }
    }

    pub async fn respond(self: Arc<Self>, request: Request<Incoming>) -> Reply {
        let id = format!("{:016x}", rand::random::<u64>());
        let what = format!("{} {}", request.method(), request.uri().path());
        // A caller who hangs up must not stop a change halfway, so it runs on its own.
        let handled = tokio::spawn(self.handle(request, id.clone())).await;
        let handled = handled.unwrap_or_else(|_| {
            let detail = "berthd panicked, and its log says where";
            Err(Problem::new(ProblemCode::Internal, detail))
        });
        match handled {
            Ok(reply) => reply,
            Err(mut problem) => {
                if problem.code == ProblemCode::Internal {
                    tracing::error!(request = id, what, detail = problem.detail, "failed");
                }
                problem.request_id = id;
                refusal(&problem)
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
        // Uploads are for a handler that can check them while it reads.
        let body = match spec.body {
            PayloadKind::Bytes => None,
            _ => Some(read(body).await?),
        };
        let caller = match spec.auth {
            AuthKind::Public => None,
            AuthKind::Invite | AuthKind::Authority => {
                return Err(Problem::not_implemented(spec.id));
            }
            AuthKind::LocalAdmin | AuthKind::Principal => {
                let caller = self.authenticate(&parts, body.as_deref(), &peer).await;
                if let Err(problem) = &caller {
                    self.audit_stranger(spec, &peer, &id, problem).await?;
                }
                Some(caller?)
            }
        };
        let call = Call {
            api: self.clone(),
            spec,
            caller,
            params,
            parts,
            body: body.unwrap_or_default(),
            id,
        };
        call.check_kind().await?;
        self.routes.run(call).await
    }
}

/// Reads no more than a JSON document may take.
async fn read(body: Incoming) -> Result<Bytes, Problem> {
    let body = Limited::new(body, MAX_JSON_BODY).collect().await;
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

fn json(status: StatusCode, kind: &'static str, value: &Value) -> Reply {
    let mut reply = Response::new(Full::new(value.to_string().into()));
    *reply.status_mut() = status;
    let headers = reply.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(kind));
    reply
}

fn refusal(problem: &Problem) -> Reply {
    let status = StatusCode::from_u16(problem.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = serde_json::to_value(problem).unwrap_or_default();
    json(status, "application/problem+json", &body)
}

/// The version of the object in the reply, or of the object that a write returns, is its ETag.
fn success(spec: &OpSpec, value: &Value) -> Reply {
    let status = StatusCode::from_u16(spec.success).unwrap_or(StatusCode::OK);
    if spec.reply == PayloadKind::Empty {
        let mut reply = Response::new(Full::default());
        *reply.status_mut() = status;
        return reply;
    }
    let mut reply = json(status, "application/json", value);
    let version = [
        "/metadata/resourceVersion",
        "/object/metadata/resourceVersion",
    ]
    .iter()
    .find_map(|path| value.pointer(path)?.as_str());
    let etag = version.and_then(|version| HeaderValue::from_str(&format!("\"{version}\"")).ok());
    if let Some(etag) = etag {
        reply.headers_mut().insert(ETAG, etag);
    }
    reply
}

#[cfg(test)]
mod tests {
    use berth_api::Method;

    use super::*;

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
