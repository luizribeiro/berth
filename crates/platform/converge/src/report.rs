use std::fmt;

use roost_api::Problem;
use roost_client::ClientError;
use roost_types::{Labels, Name};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Outcome {
    Unchanged,
    Created,
    /// The fields that were different, as paths without their values, which may be secret.
    Updated {
        fields: Vec<String>,
    },
    /// Stored, but the VM keeps its old shape until it restarts.
    RestartRequired {
        fields: Vec<String>,
    },
    Restarted {
        fields: Vec<String>,
    },
    Deleted,
    /// No longer managed, and otherwise as it was.
    Released,
    /// No longer declared, but something still uses it, or it has data and its entry did not say
    /// that it may go. The next run looks again.
    Kept(Problem),
    Failed(Problem),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectReport {
    /// The path of its entry in the manifest, such as `vms.web`.
    pub entry: String,
    pub project: Option<Name>,
    pub outcome: Outcome,
}

/// One line per object, in the order they were applied.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    /// Nothing was changed. The outcomes are what a real run would do.
    pub dry_run: bool,
    pub objects: Vec<ObjectReport>,
}

impl Report {
    pub fn failed(&self) -> bool {
        let mut outcomes = self.objects.iter().map(|object| &object.outcome);
        outcomes.any(|outcome| matches!(outcome, Outcome::Failed(_)))
    }

    /// Whether anything was different from the manifest.
    pub fn changed(&self) -> bool {
        let same = |outcome: &Outcome| matches!(outcome, Outcome::Unchanged | Outcome::Kept(_));
        !self.objects.iter().all(|object| same(&object.outcome))
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let with = |f: &mut fmt::Formatter<'_>, what, fields: &[String]| {
            write!(f, "{what} ({})", fields.join(", "))
        };
        let because = |f: &mut fmt::Formatter<'_>, what, problem: &Problem| {
            write!(f, "{what}: {problem}")?;
            (problem.hint.iter()).try_for_each(|hint| write!(f, "; {hint}"))
        };
        match self {
            Self::Unchanged => f.write_str("unchanged"),
            Self::Created => f.write_str("created"),
            Self::Updated { fields } => with(f, "updated", fields),
            Self::RestartRequired { fields } => with(f, "updated, needs a restart", fields),
            Self::Restarted { fields } => with(f, "updated and restarted", fields),
            Self::Deleted => f.write_str("deleted"),
            Self::Released => f.write_str("released"),
            Self::Kept(problem) => because(f, "kept", problem),
            Self::Failed(problem) => because(f, "failed", problem),
        }
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for object in &self.objects {
            writeln!(f, "{}: {}", object.entry, object.outcome)?;
        }
        Ok(())
    }
}

/// What went wrong with one object. The others may still work, so nothing here ends the run.
pub(crate) fn problem(error: ClientError) -> Problem {
    use roost_api::ProblemCode::{Internal, OutcomeUnknown, Timeout, Unavailable, Unreachable};

    let code = match error {
        ClientError::Api(problem) => return *problem,
        ClientError::UnknownOutcome | ClientError::MaybeCreated { .. } => OutcomeUnknown,
        ClientError::Timeout => Timeout,
        ClientError::Dial(_) | ClientError::UnknownNode(_) => Unreachable,
        ClientError::Lost(_) | ClientError::Reply(_) => Unavailable,
        _ => Internal,
    };
    Problem::new(code, error.to_string())
}

/// What a caller can declare about an object, for comparison.
pub(crate) fn document(labels: &Labels, spec: &impl Serialize) -> Value {
    json!({ "labels": labels, "spec": spec })
}

/// The paths at which two documents differ.
pub(crate) fn differences(before: &Value, after: &Value) -> Vec<String> {
    fn walk(path: &str, before: &Value, after: &Value, found: &mut Vec<String>) {
        let (Value::Object(old), Value::Object(new)) = (before, after) else {
            if before != after {
                found.push(path.to_owned());
            }
            return;
        };
        let names = old
            .keys()
            .chain(new.keys().filter(|name| !old.contains_key(*name)));
        for name in names {
            let get = |fields: &serde_json::Map<_, _>| fields.get(name).cloned();
            let at = if path.is_empty() {
                name.clone()
            } else {
                format!("{path}.{name}")
            };
            let (old, new) = (get(old).unwrap_or_default(), get(new).unwrap_or_default());
            walk(&at, &old, &new, found);
        }
    }
    let mut found = Vec::new();
    walk("", before, after, &mut found);
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use roost_api::ProblemCode;

    use super::*;

    #[test]
    fn differences_are_paths_and_never_values() {
        let before = json!({ "spec": { "a": 1, "b": { "c": [1] }, "gone": 1 }, "labels": {} });
        let after = json!({ "spec": { "a": 2, "b": { "c": [1, 2] } }, "labels": { "x": "y" } });
        assert_eq!(
            differences(&before, &after),
            ["labels.x", "spec.a", "spec.b.c", "spec.gone"]
        );
        assert!(differences(&before, &before).is_empty());
    }

    #[test]
    fn a_report_has_one_line_per_object() {
        let object = |entry: &str, outcome| ObjectReport {
            entry: entry.into(),
            project: None,
            outcome,
        };
        let mut report = Report {
            dry_run: false,
            objects: vec![object("vms.web", Outcome::Unchanged)],
        };
        assert!(!report.changed() && !report.failed());
        let fields = vec!["spec.cpu.vcpus".to_owned()];
        report
            .objects
            .push(object("vms.db", Outcome::RestartRequired { fields }));
        let problem = Problem::new(ProblemCode::HostUnreachable, "attic is down");
        let problem = problem.with_hint("start it");
        report
            .objects
            .push(object("vms.ci", Outcome::Failed(problem)));
        assert!(report.changed() && report.failed());
        assert_eq!(
            report.to_string(),
            "vms.web: unchanged\n\
             vms.db: updated, needs a restart (spec.cpu.vcpus)\n\
             vms.ci: failed: The node that runs the VM could not be reached: attic is down; start it\n"
        );
    }
}
