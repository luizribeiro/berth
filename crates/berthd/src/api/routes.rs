use std::{collections::BTreeMap, pin::Pin};

use berth_api::{Op, PathParams, Payload, PayloadKind, Problem, ProblemCode};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::{Reply, call::Call, success};

type Handler =
    Box<dyn Fn(Call) -> Pin<Box<dyn Future<Output = Result<Reply, Problem>> + Send>> + Send + Sync>;

/// What answers each operation. One without a handler is authorized and then not implemented.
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
        let handler: Handler = Box::new(move |call| {
            Box::pin(async move {
                let spec = call.spec;
                let (path, query) = (call.path()?, call.query()?);
                let body = match B::KIND {
                    PayloadKind::Empty if !call.body.is_empty() => {
                        let detail = "the operation takes no body";
                        return Err(Problem::new(ProblemCode::Invalid, detail));
                    }
                    PayloadKind::Empty => serde_json::from_value(Value::Null),
                    _ => serde_json::from_slice(&call.body),
                };
                let body = body.map_err(invalid)?;
                let reply = handler(call, path, query, body).await?;
                let reply = serde_json::to_value(reply)
                    .map_err(|error| Problem::new(ProblemCode::Internal, error.to_string()))?;
                Ok(success(spec, &reply))
            })
        });
        self.0.insert(op.spec.id, handler);
    }

    pub async fn run(&self, call: Call) -> Result<Reply, Problem> {
        let id = call.spec.id;
        if let Some(handler) = self.0.get(id) {
            return handler(call).await;
        }
        let target = call.target().await?;
        call.permit(target, None).await?;
        Err(Problem::not_implemented(id))
    }
}

pub fn invalid(error: impl std::fmt::Display) -> Problem {
    Problem::new(ProblemCode::Invalid, error.to_string())
}
