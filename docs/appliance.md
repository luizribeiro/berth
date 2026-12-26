# The appliance

An image for a disk that turns a machine, or a VM, into a node of berth. There is nothing to log in
to: no shell, no SSH, no console login and no package manager. Whatever a node does is done through
berth's API, with a key that the node knows.

## Install it

`nix build .#appliance-image` makes a raw image of 2.7 GB, most of which is empty. Write it to the
disk of a machine with UEFI and an x86_64 processor, for example from a live system:

```sh
dd if=result/berth-appliance_0.1.0.raw of=/dev/DISK bs=4M conv=fsync status=progress
```

The disk needs at least 8 GB, and the first start uses all of it. The machine gets its addresses with
DHCP, on every wired network interface.

## What is on the disk

| Partition              | Size             | Content                                         |
| ---------------------- | ---------------- | ----------------------------------------------- |
| `berth-esp`            | 512 MiB          | systemd-boot, and the kernel, initrd and command line in one file |
| `store-verity`,`store` | 24 MiB, 2 GiB    | the system, read-only, and the hashes of its blocks |
| `_empty`, `_empty`     | the same         | space for the next version                      |
| `berth-var`            | the rest         | `/var`: the node's keys, its VMs and the journal |

The root directory is in memory and becomes read-only during the start, and so is `/etc`. Only `/var`
survives a restart. To reset a node, write the image again. The node then starts with an empty `/var`,
but what was in the old one stays on the disk until something overwrites it. Erase the disk first if
that matters.

`berth node list --output json` says under `os` which version of the image each node runs, whether
dm-verity still finds the system intact, and whether the root directory is read-only.

## Limits

**dm-verity finds damage, not an attacker who can write to the disk.** The hash that the system
partition must have is in the kernel image, and nothing checks the kernel image: it is not signed, and
the appliance does not use Secure Boot. Whoever can write to the disk can replace both. The same goes
for whoever controls the firmware of a machine or the options of a VM, because systemd takes additions
to the kernel command line from there. What dm-verity does give:

- A block that rotted, or that a program changed underneath the running system, is never used. Reading
  it fails, and `verity` becomes `corrupt`.
- Nothing that gets into a running node changes its system for longer than until the next start, as
  long as it cannot write to the disk as root.

**`/var` is not encrypted.** Whoever has the disk has the node's keys and the disks of its VMs. If a
disk is lost, run `berth fleet revoke` for the node.

Not there yet:

- Secure Boot with your own keys, and a `/var` whose key is in the TPM.
- Updates. The second slot is only reserved: an update today means to write the image again, which
  loses `/var`.
- An installer, Wi-Fi, and fixed addresses without DHCP.
- Firmware files for hardware that needs them to work, such as some network cards.
- The Raspberry Pi and other aarch64 machines.
