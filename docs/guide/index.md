---
title: Virtual machines
description: Run Linux VMs on your own hardware, from a local development machine to a short-lived one for an agent.
---

Roost runs Linux VMs on your own hardware, whether you work on Linux or macOS. [Keep a development VM](/docs/lifetimes/#create-a-vm-that-stays) for as long as you like, or give a coding agent a [fresh one for each job](/docs/lifetimes/#run-a-job-in-a-vm-of-its-own). You can run a command as soon as the guest is ready and collect its output. Roost stops a VM that nobody uses and deletes it a week later, unless you say that it stays.

[Install Roost](/docs/installation/), then [create your first VM](/docs/start/). You'll log in over SSH without looking up an IP address and see what survives a restart.

## Find your way around

Use the tabs to switch sections. Each has its own sidebar and **Next** links.

- **VMs** covers everyday tasks on one computer. Start with [managing VMs](/docs/virtual-machines/) or jump straight to a task below.
- **[Fleets](/docs/fleets/)** shows how to manage several hosts from one terminal and share access with other people.
- **[Reference](/docs/reference/)** lists commands, configuration fields and API endpoints.

## Work with a VM

- [Choose an image](/docs/images/) or [keep a data disk between VMs](/docs/storage/).
- [Run a command in the guest](/docs/guest-agent/) or [connect to a web server](/docs/networking/).
- [Choose how long a VM lives](/docs/lifetimes/), or save one before it goes.
- [Find a busy VM with Roostop](/docs/roostop/) or [check a command's progress](/docs/operations/).
- [Save a repeatable setup in JSON](/docs/declarative/).
- [Take a snapshot](/docs/snapshots/) before a risky change or [back up a VM](/docs/backups/) to another drive.

For boot, SSH or network problems, start with [Troubleshooting](/docs/troubleshooting/).
