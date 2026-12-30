---
title: Installation
description: Install the Roost CLI and local service on Linux or macOS and start running VMs under your account.
---

To run VMs on this computer, install the `roost` CLI and the local service, `roostd`, together. To manage other machines, see [Fleets](/docs/fleets/).

Already running an older version? [Read the upgrade instructions](/docs/local/#before-you-upgrade) before changing it.

## What you need

Use [Nix](https://nixos.org/download/) with [flakes enabled](https://wiki.nixos.org/wiki/Flakes) and an SSH client. Choose a private login and use trusted images and guests.

- **Arch Linux or Debian** — Use x86_64 Linux with a [systemd user session and read/write access to `/dev/kvm`](/docs/troubleshooting/#my-user-node-wont-start). The SSH client package is `openssh` on Arch and `openssh-client` on Debian.
- **NixOS** — The same Linux requirements apply. For local use, follow the steps below. To start Roost at host boot, [configure the NixOS module](/docs/nixos/).
- **macOS** — Use Apple silicon with Command Line Tools. To download or import images, `uname -r` must start with `27.`. On other releases you can [boot an existing disk or kernel](/docs/macos/).

## Run as your own user

From the root of the [Roost source checkout](/releases/), install both programs in your Nix profile. The first build can take a while.

```sh
nix profile add .
```

Run `roost vm list`. On a fresh setup, press **Enter** when asked to start Roost under your account. An empty VM list means you're ready to [create your first VM](/docs/start/).

If you already have a connection, [select your local instance](/docs/local/#select-a-local-instance) before creating VMs.
