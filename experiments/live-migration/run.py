#!/usr/bin/env python3
"""Move a running Linux guest between two private QEMU processes."""

import argparse
import json
import re
import shutil
import socket
import subprocess
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path


INIT = """#!/bin/busybox sh
set -eu
/bin/busybox mount -t devtmpfs devtmpfs /dev
exec >/dev/ttyS0 2>&1
/bin/busybox mount -t proc proc /proc
read -r boot </proc/sys/kernel/random/boot_id
count=0
while true; do
    count=$((count + 1))
    echo "tick $boot $$ $count"
    /bin/busybox sleep 0.2
done
"""


def initramfs(root, busybox):
    for name in ["bin", "proc", "dev"]:
        (root / name).mkdir()
    shutil.copy(busybox, root / "bin/busybox")
    (root / "init").write_text(INIT)
    (root / "init").chmod(0o755)
    with (root / "initrd").open("wb") as out:
        subprocess.run(
            ["cpio", "--quiet", "-o", "-H", "newc"],
            cwd=root,
            input=b"bin\nbin/busybox\nproc\ndev\ninit\n",
            stdout=out,
            check=True,
        )


def wait_for(description, probe, timeout=30):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if value := probe():
            return value
        time.sleep(0.05)
    raise TimeoutError(description)


class Monitor:
    def __init__(self, process, channel):
        self.process = process
        self.channel = channel
        greeting = self.read()["QMP"]
        self.version = "{major}.{minor}.{micro}".format(**greeting["version"]["qemu"])
        self.command("qmp_capabilities")

    def read(self):
        line = self.channel.readline()
        if not line:
            raise RuntimeError(f"QEMU closed QMP (exit {self.process.poll()})")
        return json.loads(line)

    def command(self, name, **arguments):
        request = {"execute": name, "arguments": arguments}
        self.channel.write(json.dumps(request).encode() + b"\n")
        self.channel.flush()
        while True:
            reply = self.read()
            if "error" in reply:
                raise RuntimeError(f"{name}: {reply['error']}")
            if "return" in reply:
                return reply["return"]

    def complete(self):
        info = self.command("query-migrate")
        if info["status"] in ("failed", "cancelled"):
            raise RuntimeError(info)
        return info if info["status"] == "completed" else None

    def status(self):
        return self.command("query-status")["status"]

    def scratch(self, value=None):
        # The 16550 scratch register belongs to the emulated UART, outside guest RAM.
        def port(cmd):
            return self.command("human-monitor-command", **{"command-line": cmd})

        if value is not None:
            port(f"o /b 0x3ff {value}")
        return int(port("i /b 0x3ff").split("=")[-1], 16)


@contextmanager
def machine(args, root, role):
    command = [
        args.qemu,
        "-machine",
        "pc-q35-9.2",
        "-accel",
        "tcg",
        "-cpu",
        "max",
        "-m",
        "192M",
        "-nodefaults",
        "-no-user-config",
        "-display",
        "none",
        "-no-reboot",
        "-nic",
        "none",
        "-qmp",
        "stdio",
        "-serial",
        f"file:{root / role}",
        "-kernel",
        args.kernel,
        "-initrd",
        root / "initrd",
        "-append",
        "console=ttyS0 quiet panic=1",
    ]
    if role == "destination":
        # A completed transfer alone cannot authorize the second process to run.
        command += ["-S", "-incoming", f"unix:{root / 'migration'}"]
    host, guest = socket.socketpair()
    with host, guest, subprocess.Popen(command, stdin=guest, stdout=guest) as process:
        guest.close()
        host.settimeout(10)
        try:
            with host.makefile("rwb") as channel:
                yield Monitor(process, channel)
        finally:
            process.kill()


def ticks(output):
    return re.findall(rb"tick ([0-9a-f-]{36}) (\d+) (\d+)\r*\n", output)


def run(args, root):
    initramfs(root, args.busybox)
    with machine(args, root, "destination") as target:
        target_initial = target.scratch()
        marker = target_initial ^ 0x5A
        uri = f"unix:{root / 'migration'}"
        with machine(args, root, "source") as source:
            before = root / "source"
            after = root / "destination"

            def booted():
                if source.process.poll() is not None:
                    raise RuntimeError("Source exited before the guest booted")
                return len(ticks(before.read_bytes())) >= 4

            try:
                wait_for("guest boot", booted, timeout=60)
            except (RuntimeError, TimeoutError):
                print(before.read_text(errors="replace")[-2048:])
                raise
            assert source.status() == "running"
            assert source.scratch(marker) == marker
            print(
                f"QEMU {source.version}, source {source.process.pid}, target {target.process.pid}"
            )
            # Without a bandwidth limit this tiny guest fits between two ticks.
            source.command("migrate-set-parameters", **{"max-bandwidth": 8 << 20})
            source.command("migrate", uri=uri)
            initial = len(ticks(before.read_bytes()))
            info = wait_for("migration", source.complete)
            wait_for("source stop", lambda: source.status() == "postmigrate")
            wait_for("paused target", lambda: target.status() == "paused")
            old = before.read_bytes()
            sent = ticks(old)
            assert len(sent) > initial, "No guest progress during the copy"
            assert not ticks(after.read_bytes())
            assert target.scratch() == marker
            print(f"postmigrate -> paused, UART scratch {target_initial:#x} -> {marker:#x}")
            print(f"Source ticks during migration: {len(sent)-initial}")
            print(f"QEMU reported {info['total-time']} ms total, {info['downtime']} ms downtime")
        assert source.process.returncode is not None
        target.command("cont")
        assert target.status() == "running"

        # The UART may be in the middle of printing a line at switchover.
        def progress():
            seen = ticks(old + after.read_bytes())
            return seen if len(seen) >= len(sent) + 4 else None

        seen = wait_for("guest progress", progress)
        assert all(boot == seen[0][0] and pid == b"1" for boot, pid, _ in seen), seen
        assert [int(i) for _, _, i in seen] == list(range(1, len(seen) + 1)), seen
        boot, pid, _ = seen[0]
        print(
            f"Linux {boot.decode()}, PID {pid.decode()}, source 1..{len(sent)}, target {len(sent)+1}..{len(seen)}"
        )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("kernel", help="x86_64 Linux bzImage")
    parser.add_argument("busybox", help="static x86_64 BusyBox")
    parser.add_argument("--qemu", default="qemu-system-x86_64")
    if not __debug__:
        parser.error("run without -O so that the checks execute")
    with tempfile.TemporaryDirectory() as directory:
        run(parser.parse_args(), Path(directory))
