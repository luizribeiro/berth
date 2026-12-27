use std::{fs::File, path::Path};

use berth_api::Problem;
use berth_image_codec::worker_v1;
use berth_sandbox::{
    InterpretedLimits, InterpretedRequirements, MemoryLimit, Sandbox, WorkerCommand, WorkerRun,
};
use berth_types::ImageFormat;

use super::{ExpansionRequest, format_key, worker_problem};

pub(super) async fn start(
    sandbox: &Sandbox,
    program: &Path,
    image: File,
    format: ImageFormat,
    expansion: Option<ExpansionRequest>,
    max_stdout: u64,
) -> Result<WorkerRun, Problem> {
    let expanding = expansion.is_some();
    let action = if expanding { "expanding" } else { "inspecting" };
    let mut args = vec!["--format".to_owned(), format_key(format).to_owned()];
    if let Some(request) = expansion {
        args.extend([
            "--expand".to_owned(),
            request.digest.to_string(),
            "--raw-size".to_owned(),
            request.size.to_string(),
        ]);
    }
    let command =
        WorkerCommand::new(program, args).map_err(|error| worker_problem(action, error))?;
    let policy = worker_v1::policy(expanding);
    sandbox
        .start_interpreted(
            &command,
            image,
            InterpretedRequirements {
                worker: InterpretedLimits {
                    cpu_seconds: policy.cpu_seconds,
                    native_memory: MemoryLimit::for_interpreted_host(
                        policy.linux_data_bytes,
                        policy.native_address_space_headroom,
                    ),
                    linear_memory_pages: policy.linear_memory_pages,
                    fuel: policy.fuel,
                },
                wall_time: policy.wall_time,
                max_stdout,
            },
        )
        .await
        .map_err(|error| worker_problem(action, error))
}
