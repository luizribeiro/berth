"""A fleet on this machine: a home node that runs no VMs, its relay, three appliances in VMs, and a
client that reaches them through the relay only."""

import argparse
import json
import os
import shlex
import signal
import socket
import subprocess
import sys
from pathlib import Path

from common import (
    HOST_FROM_GUEST,
    Appliance,
    Berth,
    Failure,
    environment,
    expect,
    finish_undisturbed,
    free_port,
    path_line,
    program,
    run,
    temporary,
    wait_for,
)

NODES = ["attic", "cellar", "garage"]
# With the VMs that they run.
NODE_MEMORY = 3072
# Everybody uses the same URL, because the relay's admission is bound to it. No DNS knows the name.
RELAY_HOST = "relay.fleet-demo.internal"
GUEST = ["--image", "debian", "--cpus", "1", "--memory", "1G"]


def berthd_user(directory: Path, *args: str) -> None:
    """For a berthd of the user, away from the one that they may have."""
    run("berthd", "user", *args, env=environment(XDG_STATE_HOME=str(directory / "home")))


def start_home(directory: Path, instance: str) -> Berth:
    config = directory / "home/berth" / instance / "node.toml"
    config.parent.mkdir(mode=0o700, parents=True)
    config.write_text('name = "home"\n')
    berthd_user(directory, "up", "--instance", instance)
    return Berth(directory / "admin", "--instance", instance)


def remove_home(directory: Path) -> None:
    """The home node runs under the user's systemd, so it does not end with this program."""
    for state in sorted(directory.glob("home/berth/*")):
        berthd_user(directory, "down", "--purge", "--instance", state.name)


def set_up_home(berth: Berth, directory: Path) -> None:
    port = free_port(socket.SOCK_STREAM)
    url = f"http://{RELAY_HOST}:{port}"
    settings = directory / "settings.json"
    settings.write_text(
        json.dumps(
            {
                "capacity": {"vcpus": 0, "memory": 0},
                "relay": {"bind": f"127.0.0.1:{port}", "url": url},
            }
        )
    )
    berth("fleet", "init", "--user", "admin", "--device", "home", "--name", "demo")
    berth("node", "settings", "home", "--file", settings)
    relay = ["--url", url, "--host-hint", "127.0.0.1", "--node", "home"]
    berth("fleet", "relay", "set", "demo", *relay)
    berth("image", "import", "debian", os.environ["BERTH_DEBIAN_IMAGE"])


def seed(berth: Berth, name: str, path: Path) -> None:
    token = berth("fleet", "invite", "node")["token"]
    path.touch(mode=0o600)
    path.write_text(f"""\
joinToken = "{token}"

[node]
name = "{name}"
fleet.hostHints."{RELAY_HOST}" = ["{HOST_FROM_GUEST}"]
""")


def wait_for_nodes(client: Berth, vms: list[Appliance]) -> None:
    def all_online() -> bool:
        if stopped := [vm.name for vm in vms if not vm.is_running]:
            raise Failure(f"{', '.join(stopped)} stopped")
        nodes = client.try_to("node", "list") or {"items": []}
        online = {node["metadata"]["name"] for node in nodes["items"] if node["status"]["online"]}
        return online >= set(NODES)

    wait_for("every node to be online", 600, all_online)


def reads_login_prompt(client: Berth, vm: str) -> bool:
    """Watches the console for a while, as a person would."""
    command = [*client.command, "vm", "console", vm, "--replay", "65536"]
    # A pipe, so that the session leaves the terminal of whoever runs this alone.
    with subprocess.Popen(
        command, env=client.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE
    ) as console:
        try:
            output, _ = console.communicate(timeout=15)
        except subprocess.TimeoutExpired:
            console.kill()
            output, _ = console.communicate()
    return b"login:" in output


def use_the_fleet(client: Berth) -> None:
    created = client("vm", "create", "probe", "--somewhere", *GUEST)
    node = created["status"]["node"]["name"]
    expect(node in NODES, f"the VM was created on one of the appliances ({node})")
    wait_for("the VM's login prompt", 600, lambda: reads_login_prompt(client, "probe"))
    expect(True, "its console works through the relay")
    stopped = client("vm", "stop", "probe")
    # Otherwise the node has pulled its plug after a while.
    asked = stopped["status"]["lastStop"]["reason"] == "requested"
    expect(stopped["status"]["phase"] == "stopped" and asked, "it stopped when it was asked to")
    client("vm", "set", "probe", "--protected", "off")
    client("vm", "delete", "probe")
    expect(client("vm", "list")["items"] == [], "it is gone")


def explain(client: Berth) -> None:
    guest = shlex.join(GUEST)
    config = shlex.quote(client.env["XDG_CONFIG_HOME"])
    print(
        f"""
The fleet is up. In another terminal:

  unset BERTH_CONTEXT BERTH_INSTANCE
  export XDG_CONFIG_HOME={config} BERTH_RELAY_ONLY=1
  {path_line()}
  berth node list
  berth vm create probe --somewhere {guest}
  berth vm console probe
  berth vm stop probe
  berth vm set probe --protected off
  berth vm delete probe

Ctrl-C ends the demo and deletes all of it.""",
        flush=True,
    )
    try:
        while True:
            signal.pause()
    except KeyboardInterrupt:
        pass


def demo(prefix: str, *, unattended: bool) -> None:
    with temporary(prefix, remove_home) as directory:
        print("setting up the home node and its relay", flush=True)
        admin = start_home(directory, f"{prefix}{os.getpid()}")
        set_up_home(admin, directory)
        client = Berth(directory / "client", "--relay-only")
        token = admin("fleet", "invite", "device", "--user", "admin")["token"]
        client("login", "-", "--device", "client", input=token.encode())

        vms = [Appliance(f"{prefix}{name}", directory / name, NODE_MEMORY) for name in NODES]
        try:
            for name, vm in zip(NODES, vms, strict=True):
                print(f"starting {name}", flush=True)
                vm.make_disk("16G", independent=False)
                vm.seed = directory / name / "berth.seed"
                seed(admin, name, vm.seed)
                vm.start()
            wait_for_nodes(client, vms)
            if unattended:
                expect(True, "three appliances joined with the invite in their seed")
                use_the_fleet(client)
            else:
                explain(client)
        except Failure:
            for vm in vms:
                print(f"--- {vm.name}\n{vm.tail()}", file=sys.stderr)
            raise
        finally:
            finish_undisturbed()
            print("removing the fleet", flush=True)
            # Nothing on their disks is of use to anybody.
            for vm in vms:
                vm.kill()


def main() -> None:
    parser = argparse.ArgumentParser(prog="fleet-demo", description=__doc__)
    parser.add_argument("--check", action="store_true", help="test everything and exit")
    options = parser.parse_args()
    prefix = "berth-test-demo-" if options.check else "fleet-demo-"
    demo(prefix, unattended=options.check)


program(main)
