//! What is the same for every kind of object: list, show, change and delete.

use std::path::PathBuf;

use berth_api::{Applied, MAX_JSON_BODY, PutQuery, Resource};
use berth_types::{LabelKey, Labels, Name};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use similar::TextDiff;

use crate::{
    app::App,
    output,
    parse::{self, LabelOptions},
};

#[derive(Clone, Debug, Default, clap::Args)]
#[command(next_help_heading = "Options for every change")]
pub struct Write {
    /// Show what would change, and change nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Change it even if something else manages it, such as a Nix configuration.
    #[arg(long)]
    pub force: bool,
    /// Take it over if nothing manages it.
    #[arg(long, conflicts_with = "force")]
    pub adopt: bool,
    #[command(flatten)]
    pub labels: LabelOptions,
    /// Remove a label.
    #[arg(long, value_name = "KEY")]
    pub unlabel: Vec<LabelKey>,
}

impl Write {
    pub fn query(&self, project: Option<Name>) -> PutQuery {
        PutQuery {
            project,
            dry_run: self.dry_run,
            force: self.force,
            adopt: self.adopt,
            release: false,
        }
    }

    /// The labels of an object after the change.
    pub fn relabel<S, T>(&self, current: Option<&Resource<S, T>>) -> Labels {
        let mut labels = current
            .map(|current| current.metadata.labels.clone())
            .unwrap_or_default();
        labels.0.extend(self.labels.label.iter().cloned());
        labels.0.retain(|key, _| !self.unlabel.contains(key));
        labels
    }
}

/// Where a spec comes from when it is not made of options.
#[derive(Clone, Debug, Default, clap::Args)]
pub struct SpecFile {
    /// Take the whole spec from a JSON file, or from standard input for `-`. Other options win
    /// over it.
    #[arg(long, short)]
    pub file: Option<PathBuf>,
}

impl SpecFile {
    pub fn read<S: DeserializeOwned>(&self) -> anyhow::Result<Option<S>> {
        let path = self.file.as_ref();
        path.map(|path| parse::json_file(path, MAX_JSON_BODY as u64))
            .transpose()
    }
}

pub fn report<S: Serialize, T: Serialize>(
    app: &App,
    kind: &str,
    which: &str,
    before: Option<&Resource<S, T>>,
    applied: &Applied<Resource<S, T>>,
    write: &Write,
) -> anyhow::Result<()> {
    if app.is_json() {
        return output::json(applied);
    }
    let done = match (applied.changed, before.is_some()) {
        (false, _) => return output::line(format!("{kind} {which} is unchanged")),
        (true, true) => "change",
        (true, false) => "create",
    };
    if !write.dry_run {
        return output::line(format!("{done}d {kind} {which}"));
    }
    output::line(format!("would {done} {kind} {which}"))?;
    let before = before.map(written_part).transpose()?;
    let diff = difference(
        &before.unwrap_or(Value::Null),
        &written_part(&applied.object)?,
    )?;
    output::raw(output::clean(&diff).as_bytes())
}

/// The part of an object that a change writes.
fn written_part<S: Serialize, T>(object: &Resource<S, T>) -> anyhow::Result<Value> {
    let metadata = &object.metadata;
    Ok(json!({
        "labels": serde_json::to_value(&metadata.labels)?,
        "managedBy": metadata.managed_by,
        "spec": serde_json::to_value(&object.spec)?,
    }))
}

fn difference(before: &Value, after: &Value) -> anyhow::Result<String> {
    let text = |value: &Value| match value {
        Value::Null => Ok(String::new()),
        value => serde_json::to_string_pretty(value).map(|text| text + "\n"),
    };
    let (before, after) = (text(before)?, text(after)?);
    let diff = TextDiff::from_lines(&before, &after);
    Ok(diff.unified_diff().context_radius(2).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_added_and_removed() {
        let write = Write {
            labels: LabelOptions {
                label: vec![("a".parse().unwrap(), "2".parse().unwrap())],
            },
            unlabel: vec!["b".parse().unwrap()],
            ..Write::default()
        };
        let current: Resource<Value, Value> = serde_json::from_value(json!({
            "kind": "group",
            "metadata": {
                "id": "ops", "name": "ops", "project": null, "generation": 1,
                "labels": { "a": "1", "b": "1", "c": "1" }, "resourceVersion": "1",
                "managedBy": null, "createdAt": 0, "owner": null,
            },
            "spec": {},
            "status": {},
        }))
        .unwrap();
        assert_eq!(output::pairs(&write.relabel(Some(&current)).0), "a=2, c=1");
        let new = write.relabel::<Value, Value>(None);
        assert_eq!(output::pairs(&new.0), "a=2");
    }

    #[test]
    fn a_difference_shows_only_what_changes() {
        let before = json!({ "a": 1, "b": 1, "c": 1, "d": 1, "e": 1 });
        let after = json!({ "a": 1, "b": 1, "c": 1, "d": 1, "e": 2 });
        let diff = difference(&before, &after).unwrap();
        assert!(diff.contains("-  \"e\": 1\n+  \"e\": 2\n"), "{diff}");
        assert!(!diff.contains("\"a\""), "{diff}");
        let new = difference(&Value::Null, &after).unwrap();
        assert!(!new.contains("\n-"), "{new}");
    }
}
