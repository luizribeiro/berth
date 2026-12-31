---
title: How long VMs live
description: Choose whether a VM stays or ends by itself, keep detached work running, and save a VM before Roost deletes it.
---

**The VMs that you already have live for as long as before.** Each keeps the lifetime it was made with, and neither an update of Roost nor a default that you set later changes that.

A new VM is ephemeral unless you say otherwise. It ends by itself: Roost stops it when nobody uses it, and deletes it after it has been stopped for a while. A persistent VM stays until somebody deletes it. Your project or fleet can have [another default](/docs/settings/#choose-whether-new-vms-stay).

## What can delete a VM

Roost deletes a VM in these cases and in no others. The disks made for the VM go with it, unless somebody has asked to keep them.

- **Somebody asks for it**, with `roost vm delete`, through the API or by [removing the VM from a manifest](/docs/declarative/#remove-an-entry).
- **An ephemeral VM has been stopped for as long as it's kept.** That's seven days unless somebody chooses another time. With `--keep-stopped 0`, it goes within seconds of a stop.
- **An ephemeral VM reaches its hard end**, which `--delete-after` or a [limit](/docs/settings/#test-the-boundary) sets. It goes then even if somebody is using it.

Roost never deletes a persistent VM by itself. With `--stop-after 8h` it stops one eight hours after its creation and keeps its disks. Volumes that you attached separately survive the VM in every case.

## Create a VM that ends by itself

Use the `debian-13` image and the SSH key from [Your first virtual machine](/docs/start/).

```sh
roost vm create scratch --image debian-13 \
  --user me --ssh-key ~/.ssh/id_ed25519.pub
```

Roost tells you what will happen to it.

```text
scratch is stopped once nobody has used it for 1h, and deleted once it has been stopped for 7d; `roost vm set scratch --persistent` keeps it
```

The sentence goes to standard error, so `-o json` still prints only the VM. There, `spec` has the timers. With `--dry-run`, the command says how long the VM would live and creates nothing.

Choose other times with these options, for up to 90 days. They work with `vm create` and `vm set`, and each of them also makes a VM ephemeral that wouldn't be otherwise.

| Option | What Roost does | If you leave it out |
| --- | --- | --- |
| `--idle-timeout 2h` | Stops the VM after nobody has used it for this long. At least 5 minutes. | An hour |
| `--keep-stopped 14d` | Deletes the VM after it has been stopped for this long. With `0`, stopping it deletes it. | Seven days |
| `--delete-after 8h` | Deletes the VM this long after its creation, used or not. With `vm set`, the time counts from now. | No hard end, unless a limit sets one |

A new VM with `--delete-after` alone gets no other timer unless a limit adds one, so it runs until then. A project or the fleet can have [other timers](/docs/settings/#choose-whether-new-vms-stay).

Check the `NEXT` column of `roost vm list` for what comes next, such as `stopped in 43m` or `deleted in 6d 23h`. `roost vm show scratch` lists the timers, the dates and what counted as use last.

**A VM that Roost has stopped as idle doesn't start with its host**, not even with `--autostart on`. It stays down until somebody starts it, or until it's deleted. Make a VM persistent if it should be up whenever its host is.

The first two timers count only time during which Roost has been watching. A laptop that was asleep or switched off for a month deletes nothing because of them when it comes back. The hard end counts from creation, whether the host is on or not.

## Create a VM that stays

Say `--persistent` for a VM that you want to keep, such as a server or the machine you work on.

```sh
roost vm create server --image debian-13 --persistent \
  --user me --ssh-key ~/.ssh/id_ed25519.pub
```

It's protected from being deleted until you run `roost vm set server --protected off`. Making it takes the `vm.persist` right. The roles `operator` and `admin` have that, and so do you on your own computer.

[Snapshots](/docs/snapshots/) and [moves](/docs/portability/) need a persistent VM. So does a [manifest](/docs/declarative/), and there you don't have to say so: every VM that you declare is persistent.

## Run a job in a VM of its own

Give a build or an experiment a fresh VM with a hard end. Use trusted images and workloads, and keep mutually untrusted tenants on separate hosts.

```sh
roost vm create job --image debian-13 --delete-after 10m --stop-timeout 10s \
  --cpus 2 --memory 2G --disk 10G
roost vm exec job -- uname -a > job-kernel.txt
```

The file is on your computer, so it's still there after the VM has gone with its disk. Time runs from creation, whether or not your terminal stays open. Ten seconds are enough for the guest to shut down at the end, because nothing on its disk is worth a longer wait. You don't have to wait for the end either, and can run `roost vm delete job` as soon as you have the result.

On Linux KVM, such a VM reaches the internet and [not your local network](/docs/networking/). To work offline, pass `--network none`. The [guest agent](/docs/guest-agent/) still works, though Debian may spend two minutes waiting for a network card during boot.

## Stop a VM at a set time and keep its disks

With `--stop-after`, a VM is persistent and stops once, this long after its creation.

```sh
roost vm create nightly --image debian-13 --stop-after 8h --reach internet
```

Once that time has passed, remove it before you start the VM again.

```sh
roost vm set nightly --persistent
roost vm start nightly
```

## What counts as use

- An open `roost vm ssh`, `exec` or `cp`, until it ends
- A connection through `roost vm connect`. One that only listens doesn't count.
- Typing on the serial console. An open console alone doesn't count.
- A login in the guest, such as over SSH through a forwarded port
- Traffic from outside to a [forwarded port](/docs/networking/) on Linux KVM, including a health check
- A program in the guest that asks not to be stopped, as shown below
- A guest that uses a [grant](/docs/grants/). A request that Roost refuses doesn't count, such as one beyond a limit or for a VM that no node has room for.
- A change of the VM or its power. A backup or a copy of the VM doesn't count.

CPU time and connections that the guest opens itself don't count. Neither does a program that runs on after you've left, such as a coding agent in tmux.

### Keep detached work running

Start the program with `systemd-inhibit --what=idle`. The VM stays up for as long as the program runs.

```sh
tmux new -s build 'systemd-inhibit --what=idle make test'
```

This needs nothing from Roost in the guest. If the guest doesn't allow it for your user, add `sudo`. For work that never ends, use a persistent VM.

### VMs whose use Roost can't see

Roost stops a VM only while it knows that nobody uses it. These VMs run until somebody stops them or their hard end comes, whatever their idle timeout is.

- VMs without the [guest agent](/docs/guest-agent/), or whose guest has no systemd-logind
- On a Mac, VMs on QEMU/HVF, and VMs on VZ that have a network card
- VMs that an earlier version of Roost started, until you stop and start them
- Paused VMs, until somebody resumes them

`roost vm show` gives the reason after `unused for`. Set `--delete-after` if such a VM has to end.

## Come back to a stopped VM

`roost vm ssh`, `exec`, `cp` and `connect` start a VM again if it was stopped because nobody used it. They say so on standard error, so a script reads only the output of its command. If the guest is still shutting down, they wait for that first. With `--no-wait` they start nothing.

They leave a VM alone that somebody stopped or that crashed. Start that one with `roost vm start`. They also leave a VM alone that Roost has stopped if you run `roost vm stop` on it afterwards. That doesn't save the VM: it's [still deleted in time](#when-a-stopped-vm-goes), and with `--keep-stopped 0` right away. A program that uses the API has to start the VM itself in any case.

While the VM was stopped, others could use its CPUs and memory. If the host has no room for it any more, stop another VM or give this one less memory. A limit for all VMs of a project on one node counts the VM all the time, so it doesn't get in the way when you start it. Starting it also takes `vm.power`. If you don't have that right, the command names it.

## When a stopped VM goes

The time runs while the VM is down and nothing would start it again. Starting or changing the VM sets it back to zero. Backing it up or copying it doesn't.

**A VM that ended without anybody asking for it is kept for at least seven days**, however short its `--keep-stopped` is, unless its hard end comes first. Examples are a crash or a host that went down. `roost vm show` then says why after `kept longer`. On a Mac with VZ, this also holds for a guest that shuts itself down, because Roost can't see there that the guest wanted it. The same goes for a VM that's already stopped when you shorten its `--keep-stopped` to less than an hour, for example from 30 to 10 minutes. It also goes for a stopped VM that was persistent before you gave it such a short time.

**`roost vm stop` ends these seven days**, even though the VM is down already. The VM is then deleted once its own `--keep-stopped` has passed since that stop. If the VM goes sooner that way, the command says so beforehand and asks at a terminal, just as it does with `--keep-stopped 0`. Only a VM that has never run keeps its seven days. To delete a VM now, use `roost vm delete`.

**With `--keep-stopped 0`, a VM is deleted within seconds once it stops.** It doesn't matter whether you stop it, the guest shuts itself down or nobody has used it for a while. `roost vm stop` tells you beforehand, and at a terminal it asks before it goes on. It also asks if it can't find out what the stop does, for example because you don't have the `vm.read` right.

Add `--yes` if you don't want to be asked. Do that in scripts as well, because one that you start from a terminal is asked too. Without a terminal, the command only prints the warning and stops the VM.

After a stop, the command says when the VM will be deleted, if the node knows that within a few seconds. If the VM is gone by the end, the command shows the operation in its place, also with `-o json`.

If you change your mind while the guest shuts down, type `roost vm start scratch`. Roost refuses that until the stop is over, but then it keeps the VM for seven days.

## Save a VM before it goes

This command removes all timers and protects the VM from being deleted. It works while the VM runs, while it's stopped, and even while it shuts down because nobody used it.

```sh
roost vm set scratch --persistent
```

It takes the `vm.persist` right. To gain time without it, start the VM. You can also give it longer with `--keep-stopped 30d`.

Look at the `NEXT` column of `roost vm list` from time to time to see what goes soon. A day before Roost deletes a stopped VM, there's an event on the node of the VM too. This shows all events that the node still has.

```sh
roost --via attic events --since 0
```

Without `--since 0` you see only what happens from now on, and without `--via` only the events of the node that answers. There's no such event for a VM that is kept for a day or less, or before a hard end.

To let the VM end by itself again, take its protection away in the same command.

```sh
roost vm set scratch --ephemeral --protected off
```

The command says what becomes of the VM, and when it goes if it's stopped already. The timers can also come from the [defaults of the project](/docs/settings/#choose-whether-new-vms-stay). Add `--dry-run` to see them first.

## Decide for others

- [Choose whether new VMs stay](/docs/settings/#choose-whether-new-vms-stay), and for how long the others do, in a project or in the whole fleet.
- [Set limits](/docs/settings/#test-the-boundary) for the timers, or allow no VM that stays. If every VM has to end, even one that somebody keeps using, set `--max-delete-after`.
- [Give people a role without `vm.persist`](/docs/access/#grant-access-to-shared-resources), so that they can only make ephemeral VMs.
