---
title: Your first virtual machine
description: Create a Linux VM, run commands in it, log in over SSH and see what survives a restart.
head:
  - tag: script
    attrs: { src: /host-tabs.js, defer: true }
---

With [Roost installed locally](/docs/installation/), you'll create a VM called `my-first-vm`. Run the commands on your computer unless you're logged in to the VM.

## Download an image

This example uses a Debian 13 cloud image. For another distribution, [check the image and guest agent requirements](/docs/images/#choose-an-image).

If you already use Roost, check `roost image list` and `roost vm list`. If `debian-13` or `my-first-vm` is taken, choose unused names or [use a separate instance](/docs/local/#select-a-local-instance).

Choose the download for the computer running the VM. Roost verifies the SHA-256 digest and saves the image as `debian-13`.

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

If the download times out, check `roost image show debian-13` and wait for `ready`. If the node refuses the image, [check image support](/docs/troubleshooting/#a-node-wont-accept-or-expand-an-image).

## Create the VM

Use your SSH public key so you can log in as `me`. If you don't have a key, run `ssh-keygen -t ed25519` and accept the default path. For a key elsewhere, substitute its `.pub` path and load the private key with `ssh-add`.

```sh
roost vm create my-first-vm --image debian-13 --disk 10G \
  --user me --ssh-key ~/.ssh/id_ed25519.pub
```

Roost creates a private 10 GiB disk for this VM and **boots it automatically**. On Linux the VM can reach the internet and your local network by default. On a Mac it boots offline.

**Roost stops this VM once nobody has used it for an hour, and deletes it after it has been stopped for seven days**, unless you add `--persistent` here or run `roost vm set my-first-vm --persistent` later. [How long VMs live](/docs/lifetimes/) explains what counts as use.

On first boot, Debian's cloud-init reads a setup disk supplied by Roost. It creates the `me` account, authorizes your public key and installs the bundled [guest agent](/docs/guest-agent/). The guest needs no network connection for this.

## Run a command

To check which system booted, run a single command in the guest. `vm exec` waits for the agent, runs the command after `--` as root by default and returns its exit status. It doesn't need an SSH key.

```sh
roost vm exec my-first-vm -- cat /etc/os-release
```

Look for Debian 13. On a Mac, Debian can spend about two minutes waiting for a network card at each boot. If the command times out, check `roost vm show my-first-vm` and `roost vm log my-first-vm` for [boot problems](/docs/troubleshooting/#a-vm-runs-but-ssh-doesnt-work).

## Log in over SSH

For an interactive session as `me`, use your local SSH client through Roost. The agent connects it to the VM's SSH server, even offline.

```sh
roost vm ssh my-first-vm
```

Inside the VM, save a file so you can check that it survives a restart. Then return to your computer.

```sh
echo 'Hello from Debian' > ~/hello
exit
```

## Stop and start it again

Shut down the guest and check its state.

```sh
roost vm stop my-first-vm
roost vm list
```

Once stopped, the VM's processes are gone and the host can reuse their memory. Roost keeps the configuration and disk, for seven days if the VM isn't persistent. It still counts the VM's configured vCPUs, memory and 10 GiB of disk space when deciding [whether another VM fits](/docs/placement/#read-a-plan).

Start a fresh boot from the same disk and read back the file.

```sh
roost vm start my-first-vm
roost vm exec my-first-vm -- cat /home/me/hello
```

You should see `Hello from Debian`. The [snapshot](/docs/snapshots/) and [backup](/docs/backups/) guides use this file to check that a restore worked.

When you come back, run `roost vm list`. After a host reboot, press **Enter** if asked to start the local service, or run `roost local start`. If the VM is stopped, run `roost vm start my-first-vm`. The `NEXT` column says when it would be deleted.

### Optional cleanup

Confirm the destination with `roost context show` and the VM with `roost vm show my-first-vm`. [Remove any snapshots](/docs/snapshots/#retire-a-snapshot) first.

These commands stop the VM and **delete it with its disks**. Skip the first command if it's already stopped. The downloaded image stays available.

```sh
roost vm stop my-first-vm
roost vm delete my-first-vm
```

A persistent VM is protected from this. Turn that off first with `roost vm set my-first-vm --protected off`.
