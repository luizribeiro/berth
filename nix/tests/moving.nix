# A host starts VMs before its daemon can tell it who owns them.
#
# shows vm.move vm.autostart on tcg-x86_64>tcg-x86_64
{ pkgs, roost }:
let
  keys = import "${pkgs.path}/nixos/tests/ssh-keys.nix" pkgs;
  node =
    name:
    { config, ... }:
    {
      imports = [
        roost.nixosModules.roost
        (import ./lib/programs.nix { inherit pkgs roost; })
      ];
      services.roost = {
        enable = true;
        node = {
          inherit name;
          listen.iroh = "${config.networking.primaryIPAddress}:4433";
        };
      };
      networking.firewall.allowedUDPPorts = [ 4433 ];
      environment.etc."guest-key" = {
        source = keys.snakeOilEd25519PrivateKey;
        mode = "0400";
      };
      virtualisation = {
        cores = 2;
        memorySize = 2048;
        diskSize = 8192;
        qemu.options = [ "-cpu host" ];
      };
    };
in
{
  name = "roost-moving";
  globalTimeout = 3600;

  nodes = {
    home = {
      imports = [ (node "home") ];
      environment.etc."guest.qcow2".source = import ./lib/guest.nix { inherit pkgs; };
    };
    worker = node "worker";
  };

  testScript = ''
    import json
    import shlex


    def ready(host):
        host.wait_for_unit("roost-autostart.service")
        host.wait_for_unit("roostd.service")
        host.wait_until_succeeds("roost whoami")


    def connected():
        home.wait_until_succeeds(
            "roost --output json node show worker | grep '\"online\": *true'", timeout=180
        )


    def read(command):
        return json.loads(home.succeed(f"roost --output json {command}", timeout=600))


    def ssh(host, command):
        options = "-q -n -F none -i /etc/guest-key -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5"
        return host.wait_until_succeeds(
            f"ssh {options} -p 2201 guest@127.0.0.1 {shlex.quote(command)}", timeout=600
        ).strip()


    def never_started(host):
        # A second writer could have exited before the driver checked its unit.
        log = host.succeed(f"journalctl -b -q -u {unit} -o cat")
        assert not log.strip(), log
        host.fail(f"systemctl is-active {unit}")


    def owner(node, phase):
        listing = read("vm list")
        assert not listing["unreachable"], listing
        [vm] = listing["items"]
        assert vm["metadata"]["id"] == vm_id, vm
        assert vm["status"]["node"]["name"] == node, vm
        assert vm["status"]["phase"] == phase, vm
        assert vm["spec"]["autostart"]["enabled"], vm


    start_all()
    ready(home)
    ready(worker)

    with subtest("a guest that starts with its host is explicitly stopped"):
        home.succeed("roost fleet init --user alice --device console")
        home.succeed("roost context use home")
        home.succeed("roost image import guest /etc/guest.qcow2", timeout=300)
        spec = {
            "cpu": {"vcpus": 1},
            "memory": {"mib": 256},
            "disks": {"root": {"source": {"image": "guest"}}},
            "nics": {
                "lan": {
                    "network": "user",
                    "forwards": {"ssh": {"hostPort": 2201, "guestPort": 22}},
                }
            },
            "autostart": {"enabled": True, "order": 1},
            "persistent": True,
            "runStrategy": "manual",
            "stop": {"gracefulTimeoutSeconds": 180},
        }
        home.succeed(f"echo {shlex.quote(json.dumps(spec))} > /tmp/web.json")
        vm_id = read("vm create web --file /tmp/web.json")["metadata"]["id"]
        home.succeed("roost vm start web", timeout=300)
        unit = f"roost-vm@{vm_id}.service"
        state = f"/var/lib/roost/vm/{vm_id}"
        boot = "cat /proc/sys/kernel/random/boot_id"
        first = ssh(home, f"{boot} > /state/origin && sync && cat /state/origin")
        assert first
        home.succeed("roost vm stop web", timeout=300)
        home.succeed(f"test -s {state}/autostart", f"test -e {state}/stopped")
        token = read("fleet invite node")["token"]
        worker.succeed(f"echo {token} | roost fleet join - --name worker")
        connected()
        owner("home", "stopped")

    with subtest("both hosts lose power after the target reserves the disks"):
        # The runtime override disappears on reboot. Waiting for the reader avoids
        # racing a fast transfer or needing a special build of the daemon.
        reader = f"roost-backup@{vm_id}.service"
        directory = f"/run/systemd/system/{reader}.d"
        move = f"vm move {vm_id} --to worker"
        home.succeed(
            f"mkdir -p {directory}",
            f"printf '[Service]\\nTimeoutStartSec=360\\nExecStartPre=${pkgs.coreutils}/bin/sleep 300\\n' > {directory}/pause.conf",
            "systemctl daemon-reload",
            f"systemd-run --unit=move --property=Type=exec --setenv=PATH=$PATH --setenv=HOME=/root roost {move}",
        )
        home.wait_until_succeeds(f"systemctl show -p SubState --value {reader} | grep -x start-pre", timeout=180)
        operation = home.succeed(f"cat {state}/move").strip()
        assert operation
        home.crash()
        worker.crash()
        home.start()
        worker.start()
        ready(home)
        ready(worker)
        connected()
        never_started(home)
        never_started(worker)
        assert home.succeed(f"cat {state}/move").strip() == operation
        refused = home.fail(f"roost vm start {vm_id} 2>&1")
        assert operation in refused, refused
        owner("home", "stopped")

    with subtest("the same command resumes the move without starting the guest"):
        reply = read(move)
        assert reply["complete"] and reply["vm"] == vm_id, reply
        owner("worker", "stopped")
        home.succeed(f"test -s {state}/move", f"test ! -L {state}/current", f"test ! -e {state}/autostart")
        never_started(home)
        never_started(worker)
        home.succeed(f"roost vm start {vm_id}", timeout=300)
        assert ssh(worker, "cat /state/origin") == first
        second = ssh(worker, boot)
        assert first != second
        worker.wait_until_succeeds(f"test -s {state}/autostart")

    with subtest("only the new owner starts the guest at boot"):
        home.shutdown()
        worker.shutdown()
        # The old owner boots without the new owner to answer any questions.
        home.start()
        ready(home)
        never_started(home)
        assert home.succeed(f"cat {state}/move").strip() == operation
        worker.start()
        ready(worker)
        connected()
        assert ssh(worker, boot) != second
        assert ssh(worker, "cat /state/origin") == first
        owner("worker", "running")
        never_started(home)
  '';
}
