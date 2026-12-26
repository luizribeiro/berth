"""One appliance in a VM, reached through a UDP port of 127.0.0.1."""

import argparse
import base64
import shlex
import socket
import sys
from pathlib import Path

from common import (
    IMAGE,
    IROH_PORT,
    Appliance,
    Berth,
    Failure,
    expect,
    free_port,
    path_line,
    program,
    run,
    state_directory,
    temporary,
    wait_for,
)

CONTEXT = "appliance-vm"
USER = "admin"
# What the appliance shows on its console, for people to copy.
ADDRESS = r"berth login --at (\S+)\n"
# In seconds, for a start or a shutdown on a busy machine.
PATIENCE = 300


def make_key(path: Path) -> str:
    """Makes a private key if there is none, and returns the public one as berth writes it."""
    if not path.exists():
        key = run(*"openssl genpkey -algorithm EC -pkeyopt group:P-256".split())
        # Never leaves a key behind that is only half there.
        new = path.with_suffix(".new")
        new.unlink(missing_ok=True)
        new.touch(mode=0o600)
        new.write_bytes(key)
        new.rename(path)
    public = run(*"openssl ec -pubout -outform DER -conv_form compressed -in".split(), path)
    # The structure ends with the point.
    return base64.urlsafe_b64encode(public[-33:]).decode()


def own_seed(directory: Path) -> Path:
    """A seed that makes a new key on this machine the administrator."""
    seed = directory / "berth.seed"
    seed.write_text(f"""\
[node]
name = "appliance"
listen.iroh = "0.0.0.0:{IROH_PORT}"

[node.fleet.admins.{USER}]
authority = "{make_key(directory / "authority.pem")}"
devices.this = "{make_key(directory / "device.pem")}"
""")
    return seed


def login(vm: Appliance, directory: Path) -> list[str]:
    address = vm.wait_for_console(ADDRESS, PATIENCE)
    options = ["login", "--at", address, "--user", USER, "--name", CONTEXT]
    options += ["--device-key", str(directory / "device.pem")]
    return [*options, "--direct", f"127.0.0.1:{vm.udp_port}"]


def check() -> None:
    with temporary("berth-test-appliance-vm-") as directory:
        port = free_port(socket.SOCK_DGRAM)
        vm = Appliance("berth-test-appliance-vm", directory, memory=2048, udp_port=port)
        vm.make_disk("16G", independent=False)
        vm.seed = own_seed(directory)
        berth = Berth(directory / "config")
        try:
            vm.start()
            berth(*login(vm, directory))
            first = berth("node", "show", "appliance")
            fleet = berth("fleet", "status")
            expect(fleet["claimed"], "the node belongs to the key in its seed")
            expect(first["status"]["os"] is not None, "the node describes its system")
            expect(first["status"]["os"]["verity"] == "ok", "dm-verity protects the system")
            expect(first["status"]["os"]["rootReadOnly"], "the root file system is read-only")

            vm.shut_down(PATIENCE)
            vm.start()
            second = wait_for(
                "the node to answer after the restart",
                PATIENCE,
                lambda: berth.try_to("node", "show", "appliance"),
            )
            expect(second["status"]["os"] is not None, "the node still describes its system")
            boots = [node["status"]["os"]["bootId"] for node in (first, second)]
            expect(boots[0] != boots[1], "it has started again")
            expect(second["status"]["os"]["verity"] == "ok", "dm-verity still protects the system")
            same = first["metadata"]["id"] == second["metadata"]["id"]
            expect(same and berth("fleet", "status") == fleet, "it kept its keys and its fleet")
        except Failure:
            print(vm.tail(), file=sys.stderr)
            raise
        finally:
            vm.kill()


def interactive(options: argparse.Namespace) -> None:
    directory = state_directory() / CONTEXT
    vm = Appliance(f"berth-{CONTEXT}", directory, options.memory, options.port)
    if options.fresh:
        vm.disk.unlink(missing_ok=True)
    if not vm.disk.exists():
        print(f"making {vm.disk} from {IMAGE}")
        vm.make_disk(options.disk, independent=True)
    vm.seed = options.seed.resolve() if options.seed else own_seed(directory)
    try:
        vm.start()
        print(f"starting; its console is in {vm.log}")
        if options.seed:
            print(f"UDP port {options.port} of 127.0.0.1 is the node's port {IROH_PORT}")
        else:
            print(f"\nin another terminal:\n\n  {path_line()}")
            print(f"\nlog in once:\n\n  berth {shlex.join(login(vm, directory))}")
            print(f"\nand then for example:\n\n  berth --context {CONTEXT} node show appliance")
        print("\npress Ctrl-C to shut it down", flush=True)
        assert vm.process
        if vm.process.wait() != 0:
            raise Failure("QEMU failed")
    except KeyboardInterrupt:
        print("\nshutting down; press Ctrl-C again to pull the power", flush=True)
        vm.shut_down(PATIENCE)
    finally:
        vm.kill()


def main() -> None:
    parser = argparse.ArgumentParser(prog=CONTEXT, description=__doc__)
    parser.add_argument("--check", action="store_true", help="test a temporary VM and exit")
    parser.add_argument("--seed", type=Path, help="your own berth.seed")
    parser.add_argument("--fresh", action="store_true", help="start over with an empty disk")
    parser.add_argument("--port", type=int, default=IROH_PORT, help="the UDP port of 127.0.0.1")
    parser.add_argument("--memory", type=int, default=4096, help="in MiB")
    parser.add_argument("--disk", default="64G", help="the size of a new disk, at least 8G")
    options = parser.parse_args()
    if options.check:
        check()
    else:
        interactive(options)


program(main)
