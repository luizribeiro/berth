# When a machine is gone

What to do when a laptop is lost, a node died, or the home node did. You need a device that is
still logged in, or a shell on a node that is left, and in some cases the fleet's authority key.

## Before it happens

- **Put the authority key away, twice.** `berth fleet init --authority-file` writes it where
  you say, such as a USB stick. It decides who belongs to the fleet, and nothing replaces a
  dead home node without it. A second key does as well as the first, so make one that you
  keep in another place:

  ```sh
  berth fleet authority add spare --key-file /mnt/other-stick/spare.pem --authority-key authority.pem
  ```

- **Have two relays** if anybody needs one, on two nodes. The fleet uses all that it knows, and
  one that died takes nobody with it.
- **Copy what matters out of your VMs.** The disks of a VM are on its node and nowhere else,
  and berth makes no backups yet.

## A laptop is gone

```sh
berth fleet revoke eva-laptop
```

That ends everything the laptop has open, on every node, within seconds. Whoever has it may
have let other devices in meanwhile. The command names those, and with `--with-approved` it
shuts them out too.

It works without the authority key while the home node answers, and with `--authority-key
authority.pem` also when it does not. If this was your only device, run it on a node, and there
let the next one in. The invite has to be made on the home node:

```sh
berth fleet invite device --user eva --authority-key authority.pem
```

The SSH keys of the laptop are another matter, because guests know those and not the fleet.
`berth vm set --remove-ssh-key` ends what berth itself gives to a guest. A key that a guest had
at its first boot is also in a file of its own, where berth does not look, and works until you
remove it there. So for each VM that knows the key, do both:

```sh
berth vm set web --remove-ssh-key eva@laptop
berth vm exec web -- sed -i '/eva@laptop/d' /home/eva/.ssh/authorized_keys
```

The second one takes berth's agent in the guest. Without it, log in with another key and do the
same.

## A node is gone

`berth node list` shows it as not online, and lists say that they are without its VMs. If it
comes back, everything is as before, so there is nothing to do for a node that is only off.

If it is dead for good, take it out of the fleet. If it was stolen, do that at once:

```sh
berth node remove attic
```

Its VMs, volumes and images were on its own disks and are gone with it. Import the images
again on another node, and make the VMs again. A relay that ran on it goes with the node.

A node that was removed and turns up again still has its VMs and runs them. The fleet does not
know it any more, so it takes a new invite, from `berth fleet invite node`, and on the node
`berth fleet join -`.

## The home node is gone

The home node writes down every change of the fleet: who may do what, and who belongs to it.
Without it VMs go on, and on the nodes that are left you can still make, change and delete
some. What waits is every change of users, roles, projects, relays and nodes.

If it comes back soon, wait. If not, make another node the home:

```sh
berth fleet home set cellar --authority-key authority.pem
```

`--dry-run` shows first what would be lost: a change that no node which answers has heard of.
If somebody else had the old home node in their hands, `--after` drops what they may have
changed.

This works from a laptop, and also on a node that is left, by its administrator.

Then the old one is a node like any other. If it only was off, it finds that out by itself when
it is back, and you are done. If it is dead or stolen, remove it as above.

An old home node that you have removed and that turns up again still thinks that it is the home
of the nodes that it knew. Remove those on it with `berth node remove`, and then let it join.

## Nobody has the authority key any more

While the home node lives, little is lost. Users, roles and projects change as before, and a
device that is logged in can still let others in. But no node can join any more, and nothing
can replace the home node. Nodes can also leave only while it answers, so do not wait:

1. Begin a new fleet with `berth fleet init` on a machine that has been in none, and make the
   projects of your VMs there with `berth access project set`.
2. For each node of the old fleet, the home node last, run `berth node remove` in the old
   fleet, `berth fleet invite node` in the new one, and `berth fleet join -` on the node. Its
   VMs go with it.
3. Make the users and their roles again, and let them log in to the new fleet.

If the home node is dead as well, the nodes that are left go on and stay as they are. Copy what
matters out of their VMs.
