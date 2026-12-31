---
title: Apply a manifest
description: Review and apply a JSON file, manage changes over time, and control what happens when entries disappear.
---

Keep the configuration for a build VM in a JSON manifest. With `roost apply diff` you can preview what will change each time you edit the file.

## Describe one VM

On Linux, check that your local node has the [image from your first VM](/docs/start/#download-an-image) and that the name `builder` is free.

```sh
roost --context local node list
roost --context local image show debian-13
roost --context local vm list --project default
```

Save this as `build.json`. It puts `builder` in the built-in `default` project and gives it two vCPUs, 2 GiB of memory and a 10 GiB root disk. Only `builder` is managed by this file. The image stays available independently.

```json
{
  "vms": {
    "builder": {
      "project": "default",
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

For a one-off VM, `roost vm create --file` accepts just the [`spec`](/docs/reference/manifest/types/#vmspec). A VM that you declare [stays](/docs/lifetimes/#create-a-vm-that-stays). One from `vm create` only does if its `spec` says `"persistent": true`.

## Review and apply

Give this file its own manager name, `build-config`. Roost uses it to track which objects belong to the file. If two files share a manager, [pruning one](#remove-an-entry) can delete objects declared in the other.

```sh
roost --context local apply diff --file build.json --manager build-config
```

Expect one new VM. If the name is taken, pick another one. When the plan looks right, apply it and inspect the result.

```sh
roost --context local apply --file build.json --manager build-config
roost --context local vm show builder --project default
```

Run the diff again. Once the objects match, applying the same file won't recreate them. Edit `memory.mib` to `4096` and preview the change again. If Roost reports a pending restart, schedule it when the guest can be interrupted.

To change a managed object by hand, you need `--force`. A later apply can replace the manual change. Deleting a managed VM manually requires `--override-manager`. A later apply can recreate it. Power is separate, so you can stop a VM and it stays stopped across applies.

## Remove an entry

Removing `builder` from the file leaves the VM alone until you apply with `--prune`. Roost then uses the last declaration to decide what to do.

| `onRemove` | Result |
| --- | --- |
| `keepData` (default) | Delete the VM and keep its disks as volumes. |
| `deleteData` | Delete the VM and its new disks. |
| `release` | Leave the VM under manual control. |

Run the preview from the same account and computer. The CLI records VM and volume declarations under `$XDG_STATE_HOME/roost/apply` (usually `~/.local/state/roost/apply`), separately for each manager and fleet. On another computer, a missing record can leave the VM in place. For automation, use the same persistent [`--state-dir`](/docs/reference/cli/apply/) on every run.

Save a copy of `build.json`, then replace its contents with `{"vms": {}}` and preview the removal.

```sh
roost --context local apply diff --file build.json --manager build-config --prune
```

Expect the preview to fail with a deletion protection error. The VM stays in place. Restore the file from your copy to keep managing it. If you intend to remove it, first apply its declaration with `protected` set to `false` inside `spec`. Then omit it again and repeat the preview. Review every affected object before removing `diff` from the command. **Applying the pruned file can delete the VM.**

After removal, check `roost --context local volume list --project default` for retained disks. Separately declared volumes remain unless their previous entry requested `onRemove = "deleteData"`. Review [NixOS removal behavior](/docs/nixos/#review-removals) separately if the module manages your objects.

## Decide what belongs together

A [manifest](/docs/reference/manifest/) can also declare images, volumes and storage pools. Include each dependency in the file or make it available before applying. For images, use `source.file` or `source.url` with a digest. On supported entries, `"adopt": true` takes over an existing unmanaged object. You can't adopt a VM.

### Changes that survive rollback

If you [manage a fleet](/docs/fleets/), a manifest can also set projects and permissions on the home node. A node entry configures an existing member, so [join the node](/docs/fleet/#join-cellar) first.

Roost applies each authority-approved entry in `signedChanges` once. Removing it from the file won't undo it. Keys in `revokedKeys` also stay revoked across rollbacks. Review [recovery options](/docs/recovery/) before changing membership.
