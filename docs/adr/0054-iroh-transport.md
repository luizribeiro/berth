# ADR-0054: iroh as the v1 transport, with our own relays

Status: accepted, 2026-12-24. Supersedes ADR-0018 (userspace WireGuard mesh) for v1. ADR-0019 (signed requests) stays.

Not implemented yet: berthd listens only on a local Unix socket. The transport and the relay exist, but it uses neither. No build has
passed `just dist-check` yet.

## Context

Nodes, laptops and guests must reach each other from any network, including networks that block UDP, without a third-party
coordinator. ADR-0018 chose userspace WireGuard plus a userspace TCP stack. That needs our own NAT traversal, our own relay
protocol, a TCP stack inside berthd and an MPL-2.0 exception, before the first remote request works.

## Decision

- iroh 1.7 carries node-to-node and client-to-node traffic: QUIC between ed25519 endpoint keys, with hole punching and an
  encrypted relay fallback over TCP 443.
- Relays are ours: the `iroh-relay` server library inside our own program `berth-relay`. It runs as a separate process under its own
  account, with a verified copy of the signed roster and without the node's key or store. It admits an endpoint only if its key belongs
  to a node in the roster, or if it presents a hello for that relay's URL signed by a live device or token key, or by the one-time key
  of an invite whose authority signature it can check.
- No public infrastructure: `presets::Minimal`, `RelayMode::Custom`, no address lookup service, no port mapper, no fallback to
  public DNS resolvers. `just dist-check` looks for its addresses in the packages to install; it is slow and has to be run
  before a release.
- The transport identifies endpoints and nothing more. Every request still carries a proof signed for one target node, and the
  executing node authorizes it. Whoever controls a relay can drop or delay traffic and see who talks to whom, but gains no operation
  and no node key.
- Everything above the `Dialer`, `Listener` and `Connection` traits is HTTP/1.1 over a byte stream, so iroh can be replaced by
  HTTP/2 with mutual TLS without touching the API, authorization or placement.
- The local API stays on a Unix socket. VM-to-VM networking is not part of this decision; a kernel WireGuard overlay, keyed over
  this control plane, may come later.

## Consequences

- Remote access through a relay works on the first day, and relay-only mode is testable by removing the IP transports.
- Peers go around the relay only where one can reach an address that the other has on an interface or that is configured. No relay of
  ours tells an endpoint its public address (QUIC address discovery is off, and so is the port mapper), so we expect two peers that
  are both behind NAT to stay on the relay. Discovery needs a UDP port next to the relay's and may come later.
- Measured in our spike on one machine: about 1 Gbit/s through a relay, about 0.2 s for a cold client start through a relay, and
  12 to 15 MB of memory for an idle endpoint. Bulk VM traffic will need the later overlay or direct paths.
- We depend on a young 1.x library and on its relay protocol. We pin exact versions, require relay protocol V3 on both sides and
  watch the upstream repository, because its advisories do not all reach RustSec. The relay code had 7 advisories in about 10 weeks,
  which is why it does not share a process with berthd.
- `webpki-roots` data brings the CDLA-Permissive-2.0 licence, and the relay server crates bring Unlicense and MIT-0. All three are added
  to the allow list. The MPL-2.0 exception for the WireGuard implementation is not needed.
- Two connections with the same endpoint key on one relay displace each other, so a client uses a new endpoint key per process and
  proves its device key in the hello.

## Alternatives

- Userspace WireGuard (ADR-0018): more code of ours before the first remote request, and no answer to blocked UDP without a relay
  protocol of our own.
- Plain QUIC or HTTP/2 with mutual TLS: simplest where nodes have reachable addresses, but no NAT traversal. Kept as the fallback
  behind the same traits.
- Tailscale or Headscale: a third-party coordinator or a second control plane.
