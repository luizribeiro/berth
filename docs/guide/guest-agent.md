---
title: The guest agent
description: Run commands and reach services without forwarding ports, and decide what to install on an existing system disk.
---

`berth-agent` runs as root inside a guest. It talks directly to the host over vsock, so you can use it while the guest network is down.

## Check whether it's ready

```sh
berth vm show web
berth vm exec web -- uname -a
```

A new VM gets a disk with cloud-init data and the agent packages. On first boot, cloud-init installs the package for the guest distribution without downloading it. Supported cloud-init images include Debian, Ubuntu, Fedora, AlmaLinux, Amazon Linux, openSUSE, Arch and Alpine.

| Agent status | What to do |
| --- | --- |
| `ready` | Run commands, SSH in, or [connect to a service](/docs/networking/). |
| `not there yet` | Wait for boot. Debian and Ubuntu can take two minutes with `--network none`. |
| `none: the guest has not taken it` | Look for a line beginning with `berth:` in `berth vm console web`. Check whether the image includes cloud-init. |
| `none: agent.install is off` | Inspect VM, project, node and fleet defaults for new VMs. |

## Choose what to install

Pass `--agent off` to `berth vm create` to skip installation. The VM can still boot. You can use its serial console and reach forwarded ports, but `vm exec` needs the agent.

The installation preference comes first from the VM, then the project, node and fleet, in that order. A limit can rule out a choice. Changing a default affects future VMs.

## Booting an existing volume

Roost normally preserves the guest on an existing volume. It can still use an agent that's already there.

Setting `--agent on` or supplying cloud-init data such as a user or SSH key can cause cloud-init to treat the disk as a new machine. It can replace SSH host keys, the hostname and network settings. If you want to preserve the system, install the agent manually.

Build packages on a host matching the guest architecture.

```sh
nix build github:luizribeiro/berth#guest-agent-packages
ls result
```

For x86_64 Debian, copy `berth-agent-x86_64.deb` into the guest, then run `apt install ./berth-agent-x86_64.deb` there as root. The packages are unsigned. Use a build you trust. For NixOS guests, see [the guest module](/docs/nixos/#build-a-guest-image).

## Decide who can run commands

By default, anyone with `vm.exec` on a VM can run commands there as root. A guest administrator can restrict the agent in `/etc/berth/agent.toml` or remove it. These settings apply to requests through the agent. A host administrator still controls the VM's disk and memory.

To grant a teammate access, review the role's privileges in [Users and permissions](/docs/access/).
