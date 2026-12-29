---
title: Your first virtual machine
description: Start a local Roost node, boot Debian on Linux or Apple silicon, then stop and restart your VM.
head:
  - tag: script
    attrs: { src: /host-tabs.js, defer: true }
---

Boot a Debian 13 VM named `web` under your own account, log in over SSH and check that a file survives a restart.

## Check your host

You'll need an SSH client and [Nix](https://nixos.org/download/) with [flakes enabled](https://wiki.nixos.org/wiki/Flakes). Use a private login and trusted guests.

- **Linux** needs x86_64, systemd and access to `/dev/kvm`. [Check your setup](/docs/troubleshooting/#my-user-node-wont-start) if you're unsure.
- **Mac** needs Apple silicon, Command Line Tools and Darwin 27. Check that `uname -r` starts with `27.`. On other releases you can [boot an existing disk or kernel](/docs/macos/).

## Open a shell

<span id="start-a-node"></span>From the root of your [Roost checkout](/releases/), run this command and stay in the new shell. The first build can take a while.

```sh
nix shell .
```

Already using Roost? [Check where commands will run and avoid name conflicts](/docs/installation/#if-you-already-use-roost) before continuing.

## Get a Debian image

Run the command for the computer that will host the VM. When Roost offers to start a node under your account, press **Enter** to continue the download.

<div class="host-tabs" role="radiogroup" aria-label="Host operating system">
<input type="radio" name="host" id="linux-x86-64" aria-controls="linux-image" checked>
<label for="linux-x86-64">Linux · x86_64</label>
<div id="linux-image">

```sh
roost image pull debian-13 \
  https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-amd64-20261217-2695.qcow2 \
  --sha256 439392024a2d372cd83d32f115196f3eec70436ae98a5d3adbf3f9232b1b4369 \
  --arch x86_64
```

</div>
<input type="radio" name="host" id="apple-silicon" aria-controls="mac-image">
<label for="apple-silicon">macOS · Apple silicon</label>
<div id="mac-image">

```sh
roost image pull debian-13 \
  https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-arm64-20261217-2695.qcow2 \
  --sha256 8027754de5a5838fbc511e142a4f9727e9477e77e61c531e52e29d6276c34ea9 \
  --arch aarch64
```

</div>
</div>

Roost verifies the download against its SHA-256 digest. If the command times out, check `roost image show debian-13` and wait for `ready`. If the node refuses the image, [check the image worker](/docs/troubleshooting/#a-node-wont-accept-or-expand-an-image).

## Boot and log in

Use your SSH public key. If you need one, run `ssh-keygen -t ed25519` and accept the default path. For a key elsewhere, substitute its `.pub` path and load the private key with `ssh-add` first.

Create `web`. Roost starts it automatically. On Linux the VM can reach the internet and your local network by default. On a Mac it boots offline with Apple's Virtualization framework (VZ).

```sh
roost vm create web --image debian-13 --disk 10G \
  --user me --ssh-key ~/.ssh/id_ed25519.pub
roost vm ssh web
```

The first login waits for Debian to set up your key and the [guest agent](/docs/guest-agent/). The agent carries SSH traffic even when the VM is offline. On a Mac, Debian waits about two minutes for a network card at each boot. If login times out after five minutes, check `roost vm show web` and `roost vm log web` and see [Troubleshooting](/docs/troubleshooting/).

Inside Debian, save a greeting and return to the host.

```sh
echo 'Hello from Debian' > ~/hello
exit
```

## Stop and start it again

Back on the host, restart `web`. A stopped VM keeps its disk and still reserves capacity.

```sh
roost vm stop web
roost vm start web
roost vm list
```

Look for `running`, then ask the guest agent to read back the file. This command waits for Debian to finish booting.

```sh
roost vm exec web -- cat /home/me/hello
```

You should see `Hello from Debian`. Keep `web` for [Roostop](/docs/roostop/) or the [image guide](/docs/images/). The [next VM exercise](/docs/virtual-machines/) uses the Linux host and SSH key.

When you return, [open a shell](#open-a-shell) and run `roost vm list`. After a reboot the node is off, so the command offers to start it. Press **Enter**, or start it directly with `roost local start`. Then run `roost vm start web` if it's stopped.

### Optional cleanup

Check the instance and VM name and [remove any snapshots](/docs/snapshots/#retire-a-snapshot) first. These commands **delete the VM and its disk**. Skip the stop command if it's already stopped. The Debian image stays available.

```sh
roost vm stop web
roost vm set web --protected off
roost vm delete web
```
