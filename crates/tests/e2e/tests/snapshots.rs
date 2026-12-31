//! Local rollback of a Debian guest's persistent root and UEFI variables.
//! fixtures: debian-cloud-image
#![allow(clippy::unwrap_used)]

mod common;

use common::{inside, leaves_nothing, ok, read, settled, start};
use roost_api::Vm;
use roost_e2e::{Snapshot, Target, fixture};
use roost_spec::VmPhase;

#[tokio::test]
#[ignore = "e2e; shows vm.snapshot.create vm.snapshot.list vm.snapshot.restore vm.snapshot.delete storage.snapshot on kvm-x86_64"]
async fn guest_debian_can_restore_the_same_snapshot_twice() {
    let mut node = start(Target::Qemu).await;
    let file = fixture("debian-cloud-image");
    let import = [
        "image",
        "import",
        "debian",
        file.to_str().unwrap(),
        "--format",
        "qcow2",
    ];
    ok(&node, &import).await;
    let create = [
        "vm",
        "create",
        "web",
        "--image",
        "debian",
        "--memory",
        "1G",
        "--persistent",
        "--protected",
        "off",
    ];
    let web: Vm = read(&node, &create).await;
    let saved = "/sys/firmware/efi/efivars/RoostSaved-749a8f18-c785-4b82-a051-90b3ba0180eb";
    let later = "/sys/firmware/efi/efivars/RoostLater-749a8f18-c785-4b82-a051-90b3ba0180eb";
    let write = format!(
        r"set -e
        printf '\x07\x00\x00\x00saved' > {saved}
        head -c 1048576 /dev/urandom > /root/marker
        sync"
    );
    inside(&node, "web", &write).await;
    let check = format!(
        r"set -e
        test ! -e {later}
        sha256sum /root/marker {saved}
        cat /etc/machine-id /sys/class/dmi/id/product_uuid"
    );
    let original = inside(&node, "web", &check).await;
    ok(&node, &["vm", "stop", "web"]).await;
    let snapshot = Snapshot::create(&web, "web", async |args| read(&node, args).await).await;
    node.stop_daemon().await.unwrap();
    node.start_daemon().await.unwrap();

    let run = async |args: &[&str]| read(&node, args).await;
    snapshot.assert_unchanged(&run).await;
    let change = format!(
        r"set -e
        printf '\x07\x00\x00\x00later' > {later}
        test -s {later}
        echo later > /root/marker
        sync"
    );
    ok(&node, &["vm", "start", "web"]).await;
    for _ in 0..2 {
        inside(&node, "web", &change).await;
        ok(&node, &["vm", "stop", "web"]).await;
        snapshot
            .restore(&run, async || settled(&node, "web", VmPhase::Stopped).await)
            .await;
        ok(&node, &["vm", "start", "web"]).await;
        assert_eq!(inside(&node, "web", &check).await, original);
    }

    ok(&node, &["vm", "stop", "web"]).await;
    snapshot.delete(&run).await;
    ok(&node, &["vm", "delete", "web"]).await;
    leaves_nothing(node).await;
}
