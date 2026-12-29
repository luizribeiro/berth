use std::{
    path::Path,
    sync::{Arc, OnceLock},
    time::Instant,
};

use libtest_mimic::{Completion, Failed, Trial};
use roost_caps::Offer;
use roost_lower::Lower;
use serde_json::{Value, json};

use crate::bench::{Bench, LowerOf};

struct Record {
    name: String,
    kind: &'static str,
    shows: Vec<&'static str>,
    refuses: Vec<&'static str>,
    result: Arc<OnceLock<Outcome>>,
}

struct Outcome {
    status: &'static str,
    reason: Option<String>,
    duration_ms: u128,
}

impl Record {
    fn json(&self, list: bool) -> Value {
        let (status, reason) = match self.result.get() {
            Some(result) => (result.status, result.reason.as_deref()),
            None if list => ("not-run", None),
            // libtest-mimic catches a panic outside our runner.
            None => ("failed", Some("test panicked")),
        };
        json!({
            "name": self.name,
            "kind": self.kind,
            "shows": self.shows,
            "refuses": self.refuses,
            "status": status,
            "reason": reason,
            "duration_ms": self.result.get().map(|r| r.duration_ms),
        })
    }
}

pub struct Report {
    records: Vec<Record>,
    blocked: Option<String>,
}

impl Report {
    pub fn new(offer: Option<&Offer>) -> Self {
        Self {
            records: Vec::new(),
            blocked: offer.and_then(|o| o.blocked.first().cloned()),
        }
    }

    pub fn blocked(&self) -> bool {
        self.blocked.is_some()
    }

    pub fn trial(
        &mut self,
        name: impl Into<String>,
        kind: &'static str,
        shows: impl Into<Vec<&'static str>>,
        refuses: impl Into<Vec<&'static str>>,
        run: impl FnOnce() -> anyhow::Result<Completion> + Send + 'static,
    ) -> Trial {
        let name = name.into();
        let result = Arc::new(OnceLock::new());
        self.records.push(Record {
            name: name.clone(),
            kind,
            shows: shows.into(),
            refuses: refuses.into(),
            result: result.clone(),
        });
        let blocked = self.blocked.clone();
        Trial::ignorable_test(name, move || {
            let start = Instant::now();
            // A host-wide block cannot establish even a capability-specific refusal.
            let outcome = match blocked {
                Some(why) => Ok(Completion::ignored_with(why)),
                None => run().map_err(|error| Failed::from(format!("{error:#}"))),
            };
            let (status, reason) = match &outcome {
                Ok(Completion::Completed) => ("passed", None),
                Ok(Completion::Ignored { reason }) => ("skipped", reason.clone()),
                Err(error) => ("failed", error.message().map(str::to_owned)),
            };
            let _ = result.set(Outcome {
                status,
                reason,
                duration_ms: start.elapsed().as_millis(),
            });
            outcome
        })
        .with_kind(kind)
    }

    pub fn write<B: Bench>(
        &self,
        path: &Path,
        offer: Option<&Offer>,
        list: bool,
    ) -> anyhow::Result<()> {
        let results: Vec<_> = self.records.iter().map(|entry| entry.json(list)).collect();
        let report = json!({
            "backend": LowerOf::<B>::ID,
            "accelerator": LowerOf::<B>::ACCELERATOR,
            "arch": B::ARCH,
            "bench_os": B::HOST_OS,
            "offer": offer,
            "results": results,
        });
        std::fs::write(path, serde_json::to_vec_pretty(&report)?)?;
        Ok(())
    }
}
