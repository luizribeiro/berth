//! For how long nobody has used each VM, and what tells that somebody does.

use roost_api::{LastUse, VmIdle};
use roost_node_core::{Blind, IdleCounter, Run, Sight};
use roost_service::{InUse, Users};
use roost_spec::built_in;
use roost_types::{Millis, UnixMillis, VmId, VmUse, time_text};

use crate::{Node, records::VmRow};

/// What the node remembers of the use of a VM. Nobody saw what happened before, so it starts afresh
/// with roostd.
#[derive(Default)]
pub struct Usage {
    idle: IdleCounter,
    /// Those who have a stream into the guest open.
    streams: Users,
    /// What the guest itself got from roost under a grant and still has open.
    grants: Users,
    /// The log says already that nobody uses the VM.
    is_told: bool,
}

impl Usage {
    /// Somebody has something open right now, whatever the last look saw.
    pub fn open(&self) -> Option<VmUse> {
        if self.streams.is_any() {
            Some(VmUse::Stream)
        } else if self.grants.is_any() {
            Some(VmUse::Grant)
        } else {
            None
        }
    }

    /// Whether the node knows that nobody has used the VM for so long.
    pub fn is_idle_for(&self, timeout: Millis) -> bool {
        let sees_it = self.idle.blind().is_none();
        sees_it && self.open().is_none() && self.idle.unused() >= timeout
    }

    pub fn used(&mut self, by: VmUse, now: Millis, wall: UnixMillis) {
        self.idle.used(by, now, wall);
    }

    fn opened(&mut self, by: VmUse, now: Millis, wall: UnixMillis) -> InUse {
        self.used(by, now, wall);
        let users = match by {
            VmUse::Grant => &self.grants,
            _ => &self.streams,
        };
        users.one_more()
    }

    /// Somebody may have used the VM while the node could not hear of it.
    pub fn start_over(&mut self, now: Millis) {
        self.idle.start_over(now);
    }

    pub fn look(&mut self, run: Run, is_changing: bool, now: Millis, wall: UnixMillis) {
        let sight = Sight {
            open: self.open(),
            is_changing,
            run,
        };
        self.idle.look(&sight, now, wall);
    }

    /// What people see of it.
    fn shown(&self) -> Option<VmIdle> {
        let blind = self.idle.blind();
        // Nobody can use it, and nothing would come of that.
        (blind != Some(Blind::Down)).then(|| VmIdle {
            unused_seconds: self.idle.unused().0 / 1_000,
            last_use: self.idle.last_use().map(|(by, at)| LastUse { by, at }),
            stands_still: blind.map(|why| why.to_string()),
        })
    }

    /// Whether this is the first time since the last use.
    fn is_news(&mut self, timeout: Millis) -> bool {
        self.is_told &= self.idle.unused() >= timeout;
        self.is_idle_for(timeout) && !std::mem::replace(&mut self.is_told, true)
    }

    /// Says once in the log that nobody uses the VM.
    pub fn report(&mut self, row: &VmRow) {
        let own = row.spec().lifetime().idle();
        let timeout = own.unwrap_or(built_in::IDLE_TIMEOUT_SECONDS);
        if self.is_news(Millis(timeout.saturating_mul(1_000))) {
            let (vm, name) = (row.id, &row.name);
            let last_use = self.idle.last_use().map(|(by, _)| by.key());
            tracing::info!(%vm, %name, last_use, "nobody has used the VM for {}", time_text(timeout));
        }
    }
}

impl Node {
    pub fn idle(&self, vm: VmId) -> Option<VmIdle> {
        self.state().watches.get(&vm)?.usage.shown()
    }

    /// Somebody uses the VM now. What becomes of it does not matter: whoever tries wants the VM.
    pub fn saw_use(&self, vm: VmId, by: VmUse) {
        let (wall, now) = (self.deps.clock.now(), self.deps.clock.monotonic());
        let mut state = self.state();
        state
            .watches
            .entry(vm)
            .or_default()
            .usage
            .used(by, now, wall);
    }

    /// The VM is in use from now on until the result is gone, and whoever wants to stop it as an idle
    /// one sees that.
    pub fn opened(&self, vm: VmId, by: VmUse) -> InUse {
        let (wall, now) = (self.deps.clock.now(), self.deps.clock.monotonic());
        let mut state = self.state();
        let usage = &mut state.watches.entry(vm).or_default().usage;
        usage.opened(by, now, wall)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Millis = Millis(3_600_000);

    /// A VM that nobody has used for an hour, and the time when that is so.
    fn idle(usage: &mut Usage, mut now: Millis) -> Millis {
        for _ in 0..HOUR.0 / 2_000 {
            now = now.saturating_add(Millis(2_000));
            usage.look(Run::Restarting, false, now, UnixMillis(0));
        }
        now
    }

    #[test]
    fn it_is_news_once_that_nobody_uses_a_vm() {
        let mut usage = Usage::default();
        usage.look(Run::Restarting, false, Millis(0), UnixMillis(0));
        assert!(!usage.is_news(HOUR));
        let mut now = idle(&mut usage, Millis(0));
        assert!(usage.is_news(HOUR));
        assert!(!usage.is_news(HOUR));
        // For a moment the node cannot tell.
        usage.look(Run::Restarting, true, now, UnixMillis(0));
        assert!(!usage.is_news(HOUR));
        usage.look(Run::Restarting, false, now, UnixMillis(0));
        assert!(!usage.is_news(HOUR));

        usage.used(VmUse::Port, now, UnixMillis(0));
        assert!(!usage.is_news(HOUR));
        now = idle(&mut usage, now);
        assert!(usage.is_news(HOUR));
        assert!(!usage.is_news(HOUR));
        assert!(now > HOUR);
    }

    #[test]
    fn a_vm_is_idle_only_while_the_node_sees_it_and_nobody_has_anything_open() {
        let mut usage = Usage::default();
        usage.look(Run::Restarting, false, Millis(0), UnixMillis(0));
        let now = idle(&mut usage, Millis(0));
        assert!(usage.is_idle_for(HOUR));
        assert!(!usage.is_idle_for(Millis(HOUR.0 + 1)));
        // At once, and not from the next look on.
        let stream = usage.streams.one_more();
        assert_eq!(usage.open(), Some(VmUse::Stream));
        assert!(!usage.is_idle_for(HOUR));
        drop(stream);
        assert!(usage.is_idle_for(HOUR));
        let request = usage.grants.one_more();
        assert_eq!(usage.open(), Some(VmUse::Grant));
        assert!(!usage.is_idle_for(HOUR));
        drop(request);
        usage.look(Run::Unheard, false, now, UnixMillis(0));
        assert!(!usage.is_idle_for(HOUR));
    }

    #[test]
    fn what_was_open_for_a_moment_between_two_looks_counts() {
        for by in [VmUse::Stream, VmUse::Grant] {
            let mut usage = Usage::default();
            usage.look(Run::Restarting, false, Millis(0), UnixMillis(0));
            let now = idle(&mut usage, Millis(0));
            let open = usage.opened(by, now, UnixMillis(7));
            assert_eq!(usage.open(), Some(by));
            drop(open);
            assert_eq!(usage.open(), None);
            assert_eq!(usage.idle.unused(), Millis(0));
            assert_eq!(usage.idle.last_use(), Some((by, UnixMillis(7))));
        }
    }
}
