//! What the spec of a VM means. Whoever decides about a VM asks here first, so that all of them
//! decide about the same one.

use berth_api::{Problem, Vm};
use berth_spec::{CompleteSpec, Completed, SpecChange, VmSpec, resolve, rewrite};

use crate::WriteOptions;

/// The spec of a new VM with everything that nobody said.
pub fn complete(asked: &VmSpec) -> Result<Completed, Problem> {
    resolve(asked, &[]).map_err(Problem::unprocessable)
}

/// The spec that a VM would have after a change.
pub fn changed(stored: &Completed, change: SpecChange<'_>) -> Result<Completed, Problem> {
    rewrite(stored, change, &[]).map_err(Problem::unprocessable)
}

/// What a whole new spec means. A manager writes what its manifest says and nothing that it read, so
/// for it a value that happens to be the default is a choice like any other.
pub fn put<'a>(spec: &'a VmSpec, options: &WriteOptions) -> SpecChange<'a> {
    if options.manager.is_some() {
        SpecChange::Declared(spec)
    } else {
        SpecChange::Put(spec)
    }
}

/// The spec of a VM as its node shows it.
pub fn of_vm(vm: &Vm) -> Result<Completed, Problem> {
    let spec = CompleteSpec::try_from(vm.spec.clone());
    Ok(Completed {
        spec: spec.map_err(|error| Problem::unprocessable(vec![error]))?,
        origins: vm.status.origins.clone(),
    })
}
