use std::{io, time::Duration};

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use roost_api::{
    Applied, ContentQuery, ConvertImage, DeleteQuery, DigestPath, ExportQuery, FieldError, Image,
    ImagePath, ImageSpec, ImportQuery, List, ListQuery, NoBody, NoPath, NoQuery, PoolPath, Problem,
    ProjectQuery, PutQuery, PutRequest, StoragePool, StoragePoolSpec, StoredObject, Volume,
    VolumePath, VolumeSpec, ops,
};
use roost_auth::{Privilege, Target};
use roost_service::{BoxRead, Facts, ImportImage, WriteOptions, any_image};
use roost_spec::{ImageRef, code};
use roost_types::{Name, UniqueName, VolumeRef};
use tokio::time::timeout;
use tokio_util::io::StreamReader;

use super::{
    call::Call,
    reply::{self, Reply},
    routes::{Routes, invalid},
};

/// How long an upload may pause.
const PAUSE: Duration = Duration::from_secs(60);

pub fn add(routes: &mut Routes) {
    routes.add(&ops::IMAGE_LIST, images);
    routes.add(&ops::IMAGE_GET, image);
    routes.add(&ops::IMAGE_PUT, put_image);
    routes.add(&ops::IMAGE_DELETE, delete_image);
    routes.add_raw(&ops::IMAGE_IMPORT, import);
    routes.add(&ops::IMAGE_CONVERT, convert);
    routes.add_raw(&ops::IMAGE_EXPORT, export);
    routes.add_raw(&ops::IMAGE_CONTENT, content);
    routes.add(&ops::VOLUME_LIST, volumes);
    routes.add(&ops::VOLUME_GET, volume);
    routes.add(&ops::VOLUME_PUT, put_volume);
    routes.add(&ops::VOLUME_DELETE, delete_volume);
    routes.add(&ops::STORAGE_LIST, pools);
    routes.add(&ops::STORAGE_GET, pool);
    routes.add(&ops::STORAGE_PUT, put_pool);
    routes.add(&ops::STORAGE_DELETE, delete_pool);
}

impl Call {
    /// Only a conversion has a source. Nobody looks for that or for the pool: whoever is refused does
    /// not learn whether there is one.
    fn stored(
        &self,
        source: Option<&Name>,
        pool: &Name,
    ) -> Result<impl Facts<StoredObject> + use<>, Problem> {
        let nodes = self.deps().late.fleet()?.node_facts();
        let source = source.map(|image| Target::image(image.clone(), self.me()));
        let pool = Target::storage(pool.clone(), self.me(), &nodes);
        Ok(move |object| {
            Ok(match object {
                StoredObject::Source => source.iter().cloned().collect(),
                StoredObject::Pool => vec![pool.clone()],
            })
        })
    }

    async fn with_known_users(&self, mut image: Image) -> Result<Image, Problem> {
        self.show_known_users(std::slice::from_mut(&mut image))
            .await?;
        Ok(image)
    }

    /// Whoever may see an image learns only of those of its VMs that it may see as well.
    async fn show_known_users(&self, images: &mut [Image]) -> Result<(), Problem> {
        if images.iter().all(|image| image.status.used_by.is_empty()) {
            return Ok(());
        }
        let vms = self.deps().late.vms()?.targets().await?;
        for image in images {
            image.status.used_by.retain(|vm| {
                let target = vms.get(vm);
                target.is_some_and(|target| self.has(Privilege::VmRead, target))
            });
        }
        Ok(())
    }
}

async fn images(
    call: Call,
    _: NoPath,
    query: ListQuery,
    _: NoBody,
) -> Result<List<Image>, Problem> {
    call.audit_list().await?;
    let storage = call.deps().late.storage()?;
    let mut items = storage.images(call.principal()?).await?;
    items.retain(|image| call.may(&Target::image(image.metadata.name.clone(), call.me())));
    call.show_known_users(&mut items).await?;
    let is_from = |image: &Image, node| image.status.node == node;
    let unreachable = call.ask_others(query.local, &mut items, is_from).await?;
    Ok(List { items, unreachable })
}

async fn image(call: Call, path: ImagePath, _: ProjectQuery, _: NoBody) -> Result<Image, Problem> {
    let target = call.image(&ImageRef::Name(path.image)).await?;
    let permit = call.permit(&target).await?;
    let image = call.deps().late.storage()?.image(&permit).await?;
    call.with_known_users(image).await
}

async fn put_image(
    call: Call,
    path: ImagePath,
    query: PutQuery,
    image: PutRequest<ImageSpec>,
) -> Result<Applied<Image>, Problem> {
    let target = call.image(&ImageRef::Name(path.image)).await?;
    // Without `..`, so that somebody decides whether a new field names an object.
    let ImageSpec {
        storage,
        url: _,
        sha256: _,
        format: _,
        arch: _,
    } = &image.spec;
    let stored = call.stored(None, storage)?;
    let permit = call.permit_with(&target, &stored).await?;
    let options = call.put_options(&query)?;
    let storage = call.deps().late.storage()?;
    let applied = storage.put_image(&permit, image, options).await?;
    Ok(Applied {
        changed: applied.changed,
        object: call.with_known_users(applied.object).await?,
    })
}

async fn delete_image(
    call: Call,
    path: ImagePath,
    query: DeleteQuery,
    _: NoBody,
) -> Result<NoBody, Problem> {
    let target = call.image(&ImageRef::Name(path.image)).await?;
    let permit = call.permit(&target).await?;
    let options = call.delete_options(query.dry_run, query.force)?;
    let storage = call.deps().late.storage()?;
    storage.delete_image(&permit, options).await?;
    Ok(NoBody)
}

/// Whoever stops sending holds a slot and a file, so it is cut off.
fn reader(body: Incoming) -> BoxRead {
    let chunks = futures_util::stream::unfold(Some(body), |body| async {
        let mut body = body?;
        loop {
            let frame = match timeout(PAUSE, body.frame()).await {
                Err(_) => return Some((Err(io::ErrorKind::TimedOut.into()), None)),
                Ok(None) => return None,
                Ok(Some(Err(error))) => return Some((Err(io::Error::other(error)), None)),
                Ok(Some(Ok(frame))) => frame,
            };
            if let Ok(data) = frame.into_data() {
                return Some((Ok::<Bytes, io::Error>(data), Some(body)));
            }
        }
    });
    Box::pin(StreamReader::new(Box::pin(chunks)))
}

fn missing(parameter: &str) -> Problem {
    Problem::unprocessable(vec![FieldError {
        path: parameter.to_owned(),
        code: code::REQUIRED.to_owned(),
        message: "an upload has to say it in the query".to_owned(),
    }])
}

async fn import(mut call: Call, path: ImagePath, query: ImportQuery) -> Result<Reply, Problem> {
    let target = call.image(&ImageRef::Name(path.image)).await?;
    // Without `..`, so that somebody decides whether a new field names an object.
    let ImportQuery {
        storage,
        sha256,
        format,
        arch,
        adopt,
        force,
    } = query;
    let pool = storage.unwrap_or_else(Name::default_storage);
    let stored = call.stored(None, &pool)?;
    let permit = call.permit_with(&target, &stored).await?;
    let signed = call.caller()?.upload;
    let sha256 = match (signed, sha256) {
        (Some(signed), Some(named)) if signed != named => {
            return Err(invalid("the proof is for other content than the query"));
        }
        (signed, named) => signed.or(named),
    };
    let import = ImportImage {
        sha256: sha256.ok_or_else(|| missing("sha256"))?,
        format: format.ok_or_else(|| missing("format"))?,
        arch,
        storage: pool,
    };
    let options = WriteOptions {
        adopt,
        force,
        ..call.write_options()?
    };
    let body = call.upload.take();
    let body = body.ok_or_else(|| invalid("the request has no content"))?;
    let storage = call.deps().late.storage()?;
    let image = storage.import_image(&permit, import, reader(body), options);
    let image = call.with_known_users(image.await?).await?;
    let image = serde_json::to_value(image)
        .map_err(|error| Problem::new(roost_api::ProblemCode::Internal, error.to_string()))?;
    Ok(reply::success(call.spec, &image))
}

async fn convert(
    call: Call,
    path: ImagePath,
    _: NoQuery,
    request: ConvertImage,
) -> Result<Image, Problem> {
    let destination = call.image(&ImageRef::Name(path.image)).await?;
    // Without `..`, so that somebody decides whether a new field names an object.
    let ConvertImage {
        source,
        storage,
        sha256: _,
        format: _,
    } = &request;
    let stored = call.stored(Some(source), storage)?;
    let permit = call.permit_with(&destination, &stored).await?;
    let storage = call.deps().late.storage()?;
    let image = storage
        .convert_image(&permit, request, call.write_options()?)
        .await?;
    call.with_known_users(image).await
}

async fn export(call: Call, path: ImagePath, query: ExportQuery) -> Result<Reply, Problem> {
    let target = call.image(&ImageRef::Name(path.image.clone())).await?;
    let permit = call.permit(&target).await?;
    let storage = call.deps().late.storage()?;
    reply::image(
        storage
            .open_content(&permit, &query.sha256, Some(&path.image))
            .await?,
    )
}

async fn content(call: Call, path: DigestPath, query: ContentQuery) -> Result<Reply, Problem> {
    let target = match &query.image {
        Some(name) => Target::image(name.clone(), call.me()),
        None => any_image(call.me()),
    };
    let note = path.sha256.to_string();
    let permit = call.permit_noting(&target, &note).await?;
    let storage = call.deps().late.storage()?;
    let name = query.image.as_ref();
    reply::image(storage.open_content(&permit, &path.sha256, name).await?)
}

async fn volumes(
    call: Call,
    _: NoPath,
    query: ListQuery,
    _: NoBody,
) -> Result<List<Volume>, Problem> {
    call.audit_list().await?;
    let storage = call.deps().late.storage()?;
    let mut items = storage.volumes(call.principal()?).await?;
    items.retain(|volume| {
        let project = volume.metadata.project.clone();
        let in_project = query.project.is_none() || project == query.project;
        let name = VolumeRef::Name(volume.metadata.name.clone());
        let made_in = project.zip(volume.metadata.project_id);
        let made_in = made_in.map(|(name, id)| UniqueName { name, id });
        let target = made_in.map(|project| Target::volume(name, call.me(), project));
        in_project && target.is_some_and(|target| call.may(&target))
    });
    Ok(List {
        items,
        unreachable: Vec::new(),
    })
}

async fn volume(
    call: Call,
    path: VolumePath,
    query: ProjectQuery,
    _: NoBody,
) -> Result<Volume, Problem> {
    let target = call.volume(&path.volume, query.project).await?;
    let permit = call.permit(&target).await?;
    call.deps().late.storage()?.volume(&permit).await
}

async fn put_volume(
    call: Call,
    path: VolumePath,
    query: PutQuery,
    volume: PutRequest<VolumeSpec>,
) -> Result<Applied<Volume>, Problem> {
    let target = call.volume(&path.volume, query.project.clone()).await?;
    // Without `..`, so that somebody decides whether a new field names an object.
    let VolumeSpec { size: _, storage } = &volume.spec;
    let stored = call.stored(None, storage)?;
    let permit = call.permit_with(&target, &stored).await?;
    let options = call.put_options(&query)?;
    let storage = call.deps().late.storage()?;
    storage.put_volume(&permit, volume, options).await
}

async fn delete_volume(
    call: Call,
    path: VolumePath,
    query: DeleteQuery,
    _: NoBody,
) -> Result<NoBody, Problem> {
    let target = call.volume(&path.volume, query.project.clone()).await?;
    let permit = call.permit(&target).await?;
    let options = call.delete_options(query.dry_run, query.force)?;
    let storage = call.deps().late.storage()?;
    storage.delete_volume(&permit, options).await?;
    Ok(NoBody)
}

async fn pools(
    call: Call,
    _: NoPath,
    _: ListQuery,
    _: NoBody,
) -> Result<List<StoragePool>, Problem> {
    call.audit_list().await?;
    let nodes = call.deps().late.fleet()?.node_facts();
    let mut items = call.deps().late.storage()?.pools(call.principal()?).await?;
    items.retain(|pool| {
        let name = pool.metadata.name.clone();
        call.may(&Target::storage(name, call.me(), &nodes))
    });
    Ok(List {
        items,
        unreachable: Vec::new(),
    })
}

async fn pool(
    call: Call,
    path: PoolPath,
    _: ProjectQuery,
    _: NoBody,
) -> Result<StoragePool, Problem> {
    let target = call.pool(&path.pool).await?;
    let permit = call.permit(&target).await?;
    call.deps().late.storage()?.pool(&permit).await
}

async fn put_pool(
    call: Call,
    path: PoolPath,
    query: PutQuery,
    pool: PutRequest<StoragePoolSpec>,
) -> Result<Applied<StoragePool>, Problem> {
    let target = call.pool(&path.pool).await?;
    let permit = call.permit(&target).await?;
    let options = call.put_options(&query)?;
    let storage = call.deps().late.storage()?;
    storage.put_pool(&permit, pool, options).await
}

async fn delete_pool(
    call: Call,
    path: PoolPath,
    query: DeleteQuery,
    _: NoBody,
) -> Result<NoBody, Problem> {
    let target = call.pool(&path.pool).await?;
    let permit = call.permit(&target).await?;
    let options = call.delete_options(query.dry_run, query.force)?;
    let storage = call.deps().late.storage()?;
    storage.delete_pool(&permit, options).await?;
    Ok(NoBody)
}
