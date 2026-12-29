use std::{
    io::{self, Write},
    process::ExitCode,
};

use clap::Parser;
use roost_image_codec::worker_v1::{self, FAILED, REFUSED, RESOURCE, Report};
use roost_sandbox::{
    InterpreterLimits, ManagedWorker, MemoryLimit, SetupError, WorkerLimits, enter_interpreted,
};
use roost_types::{ImageFormat, Sha256};

use broker::{Job, Prepared, Refusal, RunError, Success};

mod broker;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    format: ImageFormat,
    #[arg(long, requires = "raw_size")]
    expand: Option<Sha256>,
    #[arg(long, requires = "expand")]
    raw_size: Option<u64>,
    #[arg(long, hide = true)]
    sandbox_worker: ManagedWorker,
}

static GUEST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/guest.wasm"));

/// The build script embeds an empty guest unless the build supplies one.
fn guest(bytes: &[u8]) -> Result<&[u8], SetupError> {
    if bytes.is_empty() {
        return Err(SetupError::Unsupported);
    }
    Ok(bytes)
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
        (ImageFormat::Qcow2, Some(digest), Some(size)) => Job::Expand {
            digest: *digest.as_bytes(),
            size,
        },
        (format, None, None) => Job::Inspect { format },
        _ => anyhow::bail!("expansion requires qcow2 and an expected raw size"),
    };
    let policy = worker_v1::policy(args.expand.is_some());
    let interpreter = InterpreterLimits {
        linear_memory_pages: policy.linear_memory_pages,
        fuel: policy.fuel,
    };
    let limits = WorkerLimits {
        cpu_seconds: policy.cpu_seconds.get(),
        memory: MemoryLimit::AddressSpaceHeadroom(policy.native_address_space_headroom.get()),
        interpreter: Some(interpreter),
    };
    let budget = worker_v1::import_budget(args.raw_size).ok_or(SetupError::InvalidLimits)?;
    // SAFETY: The bootstrap runs before opening any other descriptors or starting threads.
    let (input, prepared) = unsafe {
        enter_interpreted(args.sandbox_worker, limits, || {
            Prepared::new(
                guest(GUEST)?,
                job,
                interpreter.linear_memory_pages,
                interpreter.fuel,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_guest_is_unsupported() {
        assert!(matches!(guest(&[]), Err(SetupError::Unsupported)));
        assert!(matches!(guest(b"guest"), Ok(b"guest")));
    }
}
