import datetime
import http.server
import json
import shutil
import socket
import struct
import subprocess
import tempfile
import threading
import tomllib
from pathlib import Path
from typing import Any

STDIN, STDOUT, STDERR, JSON = range(4)
USER = "somebody"
SSH_PORT = 2222
SSHD_FILE = "/etc/ssh/sshd_config.d/50-berth.conf"
bundle = tomllib.loads(Path(config["bundle"]).read_text())
work = Path(tempfile.mkdtemp())
helpers: list[subprocess.Popen[bytes]] = []
started: list[QemuMachine] = []


class Stream:
    """A connection to a port of the agent, as berth's proxy opens it."""

    def __init__(self, port: int, patience: int = 300) -> None:
        self.socket = socket.socket(socket.AF_UNIX)
        self.socket.settimeout(patience)
        self.socket.connect(str(work / "vsock"))
        self.file = self.socket.makefile("rwb")
        self.file.write(f"CONNECT {port}\n".encode())
        self.file.flush()
        if not self.file.readline().startswith(b"OK"):
            raise ConnectionError("nobody listens")

    def __enter__(self) -> "Stream":
        return self

    def __exit__(self, *_: object) -> None:
        self.file.close()
        self.socket.close()

    def send(self, message: Any) -> None:
        self.data(JSON, json.dumps(message).encode())

    def data(self, kind: int, payload: bytes) -> None:
        self.file.write(struct.pack(">IB", 1 + len(payload), kind) + payload)
        self.file.flush()

    def receive(self) -> tuple[int, bytes]:
        header = self.file.read(5)
        if len(header) < 5:
            raise ConnectionError("the agent hung up")
        length, kind = struct.unpack(">IB", header)
        return kind, self.file.read(length - 1)

    def message(self) -> Any:
        return json.loads(self.receive()[1])


def request(message: Any) -> None:
    with Stream(1000) as control:
        assert control.message()["t"] == "hello"
        incarnation = "01900000-0000-7000-8000-000000000001"
        control.send({"t": "hello", "c": {"proto": 1, "incarnation": incarnation, "api_key": [7] * 32}})
        control.send(message)
        # The agent says at any time that the guest has booted.
        answers = [control.message() for _ in range(2)]
        assert [a["t"] for a in answers if a["t"] != "ready"][:2] == ["done"] * 2 or (
            control.message()["t"] == "done"
        ), answers


def run(script: str, stdin: bytes = b"") -> str:
    """Runs a script as root through the agent."""
    with Stream(1001) as stream:
        argv = ["sh", "-c", script]
        stream.send({"t": "exec", "c": {"argv": argv, "env": {}, "cwd": None, "user": None, "pty": None}})
        answer = stream.message()
        assert answer["t"] == "open", answer
        for start in range(0, len(stdin), 60000):
            stream.data(STDIN, stdin[start : start + 60000])
        stream.send({"t": "stdinEof"})
        output = ""
        while True:
            kind, payload = stream.receive()
            if kind in (STDOUT, STDERR):
                output += payload.decode()
            elif kind == JSON and (end := json.loads(payload))["t"] == "exited":
                log.info(output)
                assert end["c"]["code"] == 0, f"{script}: {end}\n{output}"
                return output.strip()


def ssh(user: str, key: str, command: str) -> subprocess.CompletedProcess[str]:
    options = ["StrictHostKeyChecking=no", "UserKnownHostsFile=/dev/null", "BatchMode=yes"]
    return subprocess.run(
        [config["ssh"], "-F", "none", "-i", str(work / key), "-p", str(SSH_PORT)]
        + [word for option in options for word in ("-o", option)]
        + [f"{user}@127.0.0.1", command],
        capture_output=True,
        text=True,
        timeout=300,
    )


def answers() -> bool:
    try:
        with Stream(1000) as control:
            return control.message()["t"] == "hello"
    except OSError:
        return False


def wait_until(what: str, condition: Any, seconds: int = 300) -> None:
    def holds(_: bool) -> bool:
        try:
            return condition()
        except (ConnectionError, TimeoutError):
            # The agent makes room for another one, or the guest restarts.
            return False

    with log.nested(f"waiting until {what}"):
        retry(holds, timeout=datetime.timedelta(seconds=seconds))


def make_seed(instance: str) -> None:
    files = Path(tempfile.mkdtemp())
    for file in Path(config["setup"]).iterdir():
        shutil.copy(file, files)
    (files / "meta-data").write_text(json.dumps({"instance-id": instance}))
    # Alpine's sshd refuses a user whose password is locked.
    unlocked = {"lock_passwd": False, "hashed_passwd": "*"}
    root = {"name": "root", "ssh_authorized_keys": [config["own_public_key"]], **unlocked}
    users = [root, {"name": USER, **unlocked}]
    # Arch starts sshd once a server on the internet has told it the time.
    no_clock = ["systemctl mask --now systemd-time-wait-sync || true"]
    user_data = json.dumps({"disable_root": False, "users": users, "bootcmd": no_clock})
    (files / "user-data").write_text(f"#cloud-config\n{user_data}\n")
    command = [config["xorriso"], "-as", "mkisofs", "-V", "cidata", "-J", "-r"]
    subprocess.run([*command, "-o", str(work / "seed.iso"), str(files)], check=True)


def start_machine(serial: str) -> QemuMachine:
    vsock = work / "vhost"
    vsock.unlink(missing_ok=True)
    (work / "vsock").unlink(missing_ok=True)
    options = f"guest-cid=77,socket={vsock},uds-path={work / 'vsock'}"
    helpers.append(subprocess.Popen([bundle["vhost-device-vsock"], "--vm", options]))
    wait_until("the helper is there", vsock.exists, 30)
    machine = create_machine(
        " ".join(
            [
                config["qemu"],
                "-machine q35,accel=kvm,memory-backend=memory -cpu host -smp 2 -m 2048",
                "-object memory-backend-memfd,id=memory,size=2048M,share=on",
                f"-drive if=pflash,format=raw,readonly=on,file={bundle['ovmf-code']}",
                f"-drive if=pflash,format=raw,file={work / 'variables'}",
                f"-drive if=none,id=root,file={work / 'root.qcow2'}",
                "-device virtio-blk-pci,drive=root,bootindex=1",
                f"-drive if=none,id=seed,format=raw,readonly=on,file={work / 'seed.iso'}",
                f"-device virtio-blk-pci,drive=seed,serial={serial}",
                f"-chardev socket,id=vsock,path={vsock}",
                "-device vhost-user-vsock-pci,chardev=vsock",
                f"-nic user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:{SSH_PORT}-:22",
            ]
        ),
        name=config["package"].replace(".", "-"),
    )
    started.append(machine)
    machine.start(allow_reboot=True)
    return machine


def new_disk() -> None:
    command = [config["qemu_img"], "create", "-f", "qcow2", "-F", "qcow2", "-b", config["image"]]
    subprocess.run([*command, str(work / "root.qcow2"), "20G"], check=True)
    shutil.copy(bundle["ovmf-vars"], work / "variables")
    (work / "variables").chmod(0o600)


def boot_id() -> str:
    # Not from a command, which a guest that goes down would kill. It may also never answer.
    with Stream(1000, patience=10) as control:
        return control.message()["c"]["boot_id"]


def is_new_program() -> bool:
    return "newer" in run("tail -c 6 /proc/$(pidof berth-agent)/exe | tr -dc a-z; echo")


def has_sshd_file() -> bool:
    words: list[str] = []

    def answered() -> bool:
        words[:] = ssh("root", "own_key", f"ls {SSHD_FILE}; echo end").stdout.split()
        return "end" in words

    # A removal reloads sshd, which refuses connections until it is back.
    wait_until("sshd answers", answered, 30)
    return SSHD_FILE in words


def test() -> None:
    for key in ("own_key", "host_key"):
        shutil.copy(config[key], work / key)
        (work / key).chmod(0o600)
    new_disk()
    make_seed("first")

    with subtest("a disk that only looks like the host's installs nothing"):
        machine = start_machine(serial="berth-data")
        wait_until("ssh answers", lambda: ssh("root", "own_key", "true").returncode == 0)
        assert not answers()
        machine.crash()

    new_disk()
    with subtest("a new machine gets the agent from its setup disk"):
        machine = start_machine(serial="berth-seed")
        wait_until("the agent answers", answers)
        run("cloud-init status --wait || [ $? = 2 ]  # with warnings")
        assert "berth: installed the guest agent" in machine.get_console_log()
        run(config["installed"])

    with subtest("the host's keys open a login"):
        keys = {"ssh_authorized_keys": [config["host_public_key"]], "user": USER, "hostname": None}
        machine_id = "01900000-0000-7000-8000-000000000002"
        request({"t": "metadata", "c": {"vm": machine_id, "name": "web", **keys}})
        login = ssh(USER, "host_key", "id -un")
        assert login.stdout.strip() == USER, login

    with subtest("an update through the agent reaches its end, and then the new program runs"):
        newer = next(Path(config["newer"]).glob(f"*.{config['package']}"))
        file = f"/root/{newer.name}"
        run(f"cat >{file}", newer.read_bytes())
        before = boot_id()
        run("echo '# mine' >>/etc/berth/agent.toml")
        assert not is_new_program()
        run(f"{config['update']} {file}")
        wait_until("the new program runs", is_new_program, 30)
        run("grep mine /etc/berth/agent.toml")
        assert boot_id() == before

    with subtest("the agent is back after a restart from inside"):
        request({"t": "shutdown", "c": {"reboot": True}})
        wait_until("the guest has started again", lambda: boot_id() != before)

    with subtest("a removal through the agent reaches its end, and then the agent ends"):
        # The agent may be there before sshd.
        wait_until("ssh answers", lambda: ssh("root", "own_key", "true").returncode == 0)
        with Stream(1001) as open_port:
            open_port.send({"t": "connect", "c": {"port": 22}})
            assert open_port.message()["t"] == "open"
            run(f"{config['remove']} && sync")
            # The agent goes on for the stream that is open, and does nothing else any more.
            with Stream(1001) as refused:
                command = {"argv": ["true"], "env": {}, "cwd": None, "user": None, "pty": None}
                refused.send({"t": "exec", "c": command})
                answer = refused.message()
                assert "was removed" in answer["c"]["message"], answer
        wait_until("nobody answers", lambda: not answers(), 30)
        wait_until("the key opens nothing", lambda: "denied" in ssh(USER, "host_key", "true").stderr, 30)
        assert not has_sshd_file()

    with subtest("a removed agent stays away, also in a copy of the machine"):
        machine.crash()
        make_seed("copy")
        machine = start_machine(serial="berth-seed")
        wait_until("ssh answers", lambda: ssh("root", "own_key", "true").returncode == 0)
        assert not answers()

    with subtest("the installer of a release brings it back"):

        class Release(http.server.SimpleHTTPRequestHandler):
            def __init__(self, *args: Any) -> None:
                super().__init__(*args, directory=config["release"])

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Release)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        installer = (Path(config["release"]) / "install-agent.sh").read_text()
        releases = f"http://10.0.2.2:{server.server_port}"
        installed = ssh("root", "own_key", f"export BERTH_RELEASES={releases}\n{installer}")
        assert "berth: installed the guest agent" in installed.stdout, installed
        wait_until("the agent answers", answers, 30)

    with subtest("a removal leaves what somebody else wants from sshd"):
        run(f"echo 'PrintMotd no' >>{SSHD_FILE}")
        run(config["remove"])
        assert has_sshd_file()
        machine.crash()


try:
    test()
finally:
    # What still runs would keep the test driver from ending.
    for process in helpers:
        process.kill()
    for machine in started:
        machine.release()
