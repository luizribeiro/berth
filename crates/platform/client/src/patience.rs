use std::time::Duration;

use berth_api::Operation;
use berth_types::UnixMillis;

use crate::clock;

/// How long to wait for something to finish when nobody says it.
pub const PATIENCE: Duration = Duration::from_secs(5 * 60);

/// How long to wait for an operation. Whoever `asked` for a time means it, whatever is waited for.
/// Otherwise `more` comes on top of the usual time: what a guest may take to shut down.
pub fn patience(asked: Option<Duration>, operation: &Operation, more: Duration) -> Duration {
    // Somebody else may have begun it, and given the guest longer.
    let more = || more.max(left_for_guest(operation, clock::now()));
    asked.unwrap_or_else(|| PATIENCE.saturating_add(more()))
}

fn left_for_guest(operation: &Operation, now: UnixMillis) -> Duration {
    let ends = operation.steps.iter().filter_map(|step| step.gives_up_at);
    let end = ends.max().unwrap_or(now);
    Duration::from_millis(end.0.saturating_sub(now.0))
}

#[cfg(test)]
mod tests {
    use berth_types::{Blake3, NodeId, OperationId};
    use serde_json::json;

    use super::*;

    fn stop(ends: [Option<u64>; 2]) -> Operation {
        let step =
            |ends| json!({ "name": "stop", "state": "running", "startedAt": 0, "givesUpAt": ends });
        let operation = json!({
            "id": OperationId::new(UnixMillis(0), [0; 10]),
            "node": NodeId::from_digest(&Blake3::of(b"node")),
            "kind": "stop", "state": "running", "steps": ends.map(step), "createdAt": 0,
        });
        serde_json::from_value(operation).unwrap()
    }

    #[test]
    fn a_guest_that_may_take_an_hour_to_shut_down_is_waited_for() {
        let [minute, hour] = [60, 60 * 60].map(Duration::from_secs);
        let stop = stop([None, None]);
        assert_eq!(patience(None, &stop, Duration::ZERO), 5 * minute);
        assert_eq!(patience(None, &stop, hour), 65 * minute);
        assert_eq!(patience(Some(minute), &stop, hour), minute);
    }

    #[test]
    fn a_guest_has_the_time_that_an_earlier_stop_gave_it() {
        let left = |ends| left_for_guest(&stop(ends), UnixMillis(5_000));
        assert_eq!(left([None, Some(65_000)]), Duration::from_secs(60));
        assert_eq!(left([Some(1_000), None]), Duration::ZERO);
    }
}
