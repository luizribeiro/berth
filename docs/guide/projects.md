---
title: Projects
description: Find a VM in the right project, set a default for new VMs and check what remains before retiring a project.
---

Use projects to give a team access to its own VMs and volumes across the fleet. On the [administrator's laptop](/docs/fleet/#choose-a-connection), `--context home` selects the fleet and user. `--project` selects resources within it.

Check that `practice` is unused. `access project set` also updates existing projects.

```sh
roost --context home access project list
```

## Give a project a default

Give new VMs in `practice` two minutes to shut down gracefully before Roost cuts power.

```sh
roost --context home access project set practice --stop-timeout 2m
roost --context home access project show practice
roost --context home settings show --project practice --node attic
```

Use [Debian on `attic`](/docs/fleet/#choose-where-a-vm-runs) to create a stopped VM with deletion protection off. Create a separate 1 GiB volume on the same host.

```sh
roost --context home --via attic vm create web --on attic --project practice \
  --image debian-13 --run-strategy manual --protected off
roost --context home --via attic volume set data --project practice --size 1G
```

## Find the right web

Two projects can each have a VM called `web` or a volume called `data`. Without `--project`, a lookup by name searches `default`, while lists span all projects you can see. Use the project name or pass the object's stable ID in place of its name.

`vm list` covers the fleet. Volume commands work on the node you contact, so use `--via attic` for `data`.

```sh
roost --context home vm show web --project practice
roost --context home vm list --project practice
roost --context home --via attic volume list --project practice
```

Look for a stop timeout of 120 seconds from `practice`. Clear the default for future VMs and check `web` again.

```sh
roost --context home access project set practice --stop-timeout none
roost --context home vm show web --project practice
```

`web` keeps its timeout. A new VM can override a default, but [fleet limits](/docs/settings/) still apply. A project can also decide [how long its new VMs live](/docs/settings/#let-new-vms-end-by-themselves).

## Retire the practice project

Every node must confirm the project is empty. Expect this preview to fail and report one VM and one volume on `attic`.

```sh
roost --context home access project delete practice --dry-run
```

Check the project on each command. **These commands delete `web`, its boot disk and `data` in `practice`.**

```sh
roost --context home vm delete web --project practice
roost --context home --via attic volume list --project practice
roost --context home --via attic volume delete data --project practice
roost --context home access project delete practice --dry-run
```

Even a [retained disk](/docs/virtual-machines/#stop-or-delete-a-vm) blocks deletion. Once the preview succeeds, remove the project.

```sh
roost --context home access project delete practice
roost --context home access project list
```

Reusing `practice` creates a new project with a fresh ID. Its old defaults and [project permissions](/docs/access/#retire-a-shared-project) are gone. Fleet limits for the name still apply.
