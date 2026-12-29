//! What is the same for every kind of object: list, show, change and delete.

use std::{marker::PhantomData, path::PathBuf};

use roost_api::{
    Applied, Collection, DeleteQuery, List, ListQuery, MAX_JSON_BODY, NoBody, NoPath, NoQuery,
    PathParams, Payload, ProblemCode, ProjectQuery, PutQuery, PutRequest, Resource,
};
use roost_client::{Client, ClientError};
use roost_types::{LabelKey, Labels, Name};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use similar::TextDiff;

use crate::{
    app::App,
    output::{self, Row},
    parse::{self, LabelOptions},
};

pub struct Kind<R> {
    pub name: &'static str,
    resource: PhantomData<R>,
}

impl<R: Collection> Kind<R> {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            resource: PhantomData,
        }
    }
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

#[derive(Clone, Debug, Default, clap::Args)]
#[command(next_help_heading = "Options for every change")]
pub struct WriteOptions {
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
}

impl WriteOptions {
    pub fn query(&self, project: Option<Name>) -> PutQuery {
        PutQuery {
            project,
            dry_run: self.dry_run,
            force: self.force,
            adopt: self.adopt,
            release: false,
        }
    }
}

#[derive(Clone, Debug, Default, clap::Args)]
#[command(next_help_heading = "Options for every change")]
pub struct Write {
    #[command(flatten)]
    pub options: WriteOptions,
    /// Remove a label.
    #[arg(long, value_name = "KEY")]
    pub unlabel: Vec<LabelKey>,
}

impl Write {
    /// Whether these options alone change something.
    pub fn is_change(&self) -> bool {
        self.options.adopt || !self.options.labels.label.is_empty() || !self.unlabel.is_empty()
    }

    /// The labels of an object after the change.
    pub fn relabel<S, T>(&self, current: Option<&Resource<S, T>>) -> Labels {
        let mut labels = current
            .map(|current| current.metadata.labels.clone())
            .unwrap_or_default();
        labels.0.extend(self.options.labels.label.iter().cloned());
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

impl<P, G, S, T, B> Kind<Resource<S, T>>
where
    P: PathParams,
    G: GetQuery,
    B: From<PutRequest<S>>,
    S: Serialize,
    T: Serialize,
    Resource<S, T>:
        Collection<Spec = S, Path = P, Query = G, Body = B> + Payload + DeserializeOwned,
{
    pub async fn list(&self, app: &App, query: ListQuery) -> anyhow::Result<()>
    where
        Resource<S, T>: Row,
        List<Resource<S, T>>: Payload + DeserializeOwned,
    {
        let client = app.client().await?;
        let list = client
            .call(&Resource::<S, T>::LIST, NoPath {}, query, NoBody)
            .await?;
        output::list(&list, app.format())
    }

    pub async fn get(
        &self,
        client: &Client,
        path: P,
        project: Option<Name>,
    ) -> Result<Resource<S, T>, ClientError> {
        client
            .call(&Resource::<S, T>::GET, path, G::within(project), NoBody)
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
        client
            .call(&Resource::<S, T>::DELETE, path, query, NoBody)
            .await?;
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
        B: Payload + Serialize,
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
        B: Payload + Serialize,
        Applied<Resource<S, T>>: Payload + DeserializeOwned,
        E: FnOnce(Option<S>) -> anyhow::Result<S>,
    {
        let client = app.client().await?;
        let current = optional(self.get(&client, path.clone(), project.clone()).await)?;
        let before = current.as_ref().map(|current| &current.spec);
        let spec = edit(before.cloned())?;
        explain(&client, before, &spec).await;
        let which = identity(&path);
        let body = B::from(PutRequest {
            labels: write.relabel(current.as_ref()),
            spec,
        });
        let options = &write.options;
        let applied = self.store(&client, path, project, options, current.as_ref(), body);
        let applied = applied.await?;
        report(app, self.name, &which, current.as_ref(), &applied, options)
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
    pub async fn create(
        &self,
        app: &App,
        path: P,
        write: &WriteOptions,
        body: B,
    ) -> anyhow::Result<()>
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
        write: &WriteOptions,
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
            .call(&Resource::<S, T>::PUT, path, write.query(project), body)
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
    write: &WriteOptions,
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
            options: WriteOptions {
                labels: LabelOptions {
                    label: vec![("a".parse().unwrap(), "2".parse().unwrap())],
                },
                ..WriteOptions::default()
            },
            unlabel: vec!["b".parse().unwrap()],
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
