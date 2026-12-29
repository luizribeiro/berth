---
title: Your first virtual machine
description: Start a local Roost node, boot Debian on Linux or Apple silicon, then stop and restart your VM.
---

Boot a Debian 13 VM named `web` under your own account, check that Debian is ready, then restart the VM.

## Check your host

Install [Nix](https://nixos.org/download/) with [flakes enabled](https://wiki.nixos.org/wiki/Flakes). Use a private login and trusted guests.

- **Linux** needs x86_64, systemd, access to `/dev/kvm` and an SSH client. [Check your setup](/docs/troubleshooting/#my-user-node-wont-start) if you're unsure.
- **Mac** needs Apple silicon, Command Line Tools and Darwin 27. Check that `uname -r` starts with `27.`. On other releases you can [boot an existing disk or kernel](/docs/macos/).

## Open a shell

Open a fresh terminal without custom Roost settings. From the root of your [Roost checkout](/releases/), run this command and stay in the new shell. The first build can take a while.

```sh
nix shell .#roost .#roost-node
```

## Start a node

Start the local service and point the CLI at it. Roost picks the backend for you.

```sh
unset ROOST_CONTEXT
export ROOST_INSTANCE=default
roostd user up
roost vm list
```

On a fresh node the list is empty.

## Get a Debian image

If you've used Roost before, also run `roost image list`. If a VM named `web` or an image named `debian-13` already exists, [start a node](#start-a-node) with an unused instance name and use it in place of `default` throughout.

Choose your host below to download Debian and boot `web`. Roost verifies the download against its SHA-256 digest. If the command times out, check `roost image show debian-13` and wait for `ready` before creating the VM.

<details>
<summary>Linux · x86_64</summary>

<span id="boot-and-log-in">Use your SSH public key.</span> If you need one, run `ssh-keygen -t ed25519` and accept the default path. For a key elsewhere, substitute its `.pub` path and load the private key with `ssh-add` first.

```sh
roost image pull debian-13 \
  https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-amd64-20261217-2695.qcow2 \
  --sha256 439392024a2d372cd83d32f115196f3eec70436ae98a5d3adbf3f9232b1b4369 \
  --arch x86_64
```

Create `web`. Roost starts the VM automatically. By default it can reach the internet and your local network.

```sh
roost vm create web --image debian-13 --disk 10G \
  --user me --ssh-key ~/.ssh/id_ed25519.pub
roost vm ssh web
```

The first login waits for Debian to set up your key and the [guest agent](/docs/guest-agent/). Inside Debian, save a greeting and return to the host.

```sh
echo 'Hello from Debian' > ~/hello
exit
```

</details>

<details>
<summary>Mac · Apple silicon</summary>

<span id="apple-silicon">Download the ARM64 image.</span> If the node refuses it, [check the image worker](/docs/troubleshooting/#a-node-wont-accept-or-expand-an-image).

```sh
roost image pull debian-13 \
  https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-arm64-20261217-2695.qcow2 \
  --sha256 8027754de5a5838fbc511e142a4f9727e9477e77e61c531e52e29d6276c34ea9 \
  --arch aarch64
```

Create `web`. The ARM64 profile boots offline and needs an explicit start.

```sh
roost vm create web --image debian-13 --profile arm64-linux-v1
roost vm start web
```

Repeat this command until you see `Debian GNU/Linux 13` and `web login:`. The console can be empty for a couple of minutes. If it's still empty after five minutes, check `roost vm show web` and see [Troubleshooting](/docs/troubleshooting/).

```sh
roost vm log web
```

The prompt confirms Debian booted. This image has no console password and the Mac package doesn't install the [guest agent for SSH](/docs/guest-agent/).

</details>

## Stop and start it again

Back on either host, restart `web`. A stopped VM keeps its disk and still reserves capacity.

```sh
roost vm stop web
roost vm start web
roost vm list
```

Look for `running`. Debian still needs time to boot before you can use it or shut it down cleanly.

- On Linux, run `roost vm exec web -- cat /home/me/hello` to read back `Hello from Debian`.
- On a Mac, wait for the login prompt in `roost vm log web` again. To check that a file survived a restart, try the [disk persistence exercise](/docs/mac-debian/).

Keep `web` for [Roostop](/docs/roostop/) or the [image guide](/docs/images/). The [next VM exercise](/docs/virtual-machines/) uses the Linux host and SSH key.

When you return, [open a shell](#open-a-shell), [start the same node](#start-a-node) and run `roost vm start web` if it's stopped.

### Optional cleanup

Check the instance and VM name and [remove any snapshots](/docs/snapshots/#retire-a-snapshot) first. These commands **delete the VM and its disk**. Skip the stop command if it's already stopped. The Debian image stays available.

```sh
roost vm stop web
roost vm set web --protected off
roost vm delete web
```
