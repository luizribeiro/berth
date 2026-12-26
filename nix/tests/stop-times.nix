# How long a guest may take to shut down, for one VM and for the whole host, with what systemd does
# about it.
{ pkgs, berth }:
let
  keys = import "${pkgs.path}/nixos/tests/ssh-keys.nix" pkgs;
in
{
  name = "berth-stop-times";
  globalTimeout = 3600;

  nodes.host = {
    imports = [
      berth.nixosModules.berth
      ./lib/emulator.nix
    ];

    services.berth = {
      enable = true;
      package = berth.packages.berth-node;
      clientPackage = berth.packages.berth;
      bundle = import ./lib/bundle.nix { inherit pkgs berth; };
      node.name = "attic";
    };
    environment.etc = {
      "guest.qcow2".source = import ./lib/guest.nix { inherit pkgs; };
      "guest-key" = {
        source = keys.snakeOilEd25519PrivateKey;
        mode = "0400";
      };
    };
    virtualisation = {
      cores = 4;
      memorySize = 4096;
      diskSize = 16384;
      qemu.options = [ "-cpu host" ];
    };
  };

  testScript = ''
    import json
    import shlex
    import time

    # Where the host keeps it. The API is tested elsewhere.
    LIMIT = "/var/lib/berth/vm/shutdown-limit"
    NEVER = 100_000


    def berth(*args):
        return shlex.join(["berth", *args])


    def prop(unit, name):
        return host.succeed(f"systemctl show --property={name} --value {unit}").strip()


    def took(action):
        since = time.monotonic()
        action()
        return time.monotonic() - since


    class Vm:
        def __init__(self, name, port, seconds):
            self.name, self.port = name, port
            spec = {
                "memory": {"mib": 256},
                "cpu": {"vcpus": 1},
                "disks": {"root": {"source": {"image": "guest"}}},
                "nics": {
                    "lan": {
                        "network": "user",
                        "forwards": {"ssh": {"hostPort": port, "guestPort": 22}},
                    }
                },
                "cloudInit": {
                    "user": "guest",
                    "sshAuthorizedKeys": ["${keys.snakeOilEd25519PublicKey}"],
                },
                "stop": {"gracefulTimeoutSeconds": seconds},
                "runStrategy": "manual",
            }
            file = f"/tmp/{name}.json"
            host.succeed(f"echo {shlex.quote(json.dumps(spec))} > {file}")
            host.succeed(berth("vm", "create", name, "--file", file), timeout=300)
            self.unit = f"berth-vm@{self.show()['metadata']['id']}.service"

        def show(self):
            return json.loads(host.succeed(berth("--output", "json", "vm", "show", self.name)))

        def ssh(self, command):
            options = "-n -F none -i /etc/guest-key -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5"
            command = f"ssh {options} -p {self.port} guest@127.0.0.1 {shlex.quote(command)}"
            return host.wait_until_succeeds(command, timeout=600)

        def start(self, needs):
            """The guest needs this many seconds to shut down. The next one is as fast as ever."""
            if self.show()["status"]["phase"] != "running":
                host.succeed(berth("vm", "start", self.name), timeout=300)
            button = "/etc/acpi/PWRF/00000080"
            self.ssh(
                "rm -f /state/shut-down && sync"
                f" && printf '#!/bin/sh\nsleep {needs}\n' > /slow && sed 1d {button} >> /slow"
                f" && chmod +x /slow && mv /slow {button}"
            )

        def shut_down_cleanly(self):
            """Whether the guest got to the end of it. Starts the VM again to see that."""
            host.succeed(berth("vm", "start", self.name), timeout=300)
            return self.ssh("test -e /state/shut-down && echo yes || echo no").strip() == "yes"

        def stop(self, *args):
            return took(lambda: host.succeed(berth("vm", "stop", self.name, *args), timeout=900))


    host.start()
    host.wait_for_unit("berthd.service")
    host.wait_for_unit("multi-user.target")
    host.succeed(berth("image", "import", "guest", "/etc/guest.qcow2"), timeout=300)
    web = Vm("web", 2201, 5)

    with subtest("a guest gets what the VM says, and more if somebody asks"):
        web.start(needs=60)
        limit = prop(web.unit, "TimeoutStopUSec")
        assert web.stop() < 40
        assert not web.shut_down_cleanly()
        web.start(needs=60)
        time_taken = web.stop("--grace", "3m")
        assert 55 < time_taken < 175, time_taken
        assert web.shut_down_cleanly()
        # Whatever the last stop took, systemd is as strict as before.
        assert prop(web.unit, "TimeoutStopUSec") == limit

    with subtest("a changed time counts for the VM that runs, also without berthd"):
        web.start(needs=60)
        run = prop(web.unit, "InvocationID")
        host.succeed(berth("vm", "set", "web", "--stop-timeout", "3m"), timeout=300)
        assert web.show()["status"]["pendingRestart"] == []
        assert prop(web.unit, "InvocationID") == run
        host.succeed("systemctl stop berthd.service")
        time_taken = took(lambda: host.succeed(f"systemctl stop {web.unit}", timeout=900))
        host.succeed("systemctl start berthd.service")
        host.wait_until_succeeds(berth("vm", "list"))
        assert 55 < time_taken < 175, time_taken
        assert web.shut_down_cleanly()

    with subtest("only whoever says so cuts off a guest that got an hour"):
        web.start(needs=NEVER)
        stop = berth("vm", "stop", "web", "--grace", "1h")
        host.succeed(f"systemd-run --unit=long --property=Type=exec --setenv=PATH=$PATH --setenv=HOME=/root {stop}")
        host.wait_until_succeeds(f"systemctl show {web.unit} | grep ActiveState=deactivating")
        assert prop(web.unit, "TimeoutStopUSec").startswith("1h ")
        host.succeed(berth("vm", "stop", "web", "--no-wait"))
        host.fail(berth("vm", "restart", "web"))
        time.sleep(30)
        host.succeed("systemctl is-active long.service")
        assert web.stop("--force") < 20
        host.wait_until_fails("systemctl is-active long.service")
        assert not web.shut_down_cleanly()

    with subtest("a host that goes down waits for its VMs, and not for longer than it may"):
        # Otherwise no limit of berth would help.
        for target in ["poweroff.target", "reboot.target"]:
            assert prop(target, "JobTimeoutUSec") == "30min"
        host.wait_until_succeeds(f"grep -x 600000 {LIMIT}")
        # Whoever upgrades berth or tidies up does not mean that the host goes down.
        host.fail("systemctl stop berth-shutdown.service")
        host.succeed(f"echo 150000 > {LIMIT}")
        steady, hung = Vm("steady", 2202, 600), Vm("hung", 2203, 3600)
        # More than systemd gives a service unless told otherwise.
        steady.start(needs=100)
        hung.start(needs=NEVER)
        web.start(needs=NEVER)
        host.succeed(berth("vm", "stop", "web", "--grace", "1h", "--no-wait"))
        host.wait_until_succeeds(f"systemctl show {web.unit} | grep ActiveState=deactivating")
        time_taken = took(host.shutdown)
        assert 140 < time_taken < 260, time_taken
        host.start()
        host.wait_until_succeeds(berth("vm", "list"))
        assert steady.shut_down_cleanly()
        assert not hung.shut_down_cleanly()
        assert not web.shut_down_cleanly()
        # berthd says again what the settings of the node are.
        host.wait_until_succeeds(f"grep -x 600000 {LIMIT}")
  '';
}
