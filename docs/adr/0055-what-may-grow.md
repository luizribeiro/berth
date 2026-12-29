# ADR-0055: Versioning stored and transmitted data

Status: revised for experimental releases.

## Context

Roost writes records that survive a daemon restart and exchanges messages
between clients, nodes, VM proxies and guest agents. A recipient that
misinterprets a request or a signed grant could give someone unintended
access.

## Decision

Until 1.0, expect breaking changes to wire and storage formats. Run the
components of a fleet from the same revision. Even within a build, a reader
must reject unsupported operations and fail safely on unknown permissions.

The table describes how to extend a format when retaining compatibility.

| What | Its version | What may come later |
| ---- | ----------- | ------------------- |
| Rows of the database | `Record::SCHEMA` of the kind | Each kind has one schema. Raise it for a breaking change. Reads, writes and deletes refuse any other schema. |
| Changes of the roster | none | An operation at the end of `RosterOp`. An older node sees that the signature holds, keeps what it has, and says that it is outdated. No new domain: the signature would look wrong instead of new. |
| Everything else that is signed | the domain, such as `roost/key-binding/v3` | Nothing. The bytes are in the order of the fields, so another field is another type with the next number. The type before stays, as long as something can still have been signed with it. |
| JSON in what is signed: the policy, what a node offers | none | A field or a value. In the policy an older node takes everything away that depends on it. What a guest asks for is refused if it is not understood whole. |
| What nodes ask each other | none | An answer may have more. A request may not, because the other node would do only half of it: it refuses what it does not know. So a new field of a request is left out while nobody uses it. |
| Commands for a proxy, and its events | `PROTO` of `roost-vmm-proto` | Both ends require the same major and minor version at every connection. Stop VMs before switching protocol versions. |
| Requests to the agent in a guest | none | A field or a request. An older agent answers `unsupported`, and roost does without. The ports 1000, 1001 and 1083 stay. |
| Messages between roostd and roost-privd | `PROTO` of `roost-privd-proto` | Anything with another number. One package has both, and if one of them was not restarted, both say so. The hello stays as it is. |
| `launch.bin`, and the files next to a disk | the first field | Anything with another number, if the code reads the number before as well. |
| `exit.bin` | the first byte | A field at the end. |
| The greeting between endpoints | `roost/1`, the ALPN | Nothing. Another one gets another ALPN. |
| Texts that people copy | the first byte of `roost-invite-`, none in `roost-address-` | An invite with another number says which side to update. An address may have more fields. |
| Files of `roost` and of `roost apply` | none | A field with a default. |
| The appliance | `roost/system/v2` for what an update consists of | Another way to install needs a system that knows it first. The sizes of the partitions stay as they were when the node was installed. |

What gives the same result on all nodes is also a form: the checks of `State` in `roost-fleet-core` and what raises the generation of an object.
If one version accepts a change that another refuses, they no longer agree on the rest. A check may only become stricter for a new
operation.

Nothing that was named keeps its name for another meaning: a privilege, a capability, a field or a unit.

## Checking a change

- The files under `crates/*/*/tests/forms/` record example messages and rows.
  Keep one JSON file per format. `roost-forms` checks round trips and compares
  the output with that file. Changing the package version needs no new fixtures.
- Add samples for new rows, messages and signed objects. Run `just bless`
  after an intentional format change and review the resulting differences.
- `crates/daemon/fleet/src/tests/versions.rs` exercises a fleet in which
  one node reports information that its peers do not understand.
