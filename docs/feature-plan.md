# Feature and testing migration record

Use [How features get built](features.md) to change Roost and [Testing Roost](testing.md) to
find or run a scenario. The [feature index](feature-index.md) and the
[backend reference](guide/backend-support.md) describe the current code.

## Testing rollout · 2026-12-28

At `005cc0510` all seven stages were in place. Snapshots proved the path from a catalogue
entry to assertions and saved results before the wider migration. The same scenarios run
on local nodes, in virtual machines or with a reserved pair of hosts. Each report preserves
which actually ran. A directed pair names the source and destination in order.

The snapshot pilot’s Linux double restore and daemon restart and the Mac APFS and identity checks remain in place. The local KVM run passed 81 conformance checks. The two external checks for CPU weight and guest readiness passed separately. On ferrum, 40 stock integration cases, six proxy checks, two archive checks and both optional Wasmi guest tests passed.

The warmed JSON inventory took 0.54 seconds. On the same Linux host, the workspace ran 2,577 tests in 66–77 seconds against a baseline of 2,556 in 74 seconds, excluding compilation. The native KVM lifecycle case took 37 seconds. Matching the console prompt directly cut the two-node guest identity check from 229 to 57 seconds. The two-node NixOS move test took 93 seconds with an emulated inner guest, or eight minutes including builds. Test reports belong in the ignored `target/` directory.

## Resources and operations · 2026-12-29

The migration from `ec403936c` to `4f630a9f2` started with snapshots. Moves, grants,
streams and uploads tested the design before it spread to the other operations.
A temporary recorder compared the authorization decisions on each route. Independent
refusal tests remain. A trial with about 50 planted faults missed two, which now have tests.

The portable API owns each operation, its rights and the order of the checks.
The daemon resolves the objects those checks need from runtime facts. Command declarations
belong to the CLI. A resource can expose several operations and one command can perform
several operations. A feature can span both, or describe a behavior without either.
The catalogue joins them and retains untested behaviors. CI checks for lost inputs and
last claims by target and condition.

### Lines and times

**Collections, operations and backends have fewer places to edit, and there is more code.** Production code grew, most of all in the API and in `xtask`. For that, the build or a test asks for steps that somebody had to remember before. No dependency came in.

| Rust without comments and blank lines | Before | After |
| --- | --- | --- |
| Production code of all crates and `xtask`, with macros | 112056 | 114156 |
| of these, `crates/portable/api` | 3851 | 4800 |
| of these, `xtask` | 2358 | 3059 |
| Tests and what only they use | 113165 | 119036 |

The times are medians from one Linux machine with six build jobs, without incremental compilation. After an edit, the number of rebuilt crates follows the time.

| What | Before | After |
| --- | --- | --- |
| Build of the workspace from nothing | 61.8 s, 465 crates | 63.6 s, 465 crates |
| First answer of `just features` from nothing | 17.8 s | 18.8 s \* |
| Build without a change | 0.26 s, no crates | 0.26 s, no crates \* |
| Build after an edit of one command | 7.4 s, 1 crate | 7.6 s, 1 crate \* |
| Build after an edit of a right | 21.5 s, 23 crates | 22.2 s, 23 crates \* |
| Build after a new field of a request | 21.5 s, 23 crates | 22.2 s, 23 crates \* |
| Build of the tests after an edit of a condition in a handler | 10.8 s, 1 crate | 12.5 s, 1 crate \* |
| Tests of the catalogue, warm | 0.84 s | 3.4 s \*, or 1.3 s with the stronger form |
| `just features --feature vm.snapshot`, warm, median of five | 0.53 s, with 0.57 s of processor time | 0.48 s, with 4.4 s of processor time |

\* Measured before the parser of the catalogue was optimised. A stronger form of that made no difference to the builds of 23 crates. The first answer took 27.7 s with it, and was not measured with the present one.

### Historical verification and gaps

The Linux workspace passed 2,734 tests, with 169 skipped, in 77 seconds. The full
x86_64 Linux flake check took 22 minutes. Native x86 KVM ran 74 of 108 cases
and three of five pair cases on a single machine. Simulated and emulated runs had
separate results. The Mac lab ran snapshots and encrypted restores with VZ and HVF
and moved a guest both ways on one machine. Some Mac runs predate the final fixes.
The initial Mac workspace run had nine baseline failures and a Linux-specific
image expectation, fixed in `ccce297f9`.

Native ARM64 KVM, moves between physical machines, legacy Mac proxy compatibility
and the full set of Mac guest and NixOS scenarios were not verified in that migration.
The original plans and exact case counts are available in the tree at `3ca035764`
under `docs/{feature-proposal,feature-plan,test-plan}.md`.

## Open questions from the migration

- A new VM field still involves many files. Nested fields may need an explicit rights check.
- Releasing a managed resource revalidates the stored spec. Stricter rules can block release.
- Restoring an absent backup as an administrator returned HTTP 500. The expected status is 404.

## Simplification · 2026-12-29

The public Nix outputs build installable packages. Tests use the same definitions with
faster profiles under `testPackages`. Linux integration suites prepare their binaries
and the union of their fixtures once. The CLI reference, backend defaults, schema
bounds and operation names now come from the declarations used by Roost.

The catalogue has 314 features, 356 test records, seven targets and no unmapped
ignored tests. The Mac worker cases apply to the standard package. A separate test
covers a missing worker. A missing external fixture produces a skip with its variable
name. See [the worker checks](experiments/image-worker.md#reproduce-the-checks).

The Linux workspace passed 2,827 tests in 92 seconds with 176 skipped. The KVM
run passed 81 cases. CPU weight and guest reconnection ran separately and passed,
as did the 12 image cases and Debian double restore. Preparing five Linux suites
together took 69 seconds and 1.9 seconds on an immediate repeat on the same
loaded machine. The repeat spent 0.37 seconds in Cargo.

On ferrum the standard node passed the VZ pull and HVF import, each with a
digest check and two cold boots. All 80 standard storage tests passed and the
packaged probe passed separately. These results cover x86_64 Linux and Apple
silicon on Darwin 27. Evaluating Linux ARM64 packages does not establish physical
ARM64 KVM support.
