---
title: Projects
description: Find a VM in the right project, set a default for new VMs and check what remains before retiring a project.
---

Your [first VM](/docs/start/) is called `web` and belongs to the **project** called `default`. A project groups VMs and **volumes**, the storage that holds disk data. You can give people access to one project. The data itself stays on the host.

## Find the right web

Use the shell on the host where you started `web`. The name `default` appears twice here. `--instance default` connects to your local daemon. `--project default` selects resources within it. Later, a saved [context](/docs/fleet/#choose-a-connection) can choose a remote connection.

```sh
berth --instance default access project list
berth --instance default vm show web --project default
berth --instance default vm list --project default
berth --instance default volume list --project default
```

Leave out `--project` when looking up a VM by name and Roost looks in `default`. Leave it out of a list and you can see resources across projects. Two projects can each have a VM called `web` or a volume called `data`. Each object has its own stable ID. You can pass that ID in place of its name to select it directly.

## Give a project a default

Check that `practice` is unused. The `set` command creates a project or updates an existing one. Give new VMs in this project two minutes to shut down gracefully before Roost cuts power.

```sh
berth --instance default access project set practice --stop-timeout 2m
berth --instance default access project show practice
berth --instance default settings show --project practice
```

Use the [Debian image](/docs/start/#get-a-debian-image) again. Create a second `web` that starts stopped (`manual`), with deletion protection off so you can discard it. Make an empty 1 GiB volume separately.

```sh
berth --instance default vm create web --project practice --image debian-13 \
  --run-strategy manual --protected off
berth --instance default volume set data --project practice --size 1G
berth --instance default vm show web --project practice
berth --instance default volume list --project practice
```

Look for a stop timeout of 120 seconds from `practice`. A VM can override this default. Clear it for future VMs and check the existing VM again.

```sh
berth --instance default access project set practice --stop-timeout none
berth --instance default vm show web --project practice
```

The second `web` keeps its timeout. Administrators can also set [limits](/docs/settings/) that apply even when you specify a value.

## Retire the practice project

Deleting a project requires it to be empty. A **dry run** checks whether the deletion would succeed without deleting anything. Expect this one to report both a VM and a volume.

```sh
berth --instance default access project delete practice --dry-run
```

Check the project on each command. **These commands delete the practice VM, its boot disk and the separate volume.** The first VM in `default` keeps running.

```sh
berth --instance default vm delete web --project practice
berth --instance default volume list --project practice
berth --instance default volume delete data --project practice
berth --instance default access project delete practice --dry-run
```

Even a volume [kept from a deleted VM](/docs/virtual-machines/#stop-or-delete-a-vm) blocks deletion. Once the check succeeds, remove the empty project and confirm that `practice` is gone.

```sh
berth --instance default access project delete practice
berth --instance default access project list
berth --instance default vm show web --project default
```

Reusing `practice` creates a new project with a new ID. Its old defaults and project-specific permissions are gone. Fleet limits for the name still apply. See [retiring a shared project](/docs/access/#retire-a-shared-project) for the checks across multiple hosts.
