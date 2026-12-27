---
title: Daemon commands
description: Start and inspect a named user instance or run the node service in the foreground.
---

`roostd` runs the node. Use [`roost`](/docs/reference/cli/) to send it commands. The [installation guide](/docs/installation/) covers the default instance.

## Run a separate user instance

Each instance has its own configuration, socket and state directory. Pick an unused name such as `trial`. Use the same name for the service and client.

```sh
roostd user up --instance trial
roostd user status --instance trial
roost --instance trial vm list
```

`ROOST_INSTANCE` supplies the name when you omit `--instance`. The `user` commands fall back to `default`. The CLI has [additional rules for choosing a connection](/docs/connections/#switch-destinations).

## Stop it

`roostd user down --instance trial` stops the service. Existing VMs keep running. Add `--stop-vms` to shut them down too.

**On Linux, adding `--purge` deletes the instance's state and disks.** macOS doesn't support this option. Storage pools with their own paths keep their files. Check [where your disks live](/docs/storage-pools/) first.

## Run in a terminal

Use `roostd run --mode user --instance trial` to see the daemon's output directly. Stop the corresponding user service first so only one process owns the instance. Running `roostd` without a subcommand also runs in the foreground.

System mode has one daemon for the machine. See [NixOS](/docs/nixos/) for a managed system service. Use `roostd run --help` to inspect backend options. Linux uses QEMU by default. [Apple silicon Macs](/docs/macos/) use Apple's Virtualization framework (VZ) by default.
