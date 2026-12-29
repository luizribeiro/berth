---
title: Daemon commands
description: Start and inspect a named user instance or run the node service in the foreground.
---

`roostd` runs the node. Use [`roost`](/docs/reference/cli/) to send it commands. The [installation guide](/docs/installation/) covers the default instance.

## Run a separate user instance

Each instance has its own configuration, socket and state directory. Pick an unused name such as `trial`. Use the same name for the service and client.

```sh
roost local start --instance trial
roost local status --instance trial
roost --instance trial vm list
```

`roost local` runs the matching `roostd user` command. A named instance never becomes your saved context.

Both `roost local` and `roostd user` use `--instance`, then `ROOST_INSTANCE`, then `default`. They always manage a service on this computer, even when a fleet is selected. Other commands follow the [connection settings](/docs/connections/#switch-destinations).

## Stop it

`roost local stop --instance trial` stops the service. Existing VMs keep running. Add `--stop-vms` to shut them down too.

**On Linux, adding `--purge` deletes the instance's state and disks.** macOS doesn't support this option. Storage pools with their own paths keep their files. Check [where your disks live](/docs/storage-pools/) first.

## Run in a terminal

Use `roostd run --mode user --instance trial` to see the daemon's output directly. Stop the corresponding user service first so only one process owns the instance. Running `roostd` without a subcommand also runs in the foreground.

System mode has one daemon for the machine. See [NixOS](/docs/nixos/) for a managed system service. Use `roostd run --help` to inspect backend options. Linux uses QEMU by default. [Apple silicon Macs](/docs/macos/) use Apple's Virtualization framework (VZ) by default.
