---
title: Your first virtual machine
description: Boot Debian, log in over SSH, and keep the disk between runs, all from a Linux user account.
---

You'll run a Debian VM named `web` on your own machine. You'll see how to keep its disk between runs and how to delete it when you're done.

Roost's current builds use the names `berth` for the CLI and `berthd` for the daemon. The commands here use those names so you can run them today.

## Check your host

You need x86_64 Linux with systemd, [Nix](https://nixos.org/download/) with [flakes enabled](https://wiki.nixos.org/wiki/Flakes), and read and write access to KVM. Check from the account you'll use to run VMs.

```sh
uname -m
test -r /dev/kvm && test -w /dev/kvm && echo "KVM is accessible"
systemctl --user show-environment > /dev/null
```

Look for `x86_64` and `KVM is accessible`. The last command should finish quietly. If any check fails, see [Troubleshooting](/docs/troubleshooting/).

## Open a shell

Open a shell with the CLI and node tools. The first build can take a while. Run the remaining commands in that shell.

```sh
nix shell github:luizribeiro/berth#berth-dist github:luizribeiro/berth#berth-node-dist
```

## Start a node

If you already opened a shell on the installation page, continue here.

```sh
unset BERTH_CONTEXT
export BERTH_INSTANCE=default
berthd user up
berth vm list
```

The variable points the CLI at the daemon in your user session. A fresh node has no VMs yet.

## Get a Debian image

The node checks the download against the SHA-256 digest and saves it under the name `debian-13`. You can reuse this image for other VMs.

```sh
berth image pull debian-13 \
  https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-amd64-20261217-2695.qcow2 \
  --sha256 439392024a2d372cd83d32f115196f3eec70436ae98a5d3adbf3f9232b1b4369
```

## Boot and log in

Use the path to your SSH **public** key. If you don't have a key pair yet, run `ssh-keygen -t ed25519` first.

```sh
berth vm create web --image debian-13 --cpus 2 --memory 2G --disk 10G \
  --user me --ssh-key ~/.ssh/id_ed25519.pub
berth vm ssh web
```

The first login can take a moment while Debian sets up the `me` account and starts the [guest agent](/docs/guest-agent/). In the guest, write a file and return to the host.

```sh
echo 'Hello from Debian' > ~/hello
exit
```

## Stop and start it again

```sh
berth vm stop web
berth vm start web
berth vm exec web -- cat /home/me/hello
```

You should see `Hello from Debian`. Stopping the VM frees its CPU and memory while keeping its disk.

## Keep it or clean up

To keep the disk for later, run `berth vm stop web`. To use it later, [open a shell](#open-a-shell), [start the node](#start-a-node), then run `berth vm start web`.

To **delete the VM and its new disk**, first turn off deletion protection. This leaves your downloaded image in place.

```sh
berth vm set web --protected off
berth vm delete web
```

Next, try a [temporary sandbox](/docs/sandboxes/) or [add a second node](/docs/fleet/).
