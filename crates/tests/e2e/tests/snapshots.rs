//! Local rollback of a Debian guest's persistent root and UEFI variables.
//! fixtures: debian-cloud-image
#![allow(clippy::unwrap_used)]

mod common;

use berth_api::{Vm, VmSnapshots};
use berth_e2e::fixture;
use berth_spec::VmPhase;
use common::{inside, leaves_nothing, ok, read, settled, start};

#[tokio::test]
#[ignore = "e2e"]
async fn guest_debian_can_restore_the_same_snapshot_twice() {
    let mut node = start(false).await;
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
        "--protected",
        "off",
    ];
    let web: Vm = read(&node, &create).await;
    let saved = "/sys/firmware/efi/efivars/BerthSaved-749a8f18-c785-4b82-a051-90b3ba0180eb";
    let later = "/sys/firmware/efi/efivars/BerthLater-749a8f18-c785-4b82-a051-90b3ba0180eb";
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
    ok(&node, &["vm", "snapshot", "create", "web", "saved"]).await;
    node.stop_daemon().await.unwrap();
    node.start_daemon().await.unwrap();

    let list = ["vm", "snapshot", "list", "web"];
    let snapshots: VmSnapshots = read(&node, &list).await;
    assert_eq!(snapshots.vm.to_string(), web.metadata.id);
    assert_eq!(snapshots.snapshots.len(), 1);
    assert!(snapshots.snapshots[0].ready);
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
        let restore = ["vm", "snapshot", "restore", "web", "saved", "--yes"];
        ok(&node, &restore).await;
        let restored = settled(&node, "web", VmPhase::Stopped).await;
        assert_eq!(restored.metadata.id, web.metadata.id);
        assert_eq!(restored.metadata.owner, web.metadata.owner);
        assert_eq!(restored.status.disks, web.status.disks);
        ok(&node, &["vm", "start", "web"]).await;
        assert_eq!(inside(&node, "web", &check).await, original);
    }

    ok(&node, &["vm", "stop", "web"]).await;
    let delete = ["vm", "snapshot", "delete", "web", "saved", "--yes"];
    ok(&node, &delete).await;
    assert!(read::<VmSnapshots>(&node, &list).await.snapshots.is_empty());
    ok(&node, &["vm", "delete", "web"]).await;
    leaves_nothing(node).await;
}
