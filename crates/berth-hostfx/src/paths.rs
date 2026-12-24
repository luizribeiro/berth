use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

use berth_privd_proto::{HostMode, PoolId, SocketFile};
use berth_types::{Generation, InstanceName, Sha256, VmId, VolumeId};

/// Environment variables as a parameter, so path rules can be tested.
pub trait Env {
    fn var(&self, name: &str) -> Option<OsString>;
}

pub struct ProcessEnv;

impl Env for ProcessEnv {
    fn var(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }
}

/// The only place that knows where anything lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    mode: HostMode,
    instance: Option<InstanceName>,
    state: PathBuf,
    runtime: PathBuf,
    units: PathBuf,
}

impl Paths {
    pub fn new(_mode: HostMode, _instance: Option<&InstanceName>, _env: &dyn Env) -> Self {
        todo!()
    }

    pub fn mode(&self) -> HostMode {
        self.mode
    }

    pub fn instance(&self) -> Option<&InstanceName> {
        self.instance.as_ref()
    }

    pub fn state(&self) -> &Path {
        &self.state
    }

    pub fn runtime(&self) -> &Path {
        &self.runtime
    }

    /// Where unit files are written in user mode.
    pub fn units(&self) -> &Path {
        &self.units
    }

    pub fn daemon(&self) -> PathBuf {
        self.state.join("daemon")
    }

    pub fn database(&self) -> PathBuf {
        self.daemon().join("berth.db")
    }

    pub fn node_key(&self) -> PathBuf {
        self.daemon().join("node.key")
    }

    pub fn transport_key(&self) -> PathBuf {
        self.daemon().join("transport.key")
    }

    pub fn api_socket(&self) -> PathBuf {
        self.runtime.join("api.sock")
    }

    pub fn privd_socket(&self) -> PathBuf {
        self.runtime.join("privd.sock")
    }

    pub fn vm_state(&self, vm: &VmId) -> PathBuf {
        self.state.join("vm").join(vm.to_string())
    }

    pub fn generation(&self, vm: &VmId, generation: Generation) -> PathBuf {
        self.vm_state(vm).join("gen").join(generation.to_string())
    }

    /// A link to the generation that the units use.
    pub fn current(&self, vm: &VmId) -> PathBuf {
        self.vm_state(vm).join("current")
    }

    pub fn launch_file(&self, vm: &VmId, generation: Generation) -> PathBuf {
        self.generation(vm, generation).join("launch.bin")
    }

    pub fn exit_record(&self, vm: &VmId) -> PathBuf {
        self.vm_state(vm).join("exit.bin")
    }

    pub fn pool(&self, pool: &PoolId) -> PathBuf {
        self.state.join("pools").join(pool.0.as_str())
    }

    pub fn volume(&self, pool: &PoolId, volume: &VolumeId) -> PathBuf {
        self.pool(pool).join("volumes").join(volume.to_string())
    }

    pub fn image(&self, pool: &PoolId, digest: &Sha256) -> PathBuf {
        self.pool(pool).join("images").join(digest.to_string())
    }

    pub fn staging(&self, pool: &PoolId) -> PathBuf {
        self.pool(pool).join("staging")
    }

    fn vm_runtime(&self, vm: &VmId) -> PathBuf {
        self.runtime.join("vm").join(vm.to_string())
    }

    /// Only the VM's own account may enter.
    pub fn vm_private(&self, vm: &VmId) -> PathBuf {
        self.vm_runtime(vm).join("rt")
    }

    pub fn vm_socket(&self, vm: &VmId, socket: SocketFile) -> PathBuf {
        self.vm_private(vm).join(socket.file_name())
    }

    /// berthd may enter this one.
    pub fn vm_shared(&self, vm: &VmId) -> PathBuf {
        self.vm_runtime(vm).join("io")
    }

    pub fn control_socket(&self, vm: &VmId) -> PathBuf {
        self.vm_shared(vm).join("ctl.sock")
    }
}
