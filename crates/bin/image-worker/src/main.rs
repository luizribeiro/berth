use std::{
    io::{self, Write},
    process::ExitCode,
};

use clap::{Parser, ValueEnum};
use roost_image_codec::worker_v1::{self, FAILED, REFUSED, RESOURCE, Report};
use roost_sandbox::{
    InterpretedLimits, ManagedInterpreted, MemoryLimit, SetupError, enter_interpreted,
};
use roost_types::Sha256;

use broker::{Format, Job, Prepared, Refusal, RunError, Success};

mod broker;

#[derive(Clone, Copy, ValueEnum)]
enum FormatArg {
    Raw,
    Qcow2,
}

#[derive(Parser)]
struct Args {
    #[arg(long)]
    format: FormatArg,
    #[arg(long, requires = "raw_size")]
    expand: Option<Sha256>,
    #[arg(long, requires = "expand")]
    raw_size: Option<u64>,
    #[arg(long, hide = true)]
    sandbox_interpreted: ManagedInterpreted,
}

fn guest() -> Result<&'static [u8], SetupError> {
    #[cfg(roost_image_worker_guest)]
    {
        Ok(include_bytes!(env!("ROOST_IMAGE_WORKER_GUEST")))
    }
    #[cfg(not(roost_image_worker_guest))]
    {
        Err(SetupError::Unsupported)
    }
}

fn main() -> ExitCode {
    match work(Args::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::from(FAILED)
        }
    }
}

#[allow(unsafe_code)]
fn work(args: Args) -> anyhow::Result<ExitCode> {
    let job = match (args.format, args.expand, args.raw_size) {
        (FormatArg::Qcow2, Some(digest), Some(size)) => Job::Expand {
            digest: *digest.as_bytes(),
            size,
        },
        (format, None, None) => Job::Inspect {
            format: match format {
                FormatArg::Raw => Format::Raw,
                FormatArg::Qcow2 => Format::Qcow2,
            },
        },
        _ => anyhow::bail!("expansion requires qcow2 and an expected raw size"),
    };
    let policy = worker_v1::policy(args.expand.is_some());
    let limits = InterpretedLimits {
        cpu_seconds: policy.cpu_seconds,
        native_memory: MemoryLimit::for_interpreted_host(
            policy.linux_data_bytes,
            policy.native_address_space_headroom,
        ),
        linear_memory_pages: policy.linear_memory_pages,
        fuel: policy.fuel,
    };
    let budget = worker_v1::import_budget(args.raw_size).ok_or(SetupError::InvalidLimits)?;
    // SAFETY: The bootstrap runs before opening any other descriptors or starting threads.
    let (input, prepared) = unsafe {
        enter_interpreted(args.sandbox_interpreted, limits, || {
            Prepared::new(
                guest()?,
                job,
                limits.linear_memory_pages,
                limits.fuel,
                budget,
            )
            .map_err(|error| SetupError::System(io::Error::other(error)))
        })
    }?;

    let mut output = io::stdout().lock();
    let code = match prepared.run(input.file(), input.length(), &mut output) {
        Ok(Success::Inspected(virtual_size)) => {
            serde_json::to_writer(&mut output, &Report::Accepted { virtual_size })?;
            ExitCode::SUCCESS
        }
        Ok(Success::Expanded) => ExitCode::SUCCESS,
        Err(RunError::Refused(_)) if args.expand.is_some() => ExitCode::from(REFUSED),
        Err(RunError::Refused(refusal)) => {
            let reason = match refusal {
                Refusal::Invalid => "invalid image",
                Refusal::External => "external or backing image",
                Refusal::Unsupported => "unsupported image feature",
                Refusal::SizeMismatch => "image size does not match",
            };
            serde_json::to_writer(
                &mut output,
                &Report::Refused {
                    reason: reason.into(),
                },
            )?;
            ExitCode::SUCCESS
        }
        Err(RunError::Resource) => ExitCode::from(RESOURCE),
        Err(RunError::Failure(error)) => return Err(error),
    };
    output.flush()?;
    Ok(code)
}
