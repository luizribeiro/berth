//! What there is to say about the agent of a guest when it does not answer.

use berth_api::{AgentState, AgentStatus, Problem, ProblemCode};
use berth_ops::vmm_problem;
use berth_privd_proto::UnitState;
use berth_spec::limits_of;
use berth_types::{Incarnation, Millis, Protocol, SettingOrigin, UnixMillis};
use berth_vmm_proto::BackendError;

use crate::{
    Node,
    link::Heard,
    records::{AgentSetup, VmRow},
};

/// How long a guest may take to start before a missing agent is no surprise any more.
const BOOT: Millis = Millis(5 * 60_000);
const SSH_PORT: u16 = 22;
const BY_HAND: &str = "install the package berth-agent in the guest";

fn is_young(run: Incarnation, now: UnixMillis) -> bool {
    now < run.time().after(BOOT)
}

impl VmRow {
    /// Whether an agent may still come up in this run.
    fn expects_agent(&self, run: Incarnation, now: UnixMillis) -> bool {
        // An old system may well have one from the VM that it was in before.
        let may_have = matches!(
            self.definition.agent,
            AgentSetup::OnSeed | AgentSetup::OldSystem
        );
        self.had_agent.unwrap_or(may_have) && is_young(run, now)
    }

    /// What a run tells about the next one. It has to be written down while it goes on, because
    /// nobody knows any more what was heard once the host has gone down.
    pub fn learn_of_agent(&mut self, heard: &Heard) {
        if heard.agent.version.is_some() {
            self.had_agent = Some(true);
            self.agent_user = heard.agent.user.clone().or(self.agent_user.take());
        }
    }

    /// What it tells that no agent answered in a run until it `ended`: the guest may have lost the one
    /// that it had.
    pub fn learn_of_silence(&mut self, heard: &Heard, ended: UnixMillis) {
        let had_time = ended >= heard.run.time().after(BOOT);
        if heard.agent.version.is_none() && heard.greeted && !heard.lost_vsock && had_time {
            self.had_agent = Some(false);
        }
    }

    /// Where the first agent of the guest would come from.
    fn whence_agent(&self) -> &'static str {
        match self.definition.agent {
            AgentSetup::OldSystem => {
                "berth installs none, because the disk was there before the VM, but its system may \
                 have one"
            }
            _ => "the guest installs it while it boots first",
        }
    }

    /// Why there is no agent although the guest had the time to start one.
    fn why_no_agent(&self) -> String {
        let name = &self.name;
        if self.had_agent == Some(true) {
            return format!(
                "it answered in an earlier run and has not in this one; `berth vm console {name}` \
                 may tell why"
            );
        }
        match self.definition.agent {
            AgentSetup::OnSeed => format!(
                "the guest has not taken it; it may have no cloud-init, or `berth vm console \
                 {name}` shows a line that begins with `berth:` and says why; {BY_HAND}"
            ),
            AgentSetup::Off => {
                let origin = self.definition.origins.get("agent.install");
                if let Some(by) = origin.and_then(|origin| origin.cut_by) {
                    return format!("{} allowed none when the VM was made", limits_of(by));
                }
                let whose = match origin.map(|origin| origin.from) {
                    Some(SettingOrigin::Project) => {
                        format!(" in the project {}", self.project.name)
                    }
                    Some(SettingOrigin::Node) => " for new VMs of this node".to_owned(),
                    Some(SettingOrigin::Fleet) => " in the fleet".to_owned(),
                    _ => String::new(),
                };
                format!("agent.install is off{whose}")
            }
            AgentSetup::NoSystem => format!(
                "the VM may start an installer, so berth has not set its guest up; {BY_HAND}"
            ),
            AgentSetup::OldSystem => format!(
                "the disk was there before the VM, so berth has not set its system up anew; \
                 {BY_HAND}, or make the VM with `--agent on`"
            ),
            AgentSetup::NoChannel => "the backend of the VM has no channel to the guest".into(),
            AgentSetup::NoPackages => {
                format!("the node had none to install when it made the VM; {BY_HAND}")
            }
        }
    }

    /// Completes what the node `heard` of the agent in this `run`. Without one the VM is down.
    pub fn agent_status(
        &self,
        run: Option<Incarnation>,
        mut heard: AgentStatus,
        now: UnixMillis,
    ) -> AgentStatus {
        if run.is_some() && heard.user.is_none() {
            heard.user.clone_from(&self.agent_user);
        }
        if heard.state != AgentState::Absent {
            return heard;
        }
        let is_first = self.had_agent.is_none();
        match run {
            Some(run) if self.expects_agent(run, now) => AgentStatus {
                state: AgentState::Starting,
                since: Some(run.time()),
                reason: is_first.then(|| self.whence_agent().into()),
                ..heard
            },
            None if self.expects_agent(Incarnation::new(now, [0; 10]), now) => heard,
            _ => AgentStatus {
                reason: Some(self.why_no_agent()),
                ..heard
            },
        }
    }
}

impl Node {
    /// Why berthd has no answer from the proxy of a VM that runs. Whoever comes right after the
    /// start is not turned away, because it takes a moment until the two know each other.
    pub fn no_proxy(&self, row: &VmRow, unit: &UnitState, error: BackendError) -> Problem {
        let is_young = (unit.incarnation).is_some_and(|run| is_young(run, self.deps.clock.now()));
        let is_lost = self.heard(row.id).is_some_and(|heard| heard.lost);
        if !is_young || is_lost {
            return vmm_problem(error);
        }
        let detail = format!(
            "{} has just started, and its proxy does not answer yet",
            row.name
        );
        Problem::new(ProblemCode::GuestStarting, detail)
    }

    /// Why nobody in the guest answers, for somebody who wanted to do something there.
    pub fn no_agent(&self, row: &VmRow, wanted: &str, error: &BackendError) -> Problem {
        let name = &row.name;
        let now = self.deps.clock.now();
        let problem = |detail| Problem::new(ProblemCode::AgentUnavailable, detail);
        let heard = self.heard(row.id);
        if heard.as_ref().is_some_and(|heard| heard.lost_vsock) {
            let detail = format!("the connection to the guest agent of {name} broke on the host");
            return problem(detail).with_hint(format!("`berth vm restart {name}` brings it back"));
        }
        let run = heard.as_ref().map(|heard| heard.run);
        let agent = heard.map(|heard| heard.agent).unwrap_or_default();
        let has_ssh = row.spec().forwards().any(|(_, _, forward)| {
            forward.protocol == Protocol::Tcp && forward.guest_port == SSH_PORT
        });
        let without = if has_ssh {
            format!("`berth vm ssh {name}` and `berth vm console {name}` need no agent")
        } else {
            format!("`berth vm console {name}` needs no agent")
        };
        match agent.state {
            AgentState::Connected | AgentState::Ready => {
                let detail = format!("cannot reach the guest in {name}: {}", error.message);
                problem(detail).with_hint(without)
            }
            AgentState::Lost if agent.version.is_some() => {
                let since = agent.since.unwrap_or(now);
                let reason = agent.reason.unwrap_or_default();
                let detail = match lasted(since, now) {
                    Some(time) => {
                        format!("the guest agent in {name} has not answered for {time}: {reason}")
                    }
                    None => format!("the guest agent in {name} has just gone: {reason}"),
                };
                problem(detail).with_hint(without)
            }
            _ if run.is_some_and(|run| row.expects_agent(run, now)) => {
                let detail = format!(
                    "the guest agent in {name} does not answer yet; the guest may still be starting"
                );
                Problem::new(ProblemCode::GuestStarting, detail).with_hint(without)
            }
            _ => {
                let mut why = row.why_no_agent();
                if row.had_agent.is_none() && run.is_some_and(|run| is_young(run, now)) {
                    why += "; if the guest has an agent of its own, it may still be starting";
                }
                let detail = format!(
                    "no guest agent has answered in {name}, so berth cannot {wanted}: {why}"
                );
                problem(detail).with_hint(without)
            }
        }
    }
}

/// For people, who do not count a day in seconds. `None` for a moment.
fn lasted(since: UnixMillis, now: UnixMillis) -> Option<String> {
    match now.0.saturating_sub(since.0) / 1_000 {
        ..2 => None,
        seconds @ ..120 => Some(format!("{seconds} s")),
        seconds @ ..7_200 => Some(format!("{} min", seconds / 60)),
        seconds => Some(format!("{} h", seconds / 3_600)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_told_in_the_unit_that_people_would_choose() {
        for (seconds, expected) in [
            (0, None),
            (2, Some("2 s")),
            (119, Some("119 s")),
            (120, Some("2 min")),
            (7_200, Some("2 h")),
        ] {
            let said = lasted(UnixMillis(5_000), UnixMillis(5_000 + seconds * 1_000));
            assert_eq!(said.as_deref(), expected, "{seconds}");
        }
    }
}
