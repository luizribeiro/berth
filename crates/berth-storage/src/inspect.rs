//! `berthd inspect-image`: reads an image's header in a process of its own, because the image is
//! untrusted.

use berth_types::ImageFormat;

#[derive(Debug, clap::Args)]
pub struct InspectArgs {
    /// The number of an open, read-only descriptor of the image.
    #[arg(long)]
    pub fd: i32,
    #[arg(long, value_parser = parse_format)]
    pub format: ImageFormat,
}

fn parse_format(text: &str) -> Result<ImageFormat, String> {
    serde_json::from_value(text.into()).map_err(|_| "must be qcow2 or raw".to_owned())
}

pub fn main(_args: InspectArgs) -> anyhow::Result<()> {
    anyhow::bail!("berthd inspect-image is not implemented yet")
}
