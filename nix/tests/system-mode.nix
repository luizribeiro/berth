# A node in system mode with guests of its own: its privileges, and what VMs live through.
#
# shows node.system-mode lifecycle.readopt vm.autostart on tcg-x86_64
# refuses vm.start on tcg-x86_64
{ pkgs, roost }:
let
  inherit (pkgs) lib;
  keys = import "${pkgs.path}/nixos/tests/ssh-keys.nix" pkgs;

  guest = import ./lib/guest.nix { inherit pkgs; };

  # Stands for the next release: the same programs under other paths.
  nextNode = pkgs.runCommand "roost-node-next" { nativeBuildInputs = [ pkgs.makeBinaryWrapper ]; } ''
    cp --recursive ${roost.testPackages.roost-node} $out
    chmod --recursive u+w $out
    rm $out/bin/roostd
    makeWrapper $out/bin/.roostd-wrapped $out/bin/roostd
  '';
  nextPrograms = pkgs.runCommand "roost-programs-next" { } ''
    cp --recursive ${roost.testPackages.roost-qemu-tcg} $out
  '';

  bundle = import ./lib/bundle.nix { inherit pkgs roost; };
in
{
  name = "roost-system-mode";
  globalTimeout = 7200;

  nodes.host = {
    imports = [
      roost.nixosModules.roost
      (import ./lib/programs.nix { inherit pkgs roost; })
    ];

    services.roost = {
      enable = true;
      node = {
        name = "attic";
        localAdmins = [ 1000 ];
        storageRoots = [ "/srv/disks" ];
      };
    };
    specialisation.next.configuration.services.roost = {
      package = lib.mkForce nextNode;
      bundle = lib.mkForce (
        import ./lib/bundle.nix {
          inherit pkgs roost;
          emulator = nextPrograms;
        }
      );
    };

    users.users = {
      alice = {
        isNormalUser = true;
        uid = 1000;
      };
      mallory = {
        isNormalUser = true;
        uid = 1001;
      };
    };
    environment = {
      etc = {
        "guest.qcow2".source = guest;
        "guest-key" = {
          source = keys.snakeOilEd25519PrivateKey;
          mode = "0400";
        };
      };
      systemPackages = [
        pkgs.qemu-utils
        pkgs.socat
      ];
    };
    systemd.tmpfiles.rules = [ "d /srv/disks 0755 root root -" ];
    # The hosts of these tests panic otherwise, and here memory runs out on purpose.
    boot.kernel.sysctl."vm.panic_on_oom" = 0;

    virtualisation = {
      cores = 4;
      memorySize = 4096;
      diskSize = 16384;
      qemu.options = [ "-cpu host" ];
    };
  };

  testScript = ''
    import json
    import re
    import shlex
    import time

    SECRET = "root's own"
    # systemd-analyze security. Lower is better, so raise one only with a reason.
    EXPOSURE = {
        "roostd.service": 1.5,
        "roost-privd-core.service": 1.5,
        "roost-privd-storage.service": 1.7,
        "roost-autostart.service": 1.3,
        "roost-shutdown.service": 1.3,
        "roost-kvm.service": 2.0,
        "roost-relay.service": 1.5,
        "roost-vm@{}.service": 2.0,
        "roost-vmm-proxy@{}.service": 2.0,
        "roost-net@{}.service": 3.5,
    }


    def as_user(user, command):
        return f"runuser -u {user} -- {command}"


    def roost(*args, user="alice"):
        return as_user(user, shlex.join(["roost", *args]))


    def show(name):
        return json.loads(host.succeed(roost("--output", "json", "vm", "show", name)))


    def spec(port, order=None, cpus=1, strategy="always"):
        spec = {
            "cpu": {"vcpus": cpus},
            "memory": {"mib": 256},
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
            "persistent": True,
            "stop": {"gracefulTimeoutSeconds": 180},
            "runStrategy": strategy,
        }
        return spec | ({} if order is None else {"autostart": {"enabled": True, "order": order}})


    class Vm:
        def __init__(self, name, port, **options):
            self.name, self.port = name, port
            file = f"/tmp/{name}.json"
            host.succeed(f"echo {shlex.quote(json.dumps(spec(port, **options)))} > {file}")
            host.succeed(roost("vm", "create", name, "--file", file), timeout=300)
            self.id = show(name)["metadata"]["id"]
            self.uid = int(host.succeed(f"cat /var/lib/roost/vm/{self.id}/uid"))
            self.unit = f"roost-vm@{self.id}.service"
            self.units = [self.unit] + [
                f"roost-{kind}@{self.id}.service" for kind in ["vmm-proxy", "net"]
            ]

        def ssh(self, command):
            # The configuration of the system is in the store, and ssh refuses it where one user owns that.
            # Without -n it would read from the shell that the test driver uses.
            options = "-n -F none -i /etc/guest-key -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5"
            return f"ssh {options} -p {self.port} guest@127.0.0.1 {shlex.quote(command)}"

        def boot_id(self):
            read = self.ssh("cat /proc/sys/kernel/random/boot_id")
            return host.wait_until_succeeds(read, timeout=600).strip()

        def invocation(self):
            return prop(self.unit, "InvocationID")

        def program(self):
            return host.succeed(f"readlink /proc/{prop(self.unit, 'MainPID')}/exe").strip()

        def run(self):
            """What stays the same as long as neither the VMM nor the guest restarts."""
            return self.invocation(), self.boot_id()


    def prop(unit, name):
        return host.succeed(f"systemctl show --property={name} --value {unit}").strip()


    def pids(unit):
        cgroup = prop(unit, "ControlGroup")
        return host.succeed(f"cat /sys/fs/cgroup{cgroup}/cgroup.procs").split()


    def connect(socket):
        return f"socat -u /dev/null UNIX-CONNECT:{socket}"


    def as_uid(uid, command):
        account = f"setpriv --reuid={uid} --regid={uid} --clear-groups --no-new-privs"
        return f"{account} sh -c {shlex.quote(command)}"


    def read_opened(uid, path):
        """Reads a file as if somebody had handed over a descriptor that is good for nothing."""
        script = f"import os; fd = os.open('{path}', os.O_PATH); os.setgroups([]); os.setgid({uid}); os.setuid({uid}); open(f'/proc/self/fd/{{fd}}', 'rb').read(1)"
        return f"${pkgs.python3Minimal}/bin/python3 -c {shlex.quote(script)}"


    host.start()
    host.wait_for_unit("roostd.service")
    host.wait_for_unit("multi-user.target")

    with subtest("roostd finds nothing wrong with its programs"):
        host.fail("journalctl -u roostd.service | grep -i 'passt'")

    with subtest("a listed user runs a VM"):
        host.succeed(roost("image", "import", "guest", "/etc/guest.qcow2"), timeout=300)
        one = Vm("one", 2201, order=2)
        first = one.run()
        # A console goes on for as long as its VM, so this always ends with the time limit.
        console = as_user("alice", "timeout 10 roost vm console --replay 65536 one")
        seen = f"({console} < /dev/null || test $? = 124) | grep 'the guest is up'"
        host.wait_until_succeeds(seen, timeout=300)

    with subtest("a VMM may use KVM"):
        real = Vm("real", 2206, cpus=2, strategy="manual")
        # Without a limit it brings the host to a standstill on GitHub.
        host.succeed(f"systemctl set-property --runtime {real.unit} CPUQuota=20%")
        # The other VMs here have an exception from this, and this one runs what is shipped.
        own = f"/run/systemd/system/{real.unit}.d"
        strict = r"[Service]\nMemoryDenyWriteExecute=yes\n"
        host.succeed(f"mkdir --parents {own} && printf '{strict}' > {own}/strict.conf")
        host.succeed("systemctl daemon-reload")
        assert prop(real.unit, "MemoryDenyWriteExecute") == "yes"
        host.succeed(roost("vm", "start", "real"), timeout=300)
        opened = host.succeed(f"ls -l /proc/{prop(real.unit, 'MainPID')}/fd")
        assert "anon_inode:kvm-vcpu:1" in opened, opened
        host.succeed(roost("vm", "set", "real", "--protected", "off"), timeout=300)
        host.succeed(roost("vm", "delete", "real", "--force"), timeout=300)

    with subtest("everybody else gets nothing"):
        host.fail(roost("vm", "list", user="mallory"))
        host.fail(roost("vm", "stop", "one", user="mallory"))
        for user in ["alice", "mallory"]:
            for half in ["core", "storage"]:
                socket = f"/run/roost/privd-{half}.sock"
                host.fail(as_user(user, connect(socket)))
                host.succeed(as_user("roost", connect(socket)))
                # Nor can roostd put a socket of its own there.
                host.fail(as_user("roost", f"rm -f {socket}"))
            host.fail(as_user(user, "ls /var/lib/roost"))
        # Also not a user who got hold of a descriptor, or root by mistake.
        host.succeed(connect("/run/roost/privd-core.sock"))
        host.wait_until_succeeds("journalctl -u roost-privd-core.service | grep 'uid=0:'")

    with subtest("no process of a VM has a privilege"):
        names = []
        for unit in one.units:
            found = pids(unit)
            assert found, f"{unit} has no process"
            for pid in found:
                status = host.succeed(f"cat /proc/{pid}/status")
                fields = dict(re.findall(r"^(\w+):[ \t]*(.*)$", status, re.MULTILINE))
                names.append(fields["Name"])
                assert set(fields["Uid"].split()) == {str(one.uid)}, status
                assert set(fields["Gid"].split()) == {str(one.uid)}, status
                assert fields.get("Groups", "").strip() == "", status
                for kind in ["CapEff", "CapPrm", "CapInh", "CapAmb"]:
                    assert int(fields[kind], 16) == 0, status
                assert fields["NoNewPrivs"] == "1", status
                assert fields["Seccomp"] == "2", status
        for program in ["qemu-system", "vhost-device", "roost-vmm-proxy", "passt"]:
            assert any(program in name for name in names), f"no {program} in {names}"

    with subtest("units are as closed as they were"):
        for unit, allowed in EXPOSURE.items():
            unit = unit.format(one.id)
            report = host.succeed(f"systemd-analyze security --no-pager {unit}")
            found = re.search(r"level for .*: ([0-9.]+)", report)
            assert found
            print(f"{unit}: {found[1]}")
            assert float(found[1]) <= allowed, report

    two = Vm("two", 2202, order=1)

    with subtest("VMs are closed to each other and to roostd"):
        assert one.uid != two.uid
        two.boot_id()
        private = host.succeed(f"find /run/roost/vm/{two.id} -name '*.sock'").split()
        qmp = [path for path in private if path.endswith("/qmp.sock")]
        assert qmp and len(private) > 2, private
        volumes = "/var/lib/roost/pools/default/volumes"
        disks = host.succeed(f"find {volumes} -type f -uid {two.uid}").split()
        assert len(disks) >= 2, disks
        host.succeed(as_uid(one.uid, "cat /etc/os-release"))
        for disk in disks:
            host.fail(as_uid(one.uid, f"cat {disk}"))
            # Not even past the directories that keep it out.
            host.succeed(read_opened(two.uid, disk))
            host.fail(read_opened(one.uid, disk))
        host.succeed(as_uid(one.uid, "ls /var/lib"))
        host.fail(as_uid(one.uid, "ls /var/lib/roost"))
        for socket in private:
            host.succeed(as_uid(two.uid, f"test -w {socket}"))
            host.fail(as_uid(one.uid, f"test -w {socket}"))
            host.fail(as_uid(one.uid, connect(socket)))
        host.fail(as_user("roost", connect(qmp[0])))
        # The same from where the VMM lives.
        # By full path, because the usual one is hidden there.
        inside = f"nsenter --target {prop(one.unit, 'MainPID')} --mount ${pkgs.coreutils}/bin/"
        seen = host.succeed(f"{inside}ls /run/roost/vm /var/lib/roost/vm")
        assert one.id in seen and two.id not in seen, seen
        host.fail(f"{inside}touch /dev/shm/seen")
        nix_daemon = "test -e /nix/var/nix/daemon-socket/socket"
        host.succeed(nix_daemon)
        host.fail(f"{inside}{nix_daemon}")
        assert host.succeed(f"{inside}ls --almost-all /var/lib/roost/daemon") == ""

    with subtest("a pool stays where only root can move it"):
        pool = "/srv/disks/fast/vms"
        host.succeed(roost("storage", "set", "fast", "--path", pool))
        host.succeed(roost("volume", "set", "scratch", "--size", "1G", "--storage", "fast"))
        assert host.succeed(f"find {pool}/volumes -type f -size 1G").strip()
        host.succeed("mkdir --mode=0777 /srv/disks/open")
        host.fail(roost("storage", "set", "open", "--path", "/srv/disks/open/vms"))
        host.succeed("chmod 0755 /srv/disks/open")
        host.succeed(roost("storage", "set", "open", "--path", "/srv/disks/open/vms"))

    with subtest("VMs outlive every process of roost"):
        before = one.run()
        assert before == first
        host.succeed("systemctl restart roostd.service")
        assert one.run() == before
        units = ["roostd", "roost-privd-core", "roost-privd-storage", f"roost-vmm-proxy@{one.id}"]
        for unit in units:
            host.succeed(f"systemctl start {unit}.service")
            host.succeed(f"systemctl kill --signal=KILL {unit}.service")
        host.wait_for_unit("roostd.service")
        host.wait_until_succeeds(roost("vm", "list"))
        assert one.run() == before
        assert show("one")["status"]["phase"] == "running"

    with subtest("a VM stops and starts while roostd is down"):
        host.succeed("systemctl stop roostd.service")
        before = two.run()
        host.succeed(f"systemctl stop {two.unit}", timeout=300)
        assert prop(two.unit, "Result") == "success"
        host.succeed(f"systemctl start {two.unit}")
        after = two.run()
        assert before[0] != after[0] and before[1] != after[1]
        host.succeed("systemctl start roostd.service")
        host.wait_until_succeeds(roost("vm", "list"))
        assert show("two")["status"]["phase"] == "running"
        assert two.run() == after

    with subtest("a long image copy holds up no VM"):
        host.succeed(roost("vm", "stop", "two"), timeout=300)
        host.succeed("head --bytes=256M /dev/urandom > /tmp/other.raw")
        slow = "systemctl set-property --runtime roost-privd-storage.service"
        host.succeed(f"{slow} CPUQuota=1%")
        copy = roost("--timeout", "30m", "image", "import", "other", "/tmp/other.raw")
        host.succeed(f"systemd-run --unit=copy --property=Type=exec --setenv=PATH=$PATH {copy}")
        admitted = "journalctl -u roost-privd-storage.service | grep -c 'admit-image'"
        host.wait_until_succeeds(f"test $({admitted}) -ge 2", timeout=600)
        host.succeed(roost("vm", "start", "two"), timeout=120)
        host.succeed("systemctl is-active copy.service")
        host.succeed(f"{slow} CPUQuota=")
        host.wait_until_succeeds("! systemctl is-active copy.service", timeout=900)
        assert prop("copy.service", "Result") == "success"
        two.boot_id()

    with subtest("a disk that points at a file of root is refused"):
        three = Vm("three", 2203)
        three.boot_id()
        host.succeed(roost("vm", "stop", "three", "--force"), timeout=300)
        disk = f"find {volumes} -type f -uid {three.uid} -exec sh -c 'head -c 3 {{}} | grep -q QFI' \\; -print"
        disk = host.succeed(disk).strip()
        # A VMM may write whatever it likes into its own disk.
        create = "qemu-img create -f qcow2 -o data_file=/root/secret,data_file_raw=on"
        host.succeed(f"{create} /tmp/evil.qcow2 1M", f"echo {shlex.quote(SECRET)} > /root/secret")
        host.succeed(f"cat /tmp/evil.qcow2 > {disk}")
        asked = time.monotonic()
        host.fail(roost("vm", "start", "three"), timeout=300)
        # Long before anybody would give up on a VMM that is only slow.
        assert time.monotonic() - asked < 40
        host.fail(f"systemctl is-active {three.unit}")
        host.succeed(f"journalctl -u {three.unit} | grep 'refused to start'")
        assert host.succeed("cat /root/secret").strip() == SECRET

    with subtest("a deleted VM leaves nothing"):
        # It cannot start, so roost tries that again and again, and locks the VM each time.
        settle = roost("vm", "set", "three", "--protected", "off", "--run-strategy", "manual")
        host.wait_until_succeeds(settle, timeout=300)
        host.succeed(roost("vm", "delete", "three"), timeout=300)
        host.fail(f"test -e /var/lib/roost/vm/{three.id}")
        host.fail(f"test -e /run/roost/vm/{three.id}")
        assert host.succeed(f"find /var/lib/roost -uid {three.uid}") == ""
        assert host.succeed(f"systemctl list-units --all --plain --no-legend '*{three.id}*'") == ""

    with subtest("VMs shut down and come back with their host, in order"):
        four = Vm("four", 2204, order=0)
        host.succeed(roost("vm", "stop", "four", "--force"), timeout=300)
        for vm in [one, two]:
            host.succeed(vm.ssh("rm -f /state/shut-down && sync"))
        before = {vm.name: vm.boot_id() for vm in [one, two]}
        host.shutdown()
        host.start()
        host.wait_for_unit("roost-autostart.service")
        for vm in [one, two]:
            assert vm.boot_id() != before[vm.name]
            host.succeed(vm.ssh("test -e /state/shut-down"))
        started = [int(prop(vm.unit, "ActiveEnterTimestampMonotonic")) for vm in [two, one]]
        assert started == sorted(started), started
        # Somebody stopped it, so it stays down although it is the first in order.
        assert prop(four.unit, "ActiveState") == "inactive"

    with subtest("a weight counts for a VM that runs"):
        before = one.run()
        host.succeed(roost("vm", "set", "one", "--cpu-weight", "200"), timeout=300)
        assert [prop(unit, "CPUWeight") for unit in one.units] == ["200"] * 3
        kinds = [condition["kind"] for condition in show("one")["status"]["conditions"]]
        assert "cpuWeight" not in kinds, kinds
        assert one.run() == before

    with subtest("VMs that use up their memory leave the host alone"):
        # The first can have all that there is for both.
        most = 1024
        for vm, memory in [(one, most), (two, 768)]:
            host.succeed(roost("vm", "set", vm.name, "--memory", f"{memory}M"), timeout=300)
            host.succeed(roost("vm", "restart", vm.name), timeout=300)
            vm.boot_id()
        [node] = json.loads(host.succeed(roost("--output", "json", "node", "list")))["items"]
        name, all_memory = node["metadata"]["name"], node["status"]["machine"]["memory"]
        settings = ["node", "settings", name, "--memory-overcommit"]
        host.succeed(roost(*settings, "2", "--host-reserve", f"{all_memory - most}M"))
        limit, alone = "systemctl show --property=MemoryMax --value roost-vms.slice", prop(one.unit, "MemoryMax")
        assert int(alone) > most << 20
        host.wait_until_succeeds(f"test $({limit}) = {alone}")
        daemon = prop("roostd.service", "InvocationID")

        def use(vm, memory):
            return vm.ssh(f"dd if=/dev/zero of=/dev/null bs={memory}M count=1")

        # Alone it can use all of that. Its VMM needs some memory as well.
        host.succeed(roost("vm", "stop", "two"), timeout=300)
        before = one.run()
        host.succeed(use(one, 800), timeout=300)
        assert one.run() == before
        host.succeed(roost("vm", "start", "two"), timeout=300)
        two.boot_id()
        # Nobody can wait for the guest: at the limit it stands still, or the kernel ends one of them.
        host.execute(f"timeout 30 {use(two, 550)}")
        group = f"/sys/fs/cgroup{prop('roost-vms.slice', 'ControlGroup')}"
        host.wait_until_succeeds(f"grep '^max [1-9]' {group}/memory.events", timeout=300)
        # As the README says. The other guest goes on although the limit is still there.
        host.wait_until_succeeds(roost("vm", "stop", "one", "--force"), timeout=300)
        two.boot_id()
        assert prop("roost-vms.slice", "MemoryMax") == alone
        _, killed = host.execute("journalctl --dmesg --output=cat --grep='oom-kill:'")
        for line in killed.splitlines():
            assert "/roost-vm@" in line.split("task_memcg=")[1], line
        assert prop("roostd.service", "InvocationID") == daemon
        host.succeed(roost(*settings, "none", "--host-reserve", "none"))
        host.wait_until_succeeds(f"test $({limit}) = infinity")
        host.succeed(roost("vm", "start", "one"), timeout=300)
        one.boot_id()

    with subtest("an upgrade leaves VMs and their programs alone"):
        before, old = one.run(), one.program()
        old_daemon = prop("roostd.service", "ExecStart")
        sockets = ["roost-privd-core.socket", "roost-privd-storage.socket"]
        listening = [prop(socket, "InvocationID") for socket in sockets]
        switch = "/run/current-system/specialisation/next/bin/switch-to-configuration test"
        host.succeed(switch, timeout=300)
        host.wait_for_unit("roostd.service")
        assert "roost-node-next" in prop("roostd.service", "ExecStart") != old_daemon
        assert listening == [prop(socket, "InvocationID") for socket in sockets]
        assert all(prop(socket, "ActiveState") == "active" for socket in sockets)
        assert one.run() == before
        # The old programs stay in the store for as long as a VM needs them.
        roots = host.succeed("readlink --canonicalize /nix/var/nix/gcroots/roost/*").split()
        assert "${bundle}" in roots, roots
        host.succeed(f"systemctl restart {one.unit}", timeout=300)
        after = one.run()
        assert before[0] != after[0] and before[1] != after[1]
        assert one.program() == old

        five = Vm("five", 2205)
        five.boot_id()
        assert five.program().startswith("${nextPrograms}/"), five.program()
  '';
}
