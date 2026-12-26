# Helpers for the tests that start the appliance's image. `IMAGE` and `QEMU_IMG` are set before.
import json
import os
import shlex
import subprocess
from datetime import timedelta
from pathlib import Path


def new_disk(name, size="16G"):
    """A copy-on-write copy of the image, on a disk that is larger than it."""
    disk = Path(os.environ["TMPDIR"]) / f"{name}.qcow2"
    disk.unlink(missing_ok=True)
    subprocess.run(
        [QEMU_IMG, "create", "-q", "-f", "qcow2", "-F", "raw", "-b", IMAGE, disk, size],
        check=True,
    )
    return disk


def seed_credential(name, text):
    seed = Path(os.environ["TMPDIR"]) / f"{name}.seed"
    seed.write_text(text)
    return f"-fw_cfg name=opt/io.systemd.credentials/berth.seed,file={seed}"


def boot(machine, disk, options="", **how):
    os.environ["NIX_DISK_IMAGE"] = str(disk)
    os.environ["QEMU_OPTS"] = options
    machine.start(**how)


def berth(machine, *args):
    """The answer of the API to a command on that machine."""
    return json.loads(machine.succeed(shlex.join(["berth", "--output", "json", *args])))
