# The appliance

An image for a disk that turns a machine, or a VM, into a Roost node. There is nothing to log in
to: no shell, no SSH, no console login and no package manager. Whatever a node does is done through
Roost's API, with a key that the node knows.

## Try it

Both programs need `/dev/kvm`, but no root and no network of their own on the host. `fleet-demo` also
needs 9 GB of memory and a login with systemd, because its home node is a service of your user.

```sh
nix run .#appliance-vm              # one appliance, reached through a UDP port of 127.0.0.1
nix run .#fleet-demo                # a home node, a relay and three appliances
```

`appliance-vm` keeps its disk and the keys that it made in `$XDG_STATE_HOME/roost/appliance-vm` and
prints how to log in. `--fresh` starts over with an empty node, for which you first have to
`roost logout appliance-vm`. `fleet-demo` prints commands to type, and deletes everything when it
ends. With `--check` both test a temporary copy of themselves.

## Install it

`nix build .#appliance-image` makes a raw image of 2.7 GB, most of which is empty. Write it to the
disk of a machine with UEFI and an x86_64 processor, for example from a live system:

```sh
image=$(nix eval --raw .#appliance-image.file)
dd if="$image" of=/dev/DISK bs=4M conv=fsync status=progress
```

The disk needs at least 8 GB, and the first start uses all of it. The machine gets its addresses with
DHCP, on every wired network interface.

## Tell it who may use it

A node without configuration is a fleet of its own that nobody can use. Its first configuration is a
file in TOML, `roost.seed`, of at most 64 KiB. Everything later goes through the API.

To start a fleet, name its administrators. The private keys never go near the node:

```toml
[node]
name = "attic"
listen.iroh = "0.0.0.0:7845"

[node.fleet.admins.alice]
authority = "A2sX..."       # decides who belongs to the fleet; keep its private key offline
devices.laptop = "A3zy..."  # signs alice's commands
```

To join a fleet, put an invite from `roost fleet invite node` into it. It works once, and until it is
used, whoever reads it can use it:

```toml
joinToken = "..."

[node]
name = "cellar"
```

`node` takes the same settings as `/etc/roost/node.toml` on any other host, except for `storageRoots`,
`backupRoots`, `manifest` and `fleet.joinTokenFile`, because nobody can put files and directories into
the appliance, or mount another disk there.
Without `listen.iroh` the node only dials out, and is reached through the fleet's relay. With `0.0.0.0`
it listens on every address, but tells nobody which ones it has. A node that others join, or that they
have to find without a relay, therefore needs its real address there, such as `192.0.2.10:7845`. Let
your DHCP server give the machine that address every time: roostd ends and starts again until it has
it, and nobody reaches the node in the meantime, not even through a relay.

The node finds the seed in one of two places:

- A partition or disk with the label `ROOST-SEED` and a FAT file system, with `roost.seed` in it. A
  USB stick made with `mkfs.vfat -n ROOST-SEED` will do. Once the node is in a fleet, it overwrites and
  deletes the file, if the medium can be written. A flash medium may keep an old copy all the same.
- The systemd credential `roost.seed`, for a VM: `-fw_cfg
  name=opt/io.systemd.credentials/roost.seed,file=roost.seed` in QEMU, or the same through SMBIOS.

A seed can be corrected, and applies again at the next start, until the node belongs to a fleet that
somebody administers. From then on every seed is ignored, so a USB stick does not take a node over.
The node notes that within 15 seconds after it got into the fleet. If it loses power before, its next
start still applies another seed, which cannot replace the administrators or say who signs updates, but
can change the other settings of `node`.

A disk that somebody plugs in does not take the node over either: the node only uses the `/var` that is
on the same disk as its system. If another disk has the same version of the system, the node cannot
tell which of them is its own. It says so on the console and **does not start until you detach the
other disk**. None of this helps if the machine starts from the other disk, or if its own disk shows up
so late that the other one was the only one. So keep strangers away from the machine, and protect the
settings of its firmware.

The screen and the first serial port show the node's name, addresses and fleet, why a seed was
refused, and the command with which an administrator from the seed logs in:

```sh
roost login --at ADDRESS --user alice --device-key laptop.pem --direct 192.0.2.10:7845
```

## System images

The appliance verifies the system image against the authority keys it received
when it joined the fleet. Rotating fleet authorities leaves those keys unchanged.
It checks the image contents, signature, age and available disk space before
writing to the inactive system partition. Both system partitions share `/var`,
including VM disks, keys and settings.

## What is on the disk

| Partition              | Size             | Content                                         |
| ---------------------- | ---------------- | ----------------------------------------------- |
| `roost-esp`            | 512 MiB          | systemd-boot, and the kernel, initrd and command line in one file |
| `store-verity`,`store` | 24 MiB, 2 GiB    | the system, read-only, and the hashes of its blocks |
| the same two again     | the same         | the version from before, or empty               |
| `roost-var`            | the rest         | `/var`: the node's keys, its VMs and the journal |

The root directory is in memory and becomes read-only during the start, and so is `/etc`. Only `/var`
survives a restart. To reset a node, write the image again. The node then starts with an empty `/var`,
but what was in the old one stays on the disk until something overwrites it. Erase the disk first if
that matters.

`roost node list --output json` says under `os` which version of the image each node runs, whether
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
disk is lost, run `roost fleet revoke` for the node.

Not there yet:

- Secure Boot with your own keys, and a `/var` whose key is in the TPM.
- An installer, Wi-Fi, and fixed addresses without DHCP.
- Firmware files for hardware that needs them to work, such as some network cards.
- The Raspberry Pi and other aarch64 machines.
