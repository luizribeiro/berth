# Roost

Roost is a virtualization platform written in Rust and inspired by Proxmox.
Run Linux VMs on a single machine or manage a fleet from one terminal.
Use `roost` to create and control VMs, `roostd` to run a node, and
`roostop` to watch the fleet.

> [!WARNING]
> **Roost is experimental.** We're iterating quickly. Expect breaking changes
> until 1.0, including changes to commands, APIs, configuration, and on-disk
> formats. You may need to start fresh. Use disposable VMs and keep independent
> copies of any data you care about.

Use trusted images and guests. Keep mutually untrusted tenants on separate
hosts. See [current limitations](#what-does-not-work-yet) and the
[hardening checklist](docs/untrusted-guests.md).

## Quick start

Try the dashboard with `roostop --demo` or follow the Linux example below
to boot your first VM. On Apple Silicon, start with the
[Mac guide](docs/macos.md) or [boot Debian 13 ARM64](docs/guide/mac-debian.md).
You can also [compare backends](docs/rc2-parity.md) or browse the
[guides and command reference](website/README.md) locally with
`just docs-serve` in the [development shell](#development-quickstart).

The following Linux example runs Roost as your own user, with nothing installed
and without root. It needs an x86_64 machine with systemd, access to `/dev/kvm`, and
[Nix](https://nixos.org/download/) with
[flakes](https://wiki.nixos.org/wiki/Flakes) switched on. Nix builds Roost from
source, which takes a while the first time. Run these commands from the repository root.

```sh
nix shell .#roost .#roost-node
unset ROOST_CONTEXT
export ROOST_INSTANCE=default
roostd user up
```

`ROOST_INSTANCE` selects the user daemon. With no context or instance selected,
`roost` on Linux uses the system daemon.

Create a VM from a cloud image of Debian. `--user` and `--ssh-key` say who may
log in. If you have no SSH key yet, `ssh-keygen -t ed25519` makes one.

```sh
roost image pull debian-13 \
  https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-amd64-20261217-2695.qcow2 \
  --sha256 439392024a2d372cd83d32f115196f3eec70436ae98a5d3adbf3f9232b1b4369
roost vm create web --image debian-13 --cpus 2 --memory 2G --disk 10G \
  --user me --ssh-key ~/.ssh/id_ed25519.pub
```

Then log in, run a command in it, or watch its console, which you leave with
Ctrl-] and a dot. The first two wait for some seconds, until the VM has booted:

```sh
roost vm ssh web
roost vm exec web -- uname -a
roost vm console web
```

`roost vm log web` shows what the console has shown, also once the VM is stopped or
has crashed, and with `--previous` what it showed the time before.

The VM keeps running when roostd stops or crashes, and its disk stays when you
stop it:

```sh
roost vm list
roost vm stop web
roost vm start web
```

A VM that you keep is protected from being deleted by mistake. This takes the
protection away and deletes the VM, and then stops roostd and deletes everything
that it has stored:

```sh
roost vm set web --protected off
roost vm delete web
roostd user down --stop-vms --purge
```

`roost --help` shows what else there is.

## Watch the fleet

Roostop is a read-only terminal dashboard. The `roostop` command uses the
same login, context and local instance as `roost`. Try a simulated fleet
with `roostop --demo`.

```sh
roostop
roostop --node attic
roostop --project lab --view vms
roostop --vm web --view processes
roostop --once
```

Press `1` through `6` for the overview, nodes, VMs, processes, storage and
recent operations. Use the arrow keys and Enter to go from a node to its
VMs and from a VM to its processes. Search with `/`, group by host with
`t`, and sort by CPU, memory, I/O or name with `c`, `m`, `i` or `n`.
Space freezes the display, Escape goes back, `?` shows the keys and `q` quits.
Redirecting output prints a single snapshot.

The graphs show measured host usage across reporting nodes. The fraction
under a graph counts the nodes contributing to it. A dash means a reading
is unavailable. CPU across nodes is
weighted by threads. For a VM or process, 100% is one busy thread. VM
memory includes what the hypervisor uses. ALLOC is the configured RAM.
Disk and network rates are bytes per second. Linux VM disk rates depend
on the host exposing cgroup I/O counters. On macOS, hosts report CPU,
memory and network usage. QEMU/HVF guests can show CPU, memory and disk
usage. VZ guests show allocations and guest processes when available,
with dashes for per-VM usage.

The process view asks [the guest agent](docs/guest-agent.md) for a bounded
sample only while the view is open. It requires `vm.process.read` on the
VM in addition to the right to see it. The numbers come from the guest.
Host measurements work without an agent where the backend supports them.

## Power and memory

`roost vm pause web` holds a running VM in memory. Check its phase with
`roost vm show web`. Use `roost vm resume web` to continue the same run.
Both operations require `vm.power` and a runtime supporting guarded pause.
The VM still owns its disks and consumes memory. Resume before asking it
to shut down gracefully. A disk fault or guest sleep can also pause a
guest. Check the reported reason before taking action.

A restart boots a fresh VM process. [Snapshots](#local-snapshots) and
[backups](#backups) preserve storage. Neither saves the memory of a running
guest. See [power and sleep](docs/vm-lifecycle.md) for backend tests and
experimental machine-state recovery.

## Changing a VM

You can add a disk, forward a port and give someone SSH access in one command.

```sh
roost vm set web --disk data=50G --forward 8080:80 --ssh-key eva.pub --autostart on
```

A running VM gets its new disks and ports when it restarts. Autostart at host boot
requires Roost to run as a system service.

`roost vm set` saves the SSH keys even if the guest is still starting.
[Roost's agent](#guests-with-roosts-agent) applies them without a restart.
When `roost vm show web` reports the agent as `ready`, delivery can still be in
progress. Check for a `guestSettings` problem. To confirm delivery for the user
`me`, look for the fingerprint from `ssh-keygen -lf eva.pub` in the output of
`roost vm exec web -- ssh-keygen -lf /run/roost-guest/ssh/me`.

To remove the disk, port and key, use the comment on the key or the public key
file. Roost keeps the removed disk as a volume.

```sh
roost vm set web --remove-disk data --remove-forward 80 --remove-ssh-key eva@laptop
```

Without the agent, the guest reads its keys only when it boots for the first time.
Those of its first boot are also in its own `~/.ssh/authorized_keys`, so remove a
lost key from that file too.

For a disk that the VM has, the size is the one to grow to. Nothing makes a disk smaller.

```sh
roost vm set web --disk root=40G
```

A running guest can see the new size at once if its VMM supports live growth. Otherwise
it sees it at the next start. A disk or volume on an image must be writable for the VMM
to make it larger. While it is read-only, `roost vm show` says how much space was
requested and warns that the guest may still see less.

The guest still has to make its partition and file system larger. Most cloud images do
that whenever they boot. In one that shall not boot now, it takes `growpart /dev/vda 1`
and, for ext4, `resize2fs /dev/vda1`.

`roost vm rename web shop` gives a VM another name. It stays the same VM with the same
rights and keys. A guest that has its host name from cloud-init takes the new one when it
boots the next time.

## Guests with Roost's agent

On Linux hosts, supported cloud images can install Roost's agent on first boot.
It gives you a shell, file transfers and access to guest services without a network
or forwarded port. On Apple Silicon, VZ can talk to an agent you install in the
guest. QEMU/HVF has no agent channel. See the [guest access matrix](docs/rc2-parity.md#boot-and-guest-access).

```sh
roost vm exec web -- uname -a
roost vm ssh web
roost vm cp site web:/srv
roost vm cp web:/etc/hosts .
roost vm connect web 8080
```

On Linux hosts the agent comes from a disk that Roost gives the VM, so the
guest downloads nothing. Supported distributions include Debian, Ubuntu, Fedora,
AlmaLinux, Amazon Linux, openSUSE, Arch and Alpine. `roost vm show web` tells how
the agent is, and if there is none, why not and what to do. A VM without it runs as
well, but Roost cannot run commands in it or copy files, and `roost vm ssh` and
`roost vm connect` reach only the ports that are forwarded, such as with
`--forward 2222:22`.

`roost vm create --agent off` makes a VM without the agent, and a project, a node or
the fleet can say that for all of their new VMs. A VM that you make from a volume
which exists already boots its system as it is, and gets the agent only with
`--agent on`. [More about the agent](docs/guest-agent.md) also tells what it means for
the security of a guest, and has packages for guests that exist already.

The image of a small NixOS has the agent built in:

```sh
nix build .#roost-guest-image --out-link nixos.qcow2
roost image import nixos nixos.qcow2
roost vm create box --image nixos --cpus 1 --memory 1G --disk 8G \
  --ssh-key ~/.ssh/id_ed25519.pub
```

A NixOS guest of your own gets it from the module `nixosModules.roost-guest`,
with `services.roost-guest.enable = true`.

`roost image export nixos copy.qcow2` saves the original image, without the
changes made inside a VM. It needs both `image.read` and `image.use` on the
named image. Roost checks the length and SHA-256 digest before creating the
destination file and refuses to overwrite an existing file.

To keep an independent image in another format on the same node, use a new
name for each conversion.

```sh
roost image convert nixos --format raw --as nixos-raw
roost image convert nixos-raw --format qcow2 --as nixos-sparse --storage fast
roost image export nixos-sparse nixos-sparse.qcow2
```

Conversion requires `image.read` and `image.use` on the source, `image.import`
and `image.read` on the new name, and `storage.use` on the selected pool
(`default` if omitted). The source must be ready on this node. Roost pins
its digest, keeps the guest architecture and refuses an existing destination.
The qcow2 writer omits all-zero data clusters. For qcow2 inputs, the same
format and temporary space limits apply as for portable disks below.

Inside a guest with the agent `roost` asks the guest's own host, which gives it the
rights of the VM. Only root and the members of the guest's group `roost-guest` can use it.

## What a VM reaches

This section covers Linux QEMU/KVM. For Apple Silicon, see
[networking on VZ and QEMU/HVF](docs/macos.md#scope).

By default a persistent VM can reach the internet and your local network.
The policy blocks direct access to the host. A disposable VM, including one
created by `roost sandbox run`, gets internet access only. Use `--reach` to
select a different policy.

| `--reach` | The VM reaches |
| --- | --- |
| `internet` | public addresses, and names through the resolver of your machine |
| `lan` | that, the network of your machine, and private networks behind your router |
| `all` | whatever your machine reaches, its VPNs and containers, and the machine itself |

```sh
roost vm set web --reach internet
roost vm stop web
roost vm start web
```

What listens only on 127.0.0.1 or ::1 of your machine is closed to every VM.

The local network is what lies at the interface through which your machine reaches the
internet. These need `--reach all`:

- the network of a second card that does not lead to the internet
- your own LAN, if the machine is its router
- private networks behind a VPN, also if that VPN carries everything

And these may be more open than you expect:

- A public address of your router is a part of the internet, so whatever the router
  shows there is open to every VM.
- Kubernetes and others rewrite addresses on their way out of the machine, and Roost sees
  only the ones that a VM asks for. On such a machine, give a VM `--reach internet`, or it
  reaches the services of the cluster.
- A VPN of IPsec often has no interface of its own, and then Roost cannot see it. A VM with
  `--reach lan` reaches the private networks behind it, so use `internet` there, too.

The log of a VM's network has a line for each address that was refused, and says why. With
the module for NixOS that is `journalctl -u 'roost-net@*'`, and otherwise:

```sh
journalctl --user -u 'roost-default-net@*'
```

## How VMs share a machine

Most VMs wait most of the time, so a node gives out four vCPUs for each of its CPU
threads. A single VM gets at most as many vCPUs as there are threads. This makes it two
for each thread, and 1 gives nothing out twice:

```sh
roost node settings NODE --cpu-overcommit 2
```

A lower number stops no VM. The node only takes no new ones until there is room.

Memory is given out once, without the part that the node keeps for itself: a sixteenth, from
256 MiB to 4 GiB. If your VMs use much less than they may, a node can take more of them:

```sh
roost node settings NODE --memory-overcommit 1.5 --host-reserve 2G
```

A node offers the extra memory only after the host has limited the VMs as a group.
A node running as your own user cannot set that limit and gives out memory only once.

Be careful with that. If all VMs together use more than there is, all of them can stand
still for minutes, and then the kernel kills one, which is for its guest as if somebody
pulled the plug. `roost vm stop <vm> --force` ends that sooner.

When the CPUs are all busy, every VM gets the same part of them. One with a higher weight
gets more, and one with a lower weight less. Everybody has 100, so `web` gets twice as
much as another VM here, and `builds` a quarter:

```sh
roost vm set web --cpu-weight 200
roost vm set builds --cpu-weight 25
```

That counts at once, also for a VM that runs. An idle CPU is for whoever wants it.
`roost fleet settings --vm-cpu-weight 200` sets the most that any VM may have. A guest that
makes VMs gives them at most 100, unless its grant says `--vm-cpu-weight`.

One project can fill a node with many small VMs. To keep room for the others, limit what all
VMs of a project may have together on each node, for all projects or for one:

```sh
roost fleet settings --node-vcpus 16 --node-memory 64G
roost fleet settings --project lab --node-vms 10
```

VMs that are off count as well. `roost settings show --project lab` lists every limit and who
set it.

## Local snapshots

Before experimenting inside a guest, shut it down cleanly and save a named
copy of its disks and EFI variables on the same node. RAM stays out of the
snapshot. Check for `storage.snapshot` on each pool the VM uses.

```sh
roost storage capabilities
roost vm stop web
roost vm set web --autostart off
roost vm snapshot create web before-test
roost vm snapshot list web
roost vm start web
```

To go back, stop the guest again. **Restoring discards current disk and
EFI changes** and keeps the saved copy available for another restore.
Take another snapshot first if you might need the current contents.

```sh
roost vm stop web
roost vm snapshot restore web before-test --yes
roost vm start web
```

Restoration keeps the VM's identity, permissions and current configuration.
It changes the guest generation ID where supported. Keep the original
backend, virtual hardware, disk layout, sizes and backing images available.
Changes to them may prevent a restore. An incomplete snapshot cannot be
restored. Retry deletion to remove any partial copies.

Use a stopped, unmanaged VM with autostart disabled, VM-owned disks and
no automatic deletion. Child VMs cannot use snapshots. If the VM has
pending changes or has never started, start and stop it once first.

Each snapshot counts its full virtual disk size
against the project's disk quota, even when the filesystem shares blocks.
A VM can have up to 32 local snapshots. Stop it and run
`roost vm snapshot delete web before-test --yes` to remove one.
Remove all local snapshots before moving or deleting the VM.

Snapshots share storage with the originals and receive no additional
encryption. Keep an encrypted backup on a separate disk for recovery
from storage failure.

## Backups

These examples use Linux. On Apple Silicon, see the [stopped ARM64 EFI
backup and restore procedure](docs/backups.md#back-up-a-mac-hosted-linux-guest).

A disk that breaks takes the VMs on it along. `roost vm backup` puts an encrypted copy of a VM into a
directory of its node, such as an external disk. Name the directory in
`~/.local/state/roost/default/node.toml`, and restart roostd:

```toml
backupRoots.usb.path = "/mnt/usb/roost"
```

Then make the recovery key once, best on a machine that is not a node, and put it on paper or into a
password manager. **Without this key nobody can open the backups, you included.**

```sh
roost backup init
roost vm backup web --stop            # shuts it down while the disks are read, and starts it again
roost backup list
roost vm restore web --as web-old     # beside it, or --over to put the disks back into it
```

**Roost makes no backups by itself yet**: there is one for each time that somebody typed this. A VM is
down while it is backed up. The backups can be restored on another node, and also without Roost: see
[Backups](docs/backups.md).

## On NixOS

The module runs Roost as a service of the system, in which each VM has an account
of its own:

```nix
{
  imports = [ inputs.roost.nixosModules.roost ];
  services.roost = {
    enable = true;
    # The ids of the users who may do everything with Roost, besides root.
    node.localAdmins = [ 1000 ];
    # The most that one VM may have here, whoever asks for it.
    node.limits.vm.memoryMib = 16384;
  };
}
```

It can also declare VMs, networks, disks and who may do what. A switch makes them,
next to what you make with `roost`: see [Declaring objects in Nix](docs/nix.md).

## Objects in a file

Without NixOS, a JSON file can declare the same objects:

```json
{
  "images": {
    "debian-13": {
      "source": { "url": "https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-amd64-20261217-2695.qcow2" },
      "sha256": "439392024a2d372cd83d32f115196f3eec70436ae98a5d3adbf3f9232b1b4369",
      "format": "qcow2"
    }
  },
  "vms": {
    "web": {
      "spec": {
        "cpu": { "vcpus": 2 },
        "memory": { "mib": 2048 },
        "disks": { "root": { "source": { "image": "debian-13" }, "size": 10 } },
        "nics": { "lan": { "forwards": { "ssh": { "hostPort": 2222, "guestPort": 22 } } } },
        "cloudInit": { "user": "me", "sshAuthorizedKeys": ["ssh-ed25519 AAAA..."] }
      }
    }
  }
}
```

```sh
roost apply diff --file lab.json     # what it would change
roost apply --file lab.json
```

A later run changes what is different in the file by then. Changing such an object by hand
needs `--force`. A VM or a volume that leaves the file stays, unless you say `--prune`; see
[what happens then](docs/nix.md#removing-an-entry).

[The schema of the file](crates/portable/api/schema/manifest.json) names every field, and an
editor can check the file with it. The spec of a VM in it is also what
`roost vm create --file` takes, and `roost vm set --file` takes a part of one.

For an editor that expects a schema for just a VM, select `VmSpec` from the manifest
schema. Replace `VmSpec` with any other name under `$defs` to select its schema. The API's
`ImageSpec` lives in [OpenAPI](crates/portable/api/openapi.json) under
`components.schemas`. The manifest uses `ManifestImage`.

```sh
jq '{"$schema", "$defs", "$ref": "#/$defs/VmSpec"}' crates/portable/api/schema/manifest.json > vm.schema.json
```

## Disks in another place

Roost keeps images and disks in its own state directory. For a pool on another disk, name a
directory above it in the `node.toml` of the node, which `roostd` reads when it starts. For
your own roostd that is `~/.local/state/roost/default/node.toml`, and on NixOS it is
`services.roost.node.storageRoots`:

```toml
storageRoots = ["/srv/vms"]
```

```sh
roost storage set fast --path /srv/vms/fast
roost storage capabilities
roost volume set data --storage fast --size 100G
```

`roost storage capabilities` compares the operations each pool supports.
`unknown` means the node did not report that capability. Writes still depend
on filesystem health, permissions and free space. On Linux, volume copies try a
reflink first and fall back to copying data. A pool can create a qcow2 overlay
even when a particular VM backend cannot attach it. Check `roost node show` too.

For a VM with `placement.profile = "arm64-linux-v1"`, an image-backed disk
starts as an independent raw copy. This requires `disk.materialize` on the node
and `storage.materialize` on the pool. Use raw or a clean standalone qcow2 v3
image with standard L2 entries and either no compression or DEFLATE.
Zstandard images can be imported but cannot be expanded. Expansion
requires temporary space for two raw copies of the virtual
disk. The node's image size limit also applies to the raw bytes. The finished
disk can run independently. Roost retains the source image while the VM's
specification references it.

See [storage and portability](docs/storage-portability.md) for capacity
planning, growth, conversion limits and offline interchange tests.

## On a machine of its own

The appliance is an image for a disk: a whole operating system that does nothing but
run Roost. Try it in QEMU with
`nix run .#appliance-vm`, or read
[how to install it](docs/appliance.md).

## More than one machine

Use `roost node capabilities` to compare host architecture, guest
architecture, acceleration and backend capabilities. Compare pool
features with `roost storage capabilities`. Set `--backend` when a VM
requires a particular hypervisor, or `--prefer-backend` when compatible
alternatives are allowed. Changing a preference does not move a VM.

For an existing VM run `roost vm compatibility NAME`. For an ARM64 guest
intended to switch between VZ and QEMU, read the [portable guest
requirements](docs/rc2.md#testing-a-stopped-switch) before creating it.
Cross-backend switches require a stopped VM and explicit consent to
replace firmware variables. A dry run cannot verify the guest's fallback
bootloader. Keep a recovery copy.

Nodes form a fleet, and whoever is logged in to it reaches all of it from anywhere, also
from a laptop that runs no VMs. Begin on one node, and tell it where others reach it: a
free UDP port in `~/.local/state/roost/default/node.toml`, or
`services.roost.node.listen.iroh` on NixOS. `roostd user up` makes it read that file again.

```toml
listen.iroh = "192.0.2.10:7845"
```

Then become the administrator of a new fleet there, and let another node and a
laptop in. An invite works once, and whoever has it can use it, so treat it like a
password. With `-` in its place, the command asks for it.

```sh
roost fleet init            # on the first node
roost fleet invite node     # there too; prints an invite for the other node
roost fleet join -          # on the other node
roost fleet invite device   # on the first node again
roost login -               # on the laptop
```

A VM that names no place can go to any node of the fleet, and whoever controls that node can
read all of the VM: its memory, its disks, and the keys and user data that you gave to it. So
invite only machines that you trust with that. `roost fleet invite node --explicit-only` is for
the others: such a node gets only the VMs that name it. What you do with other nodes does not go
through it, unless you name it with `--via`. Then it sees what you send, and says what the names
of images mean.

On the laptop it does not matter from now on where a VM is. The other node still knows
nobody but its own administrator, who sees the VMs of that node alone, until somebody there
runs `roost login -` too.

```sh
roost node list
roost node capabilities
roost vm create web --image debian-13                # wherever it fits best
roost vm create db --image debian-13 --on attic      # on this node
roost vm list
roost vm console db
```

Add `--backend qemu` to require QEMU or `--prefer-backend qemu` to try it first
and allow another compatible backend. The same settings in a manifest are
`placement.require.backend` and `placement.prefer.backend`. Choose one.
With `--dry-run`, the plan shows which backend each eligible node would use.
A node checks its capabilities again at creation. An existing VM keeps its
backend when preferences change.

The fleet roster records the host architecture at join time. Signed updates carry the
current OS and architecture, free capacity, and the features and limits of each configured
backend. `roost node capabilities` shows a column for each node and backend. Read
`guest arch` to find which guests it accepts. A question mark means the node is offline,
the offer is blocked or stale, or the information is missing. A missing feature in an
otherwise readable offer counts as unavailable. Use `roost node show attic` for reasons,
`roost node capabilities -o json` for the original offers, and `roost storage capabilities`
for pool operations. Run a VM dry run to check combinations, permission and capacity.

Nodes and laptops that cannot reach each other meet at a relay, which sees who
talks to whom and nothing of what they say. One of your nodes runs it, on an
address that all of them reach. Give the node its settings with
`roost node settings <node> --file relay.json`:

```json
{
  "relay": {
    "bind": "0.0.0.0:8443",
    "url": "https://relay.example.org:8443",
    "tls": { "files": { "cert": "/etc/relay/cert.pem", "key": "/etc/relay/key.pem" } }
  }
}
```

The certificate has to come from a public authority, such as Let's Encrypt. If the relay
does not work, `roost node show <node>` on that node says so. Then tell the fleet about it, best before
you make invites, because they carry the address:

```sh
roost fleet relay set main --url https://relay.example.org:8443 --node NODE
```

While the relay is off, those who need it reach nobody, so a second one on another node is
worth having. A fleet uses all that it knows.

### Moving a stopped VM

To move `web` to another Linux QEMU/KVM node in the fleet, stop it first. A dry run lists
what would prevent the move, including checks on the destination when possible. It reserves
nothing.

```sh
roost vm stop web
roost vm move web --to attic --dry-run
roost vm move web --to attic
roost vm start web
```

The VM stays stopped through the move. It keeps its ID, project, owner, MAC addresses and
disk serials. Check `roost vm show web` for forwarded ports. The host address and port
number can change. The nodes copy the disks and UEFI variables over their authenticated
connection and verify them before handing over the VM. They need no shared storage. Allow
space on both nodes. The old node keeps its disks for seven days after confirmation. These
are for safety during handover and do not serve as a backup.

The VM must own its disks and have no pending changes. Temporary VMs, managed VMs, parents,
children and VMs with delegated rights or bound grants cannot move. You need permission to
configure and power the VM, create it in the same project on the other node, target that
node and use the storage and networking the VM needs there. If the VM exposes services
outside the host or uses nested virtualization, you also need those permissions there.

If the copy breaks off, run the same move again. A partial copy starts over. A verified
copy can be used as it is. Closing the terminal does not cancel the move. Before the old
node gives up the VM, you can run `roost vm move web --to attic --cancel` to keep it there.
If the destination has left the fleet, use its node ID in place of its name.

Once the old node gives up the VM, it retries delivery on its own. The VM may briefly be
absent from `roost vm list`. Bring both nodes back online and let them finish. Never force
an unlock or start a VM from the old disks.

### When a machine is gone

- After a reboot, a node that you run yourself is off until `roostd user up`. The VMs that ran
  before then start again.
- `roost fleet revoke` shuts a lost laptop or a stolen node out of all nodes at once.
  Whoever has a laptop can approve more devices with it. The command names those, and
  `--with-approved` shuts them out too.
- `roost node remove` takes a dead node out of the fleet. Its VMs were on its own disks, and
  Roost has no copies.
- The first node is the home node, which writes down every change of the fleet: who may do
  what, and who belongs to it. Without it all VMs go on, and nobody can change those things.
  If it never comes back, another node takes its place, for which you need the authority key
  that you have put away.

[When a machine is gone](docs/when-a-machine-is-gone.md) has the commands for each of these,
what comes back by itself, and what to prepare.

## More than one person

Whoever makes a fleet may do everything. Others get rights at a path, such as a project,
and everything below it. This lets ana do what she likes in the project `lab`, and nothing
anywhere else:

```sh
roost access project set lab
roost access user set ana
roost access acl set ana-lab --path /projects/lab --user ana --role operator
roost access acl set ana --path / --user ana --role tenant
roost fleet invite device --user ana     # for `roost login -` on her laptop
```

The role `tenant` is there because a VM also takes an image and a storage pool, and those are
in no project. It lets her use all of them and change none. To let her use only some, make one
entry with this role at `/images/debian-13` and one at `/storage/default`, for example, instead
of the one at `/`: her VMs need one of each. Roost chooses the node for her VMs, unless she is
also `operator` at `/nodes/attic` and says `--on attic`.

Ana says with `--project lab` where her VMs are. `roost access effective /projects/lab --user
ana` shows what she may do there, and `roost access role list` which roles there are.
`roost fleet settings --project lab --vm-memory 16G` limits how much each of her VMs may have.

## What does not work yet

On Linux the QEMU backend requires UEFI. There are no private VM networks.
To reach another VM on the same Linux machine, use `--reach all` and a port
forwarded on the machine's network address, such as
`--forward 192.0.2.10:8080:80`. Everybody on that network can reach the port.

Automatic backups, backups while a guest runs, graphical consoles,
device passthrough and the web UI are still pending. For a running guest,
the [live migration experiment](docs/experiments/live-migration.md) uses
two local QEMU processes. Fleet moves require a stopped VM.
On [macOS](docs/macos.md#scope) the boot modes, networking,
guest tools and disk formats depend on the selected backend and guest.

## Planned platforms

- The appliance on Raspberry Pi 4/5.
- A systemd daemon on any Linux distribution, using KVM with Cloud Hypervisor
  and QEMU backends.

Roost will be managed through a web UI, an HTTP API, a CLI and Nix.

## Packages

On Linux and Apple Silicon, install `roost` (the CLI and Roostop) and
`roost-node` (everything a node runs). `roost-dist`, `roost-node-dist` and the
guest outputs without the `roost-` prefix are temporary aliases.

Faster builds for tests are under `.#testPackages`. They still contain the
addresses of public relays that Roost never uses.

For the [experimental image workflow](docs/experiments/image-worker.md), pair
`roost` with `roost-node-wasmi-images` from the same checkout. Linux normally
uses the native worker. Stock Mac packages decline image intake.

`roost-bundle` is the Linux runtime bundle.

`roost-guest-agent-packages` are packages of the agent for virtual machines with
Debian, Fedora, openSUSE, Arch, Alpine and their relatives, see
[docs/guest-agent.md](docs/guest-agent.md).

## Development quickstart

The development environment is provided by a Nix flake. With
[direnv](https://direnv.net/):

```sh
direnv allow
```

Or without it:

```sh
nix develop
```

Common tasks are available through [just](https://github.com/casey/just):

| Recipe                    | Action                                               |
| ------------------------- | ---------------------------------------------------- |
| `just`                    | List recipes                                         |
| `just check`              | Run all checks (`nix flake check` and `just wasm`)   |
| `just dist-check`         | Build the packages to install and check them (slow)  |
| `just test`               | Run tests (`cargo nextest run --workspace`)          |
| `just test <package>`     | Build and run tests for one Cargo package            |
| `just fast`               | Test packages with uncommitted changes               |
| `just lint`               | Run clippy, denying warnings                         |
| `just fmt`                | Format the tree (`nix fmt`)                          |
| `just watch`              | Run [bacon](https://dystroy.org/bacon/) continuously |
| `just schema`             | Regenerate the schemas, backend guide and catalogues |
| `just docs-serve`         | Preview the [website and guides](website/README.md) locally |
| `just docs-check`         | Build the site and check the reference, examples and links |
| `just conformance <name>` | Run the VMM cases against `fake` or `qemu`           |
| `just features`           | List features, reference offers and tests             |
| `just e2e <file>`         | Run one end-to-end suite (Linux guest tests use KVM) |
| `just vm <name>`          | Run one test in virtual machines (needs KVM)         |

After a workspace build, `just fast` reuses the same Cargo features. With no
arguments it selects packages with staged, unstaged or untracked changes.
Add `--dependents` to include all packages that depend on them. Workspace
manifest, lockfile, toolchain or test configuration changes select all packages.
Pass a nextest filter to override selection, even on a clean checkout.
Try `just fast -E 'package(=roost-node) & binary(=admission)'` or
`just fast -E 'test(the_exit_code)'`.

Use `just features --feature vm.snapshot` to find the tests for a workflow,
or `just features --target vz-arm64 --missing-tests` to find gaps.
Browse the [feature index](docs/feature-index.md) to find commands, API
operations and the tests that exercise them, including gaps in coverage.
[How Roost features get built](docs/features.md) says what to change for a new
option, operation, command or test. See [testing Roost](docs/testing.md) for
running a selection, combining reports and adding a backend.

[Backend capabilities](docs/guide/backend-support.md) compares reference
configurations. Workspace tests check this page for drift. List scenarios
without a VM using `just conformance qemu --list`. To run one capability
and save its evidence, try
`just conformance fake --cap lifecycle.pause --report /tmp/pause.json`.

A mapping check locates a case. Look for a passing scenario to confirm
behavior, or a refusal to confirm a backend rejects an unsupported request.
The fake simulates a guest. QEMU conformance exercises Linux KVM. For
VZ and HVF, see the [Apple silicon lab](docs/experiments/macos-lab.md).

`just e2e cli exit_codes` exercises the CLI against a disposable daemon.
The `cli`, `mesh` and `smoke` suites need no guest images or QEMU bundle.
The runner builds the bundle by default and any extra images named on
the suite's `//! fixtures:` line. Use `//! fixtures: none` only for suites
that never start a VMM.

GitHub Actions runs the same recipes for every push to `main` or `ci/**` and
every pull request (`.github/workflows/ci.yml`). It finds end-to-end tests,
backends with conformance cases and VM tests by itself.

## Repository layout

See [the crate guide](crates/README.md) to choose a home for a new package.

```
crates/             workspace members
  backends/         VMM implementations
  bin/              executables including roost and roostd
  daemon/           services wired into roostd
  platform/         host, network, persistence and client libraries
  portable/         WebAssembly-compatible logic and contracts
  tests/            integration and conformance suites
xtask/              dependency rules and generated files
  layers.toml       the layer of every crate
nix/                flake-parts modules; flake.nix imports every file
  module/, guest/   NixOS modules for nodes and guests
  checks/, tests/   flake checks and VM tests, found by file name
docs/               user guides, engineering notes and hardware test results
website/            documentation site and generated reference tooling
flake.nix           flake entry point
rust-toolchain.toml pinned Rust toolchain, the single source of truth
Cargo.toml          virtual workspace, shared metadata and lints
```

Tool configuration lives at the root: `rustfmt.toml`, `clippy.toml`,
`deny.toml` (cargo-deny), `bacon.toml`, `justfile`, `.editorconfig` and
`.envrc` (direnv).

## License

Licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or
the [MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
