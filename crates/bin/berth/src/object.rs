//! What is the same for every kind of object: list, show, change and delete.

use std::path::PathBuf;

use berth_api::{
    Applied, DeleteQuery, List, ListQuery, MAX_JSON_BODY, NoBody, NoPath, NoQuery, Op, PathParams,
    Payload, ProblemCode, ProjectQuery, PutKey, PutQuery, PutRequest, Resource,
};
use berth_client::{Client, ClientError};
use berth_types::{LabelKey, Labels, Name};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use similar::TextDiff;

use crate::{
    app::App,
    output::{self, Row},
    parse::{self, LabelOptions},
};

/// The operations of one kind of object. `P` is its path, `G` the query that shows one, and `B`
/// the body that writes one.
pub struct Kind<P, G, S, T, B> {
    pub name: &'static str,
    pub list: Op<NoPath, ListQuery, NoBody, List<Resource<S, T>>>,
    pub get: Op<P, G, NoBody, Resource<S, T>>,
    pub put: Op<P, PutQuery, B, Applied<Resource<S, T>>>,
    pub delete: Op<P, DeleteQuery, NoBody, NoBody>,
}

/// The query that shows one object. Only some kinds are in a project.
pub trait GetQuery: Serialize {
    fn within(project: Option<Name>) -> Self;
}

impl GetQuery for NoQuery {
    fn within(_: Option<Name>) -> Self {
        Self {}
    }
}

impl GetQuery for ProjectQuery {
    fn within(project: Option<Name>) -> Self {
        Self { project }
    }
}

/// The body that writes an object.
pub trait Body<S> {
    fn of(labels: Labels, spec: S) -> Self;
}

impl<S> Body<S> for PutRequest<S> {
    fn of(labels: Labels, spec: S) -> Self {
        Self { labels, spec }
    }
}

/// For changes that leave the key as it is, which need no approval.
impl<S> Body<S> for PutKey<S> {
    fn of(labels: Labels, spec: S) -> Self {
        Self {
            labels,
            spec,
            binding: None,
        }
    }
}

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

    /// Whether these options alone change something.
    pub fn is_change(&self) -> bool {
        self.adopt || !self.labels.label.is_empty() || !self.unlabel.is_empty()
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
    /// over it. It looks like the `spec` that `-o json` prints of an object.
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

#[derive(Clone, Debug, Default, clap::Args)]
pub struct DeleteOptions {
    /// Check that it can be deleted, and delete nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Delete it even if something else manages it, such as a Nix configuration.
    #[arg(long)]
    pub force: bool,
}

/// `None` when the object does not exist.
pub fn optional<T>(result: Result<T, ClientError>) -> Result<Option<T>, ClientError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) => match error.problem() {
            Some(problem) if problem.code == ProblemCode::NotFound => Ok(None),
            _ => Err(error),
        },
    }
}

impl<P, G, S, T, B> Kind<P, G, S, T, B>
where
    P: PathParams,
    G: GetQuery,
    S: Serialize,
    T: Serialize,
    Resource<S, T>: Payload + DeserializeOwned,
{
    pub async fn list(&self, app: &App, query: ListQuery) -> anyhow::Result<()>
    where
        Resource<S, T>: Row,
        List<Resource<S, T>>: Payload + DeserializeOwned,
    {
        let client = app.client().await?;
        let list = client.call(&self.list, NoPath {}, query, NoBody).await?;
        output::list(&list, app.format())
    }

    pub async fn get(
        &self,
        client: &Client,
        path: P,
        project: Option<Name>,
    ) -> Result<Resource<S, T>, ClientError> {
        client
            .call(&self.get, path, G::within(project), NoBody)
            .await
    }

    pub async fn show(&self, app: &App, path: P, project: Option<Name>) -> anyhow::Result<()> {
        let client = app.client().await?;
        output::object(&self.get(&client, path, project).await?, app.format())
    }

    pub async fn delete(
        &self,
        app: &App,
        path: P,
        project: Option<Name>,
        options: &DeleteOptions,
    ) -> anyhow::Result<()> {
        let which = identity(&path);
        let query = DeleteQuery {
            project,
            dry_run: options.dry_run,
            force: options.force,
        };
        let client = app.client().await?;
        client.call(&self.delete, path, query, NoBody).await?;
        deleted(app, self.name, &which, options.dry_run)
    }

    /// Reads the object, lets `edit` change it, and writes it back unless somebody else wrote it
    /// in the meantime. `edit` gets `None` when there is no such object yet. The API cannot say
    /// "only if there is none", so an object that appears just then is replaced.
    pub async fn change<E>(
        &self,
        app: &App,
        path: P,
        project: Option<Name>,
        write: &Write,
        edit: E,
    ) -> anyhow::Result<()>
    where
        P: Clone,
        S: Clone,
        B: Body<S> + Payload + Serialize,
        Applied<Resource<S, T>>: Payload + DeserializeOwned,
        E: FnOnce(Option<S>) -> anyhow::Result<S>,
    {
        let nothing = async |_: &Client, _: Option<&S>, _: &S| {};
        (self.change_and_explain(app, path, project, write, edit, nothing)).await
    }

    /// Like [`Self::change`]. `explain` gets the spec before and after the change, and can say
    /// something about it before anything is written.
    pub async fn change_and_explain<E>(
        &self,
        app: &App,
        path: P,
        project: Option<Name>,
        write: &Write,
        edit: E,
        explain: impl AsyncFnOnce(&Client, Option<&S>, &S),
    ) -> anyhow::Result<()>
    where
        P: Clone,
        S: Clone,
        B: Body<S> + Payload + Serialize,
        Applied<Resource<S, T>>: Payload + DeserializeOwned,
        E: FnOnce(Option<S>) -> anyhow::Result<S>,
    {
        let client = app.client().await?;
        let current = optional(self.get(&client, path.clone(), project.clone()).await)?;
        let before = current.as_ref().map(|current| &current.spec);
        let spec = edit(before.cloned())?;
        explain(&client, before, &spec).await;
        let (which, body) = (
            identity(&path),
            B::of(write.relabel(current.as_ref()), spec),
        );
        let applied = self.store(&client, path, project, write, current.as_ref(), body);
        let applied = applied.await?;
        report(app, self.name, &which, current.as_ref(), &applied, write)
    }

    /// Refuses to go on if the object exists, because a write would replace all of it.
    pub async fn must_be_new(&self, client: &Client, path: P) -> anyhow::Result<()> {
        let (kind, which) = (self.name, identity(&path));
        if optional(self.get(client, path, None).await)?.is_some() {
            anyhow::bail!("there already is a {kind} {which}; change that one or delete it first");
        }
        Ok(())
    }

    /// Writes an object for which [`Self::must_be_new`] has passed, and says so.
    pub async fn create(&self, app: &App, path: P, write: &Write, body: B) -> anyhow::Result<()>
    where
        B: Payload + Serialize,
        Applied<Resource<S, T>>: Payload + DeserializeOwned,
    {
        let client = app.client().await?;
        let which = identity(&path);
        let applied = self.store(&client, path, None, write, None, body).await?;
        report(app, self.name, &which, None, &applied, write)
    }

    /// Writes an object, and fails if it is not `current` any more.
    pub async fn store(
        &self,
        client: &Client,
        path: P,
        project: Option<Name>,
        write: &Write,
        current: Option<&Resource<S, T>>,
        body: B,
    ) -> Result<Applied<Resource<S, T>>, ClientError>
    where
        B: Payload + Serialize,
        Applied<Resource<S, T>>: Payload + DeserializeOwned,
    {
        let writer = match current {
            Some(current) => client.replacing(&current.metadata)?,
            None => client.clone(),
        };
        writer
            .call(&self.put, path, write.query(project), body)
            .await
    }
}

/// What the path calls the object.
fn identity<P: PathParams>(path: &P) -> String {
    let mut values = path.values();
    values.pop().map(|(_, value)| value).unwrap_or_default()
}

pub fn deleted(app: &App, kind: &str, which: &str, dry_run: bool) -> anyhow::Result<()> {
    if app.is_json() {
        return output::json(&json!({ "kind": kind, "name": which, "deleted": !dry_run }));
    }
    let done = if dry_run { "would delete" } else { "deleted" };
    output::line(format!("{done} {kind} {which}"))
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
