//! What a backend declares, it has to prove. What it does not declare, it has to refuse.

use anyhow::{Context, bail, ensure};
use libtest_mimic::{Completion, Trial};
use roost_caps::{Cap, Need, Offer, Rejections};
use roost_lower::{Lower, LowerInput, props};
use roost_spec::{CompleteSpec, RunStrategy, VmSpec};
use roost_types::{DeviceSlot, GiB, Name, Reach};
use roost_vmm_proto::{AgentCommand, ErrorKind, StopMode, StreamId, StreamKind, VmmCommand};

use crate::{
    bench::{Bench, LowerOf, Shape, Vm, offer},
    cases::Case,
    report::Report,
};

/// These can be requested at placement without being part of the resolved virtual hardware.
const NEVER_NEEDED: [Cap; 4] = [
    Cap::DirectKernel,
    Cap::CpuWeight,
    Cap::GuestPanicEvent,
    Cap::DiskMaterialize,
];

pub fn refusal<B: Bench>(report: &mut Report, cap: Cap, offer: Option<&Offer>) -> Trial {
    let offered = offer.is_some_and(|o| o.caps.contains(&cap));
    report.trial(
        format!("refusal::{cap}"),
        "refusal",
        [],
        [cap.key()],
        move || {
            if offered {
                return Ok(Completion::ignored_with(format!("the host offers {cap}")));
            }
            is_refused::<B>(cap)
        },
    )
}

pub fn trial<B: Bench>(
    report: &mut Report,
    cap: Cap,
    offer: Option<&Offer>,
    cases: &[Case],
) -> Trial {
    let name = format!("capability::{cap}");
    if offer.is_some_and(|o| o.has(cap).is_err()) {
        return report.trial(name, "refusal", [], [cap.key()], move || {
            is_refused::<B>(cap)
        });
    }
    let mapped = cases
        .iter()
        .any(|case| case.shows.contains(&cap) && offer.is_none_or(|o| case.lacks(o).is_none()));
    if !mapped && let Some((_, what)) = B::SHOWN_ELSEWHERE.iter().find(|(shown, _)| *shown == cap) {
        return report.trial(name, "external", [cap.key()], [], move || {
            Ok(Completion::ignored_with(format!("not shown here: {what}")))
        });
    }
    report.trial(name, "mapping", [cap.key()], [], move || {
        ensure!(
            mapped,
            "the backend declares {cap}, and no case shows that it is true"
        );
        Ok(Completion::Completed)
    })
}

fn names(rejections: &Rejections, cap: Cap) -> bool {
    let mut reasons = rejections.0.iter();
    reasons.any(|reason| reason.needs == Need::Cap(cap) && !reason.hint.is_empty())
}

pub fn is_refused<B: Bench>(cap: Cap) -> anyhow::Result<Completion> {
    let facts = B::facts()?;
    let offer = offer::<B>()?;
    let mut insists = VmSpec::default();
    let require = &mut insists.placement.require;
    require.capabilities.insert(cap.into());
    let insists = CompleteSpec::built_in(insists);
    ensure!(
        names(&offer.refuse(&insists.needs()), cap),
        "{cap} is missing, and nobody refused a VM that insists on it"
    );
    if NEVER_NEEDED.contains(&cap) {
        return Ok(Completion::Completed);
    }
    let run = CompleteSpec::built_in(VmSpec {
        run_strategy: Some(RunStrategy::RerunOnFailure),
        ..VmSpec::default()
    });
    if names(&offer.refuse(&run.needs()), cap) && cap == Cap::GuestShutdownEvent {
        return Ok(Completion::Completed);
    }

    let mut spec = props::example(facts.host.arch);
    spec.disks[1].boot_order = Some(1);
    spec.cpu_model = props::named_cpu();
    spec.nested = cap == Cap::Nested;
    if cap == Cap::ReachInternet {
        spec.nics[0].reach = Reach::Internet;
    }
    let input = LowerInput {
        spec: &spec,
        facts: &facts,
    };
    let command = asking(cap);
    match LowerOf::<B>::lower(&input) {
        Err(rejections) if names(&rejections, cap) => return Ok(Completion::Completed),
        _ if command.is_some() => {}
        Err(rejections) => bail!("{cap} is missing, and the refusal says only: {rejections}"),
        Ok(_) => bail!("{cap} is missing, and nobody refused what needs it"),
    }

    let command = command.context("nothing asks for it")?;
    let no_vm = Shape::small().refused(&offer);
    if !no_vm.0.is_empty() {
        let reason = format!("no VM that could ask for it can run: {no_vm}");
        return Ok(Completion::ignored_with(reason));
    }
    let mut vm = Vm::boot(&mut B::new(&Shape::small())?)?;
    let before = vm.state();
    let reply = vm.request(command)?;
    ensure!(
        matches!(&reply, Err(error) if error.kind == ErrorKind::Unsupported(cap)),
        "{cap} is missing, and what needs it was answered with {reply:?}"
    );
    ensure!(vm.state() == before, "the refused command had an effect");
    vm.finish()?;
    Ok(Completion::Completed)
}

fn asking(cap: Cap) -> Option<VmmCommand> {
    let commands = [
        VmmCommand::Pause,
        VmmCommand::Reset,
        VmmCommand::Stop(StopMode::Acpi),
        VmmCommand::Agent(AgentCommand::Report),
        VmmCommand::GrowDisk {
            disk: DeviceSlot::disk(&Name::root_disk()),
            size: GiB(2),
        },
        VmmCommand::OpenStream {
            stream: StreamId(0),
            kind: StreamKind::Serial { port: 0, replay: 0 },
        },
    ];
    commands
        .into_iter()
        .find(|command| command.needs() == Some(cap))
}
