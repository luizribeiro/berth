# A laptop with nothing but the CLI, on a network that lets it out to port 443 and nowhere else, uses
# a fleet of two nodes through their relay.
#
# shows fleet.relay fleet.join login vm.create vm.console key.revoke audit.list on tcg-x86_64
{ pkgs, roost }:
let
  relayPort = 443;
  relaySettings = pkgs.writeText "settings.json" (
    builtins.toJSON {
      relay = {
        bind = "0.0.0.0:${toString relayPort}";
        url = "http://home:${toString relayPort}";
      };
    }
  );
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
          # The fleet tells everybody this address, so it cannot be the one for every interface.
          listen.iroh = "${config.networking.primaryIPAddress}:4433";
        };
      };
      virtualisation = {
        cores = 2;
        memorySize = 2048;
        diskSize = 8192;
        # The nodes run guests of their own.
        qemu.options = [ "-cpu host" ];
      };
    };
in
{
  name = "roost-anywhere";
  globalTimeout = 3600;

  nodes = {
    home = {
      imports = [ (node "home") ];
      # The relay has no privileges, so the host has to let programs like it have this port.
      boot.kernel.sysctl."net.ipv4.ip_unprivileged_port_start" = relayPort;
      networking.firewall = {
        allowedTCPPorts = [ relayPort ];
        allowedUDPPorts = [ 4433 ];
      };
    };
    worker = {
      imports = [ (node "worker") ];
      networking.firewall.allowedUDPPorts = [ 4433 ];
    };
    laptop = {
      environment = {
        systemPackages = [ roost.testPackages.roost ];
        etc."guest.qcow2".source = import ./lib/guest.nix { inherit pkgs; };
      };
      networking.nftables = {
        enable = true;
        tables.only-https = {
          family = "inet";
          content = ''
            chain out {
              type filter hook output priority -10; policy accept;
              oifname "lo" accept
              ct state established accept
              tcp dport ${toString relayPort} accept
              meta l4proto udp counter drop
              drop
            }
          '';
        };
      };
    };
  };

  testScript = ''
    import json

    def roost(machine, command):
        return json.loads(machine.succeed(f"roost --output json {command}"))

    start_all()
    for node in [home, worker]:
        node.wait_for_unit("roostd.service")
        node.wait_until_succeeds("roost whoami")
    laptop.wait_for_unit("multi-user.target")

    with subtest("the home node runs a relay for the fleet"):
        home.succeed("roost fleet init --user alice --device console")
        assert roost(home, "context show")["kind"] == "system"
        home.succeed("roost context use home")
        home.succeed("roost node settings home --file ${relaySettings}")
        home.wait_for_open_port(${toString relayPort})
        home.succeed("roost fleet relay set lab --url http://home:${toString relayPort} --node home")
        # It is another process under another account, without a way to the node's key.
        user = home.succeed("ps -o user:32= -C roost-relay").strip()
        assert user == "roost-relay", user
        for key in ["node.key", "transport.key"]:
            path = f"/var/lib/roost/daemon/{key}"
            home.succeed(f"test -s {path}")
            home.fail(f"runuser -u roost-relay -- cat {path}")
        # From where the relay lives, it can add to its log and change nothing that roostd wrote.
        pid = home.succeed("systemctl show --property=MainPID --value roost-relay.service").strip()
        inside = f"nsenter --target {pid} --mount ${pkgs.util-linux}/bin/setpriv --reuid=roost-relay --regid=roost-relay --clear-groups"
        for file, may in [("refusals.log", True), ("config.toml", False), ("another", False)]:
            append = f"{inside} ${pkgs.coreutils}/bin/tee --append /var/lib/roost/relay/{file} < /dev/null"
            home.succeed(append) if may else home.fail(append)

    with subtest("another node joins"):
        token = roost(home, "fleet invite node")["token"]
        worker.succeed(f"echo {token} | roost fleet join - --name worker")
        home.wait_until_succeeds("roost --output json node show worker | grep '\"online\": *true'")

    with subtest("the laptop logs in without being told what its network is like"):
        token = roost(home, "fleet invite device --user alice")["token"]
        laptop.succeed(f"echo {token} | roost login - --device laptop")
        assert "alice" in laptop.succeed("roost whoami")
        # It did try, and nothing got through.
        dropped = laptop.succeed("nft list chain inet only-https out")
        assert "counter packets 0 " not in dropped, dropped

    with subtest("a VM somewhere, from anywhere"):
        laptop.succeed("roost image import guest /etc/guest.qcow2", timeout=300)
        create = "vm create probe --somewhere --image guest --cpus 1 --memory 256M"
        host = roost(laptop, create)["status"]["node"]["name"]
        assert host in ["home", "worker"], host
        # A console goes on for as long as its VM, so this always ends with the time limit.
        console = "timeout 10 roost vm console probe --replay 65536 < /dev/null"
        laptop.wait_until_succeeds(
            f"({console} || test $? = 124) | grep 'the guest is up'", timeout=300
        )
        laptop.succeed("roost vm set probe --protected off")
        laptop.succeed("roost vm delete probe --force")
        laptop.fail("roost vm show probe")

    with subtest("a lost laptop gets nowhere, and the log tells"):
        home.succeed("roost fleet revoke laptop")
        laptop.fail("roost vm list")
        # The relay is the only way in from there, and roostd reads now and then whom it refused.
        home.wait_until_succeeds(
            "roost --output json audit --limit 100 | grep relay.connect", timeout=120
        )

    with subtest("the laptop runs nothing of roost"):
        units = laptop.succeed("systemctl list-units --all --plain --no-legend 'roost*'")
        assert units.strip() == "", units
        laptop.fail("pgrep roost")
  '';
}
