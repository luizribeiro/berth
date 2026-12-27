---
title: Apply a manifest
description: Review and apply a JSON file, manage changes over time, and control what happens when entries disappear.
---

A manifest is a JSON file that describes the objects you want Roost to manage. Use it to review a change before touching your machines and to repeat the same setup later. On NixOS, [the node module](/docs/nixos/) can generate a manifest for you.

## Describe one VM

Start with `debian-13` from [the first VM guide](/docs/start/#get-a-debian-image). Save this as `lab.json`. The VM uses that existing image, so this file only manages `builder`.

```json
{
  "vms": {
    "builder": {
      "spec": {
        "cpu": { "vcpus": 2 },
        "memory": { "mib": 2048 },
        "disks": {
          "root": { "source": { "image": "debian-13" }, "size": 10 }
        }
      }
    }
  }
}
```

Each key under `vms` is a machine name. Memory is in MiB and disk size is in GiB. The `spec` object on its own is also valid input to `berth vm create --file`.

## Review and apply

Give each manifest a distinct manager name. Roost uses this name to identify which objects belong to the file.

```sh
berth apply diff --file lab.json --manager lab
berth apply --file lab.json --manager lab
berth vm show builder
```

Run the diff again. Once the objects match, applying the same file won't recreate them. Edit `memory.mib` to `4096` and preview the change again. If Roost reports a pending restart, schedule it when the guest can be interrupted.

To change a managed object by hand, you need `--force`. A later apply can replace the manual change. Power is separate, so you can stop a VM and it stays stopped across applies.

## Remove an entry

Without `--prune`, objects omitted from the file stay where they are. To review possible removals, include the same manager name and preview pruning.

```sh
berth apply diff --file lab.json --manager lab --prune
```

Check every removal before running the same command without `diff`. Pruning considers **all objects with this manager name**. Two unrelated files using the default manager `cli` can affect each other.

For CLI manifests, a VM is protected from pruning unless you previously applied `spec.protected = false`. A volume remains unless its previous entry requested `onRemove = "deleteData"`. Review [NixOS removal behavior](/docs/nixos/#review-removals) separately if the module manages your objects.
