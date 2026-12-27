# Isolated VZ network test

This experiment connects the guest NIC to a private Unix datagram pair
through Virtualization.framework. An unentitled test process runs libslirp
in restricted IPv4 mode, with DNS and guest access to host loopback disabled.
It offers DHCP and forwards one high TCP port on 127.0.0.1 to port 30000 in
the guest. No bridge, host route, packet filter or service needs configuring.

Run this from the private checkout on an Apple Silicon Mac with the Command
Line Tools, Python 3.9 or later and an ad hoc signed helper. Use a local
uncompressed ARM64 Linux kernel and static ARM64 BusyBox with udhcpc and nc.
The C fixture uses the public libslirp configuration ABI version 4. The
following local paths worked on ferrum with the 4.7.0 headers and the ARM64
Darwin 4.9.9 dynamic library. The include path supplies headers only.

```sh
scripts/build-vz
kernel=/nix/store/7fpxjsg1qa5sw9xcghvyh3wwklv48yy1-linux-6.12.49/Image
busybox=/nix/store/28nzi2v91ncawdkjvi3n5cxkr5h56y20-busybox-static-aarch64-unknown-linux-musl-1.37.0/bin/busybox
headers=/nix/store/msfar6wgpc3wmplf71y1y9yd945q477v-libslirp-4.7.0/include
slirp=/nix/store/6wjq0hsm275dg5hw1i5dzziwkszyww9a-libslirp-4.9.9/lib/libslirp.0.dylib
scripts/macos/probes/test-vz-network "$kernel" "$busybox" --include "$headers" --libslirp "$slirp"
```

The test builds a fresh initramfs and network worker in a temporary directory.
It checks invalid descriptors before guest identity creation, verifies the
configured MAC and DHCP address 10.0.2.15, reads a fresh random value from
the guest over the loopback forward, and shuts down via the power button.
The helper accepts `--network-fd` only with an explicit MAC and a connected
unnamed Unix datagram socket. The peer controls which frames can leave the
guest. Only pass a descriptor from a trusted supervisor.

## Placement limits

This fixture leaves fleet capabilities unchanged. Restricted libslirp drops
outbound traffic, including replies to the UDP forward tried on ferrum.
It cannot deliver the Internet or LAN connectivity promised by Berth's
restricted reach settings. Allowing routed traffic would also need a
current view of host addresses, interface routes, VPNs and DNS destinations
to enforce those settings. The helper's ordinary MAC-only path uses VZ NAT.
