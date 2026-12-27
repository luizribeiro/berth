# Hardening checklist for untrusted guests

**RC2 is for trusted images and guests.** Keep mutually untrusted
tenants on separate hosts. On macOS, use a private login account and leave guests
disconnected when they need restricted network access. See [macOS](macos.md)
and the [backend comparison](rc2-parity.md).

## Trust boundaries

- **Untrusted image.** Treat every image byte as hostile before first boot. A pinned
  digest identifies the input. It says nothing about whether the contents are safe.
  Firmware and the virtual machine monitor (VMM) also consume the resulting disk.
- **Untrusted guest root.** Assume control of the guest kernel, disks, network traffic,
  device requests, console output, and anything reported by the in-guest agent.
- **Mutually untrusted tenants.** Assume separate principals controlling VM specs,
  images, and guests through the fleet API. Host administrators, the control plane,
  and installed binaries and configuration remain trusted.

Qualify these cases separately. Start with one offline guest on a dedicated host,
using an operator-provided base disk. Then qualify user-supplied images, networking
and shared hosts independently. A successful boot or an isolated decoder alone
cannot establish guest isolation.

## Current coverage

- **Stock Linux (QEMU/KVM).** Managed image intake requires a successful startup
  probe of the native worker. It runs under supervision with a read-only input
  descriptor, seccomp and process limits. QEMU/KVM uses its
  own syscall filter and can still parse an admitted QCOW2 base and its overlay.
- **Stock macOS (VZ and QEMU/HVF).** Image pull and import are disabled. Both backends
  can boot an independent RAW disk. Their VM processes run under the login user.
- **Optional image worker.** The [private prototype](experiments/image-worker.md) runs an
  embedded Wasm codec in a supervised helper with bounded memory, fuel, and positional
  I/O. Linux retains kernel confinement. macOS limits descriptors and CPU and bounds
  virtual address space growth. The native helper still runs with login-user authority.
  The worker handles image intake for either Mac backend. See [storage](storage-portability.md).
- **Networking.** Linux supports disconnected guests, reach rules and port forwards
  with [routing caveats](../README.md#what-a-vm-reaches). VZ offers disconnected
  operation or unrestricted NAT with host/LAN reach and no forwards. HVF is offline.
  On the Mac prototype, delegated public-only image pulls fail closed because the
  daemon needs Linux route data. The guest network policy is a separate control.
- **Agent and console.** The serial console carries guest-controlled bytes. Linux
  supports the root guest agent on supported distributions. VZ has a lab path using
  a preinstalled agent over vsock, including with the NIC absent. HVF has no agent
  channel. Treat agent payloads as guest input. See the [agent guide](guest-agent.md).

## Open checks

For each configuration, test every feature it enables and verify that disabled
features stay unavailable. An offline guest can qualify independently of image
uploads and network access.

### Before running untrusted code in a guest

- [ ] **Backend and devices.** List the permitted machine types, accelerators,
  firmware and devices per backend. Check the installed versions against
  [QEMU's security policy](https://www.qemu.org/docs/master/system/security.html)
  where applicable. Test that an unsupported choice, including nested virtualization
  or software emulation, cannot silently replace a qualified configuration.

- [ ] **Host process isolation.** Record the effective identity, device and descriptor
  set, writable paths, and OS restrictions for each VMM and helper in each supported
  install mode. Assert these in packaged launch tests. Verify that stop, deadline
  expiry and daemon restart leave every job reaped or tracked by its service manager.
- [ ] **Image intake.** Require the same restrictions for pull, local import, fleet
  transfer and restore. Refuse before parsing if confinement is unavailable. Exercise
  both the decoder and later disk opens with fixed fixtures, including refusals
  for unsupported formats. Verify that each process receives only the intended disk
  access. A native Mac decoder needs a supported isolation mechanism tested in
  the packaged daemon. Apple documents
  [independently sandboxed XPC services](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingXPCServices.html)
  as one option.
- [ ] **Bounded input and quotas.** Set and measure byte, CPU, memory, wall-time and
  concurrency limits for intake, conversion, boot and guest I/O. Include downstream
  firmware and disk formats. Test exact limits with bounded fixtures, cancellation under
  backpressure, and competing workloads. Verify that refusal releases reservations
  and publishes no partial output. Include temporary copies and aggregate pool pressure.
- [ ] **Egress and tenant isolation.** Test offline and allowed paths with controlled
  IPv4 and IPv6 endpoints. Cover host, adjacent network, peer VM, DNS, and port-forward
  policy, including restart and route change. Keep unavailable policies gated.
  Separately verify image URL policy on each redirect, preserving explicit grants
  and certificate validation.
- [ ] **Console, display, logs and agent data.** Bound frames, queues, log retention and
  allocation. Test that readers can render arbitrary guest text safely and that slow
  readers cannot stall other VMs. Bind agent sessions to the current VM instance and
  test stale sessions and permissions for console, exec, file, TCP and process access.
  Cover Roostop, copied files and any future graphical console. Never authorize
  actions based on a guest's own report.

### Before sharing hosts or transferring guests

- [ ] **Storage separation.** Verify immutable bases and per-VM writable disks with
  separate tenant fixtures. Check digest, size, disk roles and ownership at admission
  and launch. Test exact bytes through sparse writes and full logical accounting.
  Check that a new VM cannot see a prior VM's data after detach, deletion or
  interrupted staging under [pool limits](storage-portability.md#capacity-and-growth).
- [ ] **Access control.** Test two scoped principals across listing, placement,
  attachment, export, console, logs, agent and lifecycle operations. Keep local
  administrative sockets private. Verify that a revoked grant blocks later operations
  and define how active sessions end. Check that seed data, credentials and
  backup keys stay private in logs and exports. See [fleet access](../README.md#more-than-one-person).
- [ ] **Placement.** Require explicit isolation capabilities and recheck them at
  start, autostart, switch, move and restore. Verify that missing or stale offers
  fail closed through CLI, API and declarative configuration, with a clear reason.
- [ ] **Move and restore.** Verify permissions, signed layout, disk identity and
  firmware compatibility before publish. Interrupt stopped moves and restores at
  staging and ownership transfer. Verify a single authorized owner, rollback or
  resumable state, and cleanup. See [lifecycle](vm-lifecycle.md) and [backups](backups.md).

### Before claiming support on any backend

- [ ] **Updates.** Track versions and provenance of codecs, runtimes, VMMs, firmware and
  agents. Verify update and rollback behavior on each install path, including refusal
  of incompatible state and selective capability disablement. See [appliance updates](appliance.md).
- [ ] **Real hardware.** Run the applicable gates on packaged Linux x86_64 and ARM64
  KVM and Apple Silicon VZ and HVF, including cold restart and mixed-fleet placement.
  Record stock and opt-in results separately. Boot, persistence and exact-byte tests
  establish functional coverage. Record the isolation and limit results separately.

## Updating the checklist

Leave a box open until each claimed configuration has independently reviewed evidence.
Link the test and result with the revision, package, OS, hardware, mode and limits.
Record unavailable combinations explicitly. Reopen affected checks when a boundary changes.
