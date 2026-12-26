# A laptop with nothing but the CLI, on a network that lets it out to port 443 and nowhere else, uses
# a fleet of two nodes through their relay.
{ pkgs, berth }:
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
        berth.nixosModules.berth
        ./lib/emulator.nix
      ];
      services.berth = {
        enable = true;
        # The ones for people to install take much longer to build.
        package = berth.packages.berth-node;
        clientPackage = berth.packages.berth;
        bundle = import ./lib/bundle.nix { inherit pkgs berth; };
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
  name = "berth-anywhere";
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
        systemPackages = [ berth.packages.berth ];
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

    def berth(machine, command):
        return json.loads(machine.succeed(f"berth --output json {command}"))

    start_all()
    for node in [home, worker]:
        node.wait_for_unit("berthd.service")
        node.wait_until_succeeds("berth whoami")
    laptop.wait_for_unit("multi-user.target")

    with subtest("the home node runs a relay for the fleet"):
        home.succeed("berth fleet init --user alice --device console")
        home.succeed("berth node settings home --file ${relaySettings}")
        home.wait_for_open_port(${toString relayPort})
        home.succeed("berth fleet relay set lab --url http://home:${toString relayPort} --node home")
        # It is another process under another account, without a way to the node's key.
        user = home.succeed("ps -o user:32= -C berth-relay").strip()
        assert user == "berth-relay", user
        for key in ["node.key", "transport.key"]:
            path = f"/var/lib/berth/daemon/{key}"
            home.succeed(f"test -s {path}")
            home.fail(f"runuser -u berth-relay -- cat {path}")
        # From where the relay lives, it can add to its log and change nothing that berthd wrote.
        pid = home.succeed("systemctl show --property=MainPID --value berth-relay.service").strip()
        inside = f"nsenter --target {pid} --mount ${pkgs.util-linux}/bin/setpriv --reuid=berth-relay --regid=berth-relay --clear-groups"
        for file, may in [("refusals.log", True), ("config.toml", False), ("another", False)]:
            append = f"{inside} ${pkgs.coreutils}/bin/tee --append /var/lib/berth/relay/{file} < /dev/null"
            home.succeed(append) if may else home.fail(append)

    with subtest("another node joins"):
        token = berth(home, "fleet invite node")["token"]
        worker.succeed(f"echo {token} | berth fleet join - --name worker")
        home.wait_until_succeeds("berth --output json node show worker | grep '\"online\": *true'")

    with subtest("the laptop logs in without being told what its network is like"):
        token = berth(home, "fleet invite device --user alice")["token"]
        laptop.succeed(f"echo {token} | berth login - --device laptop")
        assert "alice" in laptop.succeed("berth whoami")
        # It did try, and nothing got through.
        dropped = laptop.succeed("nft list chain inet only-https out")
        assert "counter packets 0 " not in dropped, dropped

    with subtest("a VM somewhere, from anywhere"):
        laptop.succeed("berth image import guest /etc/guest.qcow2", timeout=300)
        create = "vm create probe --somewhere --image guest --cpus 1 --memory 256M"
        host = berth(laptop, create)["status"]["node"]["name"]
        assert host in ["home", "worker"], host
        # A console goes on for as long as its VM, so this always ends with the time limit.
        console = "timeout 10 berth vm console probe --replay 65536 < /dev/null"
        laptop.wait_until_succeeds(
            f"({console} || test $? = 124) | grep 'the guest is up'", timeout=300
        )
        laptop.succeed("berth vm set probe --protected off")
        laptop.succeed("berth vm delete probe --force")
        laptop.fail("berth vm show probe")

    with subtest("a lost laptop gets nowhere, and the log tells"):
        home.succeed("berth fleet revoke laptop")
        laptop.fail("berth vm list")
        # The relay is the only way in from there, and berthd reads now and then whom it refused.
        home.wait_until_succeeds(
            "berth --output json audit --limit 100 | grep relay.connect", timeout=120
        )

    with subtest("the laptop runs nothing of berth"):
        units = laptop.succeed("systemctl list-units --all --plain --no-legend 'berth*'")
        assert units.strip() == "", units
        laptop.fail("pgrep berth")
  '';
}
