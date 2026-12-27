use std::{path::Path, time::Duration};

use futures_util::StreamExt as _;
use http::{Response, header::CONTENT_LENGTH};
use http_body_util::BodyExt as _;
use hyper::body::Incoming;
use roost_api::{IMAGE_FACTS_HEADER, Image};
use roost_fleet_core::ImageFacts;
use roost_types::Sha256;
use sha2::Digest as _;
use tempfile::NamedTempFile;
use tokio::{fs::File, io::AsyncWriteExt as _, time::timeout};

use crate::ClientError;

pub(crate) async fn save(
    reply: Response<Incoming>,
    patience: Duration,
    image: &Image,
    destination: &Path,
) -> Result<(), ClientError> {
    let expected = ImageFacts {
        digest: image.spec.sha256,
        format: image.spec.format,
        arch: image.spec.arch,
        size: image.status.size,
        virtual_size: image.status.virtual_size,
    };
    let facts = reply
        .headers()
        .get(IMAGE_FACTS_HEADER)
        .and_then(|value| serde_json::from_slice::<ImageFacts>(value.as_bytes()).ok());
    let length = reply
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok()?.parse::<u64>().ok());
    if facts.as_ref() != Some(&expected) || length != Some(expected.size) {
        return Err(ClientError::Reply(
            "the image headers do not match image.get".into(),
        ));
    }
    let parent = destination
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty());
    let staged = NamedTempFile::new_in(parent.unwrap_or(Path::new(".")))?;
    let mut file = File::from_std(staged.reopen()?);
    let mut stream = reply.into_body().into_data_stream();
    let mut remaining = expected.size;
    let mut hash = sha2::Sha256::default();
    while let Some(chunk) = timeout(patience, stream.next())
        .await
        .map_err(|_| ClientError::Timeout)?
    {
        let chunk = chunk.map_err(|error| ClientError::Lost(error.to_string()))?;
        remaining = remaining
            .checked_sub(chunk.len() as u64)
            .ok_or_else(|| ClientError::Reply("the image exceeds its declared size".into()))?;
        hash.update(&chunk);
        file.write_all(&chunk).await?;
    }
    let digest = Sha256::new(hash.finalize().into());
    if remaining != 0 || digest != expected.digest {
        return Err(ClientError::Reply(format!(
            "expected image digest {}, received {digest}",
            expected.digest
        )));
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    staged
        .persist_noclobber(destination)
        .map_err(|error| error.error)?;
    Ok(())
}
