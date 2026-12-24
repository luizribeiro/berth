use berth_caps::{CapReport, CapSet, HostFacts, PlatformFacts, Rejections};
use berth_lower::{
    Arg, BundleProgram, ControlPlan, LaunchPlan, LaunchProcess, Lower, LowerInput, NativePlan,
    ProcessRole, ReadError, SocketFile,
};
use berth_spec::GuestAbi;
use berth_types::MachineType;
use serde::{Deserialize, Serialize};

pub struct QemuLower;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QemuFacts {
    pub machines: Vec<QemuMachine>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QemuMachine {
    pub name: MachineType,
    pub deprecated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QemuArgv {
    pub args: Vec<Arg>,
}

impl NativePlan for QemuArgv {
    fn process(&self) -> LaunchProcess {
        LaunchProcess {
            role: ProcessRole::Vmm,
            program: BundleProgram::Qemu,
            argv: self.args.clone(),
        }
    }

    fn from_process(process: &LaunchProcess) -> Result<Self, ReadError> {
        Ok(Self {
            args: process.argv.clone(),
        })
    }

    fn control(&self) -> ControlPlan {
        ControlPlan::Qmp {
            control: SocketFile::Qmp,
            events: SocketFile::Events,
        }
    }

    fn caps(&self) -> CapSet {
        todo!()
    }
}

impl Lower for QemuLower {
    const ID: &'static str = "qemu";
    type Facts = QemuFacts;
    type Native = QemuArgv;

    fn interpret(_host: &HostFacts, _probe: &[u8]) -> Result<PlatformFacts<QemuFacts>, ReadError> {
        todo!()
    }

    fn declared(_facts: &PlatformFacts<QemuFacts>) -> CapReport {
        todo!()
    }

    fn lower(_input: &LowerInput<'_, QemuFacts>) -> Result<LaunchPlan<QemuArgv>, Rejections> {
        todo!()
    }

    fn readback(_native: &QemuArgv) -> Result<GuestAbi, ReadError> {
        todo!()
    }
}
