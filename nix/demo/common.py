"""Runs the appliance in QEMU without any setup of the host: user networking, and nothing that needs
root."""

import fcntl
import json
import os
import re
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any

IMAGE = os.environ["BERTH_APPLIANCE_IMAGE"]
# Where QEMU's user networking puts the host.
HOST_FROM_GUEST = "10.0.2.2"
IROH_PORT = 7845
ENDINGS = [signal.SIGINT, signal.SIGTERM, signal.SIGHUP]


class Failure(Exception):
    """Something that whoever started the program has to know, without a traceback."""


def expect(condition: bool, what: str) -> None:
    if not condition:
        raise Failure(f"not true: {what}")
    print(f"ok: {what}", flush=True)


def wait_for[T](what: str, seconds: float, probe: Callable[[], T | None]) -> T:
    end = time.monotonic() + seconds
    while True:
        if found := probe():
            return found
        if time.monotonic() > end:
            raise Failure(f"waited {seconds:.0f} s for {what}")
        time.sleep(0.5)


def run(*command: str | Path, env: dict[str, str] | None = None, input: bytes = b"") -> bytes:
    """The output of a command that must succeed."""
    done = subprocess.run(command, env=env, input=input, capture_output=True)
    if done.returncode != 0:
        why = done.stderr.decode(errors="replace").strip()
        raise Failure(f"{command[0]} failed ({done.returncode}): {why}")
    return done.stdout


def environment(**changes: str) -> dict[str, str]:
    """The environment without what the user's shell selects for berth."""
    inherited = {k: v for k, v in os.environ.items() if not k.startswith("BERTH_")}
    return inherited | changes


class Berth:
    """The `berth` command with a configuration of its own, away from that of the user."""

    def __init__(self, config: Path, *options: str):
        self.env = environment(XDG_CONFIG_HOME=str(config))
        self.command = ["berth", *options]

    def __call__(self, *args: str | Path, input: bytes = b"") -> Any:
        output = run(*self.command, "--output", "json", *args, env=self.env, input=input)
        return json.loads(output) if output else None

    def try_to(self, *args: str | Path) -> Any | None:
        try:
            return self(*args)
        except Failure:
            return None


def path_line() -> str:
    """What to type in another terminal, which need not have a `berth`, or has another version."""
    berth = shutil.which("berth")
    assert berth
    return f"export PATH={shlex.quote(str(Path(berth).parent))}:$PATH"


def state_directory() -> Path:
    state = os.environ.get("XDG_STATE_HOME", "")
    base = Path(state) if state.startswith("/") else Path.home() / ".local/state"
    directory = base / "berth"
    directory.mkdir(parents=True, exist_ok=True)
    return directory


def finish_undisturbed() -> None:
    """From here on nothing but SIGKILL ends the program, so that it can clean up."""
    for number in ENDINGS:
        signal.signal(number, signal.SIG_IGN)


def lock(directory: Path, *, wait: bool = False) -> int | None:
    """Locks a directory for as long as this program has the result open, however it ends."""
    handle = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(handle, fcntl.LOCK_EX if wait else fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        os.close(handle)
        return None
    return handle


@contextmanager
def temporary(prefix: str, clean: Callable[[Path], None] = lambda _: None) -> Iterator[Path]:
    """A directory for one run. `clean` ends what outlives this program, and must also work when
    only a part of it is there. If it fails, the next run with the same prefix tries again."""
    # Disks go here, and /tmp is often in memory. No instance of berthd can have this name.
    parent = state_directory() / ".demo"
    parent.mkdir(exist_ok=True)

    def remove(directory: Path) -> None:
        clean(directory)
        shutil.rmtree(directory)

    # Otherwise somebody else could take a directory that is not locked yet for an abandoned one.
    turn = lock(parent, wait=True)
    assert turn is not None
    try:
        for old in sorted(parent.glob(f"{prefix}*")):
            try:
                held = lock(old)
            except FileNotFoundError:
                continue  # Its own run has just removed it.
            if held is None:
                continue
            print(f"removing {old}, which an earlier run left behind", flush=True)
            try:
                remove(old)
            except (Failure, OSError) as error:
                print(f"it is still there: {error}", file=sys.stderr)
            finally:
                os.close(held)
        directory = Path(tempfile.mkdtemp(prefix=prefix, dir=parent))
        held = lock(directory)
    finally:
        os.close(turn)
    try:
        yield directory
    finally:
        finish_undisturbed()
        try:
            remove(directory)
        finally:
            if held is not None:
                os.close(held)


def free_port(kind: socket.SocketKind) -> int:
    with socket.socket(socket.AF_INET, kind) as probe:
        probe.bind(("127.0.0.1", 0))
        port: int = probe.getsockname()[1]
        return port


def quoted(path: Path) -> str:
    """For an option of QEMU, where a comma ends the value."""
    return str(path).replace(",", ",,")


class Appliance:
    """One VM. It ends with this program, however that ends."""

    def __init__(self, name: str, directory: Path, memory: int, udp_port: int | None = None):
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.name = name
        self.disk = directory / "disk.qcow2"
        self.firmware = directory / "firmware-vars.fd"
        self.log = directory / "console.log"
        self.memory = memory
        self.udp_port = udp_port
        self.seed: Path | None = None
        self.process: subprocess.Popen[bytes] | None = None
        self.monitor: socket.socket | None = None

    def make_disk(self, size: str, *, independent: bool) -> None:
        """An independent disk outlives this version of the image in the Nix store."""
        # Never leaves a disk behind that is only half there.
        new = self.disk.with_suffix(".new")
        if independent:
            run("qemu-img", "convert", "-f", "raw", "-O", "qcow2", IMAGE, new)
            run("qemu-img", "resize", "-q", new, size)
        else:
            run("qemu-img", "create", "-q", "-f", "qcow2", "-F", "raw", "-b", IMAGE, new, size)
        shutil.copyfile(os.environ["BERTH_OVMF_VARS"], self.firmware)
        self.firmware.chmod(0o600)
        new.rename(self.disk)

    def start(self) -> None:
        if not os.access("/dev/kvm", os.R_OK | os.W_OK):
            raise Failure("this needs /dev/kvm, and you may not use it")
        network = "user,id=net"
        if self.udp_port:
            network += f",hostfwd=udp:127.0.0.1:{self.udp_port}-:{IROH_PORT}"
        ours, theirs = socket.socketpair()
        # The appliance runs VMs of its own, so it needs the processor as it is.
        command = f"""
            qemu-system-x86_64 -name {self.name} -nodefaults -no-user-config -display none
            -machine q35,accel=kvm -cpu host -smp 2 -m {self.memory} -device virtio-rng-pci
            -run-with exit-with-parent=on
            -chardev socket,id=monitor,fd={theirs.fileno()}
            -object monitor-qmp,id=qmp,chardev=monitor
            -netdev {network} -device virtio-net-pci,netdev=net
        """.split()
        code = Path(os.environ["BERTH_OVMF_CODE"])
        command += ["-drive", f"if=pflash,format=raw,unit=0,readonly=on,file={quoted(code)}"]
        command += ["-drive", f"if=pflash,format=raw,unit=1,file={quoted(self.firmware)}"]
        command += ["-drive", f"if=virtio,format=qcow2,discard=unmap,file={quoted(self.disk)}"]
        command += ["-serial", f"file:{self.log}"]
        if self.seed:
            name = "opt/io.systemd.credentials/berth.seed"
            command += ["-fw_cfg", f"name={name},file={quoted(self.seed)}"]
        self.log.unlink(missing_ok=True)
        self.process = subprocess.Popen(
            command,
            stdin=subprocess.DEVNULL,
            pass_fds=[theirs.fileno()],
            # Ctrl-C is for this program, which then shuts the VM down.
            start_new_session=True,
        )
        theirs.close()
        self.monitor = ours
        ours.settimeout(10)
        self.tell("qmp_capabilities")

    def tell(self, command: str) -> None:
        assert self.monitor
        try:
            self.monitor.sendall(json.dumps({"execute": command}).encode() + b"\n")
        except ConnectionError:
            pass  # It has ended already.

    @property
    def is_running(self) -> bool:
        return self.process is not None and self.process.poll() is None

    def console(self) -> str:
        """What this start has printed so far."""
        if not self.log.exists():
            return ""
        text = self.log.read_text(errors="replace").replace("\r", "")
        return re.sub(r"\x1b(\[[0-9;?]*[a-zA-Z]|[()].|[=>c])", "", text)

    def wait_for_console(self, pattern: str, seconds: float) -> str:
        def probe() -> str | None:
            if found := re.search(pattern, self.console()):
                return found[1]
            if not self.is_running:
                raise Failure(f"{self.name} has stopped")
            return None

        return wait_for(f"{self.name} to print {pattern!r}", seconds, probe)

    def shut_down(self, seconds: float) -> None:
        if not self.process:
            return
        self.tell("system_powerdown")
        try:
            self.process.wait(seconds)
        except subprocess.TimeoutExpired:
            self.kill()
            raise Failure(f"{self.name} did not shut down in {seconds:.0f} s") from None
        self.kill()

    def kill(self) -> None:
        if self.process:
            self.process.kill()
            self.process.wait()
        if self.monitor:
            self.monitor.close()
        self.process = self.monitor = None

    def tail(self, lines: int = 25) -> str:
        return "\n".join(self.console().splitlines()[-lines:])


def program(main: Callable[[], None]) -> None:
    """Runs `main`, and gives it the chance to clean up when the program is told to end."""

    def stop(*_: object) -> None:
        raise KeyboardInterrupt

    for number in ENDINGS:
        signal.signal(number, stop)
    try:
        main()
    except Failure as failure:
        # Cleaning up can fail too, and must not hide what went wrong first.
        reasons: list[str] = []
        error: BaseException | None = failure
        while isinstance(error, Failure):
            reasons.insert(0, f"{Path(sys.argv[0]).stem}: {error}")
            error = None if error.__suppress_context__ else error.__context__
        sys.exit("\n".join(reasons))
    except KeyboardInterrupt:
        sys.exit(130)
