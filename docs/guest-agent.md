# The guest agent

The Roost guest agent runs as root in a virtual machine and does what the host asks:
shut down in order, run commands, reach ports on `127.0.0.1`, report addresses,
and apply the host name and the SSH keys that the host has for the machine. It
talks to the host over vsock, so it needs no network and opens no port on one.

Without an agent, the VM still boots. Guest commands and file transfers need
the agent. SSH and connections to guest services need another route, such as
a forwarded port on Linux.

On Apple silicon, VZ can talk to the ARM64 Linux agent even when the
guest has no network card. QEMU/HVF has no agent channel or port forwards.
A VM that has the channel on VZ
[cannot switch to QEMU/HVF](guide/portability.md#change-the-backend).

## How a new machine gets it

With the standard Linux KVM or Mac VZ package and agent installation enabled,
a new VM from a supported image gets a cloud-init disk with the packages below.
At first boot cloud-init installs the one that fits. Nothing is downloaded.
On the console a line that begins with `roost:` says how it went.

| `roost vm show` says of the agent | That is because |
| --- | --- |
| `not there yet` | the guest is still starting. `roost vm exec`, `ssh` and `connect --stdio` wait for it, unless they get `--no-wait` |
| `ready` | it is there, and the guest has booted |
| `none: the guest has not taken it` | the image has no cloud-init, there is no package for its distribution, or the installation failed |
| `none: agent.install is off` | somebody said so for this VM, or for its project, its node or the fleet |
| `none: the limits … allowed none` | no new VM could have it there |
| `none: the node had none to install` | the node's Roost installation came without the packages |
| `none: the VM may start an installer` | the first disk to boot from is blank or read-only, or a blank one comes after it. The data for cloud-init could answer an installer's questions. The VM gets it all the same if you name a user, a key or other data for cloud-init |
| `none: the disk was there before the VM` | the VM boots from a volume, whose system may have run before. See below |

None of these is a fault, and nothing else of the VM waits for the agent. An image
that has the agent keeps its own.

It takes as long as the image takes to boot, some ten seconds for most. The images of
Debian and Ubuntu wait two minutes for a network card if the VM has none
(`--network none`), and the agent comes after that.

A VM that you make from a volume that is there already, such as the disk of a deleted
VM, boots its system as it is, with the agent if it has one. To install it at the first
boot, make the VM with `--agent on`. cloud-init then takes the system for a new
machine: it makes new SSH host keys and the user of the image, sets the host name, and
writes its settings of the network anew, over changes that somebody made in its files.
Naming a user, a key or other data for cloud-init does the same. To keep the system as
it is, install the package by hand.

If the system stays as it is, it also finds the network card that it knows. Images such as
Debian's tie their network settings to the MAC address of the card that they first saw, so
the volume remembers which one the last VM had that ran the system on it, and the VM that
runs it next has the same. A `mac` in its spec counts more. A volume that no VM of Roost has
run from remembers nothing, for instance one that you filled by other means. `roost vm show`
tells the MAC address of each VM, and says if the guest has given its network card no
address.

A copy of such a VM is another machine than the original, like the copy of one that was made
from an image: it has a MAC address of its own, and cloud-init sets it up as a new one.

To make a VM without it, say `roost vm create --agent off`, or in its spec:

```json
{ "agent": { "install": "off" } }
```

For more VMs than one, a project, a node or the fleet says it. The first of them that
says something counts, unless the VM does itself:

```sh
roost access project set lab --agent off
roost node settings attic --agent off
roost fleet settings --agent off
```

`--agent none` takes it back. Where nobody may have the agent, or nobody may turn it
off, a limit says so. It holds for whoever asks, and a VM that says something else is
refused:

```sh
roost fleet settings --vm-agent off
roost fleet settings --project lab --vm-agent off
```

A node can have the same limit for itself, in its `node.toml`:

```toml
limits.agent.install = ["off"]
```

On NixOS that is `services.roost.node.limits.agent.install`.

All of that counts only when a VM is made: a VM that exists keeps what it has, and a
copy has what its original has.

User data of your own can say no as well, whatever the settings are. cloud-init then
takes nothing but your data from the disk:

```yaml
#cloud-config
vendor_data: { enabled: false }
```

`roost vm ssh` logs in as the user that the VM was made with. If it was made with keys
only, that is the user of the image, such as `debian`, `ubuntu` or `ec2-user`, and
`root` in a guest that has no such user.

## What it changes for the security of a machine

Whoever administers the host can read and change a guest's disk and memory
anyway. The agent gives them nothing new, but it makes it easy, and it does so
for more people: everybody who may use `vm.exec` on a machine is root in it.

The administrator of the guest can limit that in `/etc/roost/agent.toml`, or
remove the package, which does not come back at the next boot. The file names every
limit; if the agent starts without it, the host may do everything above. User data can
write it with `write_files`: at the first boot the agent answers nobody before cloud-init
has done that, unless the entry says `defer`. It keeps out users of Roost, not
whoever has the host's disks, and it counts for what comes through the agent: a port
that Roost forwards to the machine's network is open to them as before.

The `vm.process.read` privilege lets someone ask the agent for process names, user
and process IDs, CPU time and resident memory. Only the built-in admin role has
it by default. A custom role can have it without `vm.exec`. The agent omits
command arguments and environment variables, but names can still reveal what
you run. A sample contains up to 1,024 processes and says if more were present.
Guests with an older agent may lack this feature.

To turn off these requests, set `enable = false` under `[processes]` in
`/etc/roost/agent.toml`. Disabling `[report]` also prevents these requests.

The host asks every 30 seconds for a report: addresses, host name, kernel, disks and memory. Where
the guest has systemd-logind, the report also says whether somebody is logged in, other than on the serial
console, and whether something holds a block inhibitor for `idle` or `shutdown`, as `systemd-inhibit`
does. It names neither the person nor the program. The host cannot tell either way if the guest has no
logind, if its agent is older, or if `enable = false` under `[report]` turns off the whole report.

Inside the guest nobody gains anything: the agent answers to nobody but the
host. The socket in `/run/roost-guest` is for members of the group `roost-guest`,
which has none at first.

## Packages

There is one static binary, and a package of it for each family:

| Package       | For                                                                  |
| ------------- | -------------------------------------------------------------------- |
| `deb`         | Debian, Ubuntu and what descends from them                           |
| `rpm`         | Fedora, RHEL, AlmaLinux, Rocky, CentOS Stream, Amazon Linux, openSUSE |
| `pkg.tar.zst` | Arch and what descends from it                                       |
| `apk`         | Alpine                                                               |

For NixOS, import `nixosModules.roost-guest` and set
`services.roost-guest.enable = true`.

Nothing is published yet, so build them. `nix build .#roost-guest-agent-packages`
makes Linux packages for the architecture of your machine. On Linux,
`.#roost-guest-agent-release` builds both x86_64 and aarch64 packages with
checksums and an installer. They have no
signature. Copy the one that fits into the guest and install it as root:

```sh
apt install ./roost-agent-x86_64.deb                              # Debian
dnf install ./roost-agent-x86_64.rpm                              # Fedora
zypper install --allow-unsigned-rpm ./roost-agent-x86_64.rpm      # openSUSE
pacman -U roost-agent-x86_64.pkg.tar.zst                          # Arch
apk add --allow-untrusted ./roost-agent-x86_64.apk                # Alpine
```

Or copy all of `.#roost-guest-agent-release` and run `sh install-agent.sh`. It finds
out which package fits, takes it from its own directory or else from the
published release, compares the checksum, and installs it if the machine has
none or an older one. `ROOST_RELEASES` names another place to download from.

- **The service starts at once**, and again whenever it ends. If its package is
  updated, the new program takes over when nobody uses the old one, so an update
  may run through the agent itself. The same holds for removing it.
- **SSH**: the package adds `/run/roost-guest/ssh/%u` to the places where sshd
  looks for keys, in `/etc/ssh/sshd_config.d/50-roost.conf`. If somebody has set
  `AuthorizedKeysFile` to places of their own, it changes nothing and says what
  to add.
- **What stays after a removal** is the group `roost-guest`, settings that
  somebody has changed (on Debian all of them, until `apt purge`), and the empty
  file `/var/lib/roost/agent-installed`. It keeps an agent that somebody has
  removed from being installed again by the disk that sets up a machine.
- **Systems that change only as a whole**, such as Fedora CoreOS, need the
  package in their image.
