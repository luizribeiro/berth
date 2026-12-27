---
title: Roost documentation
description: Start a virtual machine, set up a fleet, and look up commands and configuration.
---

A **virtual machine (VM)** is a computer you create in software. It boots its own operating system, called the **guest**. The computer that supplies the processors, memory and disk space is the **host**.

## From a terminal to a running VM

Imagine you have a spare laptop. You want to try Debian on it without replacing the system you already use.

1. **Start Roost on the laptop.** The background program, or **daemon**, manages VMs. A host running this service is a **node**. You can run a named copy of the service under your own account. That's a **user instance**.
2. **Ask for Debian.** You type commands into the **command-line interface (CLI)**. It asks the daemon to download an **image**, a file with Debian already installed.
3. **Create a VM named `web`.** The VM starts with the contents of the image. It writes changes to its own disk. You can use the same image to make another VM without sharing those changes.
4. **Log in.** A small program inside Debian, the **guest agent**, lets the host reach the guest. You can open a shell by naming `web`.

[Try it on your computer](/docs/start/) or [choose another installation](/docs/installation/).

## Where things live

A **volume** is a disk you can keep and reuse. A **storage pool** is a place on a node that holds disk data. A **project** groups VMs and volumes by name and lets you control who can use them. Your first VM goes in the project called `default`.

A **fleet** lets you manage nodes together. It can start with one node. A **device** identifies a client, such as your laptop, to the fleet. One computer can have several device identities. A **context** is a saved connection on that device. It tells the CLI which fleet to contact and how to identify you.

You can follow the guides in order from [your first VM](/docs/start/). Each one builds on the last. For a particular task, jump in below.

## Put your machines to work

| I want to… | Read |
| --- | --- |
| Run a build in a temporary VM called a sandbox | [Sandboxes](/docs/sandboxes/) |
| Reach a guest service from the host | [Guest agent](/docs/guest-agent/) |
| Keep a disk after deleting a VM | [Storage](/docs/storage/) |
| Choose which networks a VM can reach | [Networking](/docs/networking/) |
| Add a spare computer as a host | [Fleets](/docs/fleet/) |
| Give a teammate access to one project | [Access](/docs/access/) |
| Follow a long-running change | [Operations](/docs/operations/) |
| Find a host that fits a VM | [Placement](/docs/placement/) |
| Let a guest request its own temporary VMs | [Guest grants](/docs/grants/) |
| Recover a fleet after losing a host | [Recovery](/docs/recovery/) |
| Describe a setup in a file called a manifest | [Declarative configuration](/docs/declarative/) |

## Look something up

Use the reference when you know what you want to do and need the exact syntax. Browse the [command line](/docs/reference/cli/), [manifest fields](/docs/reference/manifest/), [NixOS options](/docs/reference/nixos/), or [how programs talk to Roost](/docs/api/). If something went wrong, try [troubleshooting](/docs/troubleshooting/).
