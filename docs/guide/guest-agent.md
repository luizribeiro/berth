---
title: The guest agent
description: Run commands and reach services without forwarding ports, and decide what to install on an existing system disk.
---

With the Roost agent running inside the guest, you can run commands, update SSH keys and reach services even on a VM created with `--network none`. The agent runs as root and talks to the host over vsock.

## Check whether it's ready

Use [`my-first-vm`](/docs/start/#create-the-vm) on Linux or Apple silicon with the local instance selected. Start it with `roost vm start my-first-vm` if it's stopped. Check the agent line and ask the guest for its kernel version.

```sh
roost vm show my-first-vm
roost vm exec my-first-vm -- uname -a
```

With the standard Linux KVM or Mac VZ package, cloud-init installs the agent at first boot from a disk Roost attaches to the VM. No download is needed inside the guest.

The installer checks `ID` and `ID_LIKE` in `/etc/os-release` for Debian, Ubuntu, Fedora, RHEL, SUSE, openSUSE, Arch or Alpine. It needs the matching package manager. On OSTree systems, include the agent in the image. Check [image requirements](/docs/images/#choose-an-image) separately.

On [Apple silicon](/docs/macos/), VZ can carry SSH over the agent channel even with no network card. QEMU/HVF can supply cloud-init data but has no agent channel. Use `roost vm log NAME` or attach with `roost vm console NAME` if the guest is configured for serial login.

| Agent status | What to do |
| --- | --- |
| `ready` | Run commands or [connect to a service](/docs/networking/). SSH also needs a server and valid login credentials. |
| `not there yet` | Wait for boot. Debian and Ubuntu can take two minutes with `--network none`. |
| `none: the guest has not taken it` | Look for a line beginning with `roost:` in `roost vm console my-first-vm`. Check whether the image includes cloud-init. |
| `none: agent.install is off` | Check the [installation setting](#choose-what-to-install). |
| `none: the node had none to install` | Check whether a custom runtime bundle omitted the guest agent packages. |

## Run a command as a guest user

`vm exec` normally runs as root. Select the guest's `me` account to read the file from the first guide. If you skipped creating `hello`, use `pwd` in place of `cat hello`.

```sh
roost vm exec my-first-vm --user me --cwd /home/me -- cat hello
```

Arguments after `--` go directly to the program. For shell syntax, run a shell explicitly. Use `--tty` for interactive commands. [`vm exec`](/docs/reference/cli/vm/exec/) returns the command's exit code. Here `--no-wait` means to fail if the guest isn't ready.

## Change an SSH key

With the guest agent, `roost vm set my-first-vm --ssh-key eva.pub` can add a trusted public key without a reboot. Substitute your key file. Compare `ssh-keygen -lf eva.pub` with `roost vm exec my-first-vm -- ssh-keygen -lf /run/roost-guest/ssh/me`. Check `vm show` for a `guestSettings` problem if the new key hasn't arrived.

The agent sets the keys again each time the VM or its guest starts. `roost vm ssh` waits for that for up to 30 seconds after the start, because the guest's SSH server can be up a few seconds earlier. If the guest takes longer to start, the command waits up to eight seconds more once the SSH server answers. If a new VM refuses the first login all the same, try again a few seconds later. With `--no-wait` the command tries right away.

Use `roost vm set my-first-vm --remove-ssh-key eva.pub` to withdraw that key. A key present at first boot can also remain in the guest's `~/.ssh/authorized_keys`. Remove it there too if you need to revoke access.

## Authorize keys from your SSH agent

Run `ssh-add -l` to check which keys your SSH agent offers. If you trust **every** key on that list to log in to the guest, choose one of these commands.

To update the VM from the [first guide](/docs/start/#create-the-vm), run

```sh
roost vm set my-first-vm --authorize-agent-keys
```

To authorize the keys when creating a new VM, run

```sh
roost vm create dev --image debian-13 --user me --authorize-agent-keys
```

Roost asks the agent at `SSH_AUTH_SOCK` on the machine running the CLI for its public keys once. It saves new keys with their SHA256 fingerprints as names and preserves the keys and restrictions already in the VM spec. It never copies private keys or forwards the agent. If the agent is missing, unreachable or empty, the command fails before changing the VM. To authorize just one key, use `--ssh-key FILE.pub`.

On `vm set`, remove keys or replace the list in a JSON patch in a separate command. Without the Roost guest agent, the guest normally reads keys only at first boot.

Unloading a key or closing your agent leaves guest access in place. Loading another key doesn't grant it access until you run the command again. To revoke an imported key, find its fingerprint in `roost vm show my-first-vm` and pass it to `roost vm set my-first-vm --remove-ssh-key FINGERPRINT`. Substitute `dev` if you created a new VM. Check the guest's `~/.ssh/authorized_keys` for a first-boot copy and remove it there too.

## Supply first-boot instructions

To give cloud-init your own instructions, pass `--user-data FILE` at creation. The file takes over account and login setup. You can't combine it with `--user`, `--ssh-key` or `--authorize-agent-keys`. If it disables vendor data, cloud-init also skips the instructions that install the agent.

Keep secrets out of this file. Anyone with [`vm.credentials`](/docs/access/) can see stored user data. A [clone](/docs/virtual-machines/#clone-a-stopped-vm) can run first-boot instructions again, so make them safe to repeat.

## Choose what to install

Pass `--agent off` to `roost vm create` to skip installation. You can't change this setting on an existing VM. On a Mac, skip the agent if you want to [switch the VM from VZ to QEMU/HVF](/docs/portability/#change-the-backend) later. The VM can still boot. You can use its serial console or, on Linux, [reach services through ports on the host](/docs/networking/#publish-a-port-on-the-node). `vm exec` needs the agent.

Changing the default affects future VMs and leaves installed agents in place. On a shared host, [check which setting applies](/docs/settings/). Roost looks at the VM, project, node and fleet in that order.

## Booting an existing volume

Roost normally preserves the guest on an existing volume. It can still use an agent that's already there.

Setting `--agent on` or supplying cloud-init data such as a user or SSH key can cause cloud-init to treat the disk as a new machine. It can replace SSH host keys, the hostname and network settings. If you want to preserve the system, install the agent manually.

On a Linux host or an Apple silicon Mac matching the guest architecture, build the packages from the [Roost source checkout](/releases/).

```sh
nix build .#roost-guest-agent-packages
ls result
```

For x86_64 Debian, copy `roost-agent-x86_64.deb` into the guest, then run `apt install ./roost-agent-x86_64.deb` there as root. The packages are unsigned. Use a build you trust. For NixOS guests, see [the guest module](/docs/nixos/#build-a-guest-image).

## Decide who can run commands

The `vm.exec` permission lets someone run commands inside a VM. By default, anyone with it can run commands there as root. A guest administrator can restrict the agent in `/etc/roost/agent.toml` or remove it. The file lists the available limits. These settings apply to requests through the agent. They leave ports forwarded over the guest's network unchanged. A host administrator still controls the VM's disk and memory.

See [Roles and permissions](/docs/access/) to give a teammate access. The reverse direction, letting a guest ask the host to create VMs, requires a separate [grant](/docs/grants/).
