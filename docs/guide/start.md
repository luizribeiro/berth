---
title: Your first virtual machine
description: Boot Debian, log in over SSH, and keep the disk between runs, all from a Linux user account.
---

Boot a Debian VM named `web`, log in over SSH and write a file. Then restart the VM and check that the file is still there.

These steps run on x86_64 Linux. On an Apple silicon Mac, follow [Run Linux on macOS](/docs/macos/).

## Check your host

You'll need systemd, access to KVM, the OpenSSH client and [Nix](https://nixos.org/download/) with [flakes enabled](https://wiki.nixos.org/wiki/Flakes). Run these checks as the user who'll run the VM.

```sh
uname -m
test -r /dev/kvm && test -w /dev/kvm && echo "KVM is accessible"
systemctl --user show-environment > /dev/null
ssh -V
```

Look for `x86_64` and `KVM is accessible`. The systemd check should finish quietly. The last line prints the SSH client version. If any check fails, see [Troubleshooting](/docs/troubleshooting/).

## Open a shell

Use Nix to get the `berth` CLI and the `berthd` service. The first build can take a while. Stay in this shell for the rest of the guide.

```sh
nix shell github:luizribeiro/berth#berth-dist github:luizribeiro/berth#berth-node-dist
```

## Start a node

Check that `berth --version` and `berthd --version` match. If you're using a different release, [check which version the guides cover](/docs/installation/#check-your-version).

Start a local node under your account. Set `BERTH_INSTANCE` so the CLI connects to this instance, `default`, whenever you run `berth` in this shell.

```sh
unset BERTH_CONTEXT
export BERTH_INSTANCE=default
berthd user up
berth vm list
```

On a fresh installation, the list should be empty.

## Get a Debian image

Download Debian 13 once and reuse it for as many VMs as you like. Roost checks the download against the SHA-256 digest below before making it available as `debian-13`.

```sh
berth image pull debian-13 \
  https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-amd64-20261217-2695.qcow2 \
  --sha256 439392024a2d372cd83d32f115196f3eec70436ae98a5d3adbf3f9232b1b4369
```

## Boot and log in

Use your SSH public key below. If you need a key pair, run `ssh-keygen -t ed25519` and accept the default path. For a key elsewhere, substitute its `.pub` path and load the private key with `ssh-add` first.

Give `web` two vCPUs, 2 GiB of memory and a 10 GiB root disk. By default it can reach the internet and your local network.

```sh
berth vm create web --image debian-13 --cpus 2 --memory 2G --disk 10G \
  --user me --ssh-key ~/.ssh/id_ed25519.pub
berth vm ssh web
```

The first login can take a moment while cloud-init creates `me`, authorizes your key and installs the [guest agent](/docs/guest-agent/). Once you're in Debian, write a file and return to the host.

```sh
echo 'Hello from Debian' > ~/hello
exit
```

## Stop and start it again

Back on the host, stop and start `web`. Use `vm exec` to read the file without logging in again.

```sh
berth vm stop web
berth vm start web
berth vm exec web -- cat /home/me/hello
```

You should see `Hello from Debian`. A stopped VM keeps its disks and still reserves capacity on the host.

## Keep it or clean up

Keep `web` running for the later guides on snapshots, backups and networking. If you delete it, [create it again](#boot-and-log-in) and write the file before continuing.

If you're taking a break, run `berth vm stop web`. When you return, [open a shell](#open-a-shell), [start the node](#start-a-node), then run `berth vm start web`.

### Optional cleanup

When you're finished with `web`, [remove any snapshots](/docs/snapshots/#retire-a-snapshot) first. These commands turn off deletion protection and **delete the VM and its disk**. The Debian image stays available.

```sh
berth vm set web --protected off
berth vm delete web
```

Next, [try a second VM](/docs/virtual-machines/) or see [other installation options](/docs/installation/).
