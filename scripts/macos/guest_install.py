"""Create a verified EFI guest disk through a disposable installer VM."""
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
from uuid import UUID

from macos_test import client, loaded, owned_file, require, state_dir, wait_for

MIB = 1 << 20
INIT = r"""#!/bin/sh
set -eu
export PATH=/bin
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
exec </dev/hvc0 >/dev/hvc0 2>&1
trap 'echo INSTALL-FAILED; sleep 1; poweroff -f' EXIT
test "$(uname -m)" = aarch64
test "$(ls /sys/class/net)" = lo
test -b /dev/vda && test ! -b /dev/vdb || exit 1
test "$(cat /sys/block/vda/ro)" = 0
test "$(cat /sys/block/vda/size)" = 2097152
digest=@digest@
size=@size@
payload() { gzip -dc /disk.gz | head -c "$size"; }
hash() { sha256sum | cut -d' ' -f1; }
test "$(payload | hash)" = "$digest"
test "$(hash </dev/vda)" = "$(dd if=/dev/zero bs=1M count=1024 2>/dev/null | hash)"
payload >/dev/vda
sync
test "$(head -c "$size" /dev/vda | hash)" = "$digest"
echo "INSTALL-PASS $(cat /sys/block/vda/serial) $digest"
trap - EXIT
sleep 1
poweroff -f
"""


def prepare(env, image, busybox, sha256, *, alpine_only=False):
    home = Path(env["HOME"])
    info = home.lstat()
    require(home.resolve().parent == Path("/tmp").resolve() and stat.S_ISDIR(info.st_mode)
            and info.st_uid == os.getuid() and not info.st_mode & 0o077, home)
    require(re.fullmatch("[0-9a-f]{64}", sha256), "expected the trusted fixture SHA-256")
    rd = home / "installer"
    rd.mkdir(mode=0o700)
    for name in ["bin", "sys", "dev", "proc"]:
        (rd / name).mkdir()
    with owned_file(image) as fd:
        size = os.fstat(fd).st_size
        if size == 97 * MIB and not alpine_only:
            require(os.pread(fd, 8, MIB + 3) == b"BERTH   ", "expected scripts/macos/fixtures/efi-disk")
        else:
            require(size == 256 * MIB and os.pread(fd, 8, 512) == b"EFI PART"
                    and os.pread(fd, 2, 97 * MIB + 1080) == b"\x53\xef", "expected Alpine ext4 root")
        digest = hashlib.sha256()
        with gzip.open(rd / "disk.gz", "xb", compresslevel=1) as disk:
            for offset in range(0, size, MIB):
                chunk = os.pread(fd, MIB, offset)
                require(len(chunk) == MIB, "short fixture")
                digest.update(chunk)
                disk.write(chunk)
        require(digest.hexdigest() == sha256, "fixture SHA-256 mismatch")
    with os.fdopen(os.open(busybox, os.O_RDONLY | os.O_NONBLOCK), "rb") as source:
        require(stat.S_ISREG(os.fstat(source.fileno()).st_mode), busybox)
        binary = source.read(16 * MIB + 1)
    require(len(binary) <= 16 * MIB and binary.startswith(b"\x7fELF\x02\x01")
            and binary[18:20] == b"\xb7\x00", "provide static ARM64 BusyBox")
    (rd / "bin/busybox").write_bytes(binary)
    (rd / "bin/busybox").chmod(0o700)
    (rd / "bin/sh").symlink_to("busybox")
    (rd / "init").write_text(INIT.replace("@digest@", sha256).replace("@size@", str(size)))
    (rd / "init").chmod(0o700)
    initrd = home / "install.cpio"
    with initrd.open("xb") as output:
        subprocess.run(["/usr/bin/cpio", "-o", "-H", "newc"], cwd=rd, env=env,
                       input=b"bin\nbin/busybox\nbin/sh\nsys\nproc\ndev\ninit\ndisk.gz\n",
                       stdout=output, check=True, timeout=30)
    text = Path(env["BERTH_BUNDLE"]).read_text()
    updated, count = re.subn(r"(?m)^initrd[ \t]*=.*$", f"initrd = {json.dumps(str(initrd))}", text)
    require(count == 1, "expected a bundle with a kernel and one initrd")
    bundle = home / "installer.toml"
    with bundle.open("x") as f:
        f.write(updated)
    env["BERTH_BUNDLE"] = str(bundle)
    env["BERTH_TEST_DIGEST"] = sha256


def install(env, name, backend, attached=None):
    cmd = client(env)
    require(loaded(env, state_dir(env) / "node.plist"), "expected a disposable launchd node")
    node, = cmd("node", "list")["items"]
    status = node["status"]
    require(status["isolation"] == "user" and status["path"] == "local"
            and [o["backend"] for o in status["offers"]][0] == backend, status)
    require(not cmd("vm", "list")["items"] and not cmd("volume", "list")["items"],
            "expected a fresh node")
    cmd("volume", "set", "bootdisk", "--size", "1G")
    volume = cmd("volume", "show", "bootdisk")
    vid = volume["metadata"]["id"]
    require(vid == str(UUID(vid)) and volume["spec"]["size"] == 1
            and not volume["status"]["attachedTo"] and volume["status"]["allocated"] == 0, volume)
    spec = {"memory": {"mib": 1024}, "disks": {"root": {"source": {"volume": "bootdisk"}}},
            "nics": {}, "agent": {"install": "off"}, "runStrategy": "manual"}
    seen = set()

    def fresh(machine, direct=False, clone=False):
        uid = machine["metadata"]["id"]
        require(uid == str(UUID(uid)) and uid not in seen, uid)
        seen.add(uid)
        guest = cmd("vm", "show", uid)
        s, config = guest["status"], guest["spec"]
        disk, = s["disks"]
        require(guest["metadata"]["id"] == uid and s["phase"] == "stopped" and not s["lock"]
                and not s["incarnation"] and not s["lastStop"] and not s["nics"]
                and config["runStrategy"] == "manual" and not config.get("nics")
                and config["firmware"]["kind"] == ("linux" if direct else "uefi")
                and s["abi"]["backend"] == ("vz" if direct else backend), guest)
        if not direct:
            require(config["placement"]["profile"] == "arm64-linux-v1", config)
        source = config["disks"]["root"]["source"]
        if clone:
            require(source == "blank" and disk.get("volume") is None, disk)
        else:
            require(source == {"volume": "bootdisk"} and disk["volume"] == vid, disk)
        return uid, disk["serial"]

    def create(label, flags, config):
        return cmd("vm", "create", label, *flags, "-f", "-", "--protected", "off",
                   data=json.dumps(config))

    installer = dict(spec, arch="aarch64", firmware={"kind": "linux"})
    uid, serial = fresh(create("installer", ["--backend", "vz"], installer), direct=True)
    cmd("vm", "start", uid)
    digest = env["BERTH_TEST_DIGEST"]

    def installed():
        log = cmd("vm", "log", uid, optional=True)
        if log:
            lines = log["text"].splitlines()
            require("INSTALL-FAILED" not in lines, "guest refused the installation")
            return f"INSTALL-PASS {serial} {digest}" in lines

    wait_for(installed)
    wait_for(lambda: cmd("vm", "show", uid)["status"]["phase"] == "stopped")
    cmd("vm", "stop", uid)
    cmd("vm", "delete", uid)
    print(f"VZ guest verified blank volume {vid} and installed SHA-256 {digest}", flush=True)
    source, prior = fresh(create("portable", ["--profile", "arm64-linux-v1"], spec))
    if attached:
        attached(source)
    uid, serial = fresh(cmd("vm", "clone", source, name), clone=True)
    require(serial and serial != prior, "clone reused the original disk serial")
    cmd("vm", "delete", source)
    cmd("volume", "delete", "bootdisk")
    require(not cmd("volume", "list")["items"], "source volume remained")
    only, = cmd("vm", "list")["items"]
    require(only["metadata"]["id"] == uid, only)
    print(f"{backend} portable clone {uid} serial {serial}, source and volume removed", flush=True)
    return uid, serial
