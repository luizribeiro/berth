# ADR-0055: what berth stores, signs and sends may only grow

Status: accepted, 2026-12-26.

## Context

A fleet is updated node by node, so its nodes have different versions for a while. The proxy of a VM is as old as the last start of
the VM, the agent in a guest as old as its image, and a client as old as the laptop. An approval that an authority signed can be
good for years, and the first change of a roster for as long as the fleet exists. None of them can be asked to write again what they
wrote. Up to version 0.1.0 nothing had to be kept. From then on everything has to.

## Decision

Every later version reads what an earlier one stored, signed or sent, and gets the same from it. An earlier version that meets
something later says that it is too old, or leaves it out where that gives nobody more rights. How something may change:

| What | Its version | What may come later |
| ---- | ----------- | ------------------- |
| Rows of the database | `Record::SCHEMA` of the kind | A field with a default, if an older version does no harm when it loses it. Anything else needs a higher number and an `upgrade` from each lower one. An older berthd does not open a row with a higher number. |
| Changes of the roster | none | An operation at the end of `RosterOp`. An older node sees that the signature holds, keeps what it has, and says that it is outdated. No new domain: the signature would look wrong instead of new. |
| Everything else that is signed | the domain, such as `berth/key-binding/v3` | Nothing. The bytes are in the order of the fields, so another field is another type with the next number. The type before stays, as long as something can still have been signed with it. |
| JSON in what is signed: the policy, what a node offers | none | A field or a value. In the policy an older node takes everything away that depends on it. What a guest asks for is refused if it is not understood whole. |
| What nodes ask each other | none | An answer may have more. A request may not, because the other node would do only half of it: it refuses what it does not know. So a new field of a request is left out while nobody uses it. |
| Commands for a proxy, and its events | `PROTO` of `berth-vmm-proto` | A field, a command or an event. A higher major number cuts off all VMs that run, until they are stopped. |
| Requests to the agent in a guest | none | A field or a request. An older agent answers `unsupported`, and berth does without. The ports 1000, 1001 and 1083 stay. |
| Messages between berthd and berth-privd | `PROTO` of `berth-privd-proto` | Anything with another number. One package has both, and if one of them was not restarted, both say so. The hello stays as it is. |
| `launch.bin`, and the files next to a disk | the first field | Anything with another number, if the code reads the number before as well. |
| `exit.bin` | the first byte | A field at the end. |
| The greeting between endpoints | `berth/1`, the ALPN | Nothing. Another one gets another ALPN. |
| Texts that people copy | the first byte of `berth-invite-`, none in `berth-address-` | An invite with another number says which side to update. An address may have more fields. |
| Files of `berth` and of `berth apply` | none | A field with a default. |
| The appliance | `berth/system/v2` for what an update consists of | Another way to install needs a system that knows it first. The sizes of the partitions stay as they were when the node was installed. |

What gives the same result on all nodes is also a form: the checks of `State` in `berth-fleet-core` and what raises the generation of an object.
If one version accepts a change that another refuses, they no longer agree on the rest. A check may only become stricter for a new
operation.

Nothing that was named keeps its name for another meaning: a privilege, a capability, a field or a unit.

## How it is kept

- `crates/*/*/tests/forms/<name>-<version>.json` has samples of all this, for each version that came out. `berth-forms` checks that
  the code reads them all, that nothing of them gets lost, and that this version writes what its own file says.
- `just bless` writes the files of the version in `Cargo.toml` again. A difference there is a change of a form, and has to follow
  the table above. The files of versions that are out never change. A sample that the code cannot read any more is never dropped:
  as long as its version is not out, somebody changes it by hand.
- So the first commit after a release raises the version. Until then a changed form would be written into the file of a version that
  others already have.
- A new row, message or signed object gets a sample. For rows, nodes and the audit log the tests ask for one.
- `crates/daemon/fleet/src/tests/versions.rs` runs a fleet in which one node says more than the others know.

## Consequences

- Code to read an old form stays for as long as something of that form can exist. For what an authority signed that is for ever.
- Whoever goes back to an older version finds a database with newer rows, which the older berthd does not open. The appliance
  notices this and starts the newer system again.
- The tests know what this version writes, not what an earlier program does with it. Once a second version exists, one fleet with
  both programs has to be part of the slow tests.
