---
title: The guest agent
description: Run commands and reach services without forwarding ports, and decide what to install on an existing system disk.
---

`berth-agent` runs as root inside a guest. It talks directly to the host over a virtual socket (**vsock**), a channel separate from the network, so you can use it while the guest network is down.

## Check whether it's ready

Use the [`web` VM](/docs/start/#boot-and-log-in) with the local instance selected. Start it with `berth vm start web` if it's stopped. Check the agent line and ask the guest for its kernel version.

```sh
berth vm show web
berth vm exec web -- uname -a
```

With a supported image, a new VM gets a disk with the agent packages and instructions for **cloud-init**, the program that prepares a guest on first boot. It installs the package for the guest distribution without downloading it. Supported cloud-init images include Debian, Ubuntu, Fedora, AlmaLinux, Amazon Linux, openSUSE, Arch and Alpine.

A virtual network card connects the guest to a network. A VM created with `--network none` has no card. The agent can still communicate with its host.

A **default** supplies a value when you haven't chosen one. A **limit** restricts the choices available. For example, a project can default to installing the agent, while a fleet administrator can require it.

| Agent status | What to do |
| --- | --- |
| `ready` | Run commands, SSH in, or [connect to a service](/docs/networking/). |
| `not there yet` | Wait for boot. Debian and Ubuntu can take two minutes with `--network none`. |
| `none: the guest has not taken it` | Look for a line beginning with `berth:` in `berth vm console web`. Check whether the image includes cloud-init. |
| `none: agent.install is off` | Inspect VM, project, node and fleet defaults for new VMs. |

## Run a command as a guest user

`vm exec` normally runs as root. Select the guest's `me` account to read the file from the first guide. If you skipped creating `hello`, use `pwd` in place of `cat hello`.

```sh
berth vm exec web --user me --cwd /home/me -- cat hello
```

Arguments after `--` go directly to the program. For shell syntax, run a shell explicitly. Use `--tty` for interactive commands. [`vm exec`](/docs/reference/cli/vm/exec/) returns the command's exit code. Here `--no-wait` means to fail if the guest isn't ready.

## Change an SSH key

With the guest agent, `berth vm set web --ssh-key eva.pub` can add a trusted public key without a reboot. Substitute your key file. Compare `ssh-keygen -lf eva.pub` with `berth vm exec web -- ssh-keygen -lf /run/berth-guest/ssh/me`. Check `vm show` for a `guestSettings` problem if the new key hasn't arrived.

Use `berth vm set web --remove-ssh-key eva.pub` to withdraw that key. A key present at first boot can also remain in the guest's `~/.ssh/authorized_keys`. Remove it there too if you need to revoke access.

## Supply first-boot instructions

To give cloud-init your own instructions, pass `--user-data FILE` at creation. The file takes over account and login setup. You can't combine it with `--user` or `--ssh-key`. If it disables vendor data, cloud-init also skips the instructions that install the agent.

Keep secrets out of this file. The `vm.credentials` permission lets a caller see stored user data. A [clone](/docs/virtual-machines/#clone-a-stopped-vm) can run first-boot instructions again, so make them safe to repeat.

## Choose what to install

Pass `--agent off` to `berth vm create` to skip installation. The VM can still boot. You can use its serial console and [reach services through ports on the host](/docs/networking/#publish-a-port-on-the-node), but `vm exec` needs the agent.

The installation preference comes first from the VM, then the project, node and fleet, in that order. [Check the effective settings](/docs/settings/) before changing a default. It affects future VMs. Turning off installation leaves any existing agent in place.

## Booting an existing volume

Roost normally preserves the guest on an existing volume. It can still use an agent that's already there.

Setting `--agent on` or supplying cloud-init data such as a user or SSH key can cause cloud-init to treat the disk as a new machine. It can replace SSH host keys, the hostname and network settings. If you want to preserve the system, install the agent manually.

Build packages on a Linux host matching the guest architecture.

```sh
nix build github:luizribeiro/berth#guest-agent-packages
ls result
```

For x86_64 Debian, copy `berth-agent-x86_64.deb` into the guest, then run `apt install ./berth-agent-x86_64.deb` there as root. The packages are unsigned. Use a build you trust. For NixOS guests, see [the guest module](/docs/nixos/#build-a-guest-image).

## Decide who can run commands

The `vm.exec` permission lets someone run commands inside a VM. By default, anyone with it can run commands there as root. A guest administrator can restrict the agent in `/etc/berth/agent.toml` or remove it. The file lists the available limits. These settings apply to requests through the agent. They leave ports forwarded over the guest's network unchanged. A host administrator still controls the VM's disk and memory.

See [Roles and permissions](/docs/access/) to give a teammate access. The reverse direction, letting a guest ask the host to create VMs, requires a separate [grant](/docs/grants/).
