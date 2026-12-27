---
title: Roost documentation
description: Start a virtual machine, set up a fleet, and look up commands and configuration.
---

A **virtual machine (VM)** is a computer you create in software. It boots its own operating system, called the **guest**. The computer that supplies the processors, memory and disk space is the **host**.

## From a terminal to a running VM

Imagine you have a spare laptop. You want to try Debian on it without replacing the system you already use.

1. **Start Roost on the laptop.** The background program, or **daemon**, manages VMs. A host running this service is a **node**. A **backend** is the software that supplies a VM's virtual hardware. You can run a named copy of the service under your own account. That's a **user instance**.
2. **Ask for Debian.** You type commands into the **command-line interface (CLI)**. It asks the daemon to download an **image**, a file with Debian already installed.
3. **Create a VM named `web`.** The VM starts with the contents of the image. It writes changes to its own disk. You can use the same image to make another VM without sharing those changes.
4. **Log in.** A small program inside Debian, the **guest agent**, lets the host reach the guest. You can open a shell by naming `web`.

[Boot Debian on Linux](/docs/start/), [run Linux on an Apple silicon Mac](/docs/macos/) or [choose another installation](/docs/installation/). Roost's current commands are `berth` for the CLI and `berthd` for the daemon.

## Where things live

A **volume** is a disk you can keep and reuse. A **storage pool** is a place on a node that holds disk data. A **project** groups VMs and volumes by name and lets you control who can use them. Your first VM goes in the project called `default`.

A **fleet** lets you manage nodes together. It can start with one node. A **device** identifies a client, such as your laptop, to the fleet. One computer can have several device identities. A **context** is a saved connection on that device. It tells the CLI which fleet to contact and how to identify you.

## Read the guides in order

1. **One computer.** Start with [your first VM](/docs/start/) and keep `web` running. Learn how to find it in a [project](/docs/projects/), reuse a disk and reach a service in the guest.
2. **Several computers.** [Your first fleet](/docs/fleet/) starts a separate exercise with two fresh hosts and a laptop. You'll give a teammate access, choose a host for a job and set resource limits.
3. **Repeatable setups.** Return to your first computer and [describe a VM in a file](/docs/declarative/). The [NixOS](/docs/nixos/) and [appliance](/docs/appliance/) guides are optional deployment paths.

## Put your machines to work

| I want to… | Read |
| --- | --- |
| Run Linux on an Apple silicon Mac | [macOS](/docs/macos/) |
| Undo a guest upgrade | [Snapshots](/docs/snapshots/) |
| Recover after a drive failure | [Encrypted backups](/docs/backups/) |
| Move a VM to a different host | [Moving VMs](/docs/portability/) |
| Choose a template for a new VM | [Images](/docs/images/) |
| Run a build in a temporary VM called a sandbox | [Sandboxes](/docs/sandboxes/) |
| Reach a guest service from the host | [Guest agent](/docs/guest-agent/) |
| Keep a disk after deleting a VM | [Disks and volumes](/docs/storage/) |
| Put disks on a separate drive | [Storage pools](/docs/storage-pools/) |
| Choose which networks a VM can reach | [Networking](/docs/networking/) |
| Add a spare computer as a host | [Fleets](/docs/fleet/) |
| Switch between hosts and fleets | [Connections](/docs/connections/) |
| Add a teammate | [Users and groups](/docs/users/) |
| Give a team access to a project | [Roles and permissions](/docs/access/) |
| Cap the memory or CPUs a VM can use | [Defaults and limits](/docs/settings/) |
| Follow a long-running change | [Operations](/docs/operations/) |
| Find a host that fits a VM | [Placement](/docs/placement/) |
| Let a guest request its own temporary VMs | [Guest grants](/docs/grants/) |
| Recover a fleet after losing a host | [Recovery](/docs/recovery/) |
| Describe a setup in a file called a manifest | [Declarative configuration](/docs/declarative/) |

## Look something up

Use the reference when you know what you want to do and need the exact syntax. Browse the [command line](/docs/reference/cli/), [manifest fields](/docs/reference/manifest/), [NixOS options](/docs/reference/nixos/), or [how programs talk to Roost](/docs/api/). If something went wrong, try [troubleshooting](/docs/troubleshooting/).
