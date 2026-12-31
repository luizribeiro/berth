# ADR-0056: VMs end unless somebody keeps them

Status: accepted.

## Context

A VM exists until somebody deletes it, unless its spec has an end: `ttlSeconds` counts from its creation, and `onExpire` stops or
deletes it then. `roost sandbox run` is a second way to say the latter. It makes an ordinary VM with `onExpire: delete` and a
short shutdown, and nothing in the daemon or a backend knows the word sandbox.

Two things are wrong with that.

- Forgotten VMs keep their memory and disks. A fixed time from creation is a poor guess of when somebody is done: too short for
  the VM that turns out to be useful, too long for the one that was needed for a minute.
- "Sandbox" promises an isolation that it does not add.

Products that hold people's work, such as GitHub Codespaces and Coder, stop what nobody uses, and delete it much later. Those that
run code for a program, such as Modal, delete at once. Nearly all count connections from outside as use, and not what runs inside.

## Decision

There is one kind of object, the VM. It is **persistent** or **ephemeral**. An ephemeral VM is stopped when nobody uses it, and
deleted after it has been stopped for a while. In the end, new VMs are ephemeral unless somebody says otherwise.

Stopping is a guess, so it never costs data and gives way to doubt. Deleting follows only from what is certain: how long a VM has
been stopped, or a hard end that somebody chose.

### The spec

| Field | Meaning | Default of an ephemeral VM |
| --- | --- | --- |
| `persistent` | The VM stays until somebody deletes it. | |
| `idleTimeoutSeconds` | Stop the VM after nobody has used it for so long. | 3600 |
| `keepStoppedSeconds` | Delete it after it has been stopped for so long. | 604800 (7 days) |
| `deleteAfterSeconds` | The hard end: delete it this long after its creation, used or not. | none |

- **An ephemeral VM without a hard end always has the other two timers.** Where one is missing, its default is filled in, cut to
  the limits. A VM whose hard end somebody names gets nothing else but what a limit fills in when it is made, as `--delete-after`
  does today. So no order of changes leads to an ephemeral VM that nothing would ever delete.
- **A hard end that a limit fills in switches no timer off.** The new VM gets the other two as if it had no hard end. Otherwise a VM
  that nobody uses would run until then, and if only one node has such a limit, that would depend on where the VM was placed.
- **Beside a hard end, a VM that a guest makes never gets a built-in timer**, whether the grant or a limit filled that end in. It
  gets only timers that somebody has set, as a default or as a limit for the timer. Workers do work that Roost may not see as use,
  and a fleet that limits `ttlSeconds` today must not begin to stop its workers after an hour. Without a hard end, such a VM gets
  both timers like any other.
- `persistent` is `true` by default until step 5, and `false` from then on. Naming one of the three timers without it makes the VM
  ephemeral, whatever the default is. Naming one together with `persistent: true` is an error.
- The first two timers are at most 90 days, and an idle timeout is at least 5 minutes. The guest reports every 30 seconds, and a
  connection that is open and quiet may show a sign of life only every 90, so a shorter timeout could stop a VM in use. A hard end
  is at most 90 days away when a request sets it. Whoever wants more wants a persistent VM. A longer one from a grant, a limit, a
  backup or the original of a clone is cut to 90 days, and one that a VM has already stays.
- `ttlSeconds` keeps its meaning: a persistent VM is stopped then and keeps its disks. Naming it alone makes the VM persistent, as
  today, and it is an error beside a timer or `persistent: false`.
- `onExpire` is translated: `delete` to `deleteAfterSeconds`, with an hour if there is no `ttlSeconds`, as today, and `stop` to
  `persistent: true`. The API shows it only beside `ttlSeconds`. From step 5 on, `delete` is refused with the name of the new
  field.

`CompleteSpec::lifetime()` returns `Persistent { stop_after }` or `Ephemeral { idle, keep_stopped, delete_after }`. Everybody who
asks how long a VM lives asks that, and it replaces `deleted_after()` and `on_expire()`.

### VMs that exist

- **A change that names no lifetime field, or repeats all that the VM has, leaves `lifetime()` as it is.** Otherwise the next new
  label would fill in today's defaults. For that, `rewrite` first writes the stored lifetime out in full. The API shows it that
  way too, so whatever is read can be written back. A PUT or a manifest that says something about the lifetime and leaves out a
  timer or a stop time takes that away, as today.
- What a stored spec lacks means what it meant when it was stored. `VmRow::SCHEMA` stays as it is, because a higher one would make
  every existing VM unreadable.
- **Nobody can go back to an older roostd once there is a VM whose record says `persistent`:** a new one, or one whose spec
  somebody has changed since. It cannot read such a record, so it neither lists nor stops the VM, which may go on running or start
  with its host. Whatever needs the records of all VMs fails as well, such as creating a VM or deleting an image. The disks stay,
  and with the new version all is there again.
- The same holds for the definition in a backup. `BackedUpVm::parse` writes the lifetime out, and a restore refuses a spec that
  does not say `persistent`.
- A patch with `persistent: true` removes the timers that the VM has. This is the request that saves a VM, so it works alone.
- A protected VM is made ephemeral only by a request that also says `protected: false`, as today.

### What counts as use

| Signal | Where it comes from |
| --- | --- |
| An `exec`, `ssh` or `cp` is open, or a connection through `connect`. One that only listens does not count. | `Node::open` in roostd, which all of them go through |
| Somebody typed on the serial console. An open console alone does not count. | The same |
| A TCP segment other than a SYN, or a datagram, went to a forwarded port (Linux) | The relay in `roost-launch` |
| Somebody is logged in: a logind session whose class is `user` or begins with `user-`, as that of root does since systemd 256, in any state but `closing`, and not on the serial console | The guest agent |
| Something in the guest holds a block inhibitor for `idle` or `shutdown`, also a weak one | The guest agent, from logind |
| The guest got something under a grant or has a stream open under one, such as a runner that waits for a worker. A refused request does not count, also one beyond a limit or without room on any node: a guest that asks again and again would keep its VM up forever. One that asks for a worker that is still being made or started counts as at work, and so does one that asks for a worker on a node that is gone. | The guest API in roostd |
| Somebody changed the VM or its power | The operation |

- **The idle counter advances only while roostd knows that nobody uses the VM.** That is so while roostd controls this run, the
  guest runs and is not paused, the agent is ready, and a recent report told of logins and inhibitors. For a VM with a network
  card, the relay has to see its traffic as well. It is also so while the VM is down and waits for a restart. Otherwise the
  counter stands still, and `vm show` says why.
- So some VMs that run are never stopped as idle: those without an agent or without logind, those on QEMU/HVF, those on VZ with a
  network card, and those that a former version of Roost started. They run until somebody stops them or their hard end comes.
  `vm create` says so.
- CPU time and other traffic do not count. Updates of the guest would keep it up forever, and an agent that waits for a model
  would look idle. Step 2 says in the log of the node when nobody has used a VM for so long. It cannot say how busy the VM was,
  because roostd reads CPU times only for whoever asks for them, and counts no traffic of a single VM.
- A detached process does not count either, such as an agent in tmux whose user has gone. `systemd-inhibit --what=idle COMMAND`
  keeps the VM up for as long as the command runs. It needs nothing from Roost in the guest.
- The agent tells of logins and inhibitors in the `GuestReport` that the proxy asks for every 30 seconds.
- The relay marks use in a file of the run, at most every 30 seconds. The proxy has the same account, and sends an event when the
  file changes. Nobody compares times, and `roost-privd` stays as it is.
- A health check that exchanges data with a forwarded port keeps a VM up. `vm show` names the signal that counted last.

### When a VM counts as stopped

- A VM counts as stopped while it is down and **nothing would start it again**: somebody or an idle stop has stopped it, or its
  run strategy does not restart it after the way it ended. One that waits for a restart does not count.
- **A `keepStoppedSeconds` below 7 days, 0 included, holds only if roostd noted that the end of the last run was wanted.**
  Otherwise it is 7 days. Nothing else tells afterwards: a host that shuts down, a VMM that somebody killed and a guest that
  powered off can leave the same reason and the same desired power. roostd writes the note when
  - a stop that somebody asked for is done, also if the VM was down already;
  - the guest has shut down after an idle stop asked it to, and roostd knows that nobody has used the VM since. It does not know
    that if it was restarted in between, or if it heard nothing of the guest for too long;
  - the VMM or its proxy told that the guest powered off by itself, and nobody on the host had asked it to.
- An exit code of 0 is not enough, because a VMM that is told to quit has the same, and so has a kernel that panics while roostd
  is away. **Only VZ tells no more than that.** There a poweroff in the guest always means 7 days, and only after an idle stop is
  the exit code taken for the guest's.
- There is no note if somebody wants that run to go on and no stop has begun since, other than an idle stop that the guest
  refused. They have asked for a start, and may have been told that a stop is under way, or that the VM is up while its guest was
  going down. Or they have used the VM after an idle stop had asked its guest, which may still go down for that. This is in
  `vm_activity` as well, for the next roostd.
- The note belongs to one run, and goes when somebody or something starts the VM or gives it other disks, also if that fails or is
  refused. Other changes of the VM leave it. One that is missing or cannot be read means 7 days, as for a VM that has not run yet.
- **With 0, stopping the VM deletes it**, and `vm stop` says so. So **less than an hour holds only for an end after it was set**:
  whoever stopped the VM before that did not say that it may go, and whoever means days may write 7. If a change leaves a VM that
  is down with less than an hour, and it had more or was persistent, it is kept for 7 days, or until somebody stops it once more.
  The same goes for a change during an idle stop. From an hour on, the count starts over with the change, and that leaves time to
  react. Whoever wants the VM gone now has `vm delete`.
- For that, `vm_activity` has the value as well, if it was less than an hour when roostd last saw the run up or began to stop it.
  If it has become longer since, it has the longer one, and nothing from an hour on. Only a value that is not below that holds. A
  guest that powers off within seconds of the change is too early for that, and its VM is kept for 7 days as well.

### How time is counted

- Only time that roostd has watched counts, for both counters. Every look of the reconciler adds the time since the last look, but
  never more than a few seconds, on a clock that stands still while the host sleeps. So a laptop that slept or was off for a month
  deletes nothing when it comes back.
- Every request that changes the VM, its lifetime or its power sets both counters to zero, in the transaction of the change or
  when its operation ends. So nobody loses a VM to a count from before the change. A backup or a copy changes nothing of the VM and
  leaves both alone, also if the VM is down for its backup. Otherwise one every night would keep the VM forever.
- **The idle counter is only in memory, and nobody makes up for what roostd did not see.** It is at zero after a restart of roostd,
  and after the connection to the proxy of a run was lost and is back.
- **It also starts over once a use would have gone unheard for too long**, whatever becomes of the VM after that. For the ports
  that is 30 seconds without a connection to the proxy, with the proxy of another version, without a relay that sees the traffic,
  or with a last report of more than 90 seconds, because the proxy may hang. It is the same 30 seconds without any look, as while
  the host does not answer, because nobody saw then what became of the connection or the VM. For logins and inhibitors it is five
  minutes in which no agent told of them. While the VM is down or paused, nobody can use it.
- So a VM that starts again by itself keeps its count: its new proxy and its agent are there within that time, or it has crashed
  again. The proxy tells whoever connects whether somebody has used a port before, and then the counter starts over. What roostd
  can still miss is a use shortly before a VM goes down, if its proxy was gone or hung by then: of a port for 30 seconds to two
  minutes, and of anything for at most five.
- For two minutes after a proxy first says that the relay sees the traffic the counter stands still: a connection that was there
  before shows itself about every 90 seconds.
- A start by roostd or by the host is not use and does not reset the idle counter, or a VM in a crash loop would never end. If the
  counter is over while a VM waits for its restart, the desired power becomes stopped, and the VM counts as ended by the crash.
  The same goes for a VM that has no room after its host has booted, and for one whose starts fail, also if somebody asked for the
  first of them. **Nobody wanted that, so the note about the end goes, and the VM is kept for 7 days at least.** Its CPUs and
  memory go back at once.
- The counter for stopped VMs belongs to the last run, and is zero for any other. It is in a record of its own, `vm_activity`,
  with the note on how that run ended, because each write of `VmRow` changes the ETag of the VM. It is written when the stored
  value is more than five minutes off, all VMs of a look in one transaction, and at once when a request resets it.
- The hard end works like `ttlSeconds` with `onExpire: delete` today.

### Stopping and deleting

- An idle stop asks the agent to shut the guest down. **It never cuts the power.** Only a hard end may do that, as today.
- The agent looks for logins and inhibitors right before it does so, because its last report can be 90 seconds old. It refuses if
  there is one, or if it cannot tell.
- If the agent refuses, the stop has failed and the VM goes on. The next attempt waits by the same backoff as a restart. A VM has
  one backoff for stops and deletions, so a guest that keeps refusing can put off the hard end by up to five minutes.
- If the agent agrees or does not answer, the guest may be going down, and nobody can bring it back. From then on its desired
  power is stopped and the reason is `idle`, however long the guest takes. If it still runs after its time to shut down, it keeps
  its power, and `vm show` names `vm stop --force`.
- **The exception is a VM that somebody uses after that.** If its guest still runs once the idle stop is over, its desired power is
  running again and there is an event, so it is like any other VM and can become idle again. A crash would be its end otherwise.
  Only use that roostd has seen does this, and one that has just started has seen none.
- Opening a stream counts itself first and is then refused if an idle stop holds the lock of the VM. The transaction that begins
  an idle stop refuses if a stream is counted. The operation carries the reason `idle` and what the agent said, so both hold after
  a restart of roostd.
- A stop, restart or deletion that somebody asks for takes the place of an idle stop that is under way. A change of only the
  lifetime or the protection is taken meanwhile, because this may be the last moment to keep the VM. A start and all other changes
  are refused until it is over, and count as use, so a VM with `keepStoppedSeconds: 0` then stays for 7 days. A console can still
  be opened, because its last words say why a guest does not go down.
- A deletion is for the version of the record that the decision was made for, as today. Starting or changing the VM changes it.
- A VM with snapshots is not deleted, and says why. Roost gives an ephemeral VM none, so this should not happen.
- A VM that was stopped as idle gives its CPUs and memory back to the node, like one whose time is over (`must_claim`), and claims
  them again when it starts.
- So the host does not start such a VM when it boots, because it asks nobody whether the memory is still there. That holds even if
  somebody makes the VM persistent and it has `autostart`: it starts with its host again once somebody has started it.
- **A stop that somebody asks for on a VM that is down as idle** makes it one that somebody stopped, so nothing brings it back but
  a start. Its reason becomes `requested`, and it claims its CPUs and memory again. If others have them by now, it stays without
  them, and its host does not start it.
- `vm list` and `vm show` say when a VM would be stopped or deleted, and `vm create` says it once. A day before a deletion there
  is an event, if the VM is kept for longer than that. There is none before a hard end.
- `vm stop` says beforehand that it deletes a VM with 0. If a VM is kept for 7 days although its spec says less, it says how soon
  that one goes after the stop. Both times it names what keeps the VM. At a terminal it asks first, also if it cannot find out what
  the stop does, and without one it goes on. Afterwards it says when the VM goes.
- **Coming back.** `vm ssh`, `exec`, `cp` and `connect` start a VM that was stopped as idle, and say so. If the idle stop is still
  under way, they ask for the start nevertheless, because the refusal counts as use and keeps a VM with 0, and wait for the end of
  the stop. Without `vm.power`, or if the node has no room by now, they give the reason instead. The API starts nothing by itself.

### What else depends on it

| | Persistent | Ephemeral |
| --- | --- | --- |
| Protected from deletion | By default, if a person made it | Never |
| Reach by default | `lan` | `lan`, or `internet` with `keepStoppedSeconds: 0` or a hard end that somebody chose, as today |
| Snapshots and moves | Yes. No moves with a stop time, as today | Refused, with a hint to `vm set --persistent` |
| May delete itself | No | Yes |
| In a manifest | Yes, also with `ttlSeconds` | Refused, because the next run would make it again without its data |

Reading a `Manifest` gives every VM without `persistent` the value `true`. The client, the converger and roostd all read the file
through that type. They have to agree, because roostd lets the converger do only what the file says.

An older `roost apply` does not know the word and leaves it out. So a create that names a manager and says nothing about the
lifetime makes a persistent VM, whatever the defaults say, the built-in one included. It takes `vm.persist`, and is refused under
the limit `persistent: false`, as if it had said so.

A VM that exists reaches less by itself only when it becomes ephemeral, and never more. Whoever moves the end of an ephemeral VM, or
keeps it, has said nothing about the network. A PUT that names an interface and leaves out its reach, although somebody chose that,
goes back to the default, as with any other field, and that can be more.

A PUT or a manifest that names no interface says nothing about the network. The VM gets the default interface, whatever the others
were called, and it reaches no further than the widest of them. If the VM had none, it is the default reach of a VM like it.

### Who may do what

- **A right of its own.** `vm.persist` is needed to make a persistent VM or to make one persistent. A change is judged by
  comparing `lifetime()` before and after, and a create, a clone or a restored backup by its result. The roles operator and admin
  have it. A custom role without it can only make ephemeral VMs.
- `CloneVm` can say `persistent: false`, so such a person can still copy a persistent template. The copy is not protected,
  whatever the source is. With `persistent: true` the copy stays, also if the source is ephemeral or has a time at which it is
  stopped, and that takes `vm.persist`.
- **Limits.** `limits.vm` gets `persistent`, `idleTimeoutSeconds`, `keepStoppedSeconds` and `deleteAfterSeconds`. They hold for
  everybody. For a new VM they are filled in where nobody chose a value. From a VM that exists they take nothing, and only keep it
  from getting more, as today. With `persistent: false`, a plain create makes an ephemeral VM, and a request for a persistent one
  is refused. The other three concern only ephemeral VMs. The limit `ttlSeconds` keeps its meaning: every VM needs an end within
  that time, and `deleteAfterSeconds` is one.
  - `persistent: true` is no limit, and is refused.
  - With `persistent: false`, `protected: true` without a word about the lifetime is refused, whether that is a limit or a default.
    Under the limit, so is a new VM from a manifest, because every declared VM is persistent.
  - No hard end is filled in for a VM that exists. It counts from the creation, so it could be over already.
  - A PUT that keeps the hard end of a VM and drops one of the other timers is refused if there is a limit for that timer.
  - **A VM that moves exists already**, so `persistent: false` of the fleet or of a project does not hold for it. That of the node
    that it comes to does, because the owner of that node wants no such VM there, and a create on another node must not be a way
    around it.
  - The limit of one node spares nobody the right. What the fleet and the project say decides who may make a VM, before anybody
    knows where it will run.
- **A repeated create** that says nothing about the lifetime finds the VM that it made, also without `vm.persist`. The default may
  have been another one then. The node asks for the right before it makes a new VM.
- **What this does not do.** Right and limits keep VMs from being forgotten. Somebody who wants to keep an ephemeral VM up can, by
  using it, by moving its hard end, or by running it where nobody can see whether it is used, such as without an agent. Whoever
  has to rule that out sets `limits.vm.deleteAfterSeconds`.
- **Defaults** are for projects and the fleet. A node has only limits, because how long a VM lives must not depend on where it was
  placed. A change of a default concerns only new VMs. If somebody takes back the `persistent: true` of a VM that exists, a
  default does not make it ephemeral. Today's defaults for the timers reach such a VM only if somebody takes back a timer or its
  hard end, or makes a persistent VM ephemeral. That takes `vm.power` if the VM could be stopped sooner by it, and `vm.delete` if
  it could be deleted sooner.
- **Shorter lives.** Giving a VM an idle timeout, or a shorter one, takes `vm.power`. Making it ephemeral, or shortening how long
  it is kept, takes `vm.delete`.
- **Guests with a grant.** `persistent` in a grant works like `nested`: it answers for `vm.persist` when the guest makes a VM, and
  writing such a grant takes `vm.persist` in its project. Without it, a VM has a hard end of at most `maxTtlSeconds`, and gets
  that one if it names none. The home node sets its quota aside for that long. What becomes of the workers when their runner is
  deleted does not change.

### Commands and settings

`vm create`, `vm set` and `vm clone` get `--persistent` and `--ephemeral`, which take no value and exclude each other. The first
two also get `--idle-timeout` and `--keep-stopped`. `--delete-after` stays and sets `deleteAfterSeconds`. `--stop-after` stays as
it is. `vm set --persistent` does what `--keep` does today: it also removes a stop time and protects the VM. `--persistent
--stop-after` is allowed, because a VM that is stopped then keeps its disks. `--keep` and `roost sandbox` go away in step 5.

| For | Command | Declared |
| --- | --- | --- |
| One VM | `vm create`, `vm set` | No ephemeral VMs |
| Defaults of a project | `access project set NAME` with `--persistent on\|off`, `--idle-timeout`, `--keep-stopped` | `defaults` of the project |
| Defaults of the fleet | `fleet settings` with the same options | `fleetSettings.defaults` |
| Limits of the fleet, or of one project with `--project` | `fleet settings` with `--vm-persistent off`, `--max-idle-timeout`, `--max-keep-stopped`, `--max-delete-after` | `fleetSettings.limits.vm`, `fleetSettings.projectLimits.NAME.vm` |
| Limits of a node | None, as today | `limits.vm` in the configuration of the node |

- The project wins over the fleet, and the fleet over what is built in. Of the limits, the strictest holds. `roost settings show`
  says what holds in a project and who set it.
- A hard end has no default. Whoever wants one for all VMs sets the limit, which is filled in.

## Steps

1. The fields, `lifetime()`, and the rules for VMs that exist, for backups and for manifests. `deleteAfterSeconds` works. The
   other two timers and a plain `persistent: false` are answered with `not_implemented`. The name of the right exists, so that
   roles can be prepared.
2. The signals and the idle counter. Roost only shows what it would do, for all VMs.
3. Idle stops and deletions, with all counters at zero. The right and the limits. The options of the commands, and coming back.
4. Defaults for projects and the fleet. Whoever wants to can now have ephemeral VMs by default.
5. The other built-in default. `sandbox` and `--keep` go away, and `onExpire: delete` is refused.

No step changes how long an existing VM lives. Each can wait for as long as the one before it needs.

## Consequences

- VMs that nobody needs give their memory back within an hour or so, and their disks a week later, without anybody thinking of it.
- Others may have that memory by the time somebody comes back, so starting a VM that was stopped as idle can fail for lack of
  room.
- Somebody will lose a VM that they wanted to keep. The week, the event before its end and the output of `vm create` are there to
  make that rare.
- Work that is detached needs `systemd-inhibit` or a persistent VM. This will surprise people who run agents in tmux.
- On a Mac, a VM with a network card is never stopped as idle until the agent can report connections from outside.
- A guest that agrees to shut down and then hangs keeps its memory until somebody looks at it.
- From step 3 on, a role with `vm.create` and without `vm.persist` has to say `--ephemeral` until the default changes.
- A client that makes VMs with the API and wants them to stay has to say `persistent: true` before step 5, unless it names itself
  as their manager.

## Alternatives

- **Delete at once when idle.** Simpler, but idleness is a guess, and deleting cannot be undone.
- **CPU or network traffic as use.** Wrong in both directions, as said above.
- **`roost keep-awake` in the guest.** Most guests have no `roost`, and their users may not call the guest API.
- **Read the connections of forwarded ports from the kernel.** It needs no relay, but misses short requests between two looks.
- **An idle timeout wherever nothing is seen.** It would stop VMs on a Mac while somebody uses them, and every VM that ran during
  an update of Roost.
- **Let `ttlSeconds` mean the hard end.** Alone it means a stop today, so old requests would delete.
- **Take `ttlSeconds` away as well.** An idle timeout covers most of what a stop time is for. But manifests that have one would be
  refused as a whole, old backups could not be restored as they were, and nothing would be gained but one field less.
- **Fill in defaults only for a new VM.** Then what a change means depends on its wording, and one that takes the timers back
  leaves an ephemeral VM that never ends.
- **Keep the memory of a VM that was stopped as idle.** Coming back would always work, but a node would be full of VMs that nobody
  uses for a week.
- **Compare timers with the defaults for `vm.persist`.** Whoever may change the project could raise them.
- **Limits without a right.** They hold for everybody in a project, so two people in one project could not differ.
- **A sandbox as an object of its own.** A second API for what is a VM in every other respect.
