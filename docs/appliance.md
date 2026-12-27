# The appliance

An image for a disk that turns a machine, or a VM, into a node of berth. There is nothing to log in
to: no shell, no SSH, no console login and no package manager. Whatever a node does is done through
berth's API, with a key that the node knows.

## Try it

Both programs need `/dev/kvm`, but no root and no network of their own on the host. `fleet-demo` also
needs 9 GB of memory and a login with systemd, because its home node is a service of your user.

```sh
nix run .#appliance-vm              # one appliance, reached through a UDP port of 127.0.0.1
nix run .#fleet-demo                # a home node, a relay and three appliances
```

`appliance-vm` keeps its disk and the keys that it made in `$XDG_STATE_HOME/berth/appliance-vm` and
prints how to log in. `--fresh` starts over with an empty node, for which you first have to
`berth logout appliance-vm`. `fleet-demo` prints commands to type, and deletes everything when it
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
file in TOML, `berth.seed`, of at most 64 KiB. Everything later goes through the API.

To start a fleet, name its administrators. The private keys never go near the node:

```toml
[node]
name = "attic"
listen.iroh = "0.0.0.0:7845"

[node.fleet.admins.alice]
authority = "A2sX..."       # decides who belongs to the fleet; keep its private key offline
devices.laptop = "A3zy..."  # signs alice's commands
```

To join a fleet, put an invite from `berth fleet invite node` into it. It works once, and until it is
used, whoever reads it can use it:

```toml
joinToken = "..."

[node]
name = "cellar"
```

`node` takes the same settings as `/etc/berth/node.toml` on any other host, except for `storageRoots`,
`backupRoots`, `manifest` and `fleet.joinTokenFile`, because nobody can put files and directories into
the appliance, or mount another disk there.
Without `listen.iroh` the node only dials out, and is reached through the fleet's relay. With `0.0.0.0`
it listens on every address, but tells nobody which ones it has. A node that others join, or that they
have to find without a relay, therefore needs its real address there, such as `192.0.2.10:7845`. Let
your DHCP server give the machine that address every time: berthd ends and starts again until it has
it, and nobody reaches the node in the meantime, not even through a relay.

The node finds the seed in one of two places:

- A partition or disk with the label `BERTH-SEED` and a FAT file system, with `berth.seed` in it. A
  USB stick made with `mkfs.vfat -n BERTH-SEED` will do. Once the node is in a fleet, it overwrites and
  deletes the file, if the medium can be written. A flash medium may keep an old copy all the same.
- The systemd credential `berth.seed`, for a VM: `-fw_cfg
  name=opt/io.systemd.credentials/berth.seed,file=berth.seed` in QEMU, or the same through SMBIOS.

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
berth login --at ADDRESS --user alice --device-key laptop.pem --direct 192.0.2.10:7845
```

## Update it

An update is a whole new system, which goes into the part of the disk that is free while the node
works on. Only an authority of the fleet can sign one. This builds it and gives it to a node, from any
machine where you are logged in:

```sh
nix build .#appliance-update --out-link update
berth node update attic update --authority-key authority.pem
```

The node restarts, and with it all of its VMs, so update one node after the other. The others keep
what was uploaded, as an image called `berth-appliance-...`, and need no second upload.

The new system is on trial until berthd answers and shows its fleet and its VMs, and until the machine
has an address again, if it had one before. If that does not happen within five minutes after berthd
started, or ten minutes after the machine did, in two attempts, the node starts the system from before
again. The same goes for one that does not get that far, or hangs. `berth node update` waits for the
outcome and says which it was, and so does `berth node list --output json` under `os.lastChange`.

To go back by hand, for example because the VMs do not run well on the new version:

```sh
berth node rollback attic
```

The VMs, keys and settings in `/var` are not part of this: they stay as they are, and an older berthd
that cannot read what a newer one wrote does not get well, so the newer one comes back.

What a node refuses, whatever berthd on it says:

- A system that no trusted key signed. Those keys are the authorities that the fleet had when the node
  got into it. A node never changes them later: when `berth fleet authority` replaces a key, the node
  still trusts the old one, and takes no update from the new one until you install it again.
- A system that was signed before the last one that it took. Nobody can bring an old version with
  known holes back, except for the one that is still on the disk.
- A system that is made of an older berth or an older nixpkgs than the one that runs, also if it never
  took an update and you once signed that system for another node. If you want it, say so with
  `berth node update --older`. Such a signature is good for this one node. If you build the image in a
  flake of your own, let it count too:

  ```nix
  berth.appliance.sources.mine = self.lastModified;
  ```

- Bytes other than the signed ones, and a system for which its disk has too little space. 1 GiB always
  stays free. The system from before is still there after that, so you can go back to it.

## What is on the disk

| Partition              | Size             | Content                                         |
| ---------------------- | ---------------- | ----------------------------------------------- |
| `berth-esp`            | 512 MiB          | systemd-boot, and the kernel, initrd and command line in one file |
| `store-verity`,`store` | 24 MiB, 2 GiB    | the system, read-only, and the hashes of its blocks |
| the same two again     | the same         | the version from before, or empty               |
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
- An installer, Wi-Fi, and fixed addresses without DHCP.
- Firmware files for hardware that needs them to work, such as some network cards.
- The Raspberry Pi and other aarch64 machines.
