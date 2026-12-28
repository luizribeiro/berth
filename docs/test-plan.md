# Roost test architecture rollout

Keep feature lookup cheap on a laptop and make each new backend reuse existing checks. Start by restoring a stopped snapshot on KVM, VZ and HVF. Preserve the Linux double restore and daemon restart, and the Mac APFS and identity checks.

| Stage | Acceptance check | Progress |
| --- | --- | --- |
| Catalogue | Enumerate capabilities, commands and operations even without tests | Generating reference configurations |
| Evidence | Validate feature names, targets and exact test selectors | Snapshot pilot |
| Shared checks | Share guest assertions and preserve platform observations | Snapshot pilot |
| Portable guests | Exercise lifecycle checks on x86 and ARM with explicit host requirements | Planned |
| Fleet | Run stopped moves with named source and destination and record the host setup | Planned |
| Results | Select tests once, distinguish live, simulated and skipped outcomes, combine reports | Planned |
| Cleanup | Remove superseded helpers, verify selectors, document adding targets and features | Planned |

Verify cheap checks locally, actual Linux guests with KVM, and Apple guests in the isolated ferrum lab. A pair of daemons on one machine only verifies a local transfer. Real transfers between physical hosts need a prepared pair. Live migration remains an experiment.
