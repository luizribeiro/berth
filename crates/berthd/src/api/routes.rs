use std::{collections::BTreeMap, pin::Pin};

use berth_api::{Op, OpSpec, PathParams, Payload, PayloadKind, Problem, ProblemCode};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::{Reply, call::Call, reply::success, resolve::Place};

type Answer = Pin<Box<dyn Future<Output = Result<Reply, Problem>> + Send>>;
type Handler = Box<dyn Fn(Call) -> Answer + Send + Sync>;

/// What answers each operation.
#[derive(Default)]
pub struct Routes(BTreeMap<&'static str, Handler>);

impl Routes {
    /// The types of the path, the query, the body and the reply are those of the operation.
    pub fn add<P, Q, B, R, F, Fut>(&mut self, op: &Op<P, Q, B, R>, handler: F)
    where
        P: PathParams + DeserializeOwned + Send + 'static,
        Q: DeserializeOwned + Send + 'static,
        B: Payload + DeserializeOwned + Send + 'static,
        R: Payload + Serialize + Send + 'static,
        F: Fn(Call, P, Q, B) -> Fut + Copy + Send + Sync + 'static,
        Fut: Future<Output = Result<R, Problem>> + Send + 'static,
    {
        const { assert!(!matches!(B::KIND, PayloadKind::Bytes)) };
        const { assert!(matches!(R::KIND, PayloadKind::Json | PayloadKind::Empty)) };
        let spec = op.spec;
        self.insert(spec, move |call| async move {
            let (path, query, body) = (call.path()?, call.query()?, parse(&call.body)?);
            let reply = handler(call, path, query, body).await?;
            let reply = serde_json::to_value(reply)
                .map_err(|error| Problem::new(ProblemCode::Internal, error.to_string()))?;
            Ok(success(spec, &reply))
        });
    }

    /// For an operation that takes or returns something else than one JSON document.
    pub fn add_raw<P, Q, B, R, F, Fut>(&mut self, op: &Op<P, Q, B, R>, handler: F)
    where
        P: PathParams + DeserializeOwned + Send + 'static,
        Q: DeserializeOwned + Send + 'static,
        F: Fn(Call, P, Q) -> Fut + Copy + Send + Sync + 'static,
        Fut: Future<Output = Result<Reply, Problem>> + Send + 'static,
    {
        self.insert(op.spec, move |call| async move {
            if !call.body.is_empty() {
                return Err(no_body());
            }
            let (path, query) = (call.path()?, call.query()?);
            handler(call, path, query).await
        });
    }

    fn insert<Fut>(
        &mut self,
        spec: &'static OpSpec,
        handler: impl Fn(Call) -> Fut + Send + Sync + 'static,
    ) where
        Fut: Future<Output = Result<Reply, Problem>> + Send + 'static,
    {
        let handler: Handler = Box::new(move |call| Box::pin(handler(call)));
        self.0.insert(spec.id, handler);
    }

    pub async fn run(&self, call: Call) -> Result<Reply, Problem> {
        let (api, trail) = (call.api.clone(), call.trail.clone());
        let result = self.answer(call).await;
        if let Err(problem) = &result
            && let Some(record) = trail.refused(problem)
        {
            api.audit(record).await?;
        }
        result
    }

    async fn answer(&self, mut call: Call) -> Result<Reply, Problem> {
        call.check_kind().await?;
        call.check_conditions()?;
        match call.place().await? {
            Place::Here(target) => call.found = target.map(|target| *target),
            Place::Node(node) => return call.pass_on(node).await,
        }
        let id = call.spec.id;
        let handler = (self.0.get(id)).ok_or_else(|| Problem::not_implemented(id))?;
        handler(call).await
    }
}

pub fn no_body() -> Problem {
    Problem::new(ProblemCode::Invalid, "the operation takes no body")
}

pub fn invalid(error: impl std::fmt::Display) -> Problem {
    Problem::new(ProblemCode::Invalid, error.to_string())
}

pub fn parse<B: Payload + DeserializeOwned>(body: &[u8]) -> Result<B, Problem> {
    let parsed = match B::KIND {
        PayloadKind::Empty if !body.is_empty() => return Err(no_body()),
        PayloadKind::Empty => serde_json::from_value(Value::Null),
        _ => serde_json::from_slice(body),
    };
    parsed.map_err(invalid)
}

#[cfg(test)]
mod tests {
    use berth_api::OPS;

    use crate::api::handlers;

    #[test]
    fn every_operation_but_streams_has_a_handler_and_nothing_else_has() {
        let routes = handlers();
        let mut known: std::collections::BTreeSet<_> = OPS.iter().map(|spec| spec.id).collect();
        for stream in ["event.watch", "vm.connect", "vm.console", "vm.exec"] {
            known.remove(stream);
        }
        assert!(routes.0.keys().copied().eq(known));
    }
}
