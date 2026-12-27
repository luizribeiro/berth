---
title: Apply a manifest
description: Review and apply a JSON file, manage changes over time, and control what happens when entries disappear.
---

A manifest is a JSON file that describes the objects you want Roost to manage. Use it to review a change before touching your machines and to repeat the same setup later. On NixOS, [the node module](/docs/nixos/) can generate a manifest for you.

## Decide what belongs together

A **manager** is the name Roost records on objects it manages together. Give each file a distinct manager name. **Pruning** means removing objects that still belong to that manager but have disappeared from its file. Two files that share a manager can affect each other's objects. For VMs and volumes Roost also consults the applying computer's [local record](#remove-an-entry).

A file can declare [several kinds of objects](/docs/reference/manifest/), including storage pools, images, volumes, VMs, projects and permissions. Images can come from a local `source.file` or a `source.url` with a digest. Declare the resources a VM depends on or make them available before applying the file. In a fleet, the home node holds shared policy while individual nodes store disk data. A node entry configures an existing member. [Join the node](/docs/fleet/#join-cellar) first.

### Changes that survive rollback

A **signed change** carries an authority's approval. Roost applies each entry in `signedChanges` once. Removing it from the manifest doesn't undo it. Likewise, a key listed in `revokedKeys` stays revoked if you remove the entry or roll back the file. Review [recovery options](/docs/recovery/) before applying changes to membership.

## Describe one VM

Go back to the **first computer** where you created `web`. [Open a shell](/docs/start/#open-a-shell) and start the user service again if needed. We'll explicitly select the local instance `default` for every command, even if you've since logged in to a fleet.

```sh
berth --instance default node list
berth --instance default image show debian-13
berth --instance default vm list --project default
```

Check the host, make sure [the Debian image](/docs/start/#get-a-debian-image) is available and choose a free VM name. Save the following as `build.json` on this computer. Each key under `vms` is a machine name. Its `spec` describes the desired configuration. Memory is in MiB and disk size in GiB. The VM uses that existing image, so this file only manages `builder`.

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

For one machine, `berth vm create --file` accepts just the [`spec`](/docs/virtual-machines/#read-the-result).

## Review and apply

Here `build-config` names the manager and `default` names the project that will hold `builder`. Review the preview before applying it. If a name conflicts with an existing object, inspect it first. **Adoption** takes over an unmanaged object with `"adopt": true` on a supported entry. VMs can't be adopted.

```sh
berth --instance default apply diff --file build.json --manager build-config
```

Expect a single new VM. If the plan matches, apply it and inspect the result.

```sh
berth --instance default apply --file build.json --manager build-config
berth --instance default vm show builder --project default
```

Run the diff again. Once the objects match, applying the same file won't recreate them. Edit `memory.mib` to `4096` and preview the change again. If Roost reports a pending restart, schedule it when the guest can be interrupted.

To change a managed object by hand, you need `--force`. A later apply can replace the manual change. Deleting a managed VM manually requires `--override-manager`. A later apply can recreate it. Power is separate, so you can stop a VM and it stays stopped across applies.

## Remove an entry

Removal policy comes from the previous declaration. For a VM, `keepData` keeps disks as volumes, `deleteData` discards the new disks and `release` leaves the VM under manual control. The CLI records VM and volume declarations locally. By default, each fleet and manager has its own record under `$XDG_STATE_HOME/berth/apply` (usually `~/.local/state/berth/apply`). Use the same computer and account, or the same persistent [`--state-dir`](/docs/reference/cli/apply/) for this manager and fleet. On a different computer, a VM can be kept because that computer has no record of declaring it.

Without `--prune`, objects omitted from the file stay where they are. To try pruning safely, save a copy of `build.json`, then replace its contents with `{"vms": {}}`. Preview what would happen.

```sh
berth --instance default apply diff --file build.json --manager build-config --prune
```

Expect the preview to fail with a deletion protection error. The VM stays in place. Restore the file from your copy to keep managing it. If you intend to remove it, first apply its declaration with `protected` set to `false` inside `spec`. Then omit it again and repeat the preview. Review every affected object before removing `diff` from the command. **Applying the pruned file can delete the VM.**

After removal, check `berth --instance default volume list --project default` for retained disks. Separately declared volumes remain unless their previous entry requested `onRemove = "deleteData"`. Review [NixOS removal behavior](/docs/nixos/#review-removals) separately if the module manages your objects.
