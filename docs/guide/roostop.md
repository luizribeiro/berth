---
title: Roostop
description: Find a busy VM, inspect guest processes and compare load across hosts in the terminal dashboard.
---

Roostop shows your hosts, VMs and recent operations in a read-only terminal dashboard. It comes with the [CLI](/docs/installation/#manage-an-existing-fleet). Try it with a simulated fleet, even if you haven't started a VM yet.

```sh
roostop --demo
```

## Find the busiest VM

The demo simulates a busy fleet. As on a real Mac, VZ leaves per-VM usage blank. Press **3** for VMs, then **c** to sort by CPU. Use the arrow keys to select a VM and press **Enter** to see which processes are using CPU inside it. **Esc** takes you back. Press **q** to quit the demo.

To inspect [your Debian VM](/docs/start/), open the dashboard in the same shell you use for `roost`.

```sh
roostop --instance default --view vms
```

Press **/**, type `web` and press **Enter** to filter the list. If several machines share a name, quit and use `roostop --instance default --vm VM_ID --view vms` with the ID from `roost vm show`. Press **Space** to freeze the display while you compare readings. Press it again to resume.

| Key | View |
| --- | --- |
| **1** | Overview of reporting hosts |
| **2** | Nodes and their current load |
| **3** | VMs, resource use and allocated memory |
| **4** | Processes reported by guests |
| **5** | Storage pools |
| **6** | Recent [operations](/docs/operations/) |

Press **?** for shortcuts. To print one snapshot, run `roostop --instance default --once`. Redirecting output to a file also selects this mode.

## Read the numbers

- **CPU** of 100% for a VM or process means one busy thread. A VM with two busy vCPUs can reach 200%.
- **ALLOC** is the memory assigned to the VM. **MEMORY** is measured on the host and can include the hypervisor's own memory.
- **A dash** means the reading is unavailable. On **1** (Overview), the fraction under each graph counts reporting hosts. If it reads `2/3`, only two hosts contributed to that graph.

[Host choice](/docs/backends/) affects the readings. Linux measures each VM's control group, including cached memory. QEMU/HVF on a Mac reports the QEMU process's resident memory when the node can verify process ownership. For VZ, the dashboard shows the configured allocation and leaves per-VM usage blank.

### Missing processes

Open the process view to request a sample from the [guest agent](/docs/guest-agent/#check-whether-its-ready). A guest can be running even when its agent is unavailable. Check `roost vm show web` for agent readiness. A truncated list includes only part of the guest's processes. On a Mac, VZ can show guest processes with a compatible agent installed in the guest, even though per-VM usage is unavailable. QEMU/HVF has no agent channel.

You need `vm.read` to see the VM and [`vm.process.read`](/docs/access/) to inspect its processes. The agent and VM proxy must support process inspection. After a host upgrade, stop and start the VM when it's safe to interrupt work so it picks up the new proxy.

## Watch a fleet

With the [`home` connection](/docs/fleet/#choose-a-connection), open the node list. Select a host and press **Enter** to see its VMs.

```sh
roostop --context home --view nodes
```

Press **3** and **t** to group VMs by host. Use `--node attic` to focus on one host or `--project lab` to filter VMs and operations by [project](/docs/projects/). Host usage requires `node.read`. If a host stops reporting, check its connection before interpreting a drop in the totals.
