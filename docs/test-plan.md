# Roost test architecture rollout

All seven stages are implemented. Keep lookup offline and declare the behavior a test checks beside its assertions. See [testing Roost](testing.md) for the contributor workflow and how to reproduce the checks.

| Stage | Implementation | Verification |
| --- | --- | --- |
| 1. Catalogue | Reference offers, all public API operations, CLI actions, pool capabilities and workflows in `just features` | Drift tests and unknown-key checks |
| 2. Evidence | Explicit success and refusal links on existing tests | All 166 default integration tests and all 44 macOS Wasmi selectors matched the compiled inventory |
| 3. Shared checks | Snapshot pilot followed by console and lifecycle checks | KVM, VZ and HVF rollback, pause and restart passed |
| 4. Portability | Native Linux guest image for x86 and ARM, signed Apple direct boot and EFI guests | Linux x86 KVM and Apple silicon tested. Native Linux ARM64 hardware unavailable |
| 5. Fleet | Local peers, NixOS guests and explicitly authorized physical pairs | Simulated saved-context round trip, Mac moves and virtual power-loss recovery passed. No physical pair reserved |
| 6. Reports | Grouped execution and per-case JSON results with host, revision and duration | Combined snapshot reports across the two machines |
| 7. Migration | Reused existing tests, removed path imports and duplicate process, snapshot and crash helpers | Workspace, lint, dependency, schema, change-selection and Linux Nix checks passed |

The snapshot pilot preceded the wider migration. Its Linux double restore and daemon restart and the Mac APFS and identity checks remain in place. The local KVM run passed 81 conformance checks. The two external checks for CPU weight and guest readiness passed separately. On ferrum, 40 stock integration cases, six proxy checks, two archive checks and both optional Wasmi guest tests passed.

The warmed JSON inventory took 0.54 seconds. On the same Linux host, the workspace ran 2,577 tests in 66–77 seconds against a baseline of 2,556 in 74 seconds, excluding compilation. The native KVM lifecycle case took 37 seconds. Matching the console prompt directly cut the two-node guest identity check from 229 to 57 seconds. The two-node NixOS move test took 93 seconds with an emulated inner guest, or eight minutes including builds. Test reports belong in the ignored `target/` directory.

The remaining hardware work is to exercise the native ARM64 KVM tests, the physical pair and the legacy Mac proxy with matching fixtures. Treat simulations, Nix cache hits and unrun tests separately from hardware observations. Moving a running VM remains outside this plan.
