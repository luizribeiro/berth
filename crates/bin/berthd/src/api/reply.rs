use std::error::Error;

use berth_api::{IMAGE_FACTS_HEADER, OpSpec, PayloadKind, Problem, ProblemCode};
use berth_service::ImageContent;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use http::{
    HeaderName, HeaderValue, Response, StatusCode,
    header::{CONTENT_LENGTH, CONTENT_TYPE, ETAG, RETRY_AFTER},
};
use http_body_util::{BodyExt, Empty, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::Frame;
use serde_json::Value;
use tokio_util::io::ReaderStream;

pub type BoxError = Box<dyn Error + Send + Sync>;
pub type Body = UnsyncBoxBody<Bytes, BoxError>;
pub type Reply = Response<Body>;

pub fn full(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed_unsync()
}

pub fn empty(status: StatusCode) -> Reply {
    let body = Empty::new().map_err(|never| match never {});
    let mut reply = Response::new(body.boxed_unsync());
    *reply.status_mut() = status;
    reply
}

pub fn streamed(
    kind: &'static str,
    chunks: impl Stream<Item = Result<Bytes, BoxError>> + Send + 'static,
) -> Reply {
    let frames = chunks.map(|chunk| chunk.map(Frame::data));
    let mut reply = Response::new(StreamBody::new(frames).boxed_unsync());
    let headers = reply.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(kind));
    reply
}

/// The other node checks the digest, so a file that is damaged here does no harm there.
pub fn image(content: ImageContent) -> Result<Reply, Problem> {
    let internal = |error: &dyn Error| Problem::new(ProblemCode::Internal, error.to_string());
    let facts = serde_json::to_string(&content.facts).map_err(|error| internal(&error))?;
    let facts = HeaderValue::from_str(&facts).map_err(|error| internal(&error))?;
    let chunks = ReaderStream::with_capacity(content.bytes, 256 << 10);
    let mut reply = streamed(
        "application/octet-stream",
        chunks.map(|chunk| chunk.map_err(BoxError::from)),
    );
    let headers = reply.headers_mut();
    headers.insert(HeaderName::from_static(IMAGE_FACTS_HEADER), facts);
    headers.insert(CONTENT_LENGTH, HeaderValue::from(content.facts.size));
    Ok(reply)
}

fn json(status: StatusCode, kind: &'static str, value: &Value) -> Reply {
    let mut reply = Response::new(full(value.to_string()));
    *reply.status_mut() = status;
    let headers = reply.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(kind));
    reply
}

pub fn refusal(problem: &Problem) -> Reply {
    let status = StatusCode::from_u16(problem.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = serde_json::to_value(problem).unwrap_or_default();
    let mut reply = json(status, "application/problem+json", &body);
    if problem.code == ProblemCode::RateLimited {
        let headers = reply.headers_mut();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("1"));
    }
    reply
}

/// The version of the object in the reply, or of the object that a write returns, is its ETag.
pub fn success(spec: &OpSpec, value: &Value) -> Reply {
    let status = StatusCode::from_u16(spec.success).unwrap_or(StatusCode::OK);
    if spec.reply == PayloadKind::Empty {
        return empty(status);
    }
    let mut reply = json(status, "application/json", value);
    let version = [
        "/metadata/resourceVersion",
        "/object/metadata/resourceVersion",
        "/vm/metadata/resourceVersion",
    ]
    .iter()
    .find_map(|path| value.pointer(path)?.as_str());
    let etag = version.and_then(|version| HeaderValue::from_str(&format!("\"{version}\"")).ok());
    if let Some(etag) = etag {
        reply.headers_mut().insert(ETAG, etag);
    }
    reply
}
