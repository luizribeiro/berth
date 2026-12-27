//! Updates of the system that the appliance runs.

use std::{path::Path, time::Duration};

use anyhow::{Context as _, bail};
use roost_api::{
    ImagePath, ImportQuery, ListQuery, NoBody, NoPath, NoQuery, Node, NodePath, OsStatus,
    ProjectQuery, SystemAction, SystemChange, ops,
};
use roost_auth::{NodeRef, Signed};
use roost_client::{Client, ClientError, Upload};
use roost_fleet_core::{SystemBuild, SystemRelease};
use roost_types::{ImageFormat, MAX_SHUTDOWN_SECONDS, Name, Sha256};
use tokio::time::{Instant, sleep};

use crate::{
    app::App,
    exit::{not_found, usage},
    fleet::survey,
    keys::AuthorityOption,
    object::optional,
    output::{self, Progress},
    parse,
};

const POLL: Duration = Duration::from_secs(2);

/// What a restart can take longer than other things: VMs shut down for as long as the node lets them,
/// and a new system has two attempts of ten minutes to get well.
const RESTART: Duration = Duration::from_secs(MAX_SHUTDOWN_SECONDS as u64 + 2 * 10 * 60);

/// What the build puts next to each other.
const DESCRIPTION: &str = "system.json";
const CONTENT: &str = "system.raw";

pub async fn update(
    app: &App,
    node: NodeRef,
    directory: &Path,
    older: bool,
    authority: &AuthorityOption,
    wait: bool,
) -> anyhow::Result<()> {
    let build: SystemBuild = parse::json_file(&directory.join(DESCRIPTION), 64 << 10)?;
    build.check()?;
    let client = app.client().await?;
    let before = find(&client, &node).await?;
    let system = system_of(&before)?;
    if before.status.arch != build.arch {
        let (arch, own) = (build.arch, before.status.arch);
        return Err(usage(format!(
            "the system is for {arch}, and {node} is {own}"
        )));
    }
    let survey = survey(&client).await?;
    let key = authority.load(&app.contexts, survey.chain.roster())?;

    let version = build.version.clone();
    let mut progress = Progress::new();
    let (image, sha256) = provide(&client, &build, &directory.join(CONTENT), &mut progress).await?;
    let release = SystemRelease {
        build,
        older_on: older.then_some(before.status.id),
        signed_at: parse::now(),
    };
    let action = SystemAction::Update {
        image,
        sha256,
        release: Signed::sign(&release, &key)?.to_token(),
    };
    change(&client, &node, action).await?;
    if !wait {
        drop(progress);
        return report(app, &before, &format!("{node} installs {version}"));
    }
    progress.show(&format!("{node} installs {version} and starts it…"));
    let after = settled(app, &client, &node, system).await?;
    drop(progress);
    report(app, &after, &format!("{node} runs {version}"))
}

pub async fn rollback(app: &App, node: NodeRef, wait: bool) -> anyhow::Result<()> {
    let client = app.client().await?;
    let before = find(&client, &node).await?;
    let system = system_of(&before)?;
    let version = system.other_version.clone().unwrap_or_default();
    change(&client, &node, SystemAction::Rollback {}).await?;
    if !wait {
        return report(app, &before, &format!("{node} starts {version}"));
    }
    let mut progress = Progress::new();
    progress.show(&format!("{node} starts {version}…"));
    let after = settled(app, &client, &node, system).await?;
    drop(progress);
    report(app, &after, &format!("{node} runs {version}"))
}

fn report(app: &App, node: &Node, text: &str) -> anyhow::Result<()> {
    if app.is_json() {
        output::json(node)
    } else {
        output::line(text)
    }
}

async fn change(client: &Client, node: &NodeRef, action: SystemAction) -> anyhow::Result<()> {
    let path = NodePath { node: node.clone() };
    client
        .call(&ops::NODE_SYSTEM, path, NoQuery {}, action)
        .await?;
    Ok(())
}

/// From the list, because there every node speaks for itself.
async fn find(client: &Client, node: &NodeRef) -> anyhow::Result<Node> {
    let list = client.call(&ops::NODE_LIST, NoPath {}, ListQuery::default(), NoBody);
    let is_it = |found: &Node| match node {
        NodeRef::Id(id) => found.status.id == *id,
        NodeRef::Name(name) => found.metadata.name == *name,
    };
    let found = list.await?.items.into_iter().find(is_it);
    found.ok_or_else(|| not_found(format!("there is no node {node}")))
}

fn system_of(node: &Node) -> anyhow::Result<&OsStatus> {
    let name = &node.metadata.name;
    (node.status.os.as_ref()).with_context(|| match node.status.online {
        true => format!("{name} does not run the system of Roost's appliance"),
        false => format!("{name} does not answer"),
    })
}

/// Uploads the content, unless a node has it from an update of another one.
async fn provide(
    client: &Client,
    build: &SystemBuild,
    file: &Path,
    progress: &mut Progress,
) -> anyhow::Result<(Name, Sha256)> {
    let reading = || format!("reading {}", file.display());
    let source = tokio::fs::File::open(file).await.with_context(reading)?;
    progress.show("computing the digest…");
    let upload = Upload::new(source).await.with_context(reading)?;
    let sha256 = upload.sha256();
    let digits: String = build.root_hash.to_string().chars().take(12).collect();
    let image: Name = format!("roost-appliance-{digits}").parse()?;
    let path = ImagePath {
        image: image.clone(),
    };
    let known = client.call(
        &ops::IMAGE_GET,
        path.clone(),
        ProjectQuery::default(),
        NoBody,
    );
    let known = optional(known.await)?;
    if known.is_none_or(|known| known.spec.sha256 != sha256) {
        progress.show(&format!("uploading {}…", output::bytes(upload.len())));
        let query = ImportQuery {
            sha256: Some(sha256),
            format: Some(ImageFormat::Raw),
            arch: Some(build.arch),
            storage: None,
            adopt: false,
            force: false,
        };
        client
            .upload(&ops::IMAGE_IMPORT, path, query, upload)
            .await?;
    }
    Ok((image, sha256))
}

#[derive(Debug, PartialEq, Eq)]
enum Progressed {
    Open,
    Done,
    Failed(String),
}

fn compare(before: &OsStatus, now: &OsStatus) -> Progressed {
    match &now.last_change {
        last if *last == before.last_change => Progressed::Open,
        Some(SystemChange {
            succeeded: Some(true),
            ..
        }) if now.boot_id != before.boot_id => Progressed::Done,
        Some(SystemChange {
            succeeded: Some(false),
            message,
            ..
        }) => Progressed::Failed(message.clone()),
        _ => Progressed::Open,
    }
}

async fn settled(
    app: &App,
    client: &Client,
    node: &NodeRef,
    before: &OsStatus,
) -> anyhow::Result<Node> {
    let deadline = Instant::now() + app.patience(RESTART);
    loop {
        sleep(POLL).await;
        // While it restarts it does not answer, and then nobody else may answer either.
        if let Ok(after) = find(client, node).await
            && let Some(now) = &after.status.os
        {
            match compare(before, now) {
                Progressed::Open => {}
                Progressed::Done => return Ok(after),
                Progressed::Failed(why) => bail!("{node}: {why}"),
            }
        }
        if Instant::now() >= deadline {
            let waiting =
                "it goes on; `roost node list --output json` says under `os` how it ended";
            return Err(anyhow::Error::from(ClientError::Timeout).context(waiting));
        }
    }
}

#[cfg(test)]
mod tests {
    use roost_api::Verity;
    use roost_types::UnixMillis;

    use super::*;

    fn status(boot_id: &str, last: Option<(u64, Option<bool>)>) -> OsStatus {
        OsStatus {
            image_version: "0.1.0".into(),
            boot_id: boot_id.into(),
            verity: Verity::Ok,
            root_read_only: true,
            trial: false,
            other_version: None,
            last_change: last.map(|(at, succeeded)| SystemChange {
                at: UnixMillis(at),
                succeeded,
                message: "why".into(),
            }),
        }
    }

    #[test]
    fn an_update_has_ended_when_the_node_says_something_new() {
        let failed = || Progressed::Failed("why".into());
        let before = status("a", Some((1, Some(false))));
        let after = |boot, at, succeeded| compare(&before, &status(boot, Some((at, succeeded))));
        assert_eq!(compare(&before, &before), Progressed::Open);
        assert_eq!(after("a", 2, None), Progressed::Open);
        assert_eq!(after("b", 2, None), Progressed::Open);
        assert_eq!(after("a", 2, Some(false)), failed());
        assert_eq!(after("b", 3, Some(false)), failed());
        assert_eq!(after("b", 3, Some(true)), Progressed::Done);
        assert_eq!(
            compare(&status("a", None), &status("a", None)),
            Progressed::Open
        );
    }
}
