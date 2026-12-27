#!/usr/bin/python3
"""Sends packets to the loopback addresses of the host. No kernel lets such packets out, so this builds
them itself, as a guest that keeps no rules would. PORT is where the host listens."""
import socket, struct, time

RESOLVER = "169.254.1.1"
with open("/proc/net/route") as routes:
    # The first with the destination 0.0.0.0.
    nic = next(line.split()[0] for line in routes if line.split()[1] == "00000000")
with open(f"/sys/class/net/{nic}/address") as address:
    mac = bytes.fromhex(address.read().strip().replace(":", ""))
wire = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(3))
wire.bind((nic, 0))
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
    probe.connect((RESOLVER, 53))
    own4 = probe.getsockname()[0]
with open("/proc/net/if_inet6") as addresses:
    own6 = next(line.split()[0] for line in addresses if line.split()[-1] == nic)


def checksum(data):
    data += b"\0" * (len(data) % 2)
    total = sum(struct.unpack(f"!{len(data) // 2}H", data))
    while total >> 16:
        total = (total & 0xFFFF) + (total >> 16)
    return struct.pack("!H", ~total & 0xFFFF)


def send(protocol, to, port, own_port, body=b"berth-test"):
    if protocol == socket.IPPROTO_TCP:
        segment = struct.pack("!HHIIBBHHH", own_port, port, 1, 0, 5 << 4, 2, 65535, 0, 0)
        at = 16
    else:
        segment = struct.pack("!HHHH", own_port, port, 8 + len(body), 0) + body
        at = 6
    if ":" in to:
        ends = bytes.fromhex(own6) + socket.inet_pton(socket.AF_INET6, to)
        header = struct.pack("!IHBB", 6 << 28, len(segment), protocol, 64)
        kind = 0x86DD
    else:
        ends = socket.inet_aton(own4) + socket.inet_aton(to)
        header = struct.pack("!BBHIBB", 0x45, 0, 20 + len(segment), 0, 64, protocol)
        header += checksum(header + ends)
        kind = 0x0800
    over = ends + struct.pack("!II", len(segment), protocol) + segment
    segment = segment[:at] + checksum(over) + segment[at + 2 :]
    wire.send(b"\xff" * 6 + mac + struct.pack("!H", kind) + header + ends + segment)


def answered(own_port):
    end = time.monotonic() + 10
    while (left := end - time.monotonic()) > 0:
        wire.settimeout(left)
        try:
            frame = wire.recv(65536)
        except TimeoutError:
            break
        if frame[12:14] == b"\x08\x00" and frame[34:38] == struct.pack("!HH", 53, own_port):
            return True
    return False


for protocol in socket.IPPROTO_UDP, socket.IPPROTO_TCP:
    for n, to in enumerate(["127.0.0.1", "::1", "::ffff:127.0.0.1"]):
        send(protocol, to, PORT, 40000 + n)
# One question for the address of localhost. passt takes everything in order, so an answer also says
# that it is through with the packets before, and has survived them.
name = b"\x09localhost\0"
question = struct.pack("!HHHHHH", 1, 0x0100, 1, 0, 0, 0) + name + struct.pack("!HH", 1, 1)
send(socket.IPPROTO_UDP, RESOLVER, 53, 40053, question)
alive = answered(40053)
with open("/dev/ttyS0", "w") as console:
    console.write("berth-test-sent\n")
    if alive:
        console.write("berth-test-still-connected\n")
