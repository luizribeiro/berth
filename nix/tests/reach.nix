# How far guests get in system mode: a host behind a router, and VMs that differ in what they may reach.
{ pkgs, berth }:
let
  inherit (pkgs) lib;
  keys = import "${pkgs.path}/nixos/tests/ssh-keys.nix" pkgs;
  wireguard = import "${pkgs.path}/nixos/tests/wireguard/snakeoil-keys.nix";
  port = 4242;

  # Says who answered, on every address of the machine.
  service = name: {
    wantedBy = [ "multi-user.target" ];
    after = [ "network.target" ];
    script = ''
      exec ${lib.getExe pkgs.socat} TCP6-LISTEN:${toString port},ipv6only=0,fork,reuseaddr \
        SYSTEM:'echo ${name}'
    '';
  };
  addresses =
    v4: v6:
    lib.mapAttrs (_: addresses: { addresses = lib.mkForce addresses; }) {
      ipv4 = [
        {
          address = v4;
          prefixLength = 24;
        }
      ];
      ipv6 = [
        {
          address = v6;
          prefixLength = 64;
        }
      ];
    };
in
{
  name = "berth-reach";
  globalTimeout = 3600;

  nodes = {
    router = {
      networking = {
        useDHCP = false;
        firewall.enable = false;
        interfaces.eth1 = addresses "192.168.1.1" "2001:db8:1::1";
        # The other end of a VPN of the host.
        wg-quick.interfaces.vpn = {
          address = [ "10.8.0.1/24" ];
          listenPort = 51820;
          inherit (wireguard.peer0) privateKey;
          peers = [
            {
              inherit (wireguard.peer1) publicKey;
              allowedIPs = [ "10.8.0.2/32" ];
            }
          ];
        };
        # What lies behind it: the internet, and another private network.
        localCommands = ''
          for address in 203.0.113.9/32 2001:db8:ffff::9/128 10.99.0.9/32; do
            ip address replace $address dev lo
          done
        '';
      };
      systemd.services.somebody = service "router";
      environment.systemPackages = [ pkgs.socat ];
      services.dnsmasq = {
        enable = true;
        settings.address = [
          "/internet.test/203.0.113.9"
          "/internet.test/2001:db8:ffff::9"
        ];
      };
    };

    host = {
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
      networking = {
        useDHCP = false;
        interfaces.eth1 = addresses "192.168.1.2" "2001:db8:1::2";
        defaultGateway = {
          address = "192.168.1.1";
          interface = "eth1";
        };
        defaultGateway6 = {
          address = "2001:db8:1::1";
          interface = "eth1";
        };
        nameservers = [ "192.168.1.1" ];
        wg-quick.interfaces.vpn = {
          autostart = false;
          address = [ "10.8.0.2/24" ];
          inherit (wireguard.peer1) privateKey;
          peers = [
            {
              inherit (wireguard.peer0) publicKey;
              endpoint = "192.168.1.1:51820";
              allowedIPs = [ "0.0.0.0/0" ];
            }
          ];
        };
        firewall.allowedTCPPorts = [ 8001 ];
        # A network that only the host reaches, as it has for containers.
        bridges.containers.interfaces = [ ];
        interfaces.containers.ipv4.addresses = [
          {
            address = "172.17.0.1";
            prefixLength = 16;
          }
        ];
      };
      systemd.services.somebody = service "host";
      environment = {
        systemPackages = [ pkgs.socat ];
        etc = {
          "guest.qcow2".source = import ./lib/guest.nix { inherit pkgs; };
          "guest-key" = {
            source = keys.snakeOilEd25519PrivateKey;
            mode = "0400";
          };
        };
      };
      virtualisation = {
        cores = 4;
        memorySize = 4096;
        diskSize = 16384;
        qemu.options = [ "-cpu host" ];
      };
    };
  };

  testScript = ''
    import json
    import shlex

    PORT = ${toString port}
    INTERNET = ["203.0.113.9", "2001:db8:ffff::9"]
    LAN = ["192.168.1.1", "2001:db8:1::1", "10.99.0.9"]
    HOST = ["192.168.1.2", "2001:db8:1::2", "172.17.0.1"]
    # Leads to the resolver of the host, and to nothing else there.
    RESOLVER = ["169.254.1.1"]


    def berth(*args):
        return shlex.join(["berth", *args])


    class Vm:
        def __init__(self, name, port, web, **more):
            self.name, self.port = name, port
            forwards = {
                "ssh": {"hostPort": port, "guestPort": 22},
                "web": {"hostAddress": "0.0.0.0", "hostPort": web, "guestPort": 80},
            }
            spec = {
                "memory": {"mib": 256},
                "cpu": {"vcpus": 1},
                "disks": {"root": {"source": {"image": "guest"}}},
                "nics": {"lan": {"forwards": forwards}},
                "cloudInit": {
                    "user": "guest",
                    "sshAuthorizedKeys": ["${keys.snakeOilEd25519PublicKey}"],
                },
            } | more
            file = f"/tmp/{name}.json"
            host.succeed(f"echo {shlex.quote(json.dumps(spec))} > {file}")
            host.succeed(berth("vm", "create", name, "--file", file), timeout=300)

        def ssh(self, command):
            options = "-n -F none -i /etc/guest-key -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5"
            return f"ssh {options} -p {self.port} guest@127.0.0.1 {shlex.quote(command)}"

        def comes_up(self):
            """Also answers on port 80, and has an address of each family."""
            host.wait_until_succeeds(self.ssh("ip -6 route show default | grep via"), timeout=600)
            serve = f"nc -lk -p 80 -e echo {self.name} > /dev/null 2>&1 &"
            host.succeed(self.ssh(serve))

        def asks(self, address, port=PORT):
            """Who answers the guest there. Nobody has to say no at once."""
            status, said = host.execute(self.ssh(f"timeout 30 nc -w 60 {address} {port} < /dev/null"))
            assert status in [0, 1], f"{self.name} waits in vain for {address}"
            return said.strip()

        def hears(self, answers):
            for addresses, expected in answers:
                for address in addresses:
                    heard = self.asks(address)
                    assert heard == expected, f"{self.name} hears {heard!r} from {address}"

        def reaches(self):
            shown = host.succeed(berth("vm", "show", self.name)).splitlines()
            return next(line for line in shown if line.startswith("reaches"))


    start_all()
    router.wait_for_unit("somebody.service")
    router.wait_for_unit("dnsmasq.service")
    host.wait_for_unit("berthd.service")
    host.wait_for_unit("somebody.service")
    for address in HOST:
        at = f"[{address}]" if ":" in address else address
        assert host.succeed(f"socat -u TCP:{at}:{PORT} -").strip() == "host"
    host.succeed(berth("image", "import", "guest", "/etc/guest.qcow2"), timeout=300)
    stays = Vm("stays", 2201, 8001)
    ends = Vm("ends", 2202, 8002, onExpire="delete", ttlSeconds=7200)
    stays.comes_up()
    ends.comes_up()

    with subtest("a VM that stays reaches the local network, and one that ends the internet only"):
        stays.hears([(INTERNET, "router"), (LAN, "router"), (HOST + RESOLVER, "")])
        ends.hears([(INTERNET, "router"), (LAN + HOST + RESOLVER, "")])
        for vm in [stays, ends]:
            assert vm.asks("internet.test") == "router"

    with subtest("the log says what was refused"):
        journal = host.succeed("journalctl -u 'berth-net@*'")
        for address, why in [
            ("192.168.1.2", "only the host reaches: the VM has reach lan"),
            ("192.168.1.1", "is in the local network of the host: the VM has reach internet"),
        ]:
            assert f"refused {address}, which {why}" in journal, journal

    with subtest("a forwarded port is open to others, and not to a VM of the same host"):
        assert router.succeed("socat -u TCP:192.168.1.2:8001 -").strip() == "stays"
        assert ends.asks("192.168.1.2", 8001) == ""
        assert stays.asks("192.168.1.2", 8002) == ""

    with subtest("what the host does to its network counts at once"):
        # The address becomes one of the host's own, and then one of a network that only it reaches.
        for change, undo in [
            ("ip address add 203.0.113.9/32 dev lo", "ip address del 203.0.113.9/32 dev lo"),
            ("ip route add 203.0.113.0/24 dev containers", "ip route del 203.0.113.0/24"),
        ]:
            host.succeed(change)
            stays.hears([(["203.0.113.9"], "")])
            host.succeed(undo)
            stays.hears([(["203.0.113.9"], "router")])

    with subtest("a VPN that carries everything leads to the internet, and to nothing behind it"):
        host.succeed("systemctl start wg-quick-vpn")
        assert "dev vpn" in host.succeed("ip route get 203.0.113.9")
        behind = ["10.8.0.1", "10.99.0.9"]
        stays.hears([(["203.0.113.9", "192.168.1.1"], "router"), (behind, "")])
        ends.hears([(["203.0.113.9"], "router"), (["192.168.1.1", *behind], "")])
        host.succeed("systemctl stop wg-quick-vpn")
        stays.hears([(["203.0.113.9", "10.99.0.9"], "router")])

    with subtest("names are found after the host got another resolver"):
        router.succeed("ip address add 192.168.1.3/24 dev eth1")
        # Many programs replace the file.
        host.succeed("echo nameserver 192.168.1.3 > /etc/new && mv /etc/new /etc/resolv.conf")
        # This one gets no answer, and its own connection ends.
        host.execute(stays.ssh("nslookup internet.test"), timeout=60)
        host.wait_until_succeeds("journalctl -u 'berth-net@*' | grep 'has other resolvers now'")
        host.wait_until_succeeds(stays.ssh("nc internet.test ${toString port} < /dev/null | grep router"))

    with subtest("a VM reaches its host after its next start, if somebody said so"):
        host.succeed(berth("vm", "set", "stays", "--reach", "all"))
        assert stays.reaches().endswith("once it restarts"), stays.reaches()
        stays.hears([(HOST, "")])
        host.succeed(berth("vm", "restart", "stays"), timeout=300)
        stays.comes_up()
        assert stays.reaches().endswith("and the host itself"), stays.reaches()
        stays.hears([(INTERNET + LAN, "router"), (HOST, "host"), (RESOLVER, "")])
        assert stays.asks("192.168.1.2", 8002) == "ends"
        ends.hears([(LAN + HOST, "")])
  '';
}
