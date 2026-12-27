---
title: Your first virtual machine
description: Boot Debian, log in over SSH, and keep the disk between runs, all from a Linux user account.
---

You'll run Debian inside a **virtual machine (VM)** named `web`. Your computer is the **host** and Debian is the **guest**. You'll see how to keep its disk between runs and how to delete it when you're done.

Roost ships two programs. You give commands to `berth`, the command-line interface (CLI). The background service, `berthd`, is the daemon that carries them out. A host running the daemon is a **node**.

This walkthrough uses x86_64 Linux. On an Apple silicon Mac, follow [Run Linux on macOS](/docs/macos/).

## Check your host

Use x86_64 Linux with systemd to run the service. Linux provides hardware virtualization through **KVM**, which your user must be able to access. The [Nix package manager](https://nixos.org/download/) builds the tools from the project's package definition, called a [flake](https://wiki.nixos.org/wiki/Flakes). Enable flakes and install the OpenSSH client on the host before continuing. Check from the account you'll use to run VMs.

```sh
uname -m
test -r /dev/kvm && test -w /dev/kvm && echo "KVM is accessible"
systemctl --user show-environment > /dev/null
ssh -V
```

Look for `x86_64` and `KVM is accessible`. The systemd check should finish quietly. The last line prints the SSH client version. If any check fails, see [Troubleshooting](/docs/troubleshooting/).

## Open a shell

Open a shell with the CLI and node tools. The first build can take a while. Run the remaining commands in that shell.

```sh
nix shell github:luizribeiro/berth#berth-dist github:luizribeiro/berth#berth-node-dist
```

## Start a node

If you opened a shell on the installation page, continue here. Run `berth --version` and `berthd --version` on the host. Check that the versions match. If your build differs from the [documented version](/docs/installation/#check-your-version), some commands may be unavailable. For a matching source checkout, open a shell at its root with `nix shell .#berth-dist .#berth-node-dist`.

`berthd user up` starts the background service and `berth` sends it commands.

A **user instance** runs the daemon under your account. We'll call this one `default`. A **context** is a saved connection to a group of nodes. Clear any context selected in this shell, then point the CLI at the local instance.

```sh
unset BERTH_CONTEXT
export BERTH_INSTANCE=default
berthd user up
berth vm list
```

A fresh node has no VMs yet. Keep this shell open for the rest of the guide.

## Get a Debian image

An **image** supplies the starting contents of a new disk. Download Debian under the name `debian-13`. The SHA-256 digest is a fingerprint that the node checks against the downloaded file. You can reuse this image for other VMs.

```sh
berth image pull debian-13 \
  https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-amd64-20261217-2695.qcow2 \
  --sha256 439392024a2d372cd83d32f115196f3eec70436ae98a5d3adbf3f9232b1b4369
```

## Boot and log in

A **project** groups VMs and their disks. We'll use the built-in project `default`. Give `web` two virtual CPUs (vCPUs), 2 GiB of memory and a 10 GiB **root disk**, the disk Debian boots from. By default, this VM can reach the internet and your local network.

**SSH** opens a shell on another computer. Check for the OpenSSH client with `ssh -V`. If it's missing, install it on the host before continuing. The SSH client on your host proves your identity with a private key. The guest needs only the matching **public** key. If you don't have a pair, run `ssh-keygen -t ed25519` and accept the default path. For a key in a different location, use its `.pub` path below and load the matching private key into your SSH agent with `ssh-add` first.

On first boot, **cloud-init** prepares Debian. It creates a guest account called `me`, authorizes the public key and installs the [guest agent](/docs/guest-agent/). The agent lets Roost reach Debian's SSH service.

```sh
berth vm create web --image debian-13 --cpus 2 --memory 2G --disk 10G \
  --user me --ssh-key ~/.ssh/id_ed25519.pub
berth vm ssh web
```

The first login can take a moment while the guest agent starts. In the guest, write a file and return to the host.

```sh
echo 'Hello from Debian' > ~/hello
exit
```

## Stop and start it again

Run these commands on the host. `vm exec` asks the guest agent to run a single command inside Debian.

```sh
berth vm stop web
berth vm start web
berth vm exec web -- cat /home/me/hello
```

You should see `Hello from Debian`. Stopping the VM ends the running guest and preserves its disk. The node still reserves capacity for the next start.

## Keep it or clean up

**Keep `web` running if you're following the next guides.** They use it for guest commands and networking. If you delete it, [boot it again from the image](#boot-and-log-in) before those steps.

If you're taking a break, run `berth vm stop web`. When you return, [open a shell](#open-a-shell), [start the node](#start-a-node), then run `berth vm start web`.

### Optional cleanup

A VM without a deletion timer is persistent. It has **deletion protection** by default. Before deleting a VM, [remove its snapshots](/docs/snapshots/#retire-a-snapshot) if you made any. When you're finished, turn protection off to **delete the VM and its new disk**. This leaves your downloaded image in place.

```sh
berth vm set web --protected off
berth vm delete web
```

Next, [choose how to run the node](/docs/installation/) or [see which project holds `web`](/docs/projects/).
