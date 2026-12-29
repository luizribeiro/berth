# Three appliances that find their fleet with nothing but an invite in their seed, and a laptop that
# uses them.
#
# shows node.appliance fleet.join vm.console vm.stop vm.delete node.update node.rollback on tcg-x86_64
{ pkgs, roost }:
let
  inherit (pkgs) lib;
  image = roost.testPackages.appliance-image-test;
  inherit ((image.variant [ { system.image.version = "0.2.0"; } ])) update;
  relayPort = 3340;
  settings = pkgs.writeText "settings.json" (
    builtins.toJSON {
      # It keeps the policy, the images and the relay, and runs no VMs.
      capacity = {
        vcpus = 0;
        memory = 0;
      };
      relay = {
        bind = "0.0.0.0:${toString relayPort}";
        url = "http://home:${toString relayPort}";
      };
    }
  );
  appliance = {
    imports = [ ../appliance/test-machine.nix ];
    virtualisation.memorySize = 3072;
  };
in
{
  name = "roost-appliance-fleet";

  nodes = {
    home = {
      imports = [
        roost.nixosModules.roost
        (import ./lib/programs.nix { inherit pkgs roost; })
      ];
      services.roost = {
        enable = true;
        openFirewall = true;
        node = {
          name = "home";
          listen.iroh = "0.0.0.0:7845";
        };
      };
      # The appliances have no addresses of their own, as on any network they are put on.
      services.dnsmasq = {
        enable = true;
        resolveLocalQueries = false;
        settings = {
          port = 0;
          interface = "eth1";
          bind-interfaces = true;
          dhcp-range = "192.168.1.100,192.168.1.150";
          # Neither a router nor a name server.
          dhcp-option = [
            "3"
            "6"
          ];
        };
      };
      networking.firewall = {
        allowedTCPPorts = [ relayPort ];
        interfaces.eth1.allowedUDPPorts = [ 67 ];
      };
      virtualisation = {
        memorySize = 1536;
        diskSize = 4096;
      };
    };

    laptop = {
      environment.systemPackages = [ roost.testPackages.roost ];
      virtualisation.memorySize = 512;
    };

    attic = appliance;
    cellar = appliance;
    garage = appliance;
  };

  testScript =
    { nodes, ... }:
    ''
      IMAGE = "${image.file}"
      QEMU_IMG = "${lib.getExe' pkgs.qemu_kvm "qemu-img"}"
      ${builtins.readFile ../appliance/test-driver.py}

      # Their system is on a disk that does not exist yet.
      home, laptop = globals()["home"], globals()["laptop"]
      appliances = {name: globals()[name] for name in ["attic", "cellar", "garage"]}


      def remote(*args):
          return roost(laptop, "--relay-only", *args)


      def status(name):
          # Only the list has what every node says about itself.
          nodes = remote("node", "list")["items"]
          return next(node["status"] for node in nodes if node["metadata"]["name"] == name)


      def is_online(name):
          return status(name)["online"]


      with subtest("a home node with a relay, and a laptop"):
          home.start()
          laptop.start()
          home.wait_for_unit("roostd.service")
          home.wait_until_succeeds("roost whoami")
          home.succeed("roost fleet init --user alice --device console")
          home.succeed("roost node settings home --file ${settings}")
          home.wait_for_open_port(${toString relayPort})
          home.succeed(
              "roost fleet relay set lab --node home --url http://home:${toString relayPort}"
              " --host-hint ${nodes.home.networking.primaryIPAddress}"
          )
          home.succeed("roost image import guest ${import ./lib/guest.nix { inherit pkgs; }}")
          token = roost(home, "fleet", "invite", "device", "--user", "alice")["token"]
          laptop.wait_for_unit("multi-user.target")
          laptop.succeed(f"echo {token} | roost --relay-only login - --device laptop")

      with subtest("each appliance joins with the invite in its seed"):
          for name, machine in appliances.items():
              token = roost(home, "fleet", "invite", "node")["token"]
              seed = f'joinToken = "{token}"\nnode.name = "{name}"\n'
              boot(machine, new_disk(name), seed_credential(name, seed), allow_reboot=True)
              machine.wait_for_unit("multi-user.target")
              machine.wait_for_file("/var/lib/roost-os/claimed", timeout=timedelta(minutes=5))
          for name in appliances:
              retry(lambda _, name=name: is_online(name), timeout=timedelta(minutes=3))
              t.assertEqual("ok", status(name)["os"]["verity"])

      with subtest("the laptop creates a VM somewhere and uses its console"):
          create = ["--image", "guest", "--cpus", "1", "--memory", "256M"]
          vm = remote("vm", "create", "probe", "--somewhere", *create)
          host = vm["status"]["node"]["name"]
          t.assertIn(host, appliances)
          units = appliances[host].succeed("systemctl list-units --plain --quiet 'roost-vm@*'")
          t.assertIn(vm["metadata"]["id"], units)
          # A console goes on for as long as its VM, so this always ends with the time limit.
          console = "timeout 10 roost --relay-only vm console probe --replay 65536 < /dev/null"
          laptop.wait_until_succeeds(
              f"({console} || test $? = 124) | grep --text 'the guest is up'",
              timeout=timedelta(minutes=10),
          )

      with subtest("it stops and deletes the VM"):
          stopped = remote("vm", "stop", "probe")["status"]
          # Another reason would mean that the node pulled its plug.
          t.assertEqual(
              ("stopped", "requested"), (stopped["phase"], stopped["lastStop"]["reason"])
          )
          remote("vm", "set", "probe", "--protected", "off")
          remote("vm", "delete", "probe")
          # The code for something that does not exist.
          t.assertEqual(4, laptop.execute("roost --relay-only vm show probe")[0])
          appliances[host].succeed(f"test ! -e /var/lib/roost/vm/{vm['metadata']['id']}")

      with subtest("the laptop updates a node, and takes that back"):
          def runs(version):
              now = status("attic")["os"]
              t.assertEqual(version, now["imageVersion"])
              t.assertTrue(now["lastChange"]["succeeded"])

          # The person who set up the fleet has it, and brings it along.
          key = home.succeed("cat /root/.config/roost/keys/authority-*.pem")
          laptop.succeed(f"umask 077; printf %s {shlex.quote(key)} > /root/authority.pem")
          update = "roost --relay-only --timeout 10m node update attic"
          laptop.succeed(
              f"{update} ${update} --authority-key /root/authority.pem",
              timeout=timedelta(minutes=12),
          )
          runs("0.2.0")
          laptop.succeed(
              "roost --relay-only --timeout 10m node rollback attic", timeout=timedelta(minutes=12)
          )
          runs("${image.config.system.image.version}")
          # The connection of the test driver ended with the first restart.
          appliances["attic"].connected = False
          appliances["attic"].wait_for_unit("roostd.service")

      with subtest("a node that is off is reported, and the others go on"):
          remote("vm", "create", "asleep", "--on", "cellar", "--run-strategy", "halted", *create)
          appliances["cellar"].shutdown()
          retry(lambda _: not is_online("cellar"), timeout=timedelta(minutes=5))
          t.assertTrue(is_online("attic"))
          code, said = laptop.execute("roost --relay-only --timeout 30s vm start asleep 2>&1")
          t.assertNotEqual(0, code)
          t.assertRegex(said, "could not be reached.*cellar")
          vm = remote("vm", "create", "awake", "--somewhere", *create)
          t.assertIn(vm["status"]["node"]["name"], ["attic", "garage"])
          remote("vm", "set", "awake", "--protected", "off")
          remote("vm", "delete", "awake", "--force")
    '';
}
