"""Launch a disposable VZ helper and check its console or diagnostic response."""

from contextlib import contextmanager
from pathlib import Path
import re
import socket
import subprocess
import time

PROBES = Path(__file__).resolve().parent
FIXTURES = PROBES.parent / "fixtures"
ROOT = PROBES.parents[2]
HELPER = ROOT / "target/debug/berth-vz"


def expect(console, pattern):
    end = time.monotonic() + 20
    data = b""
    while not (match := re.search(pattern, data)):
        console.settimeout(max(0.01, end - time.monotonic()))
        try:
            block = console.recv(8192)
        except (socket.timeout, TimeoutError):
            block = b""
        if not block or time.monotonic() > end:
            raise RuntimeError(f"expected {pattern!r}, received {data[-1024:]!r}")
        data += block
    print(match[0].decode().strip())
    return match


@contextmanager
def guest(command, pass_fds=()):
    host, vm = socket.socketpair()
    with host, vm, subprocess.Popen(command, stdin=vm, stdout=vm, pass_fds=pass_fds) as child:
        vm.close()
        try:
            yield host, child
            if child.wait(timeout=10):
                raise RuntimeError(f"VM exited with {child.returncode}")
        finally:
            if child.poll() is None:
                child.kill()


def refused(command, reason):
    result = subprocess.run(command, stderr=subprocess.PIPE, timeout=10)
    if not result.returncode or reason not in result.stderr:
        raise RuntimeError(f"expected {reason!r}, got {result.stderr!r}")
