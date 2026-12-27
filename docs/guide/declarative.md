---
title: Apply a manifest
description: Review and apply a JSON file, manage changes over time, and control what happens when entries disappear.
---

A manifest is a JSON file that describes the objects you want Roost to manage. Use it to review a change before touching your machines and to repeat the same setup later. On NixOS, [the node module](/docs/nixos/) can generate a manifest for you.

## Decide what belongs together

A **manager** is the name Roost records on objects it manages together. Give each file a distinct manager name. **Pruning** means removing objects that still belong to that manager but have disappeared from its file. All objects with the same manager are in scope, even if you created them from different files.

A file can declare [several kinds of objects](/docs/reference/manifest/), including storage pools, images, volumes, VMs, projects and permissions. Images can come from a local `source.file` or a `source.url` with a digest. Declare the resources a VM depends on or make them available before applying the file. In a fleet, the home node holds shared policy while individual nodes store disk data. A node entry configures an existing member. [Join the node](/docs/fleet/#join-cellar) first.

### Changes that survive rollback

A **signed change** carries an authority's approval. Roost applies each entry in `signedChanges` once. Removing it from the manifest doesn't undo it. Likewise, a key listed in `revokedKeys` stays revoked if you remove the entry or roll back the file. Review [recovery options](/docs/recovery/) before applying changes to membership.

## Describe one VM

Start with `debian-13` from [the first VM guide](/docs/start/#get-a-debian-image). Save this as `lab.json`. Each key under `vms` is a machine name. Its `spec` describes the desired configuration. Memory is in MiB and disk size in GiB. The VM uses that existing image, so this file only manages `builder`.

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

For one machine, `berth vm create --file` accepts just the [`spec`](/docs/virtual-machines/#read-the-result).

## Review and apply

Use the same name (`lab`) for the preview and the actual change. If a name conflicts with an existing object, inspect it first. **Adoption** takes over an unmanaged object with `adopt: true` on a supported entry. VMs can't be adopted.

```sh
berth apply diff --file lab.json --manager lab
berth apply --file lab.json --manager lab
berth vm show builder
```

Run the diff again. Once the objects match, applying the same file won't recreate them. Edit `memory.mib` to `4096` and preview the change again. If Roost reports a pending restart, schedule it when the guest can be interrupted.

To change a managed object by hand, you need `--force`. A later apply can replace the manual change. Deleting a managed VM manually requires `--override-manager`. A later apply can recreate it. Power is separate, so you can stop a VM and it stays stopped across applies.

## Remove an entry

Removal policy comes from the previous declaration. For a VM, `keepData` keeps disks as volumes, `deleteData` discards the new disks and `release` leaves the VM under manual control. If you supply [`--state-dir`](/docs/reference/cli/apply/), keep using the same persistent directory so Roost remembers those choices.

Without `--prune`, objects omitted from the file stay where they are. To review possible removals, include the same manager name and preview pruning.

```sh
berth apply diff --file lab.json --manager lab --prune
```

Check every removal before running the same command without `diff`. Pruning considers **all objects with this manager name**. Two unrelated files using the default manager `cli` can affect each other.

For CLI manifests, a VM is protected from pruning unless you previously applied `spec.protected = false`. A volume remains unless its previous entry requested `onRemove = "deleteData"`. Review [NixOS removal behavior](/docs/nixos/#review-removals) separately if the module manages your objects.
