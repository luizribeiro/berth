"""Says on the console how far this guest gets: whether the host resolves names for it, and whether
each of SERVICES answers, which are addresses with ports. Then answers whoever calls port 80."""
import socket, struct, threading, time

RESOLVER = ("169.254.1.1", 53)


def until_there_is_a_network(action):
    for _ in range(120):
        try:
            return action()
        except OSError as error:
            # Nobody has refused anything yet.
            if error.strerror != "Network is unreachable":
                return False
            time.sleep(1)
    return False


def resolves():
    name = b"\x09localhost\0"
    query = struct.pack("!HHHHHH", 1, 0x0100, 1, 0, 0, 0) + name + struct.pack("!HH", 1, 1)
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as wire:
        wire.settimeout(20)
        wire.sendto(query, RESOLVER)
        return len(wire.recv(512)) > 12


def answers(address, port):
    """A silent refusal would take longer than this, and what waits for it would look broken."""
    with socket.create_connection((address, port), 20) as service:
        return service.recv(5) == b"berth"


def serve():
    with socket.create_server(("0.0.0.0", 80)) as server:
        while True:
            with server.accept()[0] as caller:
                caller.sendall(b"guest")


threading.Thread(target=serve).start()
named = until_there_is_a_network(resolves)
since = time.monotonic()
reached = [until_there_is_a_network(lambda: answers(*service)) for service in SERVICES]
quick = time.monotonic() - since < 60
with open("/dev/ttyS0", "w") as console:
    console.write(f"berth-test: names={named} services={reached} quick={quick}.\n")
