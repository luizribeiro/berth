"""Private Darwin fixtures shared by the macOS command-line tests."""
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import plistlib
import re
import select
import socket
import stat
import subprocess
import time
from uuid import UUID

ROOT = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get("BERTH_BIN_DIR", ROOT / "target/debug")).resolve()
CLI = BIN / "berth"
NODE = BIN / "berthd"


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def wait_for(check):
    until = time.monotonic() + 35
    while time.monotonic() < until:
        result = check()
        if result:
            return result
        time.sleep(0.2)
    raise TimeoutError(check)


def wait_running(uid, show, reported, previous=None):
    def observed(machine):
        status = machine["status"]
        require(machine["metadata"]["id"] == uid and status["desiredPower"] == "running"
                and not status["lock"], status)
        if previous:
            require(status["lastStop"] and status["lastStop"]["incarnation"] == previous, status)
        # launchd can accept the job before the runner records its ID or reports its first state.
        if status["phase"] in ("starting", "unknown"):
            return None
        require(status["phase"] == "running", status)
        if not status["incarnation"]:
            return None
        require(status["incarnation"] != previous, status)
        return machine

    first = observed(reported)
    current = wait_for(lambda: observed(show()))
    require(not first or first["status"]["incarnation"] == current["status"]["incarnation"],
            "run changed after start")
    return current


def cli_result(env, *args, data=None, timeout=30, slack=10):
    return subprocess.run([CLI, "--timeout", f"{timeout}s", "-o", "json", *args], env=env,
                          text=True, input=data, capture_output=True, timeout=timeout + slack)


def client(env, *prefix, timeout=30):
    def invoke(*args, data=None, optional=False):
        result = cli_result(env, *prefix, *args, data=data, timeout=timeout)
        if optional and result.returncode:
            return None
        require(not result.returncode, f"{prefix + args} failed: {result.stderr}")
        return json.loads(result.stdout) if result.stdout else None

    return invoke


def run(env, *args, data=None, ok=True):
    result = subprocess.run(args, env=env, input=data, text=True, capture_output=True, timeout=40)
    if ok and result.returncode:
        raise RuntimeError(f"{args} failed: {result.stderr} {result.stdout[-500:]}")
    return result


def console_reply(process, command, wanted):
    process.stdin.write((command + "\n").encode())
    process.stdin.flush()
    output = bytearray()
    until = time.monotonic() + 10
    while wanted.encode() not in output:
        remaining = until - time.monotonic()
        require(remaining > 0, f"console timeout, got {output[-500:]!r}")
        ready, _, _ = select.select([process.stdout], [], [], remaining)
        require(ready, f"console timeout, got {output[-500:]!r}")
        chunk = os.read(process.stdout.fileno(), 4096)
        if not chunk:
            raise EOFError("console closed")
        output.extend(chunk)
        require(len(output) <= 1 << 20, "excessive console output")


@contextmanager
def console(env, name="arm"):
    # Boot logs can precede the daemon's connection to the runner.
    deadline = time.monotonic() + 10
    while True:
        with subprocess.Popen(
            [CLI, "vm", "console", name, "--replay", "0"], env=env,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        ) as process:
            try:
                try:
                    console_reply(process, "printf 'SHELL-%s\\n' READY", "SHELL-READY")
                except (EOFError, BrokenPipeError):
                    process.wait(timeout=5)
                    error = process.stderr.read()
                    require(b"its proxy does not answer yet" in error and time.monotonic() < deadline, error)
                    time.sleep(0.1)
                    continue
                yield lambda command, wanted: console_reply(process, command, wanted)
                return
            finally:
                if process.poll() is None:
                    process.terminate()
                    process.wait(timeout=5)


def environment(root, name="test", runtime=None, bundle=True):
    env = {
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": str(root),
        "XDG_CONFIG_HOME": str(root / "config"), "XDG_STATE_HOME": str(root / "s"),
        "XDG_RUNTIME_DIR": str(runtime or root / "r"), "BERTH_INSTANCE": name,
    }
    if bundle:
        env["BERTH_BUNDLE"] = str(Path(os.environ["BERTH_BUNDLE"]).resolve(strict=True))
    return env


def loopback_node(env, name):
    state = state_dir(env)
    state.mkdir(parents=True)
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    (state / "node.toml").write_text(f'name = "{name}"\nlisten.iroh = "127.0.0.1:{port}"\n')
    return state, port


def state_dir(env):
    name = env["BERTH_INSTANCE"]
    require(re.fullmatch("[a-z0-9-]+", name), name)
    return Path(env["XDG_STATE_HOME"]) / "berth" / name


@contextmanager
def owned_file(path, flags=os.O_RDONLY):
    fd = os.open(path, flags | os.O_NONBLOCK | os.O_NOFOLLOW)
    try:
        info = os.fstat(fd)
        require(stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid() and info.st_nlink == 1, path)
        yield fd
    finally:
        os.close(fd)


def read_owned(path, limit=4096):
    with owned_file(path) as fd:
        content = os.read(fd, limit)
        require(len(content) == os.fstat(fd).st_size, path)
        return content


def job(env, path):
    state = state_dir(env)
    home = Path(env["HOME"])
    require(home.is_absolute() and Path("/tmp").resolve() in home.resolve(strict=True).parents, home)
    info = home.lstat()
    require(stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid() and not info.st_mode & 0o077, home)
    relative = path.relative_to(home)
    require(".." not in relative.parts and path.resolve(strict=True) == home.resolve() / relative, path)
    if path == state / "node.plist":
        suffix = ""
    else:
        require(path.parent.parent == state / "vm" and path.name in
                ("runner.plist", "backup.plist", "restore.plist"), path)
        vm = path.parent.name
        require(str(UUID(vm)) == vm, path)
        suffix = f".{vm}" if path.stem == "runner" else f".{path.stem}.{vm}"
    with owned_file(path) as fd:
        require(not os.fstat(fd).st_mode & 0o077, path)
        with os.fdopen(fd, "rb", closefd=False) as f:
            plist = plistlib.load(f)
    label = plist["Label"]
    require(re.fullmatch(r"org\.berth\.vz\.[a-f0-9]{64}" + re.escape(suffix), label), label)
    settings = plist["EnvironmentVariables"]
    require(settings["BERTH_MODE"] == "user", path)
    for key in ("BERTH_INSTANCE", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"):
        require(settings[key] == env[key], path)
    target = f"user/{os.getuid()}/{label}"
    node = state / "node.plist"
    if suffix and node.exists():
        require(target == job(env, node) + suffix, path)
    return target


def loaded(env, path):
    target = job(env, path)
    info = run(env, "/bin/launchctl", "print", target, ok=False)
    if info.returncode == 113:
        return None
    require(not info.returncode and info.stdout.startswith(target + " = {\n"), target)
    origins = re.findall(r"^\tpath = (.+)$", info.stdout, re.MULTILINE)
    require(origins == [str(path.resolve(strict=True))], target)
    for key in ("BERTH_INSTANCE", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"):
        values = re.findall(rf"^\t\t{key} => (.+)$", info.stdout, re.MULTILINE)
        require(values == [env[key]], target)
    return target


def kill_node(env):
    target = loaded(env, state_dir(env) / "node.plist")
    require(target, "test daemon is not loaded")
    run(env, "/bin/launchctl", "kill", "SIGKILL", target)


def wait_unloaded(env, target):
    wait_for(lambda: run(env, "/bin/launchctl", "print", target, ok=False).returncode == 113)


def cleanup(env, daemon=True):
    state = state_dir(env)
    node = state / "node.plist"

    def jobs():
        for path in [node, *state.glob("vm/*/*.plist")]:
            if path.exists() and loaded(env, path):
                yield path

    # A timed-out start can still create a runner while the daemon shuts down.
    paths = list(jobs())
    if daemon and node in paths:
        try:
            run(env, NODE, "user", "down", "--stop-vms", ok=False)
        except subprocess.TimeoutExpired:
            # The guest may never reach its ACPI handler during a firmware failure.
            pass
        paths = list(jobs())
    for path in paths:
        target = loaded(env, path)
        if target:
            run(env, "/bin/launchctl", "bootout", target, ok=False)
            wait_unloaded(env, target)


def volume_records(state, uid):
    volumes = state / "pools/default/volumes"
    require(volumes.resolve(strict=True) == state.resolve(strict=True) / volumes.relative_to(state), volumes)
    for record in volumes.glob("*.toml"):
        text = read_owned(record).decode()
        if f'vm = "{uid}"\n' not in text:
            continue
        match = re.search(r'^purpose = "(disk|nvram)"$', text, re.MULTILINE)
        if not match:
            continue
        kind = match[1]
        require(text == f'v = 1\nvm = "{uid}"\npurpose = "{kind}"\nformat = "raw"\n', record)
        yield kind, record.with_suffix("")


def storage(state, uid, backend, observe):
    found = {}
    for kind, volume in volume_records(state, uid):
        require(kind not in found, f"duplicate {kind} in {volume}")
        expected = 1 << 30 if kind == "disk" else (128 << 10 if backend == "vz" else 64 << 20)
        with owned_file(volume) as fd:
            require(os.fstat(fd).st_size == expected, volume)
            found[kind] = (volume.name, observe(fd))
    require(set(found) == {"disk", "nvram"}, found)
    return found


def seed_efi(state, uid, image, alpine=False):
    # The VM lock excludes a concurrent start while the raw disk is being seeded.
    lock = state / "vm" / uid / "lock"
    require(lock.resolve(strict=True) == state.resolve(strict=True) / lock.relative_to(state), lock)
    with owned_file(lock) as guard, owned_file(image) as source:
        fcntl.flock(guard, fcntl.LOCK_EX | fcntl.LOCK_NB)
        require(os.fstat(guard).st_nlink == 1, lock)
        size = os.fstat(source).st_size
        if alpine:
            require(size == 256 << 20 and os.pread(source, 8, 512) == b"EFI PART"
                    and os.pread(source, 2, (97 << 20) + 1080) == b"\x53\xef",
                    "expected a disposable scripts/make-arm-fixture disk")
        else:
            require(size == 97 << 20 and os.pread(source, 8, (1 << 20) + 3) == b"BERTH   ",
                    "expected a disposable scripts/macos/fixtures/efi-disk fixture")
        disks = [path for kind, path in volume_records(state, uid) if kind == "disk"]
        require(len(disks) == 1, f"expected one fresh raw disk for {uid}, found {disks}")
        with owned_file(disks[0], os.O_RDWR) as disk:
            info = os.fstat(disk)
            require(info.st_size == 1 << 30 and info.st_blocks == 0, "expected a blank 1 GiB disk")
            for offset in range(0, size, 1 << 20):
                chunk = os.pread(source, 1 << 20, offset)
                require(len(chunk) == 1 << 20 and os.pwrite(disk, chunk, offset) == len(chunk),
                        "short EFI fixture copy")
            os.fsync(disk)


def alpine_boot(vm, name, backend, serial, prior):
    last = vm("log", name, optional=True)
    vm("start", name)

    def marker():
        log = vm("log", name, optional=True)
        if not log or last and last["incarnation"] == log["incarnation"]:
            return None
        return re.search(r"BERTH_ALPINE=3\.25\.1 ARCH=aarch64 EFI=1 CONSOLE=/dev/hvc0 "
                         r"SERIAL=(\S+) PRIOR=(\S+) SAVED=(\S+)", log["text"])

    def stopped():
        status = vm("show", name)["status"]
        return status["phase"] == "stopped" and not status.get("lock")

    found = wait_for(marker)
    disk, previous, saved = found.groups()
    require(disk == serial and previous == prior and saved != prior, found[0])
    require(str(UUID(saved)) == saved, saved)
    print(f"{backend} {found[0]}", flush=True)
    wait_for(stopped)
    # A guest poweroff leaves the desired power unchanged.
    vm("stop", name, "--grace", "10s")
    wait_for(stopped)
    return saved
