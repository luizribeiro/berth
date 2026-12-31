use std::{collections::BTreeMap, pin::Pin};

use roost_api::{
    Op, OpSpec, PathParams, Payload, PayloadKind, Problem, ProblemCode, PutQuery, Validate,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::{Reply, call::Call, reply::success, resolve::Place};

type Answer = Pin<Box<dyn Future<Output = Result<Reply, Problem>> + Send>>;
type Handler = Box<dyn Fn(Call) -> Answer + Send + Sync>;

/// What answers each operation.
#[derive(Default)]
pub struct Routes(BTreeMap<&'static str, Handler>);

const fn is_raw(payload: PayloadKind) -> bool {
    match payload {
        PayloadKind::Empty | PayloadKind::Json => false,
        PayloadKind::Bytes | PayloadKind::Ndjson | PayloadKind::Upgrade => true,
    }
}

/// A body that can be wrong. Only [`Self::checked`] gives it to a handler.
pub struct Unchecked<B>(B);

impl<B: Validate> Unchecked<B> {
    pub fn checked(self) -> Result<B, Problem> {
        self.0.validate().map_err(Problem::unprocessable)?;
        Ok(self.0)
    }
}

impl Routes {
    /// The types of the path, the query, the body and the reply are those of the operation. The body is
    /// checked before the handler gets it, so none can forget that.
    pub fn add<P, Q, B, R, F, Fut>(&mut self, op: &Op<P, Q, B, R>, handler: F)
    where
        P: PathParams + DeserializeOwned + Send + 'static,
        Q: DeserializeOwned + Send + 'static,
        B: Payload + DeserializeOwned + Validate + Send + 'static,
        R: Payload + Serialize + Send + 'static,
        F: Fn(Call, P, Q, B) -> Fut + Copy + Send + Sync + 'static,
        Fut: Future<Output = Result<R, Problem>> + Send + 'static,
    {
        self.add_late(op, move |call, path, query, body| async move {
            handler(call, path, query, body.checked()?).await
        });
    }

    /// For a write that can release the object. That keeps the object as it is, so it does not matter
    /// what is wrong with the body. Images, volumes, storage pools, relays, nodes and their settings use
    /// [`Self::add`] and refuse a wrong body all the same. To accept it there would change the API.
    pub fn add_releasable<P, B, R, F, Fut>(&mut self, op: &Op<P, PutQuery, B, R>, handler: F)
    where
        P: PathParams + DeserializeOwned + Send + 'static,
        B: Payload + DeserializeOwned + Validate + Send + 'static,
        R: Payload + Serialize + Send + 'static,
        F: Fn(Call, P, PutQuery, B) -> Fut + Copy + Send + Sync + 'static,
        Fut: Future<Output = Result<R, Problem>> + Send + 'static,
    {
        self.add_late(op, move |call, path, query: PutQuery, body| async move {
            let body = match query.release {
                true => body.0,
                false => body.checked()?,
            };
            handler(call, path, query, body).await
        });
    }

    /// For a handler that says what is wrong with the body only to somebody who may do this to the
    /// object that it found.
    pub fn add_late<P, Q, B, R, F, Fut>(&mut self, op: &Op<P, Q, B, R>, handler: F)
    where
        P: PathParams + DeserializeOwned + Send + 'static,
        Q: DeserializeOwned + Send + 'static,
        B: Payload + DeserializeOwned + Send + 'static,
        R: Payload + Serialize + Send + 'static,
        F: Fn(Call, P, Q, Unchecked<B>) -> Fut + Copy + Send + Sync + 'static,
        Fut: Future<Output = Result<R, Problem>> + Send + 'static,
    {
        const { assert!(!is_raw(B::KIND) && !is_raw(R::KIND), "use add_raw") };
        let spec = op.spec;
        self.insert(spec, move |call| async move {
            let (path, query, body) = (call.path()?, call.query()?, parse(&call.body)?);
            let reply = handler(call, path, query, Unchecked(body)).await?;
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
        B: Payload,
        R: Payload,
        F: Fn(Call, P, Q) -> Fut + Copy + Send + Sync + 'static,
        Fut: Future<Output = Result<Reply, Problem>> + Send + 'static,
    {
        const { assert!(is_raw(B::KIND) || is_raw(R::KIND), "use add") };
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
        let earlier = self.0.insert(spec.id, handler);
        assert!(earlier.is_none(), "{spec:?} has two handlers");
    }

    pub async fn run(&self, call: Call) -> Result<Reply, Problem> {
        let (api, trail) = (call.api.clone(), call.trail.clone());
        let (guest, in_use) = (call.under_a_grant()?, call.in_use.clone());
        let result = self.answer(call).await;
        if let Some(vm) = guest
            && !is_refusal(&result)
        {
            let vms = api.deps.late.vms()?;
            in_use.get_or_init(|| vms.guest_asks(vm));
        }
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
        call.apply_manifest().await?;
        match call.place().await? {
            Place::Here(target) => call.found = target.map(|target| *target),
            Place::Node(node) => return call.pass_on(node).await,
        }
        let id = call.spec.id;
        let handler = (self.0.get(id))
            .ok_or_else(|| Problem::new(ProblemCode::Internal, format!("nothing answers {id}")))?;
        handler(call).await
    }
}

/// Whether the caller gets nothing, now or if it asks for the same again. A guest that goes on asking
/// does no work, and would keep its VM up for ever.
fn is_refusal(answer: &Result<Reply, Problem>) -> bool {
    let (status, code) = match answer {
        // What another node says is passed back as it is.
        Ok(reply) => (reply.status().as_u16(), reply.extensions().get()),
        Err(problem) => (problem.status, Some(&problem.code)),
    };
    match code {
        // VMs that wait for the room of each other would keep it from each other for ever.
        Some(ProblemCode::NoCapacity | ProblemCode::NotImplemented) => true,
        // Another operation ends, and the guest of a VM that has just started will do what it cannot
        // do yet. Whoever waits for that is at work.
        Some(
            ProblemCode::Locked
            | ProblemCode::PreconditionFailed
            | ProblemCode::GuestNotFound
            | ProblemCode::GuestNotAllowed
            | ProblemCode::GuestRefused,
        ) => false,
        _ => (400..500).contains(&status),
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
    use std::collections::BTreeSet;

    use roost_api::{NoBody, NoPath, NoQuery, OPS, OpSpec, Problem, Version, ops};

    use super::{Call, Routes};
    use crate::api::handlers;

    /// Operations without a handler, and handlers without an operation.
    fn unmatched(ops: &[&OpSpec], routes: &Routes) -> Vec<&'static str> {
        let known: BTreeSet<_> = ops.iter().map(|spec| spec.id).collect();
        let answered = routes.0.keys().copied().collect();
        known.symmetric_difference(&answered).copied().collect()
    }

    #[test]
    fn every_operation_has_a_handler_and_nothing_else_has() {
        let mut routes = handlers();
        assert_eq!(unmatched(&OPS, &routes), [""; 0]);
        assert_eq!(unmatched(&OPS[1..], &routes), [OPS[0].id]);
        routes.0.remove(ops::VERSION_GET.spec.id);
        assert_eq!(unmatched(&OPS, &routes), ["version.get"]);
    }

    async fn version(_: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<Version, Problem> {
        Err(Problem::not_implemented("telling the version"))
    }

    #[test]
    #[should_panic(expected = "has two handlers")]
    fn an_operation_has_one_handler() {
        let mut routes = Routes::default();
        routes.add(&ops::VERSION_GET, version);
        routes.add(&ops::VERSION_GET, version);
    }
}
