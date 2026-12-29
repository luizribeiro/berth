# Storage and portability

Check `roost storage capabilities` on the source and destination and compare the
backend offers with `roost node capabilities`. An older node that omits a pool
capability leaves its status unknown. A node that cannot run its isolated image
inspector reports the affected capabilities as unavailable. A successful pool
usage query measures free space. It does not test write permission, reserve
blocks or promise that two files can share blocks.

## Getting a bootable image

Use [image pull or import](guide/images.md) with a trusted source and its
published digest. A Linux node probes its native worker on startup. If the
worker cannot run, the affected pool capabilities stay unavailable.

On Apple Silicon the standard package boots existing raw volumes. On
Darwin 27 it also accepts verified images if its [bundled worker](experiments/image-worker.md)
passes the startup probe. In the [Debian walkthrough](guide/start.md),
the node inspects the QCOW2 file and creates an independent writable
raw disk. Both Mac backends can boot this format. Keep space for the source, the
expanded image and the VM disk even when the filesystem supports sparse files
or copy-on-write clones.

## Choosing a disk

| Use | Behavior | Check before relying on it |
| --- | --- | --- |
| Blank raw volume | The host sets the file length. Holes read as zero on a sparse filesystem. | Check available space as the guest writes. Filesystem quotas, allocation and compression affect actual consumption. |
| Ordinary image on an overlay-capable backend | The new writable qcow2 layer refers to the immutable base by digest. | Check `storage.overlay` and `disk.overlay`. Keep the base available. A copied overlay still needs its base. |
| Backend without overlays or [portable ARM64 profile](guide/portability.md#hardware-profiles) | A new image-backed disk becomes an independent raw disk. | Check `disk.materialize` and `storage.materialize`. Roost still retains source images named by a VM specification. |
| Managed volume copy | Linux tries a reflink. macOS tries a native file clone for a regular mode-0600 source. Files that cannot share blocks may need space for a full copy. | Check `storage.copy`. The clone strategy depends on the actual source and destination filesystems. |
| Named image conversion | A new image has its own digest and name. The new qcow2 format has no backing file. | Check `storage.convert`, the image size limit and available space. Conversion does not capture changes in a VM's writable disk. |

Use `roost image convert SOURCE --format raw --as NEW` or
`roost image convert SOURCE --format qcow2 --as NEW`. Optionally specify
`--storage POOL`. The node verifies the source digest, rechecks the source
before committing the name and refuses to replace a destination. The source
must be ready locally. The operation requires read and use on the source,
import and read on the destination, and use of the selected pool. Export
with `roost image export NEW FILE` to a path that does not exist.

Expansion accepts clean, standalone qcow2 v3 images with standard L2 entries
and uncompressed or DEFLATE data. Roost rejects external data files, backing
paths and encrypted image headers on import. A Zstandard or extended-L2
image may pass header inspection for use as a QEMU base but cannot be expanded.
Supply a verified raw image or a compatible standalone qcow2 image for portable
provisioning. Never pass an untrusted image to an unrestricted converter.

Allow space for two copies of the converted bytes during staging and admission,
in addition to the original and any existing guest disks. For raw output,
budget for the entire virtual disk. The image size limit applies to the output
too. The raw-to-qcow2 writer skips zero clusters, but the format metadata can
make a small or dense image larger. Roost can retain unnamed conversions in
its verified content cache until unused content is collected.

## Capacity and growth

The default pool ledger charges VM-owned disks at their full virtual size.
Attached volumes and other pools do not receive the same reservation.
A sparse file or reflink saves physical space now. Later writes can consume
the full logical length. Track actual pool free space, including space shared
with other pools on the same filesystem.

For a disposable standalone volume, try the following in an isolated instance.

```sh
roost volume set growth-test --size 1G
roost volume set growth-test --size 2G --dry-run
roost volume show growth-test
roost volume set growth-test --size 2G
roost volume show growth-test
```

The dry run leaves the volume at 1 GiB. The committed change makes it 2 GiB.
Roost refuses a shrink. The host can extend a raw file without a hypervisor.
For a running VM, visibility depends on `disk.grow` and a successful backend
resize. Otherwise check again after a stop and start. Growing an overlay
requires a capable backend and writable attachment. A guest partition or
filesystem can still need an explicit expansion inside the guest.

## Interchange experiments

On Linux with Python 3 and `qemu-img`, run the following from a checkout.

```sh
cargo build -p roost -p roostd
scripts/check-storage-interop
```

This starts a disposable fake node with a private socket and creates a synthetic
16 MiB disk. No guest boots. The script accepts no external disk paths.
With QEMU 11.1.2, six paths produced the same logical bytes as the original.

| External format | Staged by qemu-img | Converted and exported by Roost |
| --- | --- | --- |
| VMDK, VHDX, VDI | RAW | qcow2, checked with `qemu-img check` and compared |
| VMDK, VHDX, VDI | qcow2 | RAW, digest verified and compared |

These results cover single-file fixtures generated by the local QEMU tools.
Roost does not import VMDK, VHDX or VDI directly. The experiment says nothing
about third-party snapshots, split extents, encryption or guest bootability.

The [Mac experiments](experiments/macos-rc2.md) served qcow2 to VZ via an NBD helper
over a private Unix socket. Explicit flush behavior and power-loss durability
still need proof. Direct attachment through Roost is unverified. ASIF has
no completed test here. Before advertising it, verify sparse allocation,
growth, descriptor ownership, crash recovery and byte-exact portable export
on Apple hardware.

## Future storage drivers

Keep logical disk identity and guest-visible size independent of the pool
locator. A ZFS or LVM-thin driver would need evidence for clone isolation,
snapshot retention, growth and physical-space accounting. Shared filesystems
and distributed stores also need single-writer fencing across nodes and
recovery after losing a peer. An object store can hold verified immutable
content, but writable VM disks require a separate block interface with
tested ordering and durability. Advertise each operation only after the
driver can honor the same ownership and recovery checks as a local file.
