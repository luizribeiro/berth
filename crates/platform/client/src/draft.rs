use std::io;

use berth_api::{MANAGER_HEADER, Method, Op, OpSpec, PathParams, Payload, ops::PLACEMENT_PLAN};
use berth_auth::{BodyDigest, NodeRef};
use berth_transport::UPGRADE_HEADER;
use berth_types::{Blake3, Manager, Name, NodeId, OperationId, VmId, VmRef};
use bytes::Bytes;
use http::{
    HeaderName, HeaderValue, Request,
    header::{CONTENT_TYPE, HOST, IF_MATCH},
};
use http_body_util::{BodyExt, Empty, Full, combinators::UnsyncBoxBody};
use serde::Serialize;

use crate::{ClientError, Upload, upload::Returned};

pub(crate) type RequestBody = UnsyncBoxBody<Bytes, io::Error>;

/// Something whose node is found out once and then remembered.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Hosted {
    /// The project is set only for a name.
    Vm(VmRef, Option<Name>),
    Operation(OperationId),
}

impl Hosted {
    pub(crate) fn vm(vm: VmRef, project: Option<Name>) -> Self {
        match vm {
            VmRef::Id(_) => Self::Vm(vm, None),
            VmRef::Name(_) => Self::Vm(vm, Some(project.unwrap_or_else(Name::default_project))),
        }
    }
}

/// A request before anyone knows which node gets it. It may be sent more than once.
pub(crate) struct Draft {
    pub(crate) spec: &'static OpSpec,
    path_and_query: String,
    pub(crate) hosted: Option<Hosted>,
    pub(crate) node: Option<NodeRef>,
    /// The caller wants the answer of one node to an operation that asks all of them.
    pub(crate) one_node: bool,
    pub(crate) content: Content,
    /// The VM that the request makes, once its id is fixed.
    pub(crate) vm: Option<VmId>,
    /// Whether this client made that id up and no node has seen it, so that no node has the VM.
    pub(crate) is_new_vm: bool,
    /// Whether any node may have seen the request.
    pub(crate) sent: bool,
    /// The node of the fleet that was asked last.
    pub(crate) via: Option<NodeId>,
}

pub(crate) enum Content {
    Empty,
    Json(Bytes),
    Upload(Upload),
    /// Lost with a connection that never gave it back.
    Gone,
}

impl Content {
    pub(crate) fn json(body: &impl Serialize) -> Result<Self, ClientError> {
        let json =
            serde_json::to_vec(body).map_err(|error| ClientError::Io(io::Error::other(error)))?;
        Ok(Self::Json(json.into()))
    }

    fn digest(&self) -> BodyDigest {
        match self {
            Self::Json(json) => BodyDigest::Blake3(Blake3::of(json)),
            Self::Upload(upload) => BodyDigest::Streamed(upload.sha256()),
            Self::Empty | Self::Gone => BodyDigest::Empty,
        }
    }
}

/// Headers that a client sends with every request.
#[derive(Clone, Default)]
pub(crate) struct Extras {
    pub(crate) manager: Option<Manager>,
    pub(crate) if_match: Option<HeaderValue>,
}

impl Draft {
    pub(crate) fn new<P: PathParams, Q: Serialize, B: Payload, R: Payload>(
        op: &Op<P, Q, B, R>,
        path: &P,
        query: &Q,
        content: Content,
    ) -> Result<Self, ClientError> {
        let invalid = |error: &dyn std::error::Error| {
            ClientError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                error.to_string(),
            ))
        };
        let query = serde_urlencoded::to_string(query).map_err(|error| invalid(&error))?;
        let pairs: Vec<(String, String)> =
            serde_urlencoded::from_str(&query).map_err(|error| invalid(&error))?;
        let pair = |name: &str| {
            let found = pairs.iter().find(|(key, _)| key == name);
            found.map(|(_, value)| value.as_str())
        };
        let project = pair("project").and_then(|project| project.parse().ok());
        let mut hosted = None;
        let mut node = pair("node").and_then(|node| node.parse().ok());
        for (name, value) in path.values() {
            match name {
                "vm" => hosted = value.parse().ok().map(|vm| Hosted::vm(vm, project.clone())),
                "operation" => hosted = value.parse().ok().map(Hosted::Operation),
                "node" => node = value.parse().ok(),
                _ => {}
            }
        }
        let mut path_and_query = op.path(path);
        if !query.is_empty() {
            path_and_query.push('?');
            path_and_query.push_str(&query);
        }
        Ok(Self {
            spec: op.spec,
            path_and_query,
            hosted,
            node,
            one_node: pair("local") == Some("true"),
            content,
            vm: None,
            is_new_vm: false,
            sent: false,
            via: None,
        })
    }

    /// Whether it changes nothing. A plan is a question too long for a URL.
    pub(crate) fn is_read(&self) -> bool {
        self.spec.method == Method::Get || self.spec.id == PLACEMENT_PLAN.spec.id
    }

    /// The error for a request that got no answer.
    pub(crate) fn unanswered(&self, why: ClientError) -> ClientError {
        if self.sent && !self.is_read() {
            let via = self.via;
            self.vm.map_or(ClientError::UnknownOutcome, |vm| {
                ClientError::MaybeCreated { vm, via }
            })
        } else {
            why
        }
    }

    /// The request without its body, and the digest of the body.
    pub(crate) fn head(
        &self,
        extras: &Extras,
        upgrade: bool,
    ) -> Result<(Request<()>, BodyDigest), ClientError> {
        let mut request = Request::new(());
        *request.method_mut() = self.spec.method.key().parse().map_err(invalid_request)?;
        *request.uri_mut() = self.path_and_query.parse().map_err(invalid_request)?;
        let headers = request.headers_mut();
        headers.insert(HOST, HeaderValue::from_static("berth"));
        if matches!(self.content, Content::Json(_)) {
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        if let Some(manager) = &extras.manager {
            let value = HeaderValue::from_str(&manager.to_string()).map_err(invalid_request)?;
            headers.insert(HeaderName::from_static(MANAGER_HEADER), value);
        }
        if let Some(version) = extras.if_match.as_ref().filter(|_| !self.is_read()) {
            headers.insert(IF_MATCH, version.clone());
        }
        if upgrade {
            headers.extend([UPGRADE_HEADER]);
        }
        Ok((request, self.content.digest()))
    }

    /// The body for one attempt. An upload must be returned with [`Self::restore`] to be repeated.
    pub(crate) async fn body(&mut self) -> Result<(RequestBody, Option<Returned>), ClientError> {
        let never = |error| match error {};
        Ok(match std::mem::replace(&mut self.content, Content::Gone) {
            Content::Empty => {
                self.content = Content::Empty;
                (Empty::new().map_err(never).boxed_unsync(), None)
            }
            Content::Json(json) => {
                self.content = Content::Json(json.clone());
                (Full::new(json).map_err(never).boxed_unsync(), None)
            }
            Content::Upload(upload) => {
                let (body, returned) = upload.start().await?;
                (body.boxed_unsync(), Some(returned))
            }
            Content::Gone => {
                return Err(ClientError::Lost("the upload cannot be repeated".into()));
            }
        })
    }

    pub(crate) async fn restore(&mut self, returned: Returned) {
        if let Some(upload) = returned.upload().await {
            self.content = Content::Upload(upload);
        }
    }
}

fn invalid_request(error: impl std::error::Error + Send + Sync + 'static) -> ClientError {
    ClientError::Io(io::Error::new(io::ErrorKind::InvalidInput, error))
}
