use roost_api::{Vm, VmSnapshot, VmSnapshots};
use serde_json::Value;

use crate::assert_vm_identity;

pub struct Snapshot<'a> {
    original: &'a Vm,
    selector: &'a str,
    pub saved: VmSnapshot,
}

async fn list(
    run: impl AsyncFn(&[&str]) -> Value,
    selector: &str,
    original: &Vm,
) -> Vec<VmSnapshot> {
    let result = run(&["vm", "snapshot", "list", selector]).await;
    let report: VmSnapshots = serde_json::from_value(result).expect("vm snapshot list");
    assert_eq!(report.vm.to_string(), original.metadata.id);
    report.snapshots
}

impl<'a> Snapshot<'a> {
    pub async fn create(
        original: &'a Vm,
        selector: &'a str,
        run: impl AsyncFn(&[&str]) -> Value,
    ) -> Self {
        run(&["vm", "snapshot", "create", selector, "saved"]).await;
        let mut snapshots = list(run, selector, original).await;
        assert_eq!(snapshots.len(), 1);
        let saved = snapshots.remove(0);
        assert!(saved.ready);
        assert_eq!(saved.name.as_str(), "saved");
        Self {
            original,
            selector,
            saved,
        }
    }

    pub async fn assert_unchanged(&self, run: impl AsyncFn(&[&str]) -> Value) {
        let saved = list(run, self.selector, self.original).await;
        assert_eq!(saved, std::slice::from_ref(&self.saved));
    }

    pub async fn restore(
        &self,
        run: impl AsyncFn(&[&str]) -> Value,
        stopped: impl AsyncFn() -> Vm,
    ) {
        run(&["vm", "snapshot", "restore", self.selector, "saved", "--yes"]).await;
        self.assert_unchanged(run).await;
        assert_vm_identity(self.original, &stopped().await);
    }

    pub async fn delete(self, run: impl AsyncFn(&[&str]) -> Value) {
        run(&["vm", "snapshot", "delete", self.selector, "saved", "--yes"]).await;
        assert!(list(run, self.selector, self.original).await.is_empty());
    }
}
