use std::{path::PathBuf, time::Duration};

use anyhow::Context as _;
use clap::ValueEnum;
use roost_api::{
    Image, ImagePath, ImageSpec, ImageState, ImportQuery, ListQuery, NoBody, ProjectQuery,
    PutRequest, ops,
};
use roost_client::{Client, ClientError, Upload};
use roost_types::{Arch, ImageFormat, Name, Sha256};
use tokio::time::{Instant, sleep_until};

use crate::{
    app::App,
    exit::usage,
    object::{DeleteOptions, Kind, Write, optional, report},
    output::{self, Format, Progress, Row},
};

const IMAGES: Kind<Image> = Kind::new("image");

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// List the images of every node.
    List,
    /// Show one image.
    Show { image: Name },
    /// Save a named image in its original format to a new file. Verifies the SHA-256 digest.
    Export { image: Name, file: PathBuf },
    /// Convert a ready local image to a new name. Never replaces the original or an existing name.
    Convert {
        image: Name,
        #[arg(long = "as")]
        destination: Name,
        #[arg(long, value_enum)]
        format: FormatArg,
        #[arg(long, value_name = "POOL")]
        storage: Option<Name>,
    },
    /// Upload an image from this device.
    Import {
        image: Name,
        file: PathBuf,
        #[command(flatten)]
        about: About,
        /// Refuse the file unless it has this digest.
        #[arg(long)]
        sha256: Option<Sha256>,
        /// Replace the image even if something else manages it.
        #[arg(long)]
        force: bool,
        /// Take the image over if nothing manages it.
        #[arg(long, conflicts_with = "force")]
        adopt: bool,
    },
    /// Let the node download an image.
    Pull {
        image: Name,
        url: String,
        /// What the publisher says the digest is. The node refuses anything else.
        #[arg(long)]
        sha256: Sha256,
        #[command(flatten)]
        about: About,
        /// Return as soon as the node has begun.
        #[arg(long)]
        no_wait: bool,
        #[command(flatten)]
        write: Write,
    },
    /// Delete an image. Not possible while there are VMs or volumes that were made from it.
    Delete {
        image: Name,
        #[command(flatten)]
        options: DeleteOptions,
    },
}

#[derive(Debug, clap::Args)]
pub struct About {
    /// Needed when the name of the file does not end in `.qcow2`, `.raw` or `.iso`.
    #[arg(long, value_enum)]
    format: Option<FormatArg>,
    /// The architecture of the guest inside.
    #[arg(long, value_parser = arch)]
    arch: Option<Arch>,
    /// The storage pool that holds it.
    #[arg(long, value_name = "POOL")]
    storage: Option<Name>,
}

#[cfg(test)]
pub fn bindings() -> [crate::bindings::Binding; 7] {
    use crate::bindings::bind;
    let [list, show, set, delete] = IMAGES.bindings();
    [
        list,
        show,
        set.named("pull"),
        delete,
        bind("export", &ops::IMAGE_EXPORT).needs(&ops::IMAGE_GET),
        bind("convert", &ops::IMAGE_CONVERT).needs(&ops::IMAGE_GET),
        bind("import", &ops::IMAGE_IMPORT),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum FormatArg {
    Qcow2,
    Raw,
}

pub fn arch(text: &str) -> Result<Arch, String> {
    let arches = [Arch::X86_64, Arch::Aarch64];
    let arch = arches.into_iter().find(|arch| arch.as_str() == text);
    arch.ok_or_else(|| "expected x86_64 or aarch64".to_owned())
}

impl About {
    /// The content of an image never says what its format is: a guest could have written the
    /// header of another format into its own raw disk.
    fn format(&self, name: &str) -> anyhow::Result<ImageFormat> {
        match self.format {
            Some(FormatArg::Qcow2) => return Ok(ImageFormat::Qcow2),
            Some(FormatArg::Raw) => return Ok(ImageFormat::Raw),
            None => {}
        }
        let path = name.split(['?', '#']).next().unwrap_or_default();
        match path.rsplit_once('.') {
            Some((_, "qcow2")) => Ok(ImageFormat::Qcow2),
            Some((_, "raw" | "iso")) => Ok(ImageFormat::Raw),
            _ => Err(usage(format!(
                "say with --format qcow2 or --format raw what {name} is"
            ))),
        }
    }
}

impl Row for Image {
    const HEADER: &'static [&'static str] =
        &["NAME", "STATE", "FORMAT", "ARCH", "SIZE", "SHA256", "NODE"];

    fn cells(&self) -> Vec<String> {
        let digest = self.spec.sha256.to_string();
        vec![
            self.metadata.name.to_string(),
            state(&self.status.state),
            format(self.spec.format).to_owned(),
            output::maybe(self.spec.arch.as_ref()),
            output::bytes(self.status.size),
            digest.chars().take(12).collect(),
            self.status.node.to_string(),
        ]
    }
}

fn format(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Qcow2 => "qcow2",
        ImageFormat::Raw => "raw",
    }
}

fn state(state: &ImageState) -> String {
    match state {
        ImageState::Pending => "pending".into(),
        ImageState::Downloading { received } => format!("downloading {}", output::bytes(*received)),
        ImageState::Verifying => "verifying".into(),
        ImageState::Ready => "ready".into(),
        ImageState::Failed { reason } => format!("failed: {reason}"),
        ImageState::Unknown => "unknown".into(),
    }
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    match command {
        Command::List => IMAGES.list(app, ListQuery::default()).await,
        Command::Show { image } => IMAGES.show(app, ImagePath { image }, None).await,
        Command::Convert {
            image,
            destination,
            format,
            storage,
        } => {
            if image == destination {
                return Err(usage("choose a new name with --as"));
            }
            let client = app.client().await?;
            let original = IMAGES.get(&client, ImagePath { image }, None).await?;
            if !matches!(original.status.state, ImageState::Ready) {
                anyhow::bail!(
                    "image {} is {}",
                    original.metadata.name,
                    state(&original.status.state)
                );
            }
            let request = roost_api::ConvertImage {
                source: original.metadata.name,
                sha256: original.spec.sha256,
                format: match format {
                    FormatArg::Raw => ImageFormat::Raw,
                    FormatArg::Qcow2 => ImageFormat::Qcow2,
                },
                storage: storage.unwrap_or_else(Name::default_storage),
            };
            let path = ImagePath { image: destination };
            let deadline = client
                .options()
                .timeout
                .unwrap_or(Duration::from_secs(3600));
            let image = client
                .within(deadline)
                .call(&ops::IMAGE_CONVERT, path, roost_api::NoQuery {}, request)
                .await?;
            print(app, &image, "converted")
        }
        Command::Export { image, file } => {
            let client = app.client().await?;
            let image = IMAGES.get(&client, ImagePath { image }, None).await?;
            if !matches!(image.status.state, ImageState::Ready) {
                anyhow::bail!(
                    "image {} is {}",
                    image.metadata.name,
                    state(&image.status.state)
                );
            }
            if file.try_exists()? {
                anyhow::bail!("{} already exists", file.display());
            }
            client
                .export_image(&image, &file)
                .await
                .with_context(|| format!("exporting to {}", file.display()))?;
            print(app, &image, "exported")
        }
        Command::Delete { image, options } => {
            IMAGES
                .delete(app, ImagePath { image }, None, &options)
                .await
        }
        Command::Import {
            image,
            file,
            about,
            sha256,
            force,
            adopt,
        } => {
            let format = about.format(&file.to_string_lossy())?;
            let reading = || format!("reading {}", file.display());
            let source = tokio::fs::File::open(&file).await.with_context(reading)?;
            let client = app.client().await?;
            let mut progress = Progress::new();
            progress.show("computing the digest…");
            let upload = Upload::new(source).await.with_context(reading)?;
            if let Some(expected) = sha256.filter(|expected| *expected != upload.sha256()) {
                let found = upload.sha256();
                anyhow::bail!("{} is {found} and not {expected}", file.display());
            }
            let query = ImportQuery {
                sha256: Some(upload.sha256()),
                format: Some(format),
                arch: about.arch,
                storage: about.storage,
                adopt,
                force,
            };
            progress.show(&format!("uploading {}…", output::bytes(upload.len())));
            let path = ImagePath { image };
            let image = client.upload(&ops::IMAGE_IMPORT, path, query, upload);
            let image = image.await?;
            drop(progress);
            print(app, &image, "imported")
        }
        Command::Pull {
            image,
            url,
            sha256,
            about,
            no_wait,
            write,
        } => {
            let spec = ImageSpec {
                format: about.format(&url)?,
                url: Some(url),
                sha256,
                arch: about.arch,
                storage: about.storage.unwrap_or_else(Name::default_storage),
            };
            pull(app, ImagePath { image }, spec, !no_wait, &write).await
        }
    }
}

async fn pull(
    app: &App,
    path: ImagePath,
    spec: ImageSpec,
    wait: bool,
    write: &Write,
) -> anyhow::Result<()> {
    let client = app.client().await?;
    let current = optional(IMAGES.get(&client, path.clone(), None).await)?;
    let (current, name) = (current.as_ref(), path.image.clone());
    let labels = write.relabel(current);
    let body = PutRequest { labels, spec };
    let applied = IMAGES.store(&client, path.clone(), None, write, current, body);
    let applied = applied.await?;
    if write.dry_run {
        return report(app, IMAGES.name, name.as_str(), current, &applied, write);
    }
    let mut image = applied.object;
    if wait {
        let ready = ready(app, &client, &path, image).await;
        image = ready.with_context(|| format!("see `roost image show {name}`"))?;
    }
    print(app, &image, if wait { "pulled" } else { "pulling" })
}

/// Waits until the node has the whole image and has checked it.
async fn ready(
    app: &App,
    client: &Client,
    path: &ImagePath,
    mut image: Image,
) -> anyhow::Result<Image> {
    let deadline = Instant::now() + app.patience(Duration::ZERO);
    let mut progress = Progress::new();
    loop {
        match &image.status.state {
            ImageState::Ready => return Ok(image),
            ImageState::Failed { reason } => {
                anyhow::bail!("image pull failed: {reason}");
            }
            other => {
                progress.show(&state(other));
            }
        }
        if Instant::now() >= deadline {
            return Err(ClientError::Timeout.into());
        }
        sleep_until(deadline.min(Instant::now() + Duration::from_millis(500))).await;
        let query = ProjectQuery::default();
        match client
            .call(&ops::IMAGE_GET, path.clone(), query, NoBody)
            .await
        {
            Ok(latest) => image = latest,
            Err(error) if error.is_transient() => {}
            Err(error) => return Err(error.into()),
        }
    }
}

fn print(app: &App, image: &Image, done: &str) -> anyhow::Result<()> {
    match app.format() {
        Format::Json => output::json(image),
        Format::Table => output::line(format!(
            "{done} {} ({}, sha256:{})",
            image.metadata.name,
            output::bytes(image.status.size),
            image.spec.sha256
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_format_is_said_or_in_the_name_and_never_guessed() {
        let about = |format| About {
            format,
            arch: None,
            storage: None,
        };
        let from_name = |name| about(None).format(name).ok();
        assert_eq!(from_name("a/debian.qcow2"), Some(ImageFormat::Qcow2));
        assert_eq!(
            from_name("https://x.example/d.raw?v=1.qcow2"),
            Some(ImageFormat::Raw)
        );
        assert_eq!(from_name("debian.iso"), Some(ImageFormat::Raw));
        for unclear in ["debian.img", "debian", "raw"] {
            assert_eq!(from_name(unclear), None, "{unclear}");
        }
        let said = about(Some(FormatArg::Raw)).format("debian.img").unwrap();
        assert_eq!(said, ImageFormat::Raw);
    }
}
