use berth_privd_proto::RenderedLaunch;
use berth_types::Millis;

use crate::Paths;

/// Given to systemd on top of what the stop ladder takes by itself.
const STOP_MARGIN: Millis = Millis(30_000);

pub fn relay_unit(paths: &Paths) -> String {
    format!("{}-relay.service", paths.unit_prefix())
}

/// What differs from VM to VM. Template units cannot express it.
pub(crate) fn drop_in(launch: &RenderedLaunch) -> String {
    let limits = &launch.limits;
    let start = seconds(launch.bringup_timeout.saturating_add(STOP_MARGIN));
    let stop = seconds(
        launch
            .stop
            .graceful
            .saturating_add(launch.stop.quit_grace)
            .saturating_add(STOP_MARGIN),
    );
    format!(
        "# Written by berth from the current generation.\n\
         [Service]\n\
         MemoryMax={}M\n\
         TasksMax={}\n\
         LimitNOFILE={}\n\
         CPUWeight={}\n\
         TimeoutStartSec={start}\n\
         TimeoutStopSec={stop}\n",
        limits.memory_max, limits.tasks_max, limits.nofile, limits.cpu_weight,
    )
}

fn seconds(wait: Millis) -> u64 {
    wait.0.div_ceil(1000)
}
