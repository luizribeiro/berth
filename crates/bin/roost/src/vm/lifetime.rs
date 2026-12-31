//! What people read about how long a VM lives. When it ends is only ever what its node says, because
//! the node alone knows for how long nobody has used it.

use std::time::Duration;

use roost_api::{OpKind, ProblemCode, Vm};
use roost_client::{Client, ClientError};
use roost_spec::{VmPhase, VmSpec, write_out};
use roost_types::{Millis, Origins, UnixMillis, time_text};
use tokio::time::{Instant, sleep, timeout_at};

use super::{Which, starting::has_code, typed};
use crate::{
    output::{self, span},
    parse::now,
};

const STOPPED: &str = "stopped";
const DELETED: &str = "deleted";
/// How long to wait for the node to say when a VM goes, and how often to look. The node looks at its VMs
/// every few seconds.
const DECIDES: Duration = Duration::from_secs(5);
const PAUSE: Duration = Duration::from_millis(500);

/// What becomes of the VM next if nobody does anything about it.
pub fn next(vm: &Vm) -> Option<String> {
    let status = &vm.status;
    let idle = status.idle.as_ref().and_then(|idle| idle.stop_at);
    let end = match is_ephemeral(vm) {
        true => (status.expires_at, DELETED),
        // The time at which a VM is stopped stays in its spec.
        false if status.phase == VmPhase::Stopped => (None, STOPPED),
        false => (status.expires_at, STOPPED),
    };
    let when_idle = if goes_when_stopped(vm) {
        DELETED
    } else {
        STOPPED
    };
    let ends = [(idle, when_idle), (status.delete_at, DELETED), end];
    let ends = ends.into_iter().filter_map(|(at, what)| Some((at?, what)));
    let (at, what) = ends.min()?;
    // The node looks at its VMs every few seconds, and waits longer after something has failed.
    let when = until(at).unwrap_or_else(|| "soon".to_owned());
    Some(format!("{what} {when}"))
}

/// A time that has passed says enough without how long ago that was.
pub fn moment(at: UnixMillis) -> String {
    let time = output::time(at);
    until(at).map_or_else(|| time.clone(), |until| format!("{time}, {until}"))
}

/// To the nearest minute. What was an hour a moment ago would be 59 minutes otherwise.
fn until(at: UnixMillis) -> Option<String> {
    let seconds = at.saturating_sub(now()).0.div_ceil(1_000);
    let seconds = if seconds < 60 { seconds } else { seconds + 30 };
    (seconds > 0).then(|| format!("in {}", span(seconds)))
}

pub fn kept(seconds: u64) -> String {
    match seconds {
        0 => "not at all".to_owned(),
        seconds => time_text(seconds),
    }
}

/// Tells whoever has just made a VM ephemeral how it ends.
pub fn tell(vm: &Vm) {
    let Some(ends) = ends(vm) else {
        return;
    };
    let (name, typed) = (&vm.metadata.name, typed(vm));
    // Whoever asks for less may expect that it holds for one that is stopped already.
    let now = if vm.status.kept_longer.is_some() {
        format!(", and `roost vm delete {typed}` lets it go now")
    } else {
        String::new()
    };
    output::note(format!(
        "{name} is {ends}; `roost vm set {typed} --persistent` keeps it{now}"
    ));
    if spec(vm).idle_timeout_seconds.is_some() && !is_down(vm) {
        output::note(format!(
            "while roost cannot tell whether somebody uses {name}, it goes on running, and \
             `roost vm show {typed}` says why"
        ));
    }
}

fn ends(vm: &Vm) -> Option<String> {
    let spec = spec(vm);
    let idle = spec.idle_timeout_seconds.map(time_text);
    let kept = spec.keep_stopped_seconds.map(|time| match time {
        0 => "deleted with its next stop".to_owned(),
        time => format!("deleted once it has been stopped for {}", time_text(time)),
    });
    let unless_started = |at| format!("deleted at {}, unless somebody starts it", moment(at));
    let end = vm.status.expires_at;
    let (first, then) = match vm.status.delete_at {
        // How much of the time in the spec is left, only the node knows.
        Some(at) => (
            end.is_none_or(|end| at < end).then(|| unless_started(at)),
            None,
        ),
        None => (
            idle.map(|time| format!("stopped once nobody has used it for {time}")),
            kept,
        ),
    };
    let end = end.map(|at| format!("deleted at {}, used or not", moment(at)));
    let ends: Vec<_> = [first, then, end].into_iter().flatten().collect();
    (is_ephemeral(vm) && !ends.is_empty()).then(|| ends.join(", and "))
}

/// Tells whoever is about to stop a VM that it goes at once then, or sooner than it would without that.
/// False if neither is so.
pub fn warns_before_stop(vm: &Vm) -> bool {
    let (status, name) = (&vm.status, &vm.metadata.name);
    let what = if status.kept_longer.is_some() {
        // Nobody can end a run that there has not been.
        let is_unknown = status.conditions.iter().any(|it| it.kind == "lastStop");
        if status.last_stop.is_none() && !is_unknown {
            return false;
        }
        let kept = spec(vm).keep_stopped_seconds.unwrap_or_default();
        let goes_at = status.delete_at.into_iter().chain(status.expires_at).min();
        if goes_at.is_some_and(|at| at <= now().after(Millis(kept.saturating_mul(1_000)))) {
            // It does not go sooner because of the stop.
            return false;
        }
        let until = goes_at.filter(|_| status.delete_at.is_some());
        let until = until.map(|at| format!("until {}", moment(at)));
        let until = until.unwrap_or_else(|| "for now".to_owned());
        let goes = match kept {
            0 => "within seconds of".to_owned(),
            time => format!("{} after", time_text(time)),
        };
        format!("{name} is kept {until}, but goes {goes} this stop")
    } else if goes_when_stopped(vm) {
        format!(
            "{name} has `--keep-stopped 0`, so stopping it deletes it within seconds, also if it is \
             down already"
        )
    } else {
        return false;
    };
    let typed = typed(vm);
    output::warn(format!(
        "{what}; `roost vm set {typed} --persistent` before that keeps it"
    ));
    true
}

/// Tells whoever has stopped a VM when it goes, if that is known. Somebody else may have started it by
/// now.
pub fn tell_after_stop(vm: &Vm) {
    let lock = vm.status.lock.as_ref();
    if lock.is_some_and(|lock| lock.reason == OpKind::Delete.key()) {
        output::note(format!("{} is being deleted", vm.metadata.name));
    } else if is_down(vm) && !is_undecided(vm) {
        tell(vm);
    }
}

/// Whether a change says something else about how long the VM lives.
pub fn differs(before: &Vm, after: &Vm) -> bool {
    let of = |vm| {
        let spec = spec(vm);
        let timers = (spec.idle_timeout_seconds, spec.keep_stopped_seconds);
        (spec.persistent, timers, spec.delete_after_seconds)
    };
    of(before) != of(after)
}

/// The VM once its node says when it goes, because one that is down has begun to count again with a
/// change or a stop. If that takes too long, the VM as it was seen last. The error is that it is gone.
pub async fn decided(client: &Client, which: &Which, mut vm: Vm) -> Result<Vm, ClientError> {
    let until = Instant::now() + DECIDES;
    while is_undecided(&vm) {
        let look = async {
            sleep(PAUSE).await;
            which.get(client).await
        };
        match timeout_at(until, look).await {
            Ok(Ok(now)) => vm = now,
            Ok(Err(error)) if has_code(&error, ProblemCode::NotFound) => return Err(error),
            // Whoever may change a VM may perhaps not look at it.
            _ => break,
        }
    }
    Ok(vm)
}

/// Whether the node has yet to say when it deletes the VM. One that has only a hard end has no other
/// date.
fn is_undecided(vm: &Vm) -> bool {
    let is_kept = spec(vm).keep_stopped_seconds.is_some();
    is_kept && is_down(vm) && vm.status.delete_at.is_none()
}

fn goes_when_stopped(vm: &Vm) -> bool {
    is_ephemeral(vm) && spec(vm).keep_stopped_seconds == Some(0)
}

fn is_down(vm: &Vm) -> bool {
    matches!(vm.status.phase, VmPhase::Stopped | VmPhase::Failed)
}

fn is_ephemeral(vm: &Vm) -> bool {
    spec(vm).persistent == Some(false)
}

/// A node with an older version of Roost says in other words how long the VM lives.
fn spec(vm: &Vm) -> VmSpec {
    let mut spec = vm.spec.clone();
    write_out(&mut spec, &mut Origins::new());
    spec
}
