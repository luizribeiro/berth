# A node in system mode with guests of its own: its privileges, and what VMs live through.
{ pkgs, berth }:
let
  inherit (pkgs) lib;
  keys = import "${pkgs.path}/nixos/tests/ssh-keys.nix" pkgs;

  # A guest that is up within seconds also inside another VM. It answers on ssh, shuts down when
  # its power button is pressed, and then leaves a file on its disk.
  guest =
    let
      inherit (pkgs.stdenv.hostPlatform) efiArch;
      kernel = pkgs.linuxPackages.kernel;
      modules = [
        "af_packet"
        "ext4"
        "button"
        "evdev"
        "virtio_blk"
        "virtio_net"
        "virtio_pci"
      ];
      tools = pkgs.buildEnv {
        name = "guest-tools";
        paths = [
          pkgs.busybox
          pkgs.dropbear
        ];
        pathsToLink = [ "/bin" ];
      };
      init = pkgs.writeScript "init" ''
        #!/bin/sh
        export PATH=/bin
        mkdir -p /proc /sys /dev /state /etc/dropbear /var/log /var/run
        mount -t proc none /proc
        mount -t sysfs none /sys
        mount -t devtmpfs none /dev
        mkdir -p /dev/pts
        mount -t devpts none /dev/pts
        for module in ${toString modules}; do modprobe $module; done
        until mount LABEL=state /state; do sleep 0.1; done
        ip link set lo up
        ip link set eth0 up
        udhcpc -b -i eth0 -s /etc/lease
        dropbear -R -E
        echo 'the guest is up'
        exec acpid -f
      '';
      lease = pkgs.writeScript "lease" ''
        #!/bin/sh
        [ "$1" = bound ] || exit 0
        ip address add "$ip/$mask" dev "$interface"
        ip route add default via "$router"
      '';
      shutDown = pkgs.writeScript "shut-down" ''
        #!/bin/sh
        touch /state/shut-down
        umount /state
        poweroff -f
      '';
      initrd = pkgs.makeInitrdNG {
        symlinks = { };
        contents = [
          {
            source = init;
            target = "/init";
          }
          {
            source = "${tools}/bin";
            target = "/bin";
          }
          {
            source = lease;
            target = "/etc/lease";
          }
          {
            source = shutDown;
            target = "/etc/acpi/PWRF/00000080";
          }
          {
            source = "${
              pkgs.makeModulesClosure {
                kernel = kernel.modules;
                firmware = pkgs.emptyDirectory;
                rootModules = modules;
              }
            }/lib/modules";
            target = "/lib/modules";
          }
          {
            source = pkgs.writeText "passwd" "guest:x:0:0::/root:/bin/sh\n";
            target = "/etc/passwd";
          }
          {
            source = pkgs.writeText "authorized_keys" keys.snakeOilEd25519PublicKey;
            target = "/root/.ssh/authorized_keys";
          }
        ];
      };
      partitions = {
        "10-esp" = ''
          Type=esp
          Format=vfat
          SizeMinBytes=48M
          CopyFiles=/build/uki.efi:/EFI/BOOT/BOOT${lib.toUpper efiArch}.EFI
        '';
        "20-state" = ''
          Type=linux-generic
          Format=ext4
          Label=state
          SizeMinBytes=32M
        '';
      };
    in
    pkgs.runCommand "tiny-guest.qcow2"
      {
        nativeBuildInputs = [
          pkgs.dosfstools
          pkgs.e2fsprogs
          pkgs.fakeroot
          pkgs.mtools
          pkgs.qemu-utils
          pkgs.systemd
          pkgs.systemdUkify
        ];
      }
      ''
        ukify build --output /build/uki.efi --os-release ID=guest --cmdline 'console=ttyS0 quiet panic=1' \
          --linux ${kernel}/${kernel.target} --initrd ${initrd}/initrd \
          --stub ${pkgs.systemd}/lib/systemd/boot/efi/linux${efiArch}.efi.stub
        mkdir definitions
        ${lib.concatStrings (
          lib.mapAttrsToList (name: text: ''
            printf '[Partition]\n%s' ${lib.escapeShellArg text} > definitions/${name}.conf
          '') partitions
        )}
        fakeroot systemd-repart --offline=yes --empty=create --size=auto --definitions=definitions \
          --dry-run=no disk.raw
        qemu-img convert -O qcow2 disk.raw $out
      '';

  # Stands for the next release: the same programs under other paths.
  nextNode = pkgs.runCommand "berth-node-next" { nativeBuildInputs = [ pkgs.makeBinaryWrapper ]; } ''
    cp --recursive ${berth.packages.berth-node} $out
    chmod --recursive u+w $out
    rm $out/bin/berthd
    makeWrapper $out/bin/.berthd-wrapped $out/bin/berthd
  '';
  nextPrograms = pkgs.runCommand "berth-programs-next" { } ''
    cp --recursive ${berth.packages.berth-qemu-tcg} $out
  '';

  # GitHub's machines are VMs themselves. A VM in a VM in one of those takes many minutes to boot
  # with KVM, and seconds without. VMs with two CPUs get KVM all the same, and the QEMU that is
  # shipped. The other one differs only in that it can do without KVM.
  bundleOf =
    emulator:
    let
      qemu = pkgs.writeShellScript "qemu" ''
        given=("$@")
        for arg in "''${given[@]}"; do
          shift
          case $arg in
            cpus=2,*) exec ${lib.getExe berth.packages.berth-qemu} "''${given[@]}" ;;
            host | host,*) arg=max''${arg#host} ;;
            kvm,device=*) arg=tcg,tb-size=64 ;;
          esac
          set -- "$@" "$arg"
        done
        exec ${emulator}/bin/${berth.packages.berth-qemu-tcg.meta.mainProgram} "$@"
      '';
    in
    pkgs.runCommand "bundle.toml" { } ''
      sed 's|^qemu = .*|qemu = "${qemu}"|' ${berth.packages.berth-bundle} > $out
    '';
  bundle = bundleOf berth.packages.berth-qemu-tcg;
in
{
  name = "berth-system-mode";
  globalTimeout = 7200;

  nodes.host = {
    imports = [ berth.nixosModules.berth ];

    services.berth = {
      enable = true;
      # The ones for people to install take much longer to build.
      package = berth.packages.berth-node;
      clientPackage = berth.packages.berth;
      inherit bundle;
      node = {
        name = "attic";
        localAdmins = [ 1000 ];
        storageRoots = [ "/srv/disks" ];
      };
    };
    specialisation.next.configuration.services.berth = {
      package = lib.mkForce nextNode;
      bundle = lib.mkForce (bundleOf nextPrograms);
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
        "berthd.service": 1.5,
        "berth-privd-core.service": 1.5,
        "berth-privd-storage.service": 1.7,
        "berth-autostart.service": 1.3,
        "berth-kvm.service": 2.0,
        "berth-relay.service": 1.5,
        "berth-vm@{}.service": 2.0,
        "berth-vmm-proxy@{}.service": 2.0,
        "berth-net@{}.service": 3.5,
    }


    def as_user(user, command):
        return f"runuser -u {user} -- {command}"


    def berth(*args, user="alice"):
        return as_user(user, shlex.join(["berth", *args]))


    def show(name):
        return json.loads(host.succeed(berth("--output", "json", "vm", "show", name)))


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
            "stop": {"gracefulTimeoutSeconds": 180},
            "runStrategy": strategy,
        }
        return spec | ({} if order is None else {"autostart": {"enabled": True, "order": order}})


    class Vm:
        def __init__(self, name, port, **options):
            self.name, self.port = name, port
            file = f"/tmp/{name}.json"
            host.succeed(f"echo {shlex.quote(json.dumps(spec(port, **options)))} > {file}")
            host.succeed(berth("vm", "create", name, "--file", file), timeout=300)
            self.id = show(name)["metadata"]["id"]
            self.uid = int(host.succeed(f"cat /var/lib/berth/vm/{self.id}/uid"))
            self.unit = f"berth-vm@{self.id}.service"
            self.units = [self.unit] + [
                f"berth-{kind}@{self.id}.service" for kind in ["vmm-proxy", "net"]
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
    host.wait_for_unit("berthd.service")
    host.wait_for_unit("multi-user.target")

    with subtest("berthd finds nothing wrong with its programs"):
        host.fail("journalctl -u berthd.service | grep -i 'passt'")

    with subtest("a listed user runs a VM"):
        host.succeed(berth("image", "import", "guest", "/etc/guest.qcow2"), timeout=300)
        one = Vm("one", 2201, order=2)
        first = one.run()
        # A console goes on for as long as its VM, so this always ends with the time limit.
        console = as_user("alice", "timeout 10 berth vm console --replay 65536 one")
        seen = f"({console} < /dev/null || test $? = 124) | grep 'the guest is up'"
        host.wait_until_succeeds(seen, timeout=300)

    with subtest("a VMM may use KVM"):
        real = Vm("real", 2206, cpus=2, strategy="manual")
        # Without a limit it brings the host to a standstill on GitHub.
        host.succeed(f"systemctl set-property --runtime {real.unit} CPUQuota=20%")
        host.succeed(berth("vm", "start", "real"), timeout=300)
        opened = host.succeed(f"ls -l /proc/{prop(real.unit, 'MainPID')}/fd")
        assert "anon_inode:kvm-vcpu:1" in opened, opened
        host.succeed(berth("vm", "set", "real", "--protected", "off"), timeout=300)
        host.succeed(berth("vm", "delete", "real", "--force"), timeout=300)

    with subtest("everybody else gets nothing"):
        host.fail(berth("vm", "list", user="mallory"))
        host.fail(berth("vm", "stop", "one", user="mallory"))
        for user in ["alice", "mallory"]:
            for half in ["core", "storage"]:
                socket = f"/run/berth/privd-{half}.sock"
                host.fail(as_user(user, connect(socket)))
                host.succeed(as_user("berth", connect(socket)))
                # Nor can berthd put a socket of its own there.
                host.fail(as_user("berth", f"rm -f {socket}"))
            host.fail(as_user(user, "ls /var/lib/berth"))
        # Also not a user who got hold of a descriptor, or root by mistake.
        host.succeed(connect("/run/berth/privd-core.sock"))
        host.wait_until_succeeds("journalctl -u berth-privd-core.service | grep 'uid=0:'")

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
        for program in ["qemu-system", "vhost-device", "berth-vmm-proxy", "passt"]:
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

    with subtest("VMs are closed to each other and to berthd"):
        assert one.uid != two.uid
        two.boot_id()
        private = host.succeed(f"find /run/berth/vm/{two.id} -name '*.sock'").split()
        qmp = [path for path in private if path.endswith("/qmp.sock")]
        assert qmp and len(private) > 2, private
        volumes = "/var/lib/berth/pools/default/volumes"
        disks = host.succeed(f"find {volumes} -type f -uid {two.uid}").split()
        assert len(disks) >= 2, disks
        host.succeed(as_uid(one.uid, "cat /etc/os-release"))
        for disk in disks:
            host.fail(as_uid(one.uid, f"cat {disk}"))
            # Not even past the directories that keep it out.
            host.succeed(read_opened(two.uid, disk))
            host.fail(read_opened(one.uid, disk))
        host.succeed(as_uid(one.uid, "ls /var/lib"))
        host.fail(as_uid(one.uid, "ls /var/lib/berth"))
        for socket in private:
            host.succeed(as_uid(two.uid, f"test -w {socket}"))
            host.fail(as_uid(one.uid, f"test -w {socket}"))
            host.fail(as_uid(one.uid, connect(socket)))
        host.fail(as_user("berth", connect(qmp[0])))
        # The same from where the VMM lives.
        # By full path, because the usual one is hidden there.
        inside = f"nsenter --target {prop(one.unit, 'MainPID')} --mount ${pkgs.coreutils}/bin/"
        seen = host.succeed(f"{inside}ls /run/berth/vm /var/lib/berth/vm")
        assert one.id in seen and two.id not in seen, seen
        host.fail(f"{inside}touch /dev/shm/seen")
        nix_daemon = "test -e /nix/var/nix/daemon-socket/socket"
        host.succeed(nix_daemon)
        host.fail(f"{inside}{nix_daemon}")
        assert host.succeed(f"{inside}ls --almost-all /var/lib/berth/daemon") == ""

    with subtest("a pool stays where only root can move it"):
        pool = "/srv/disks/fast/vms"
        host.succeed(berth("storage", "set", "fast", "--path", pool))
        host.succeed(berth("volume", "set", "scratch", "--size", "1G", "--storage", "fast"))
        assert host.succeed(f"find {pool}/volumes -type f -size 1G").strip()
        host.succeed("mkdir --mode=0777 /srv/disks/open")
        host.fail(berth("storage", "set", "open", "--path", "/srv/disks/open/vms"))
        host.succeed("chmod 0755 /srv/disks/open")
        host.succeed(berth("storage", "set", "open", "--path", "/srv/disks/open/vms"))

    with subtest("VMs outlive every process of berth"):
        before = one.run()
        assert before == first
        host.succeed("systemctl restart berthd.service")
        assert one.run() == before
        units = ["berthd", "berth-privd-core", "berth-privd-storage", f"berth-vmm-proxy@{one.id}"]
        for unit in units:
            host.succeed(f"systemctl start {unit}.service")
            host.succeed(f"systemctl kill --signal=KILL {unit}.service")
        host.wait_for_unit("berthd.service")
        host.wait_until_succeeds(berth("vm", "list"))
        assert one.run() == before
        assert show("one")["status"]["phase"] == "running"

    with subtest("a VM stops and starts while berthd is down"):
        host.succeed("systemctl stop berthd.service")
        before = two.run()
        host.succeed(f"systemctl stop {two.unit}", timeout=300)
        assert prop(two.unit, "Result") == "success"
        host.succeed(f"systemctl start {two.unit}")
        after = two.run()
        assert before[0] != after[0] and before[1] != after[1]
        host.succeed("systemctl start berthd.service")
        host.wait_until_succeeds(berth("vm", "list"))
        assert show("two")["status"]["phase"] == "running"
        assert two.run() == after

    with subtest("a long image copy holds up no VM"):
        host.succeed(berth("vm", "stop", "two"), timeout=300)
        host.succeed("head --bytes=256M /dev/urandom > /tmp/other.raw")
        slow = "systemctl set-property --runtime berth-privd-storage.service"
        host.succeed(f"{slow} CPUQuota=1%")
        copy = berth("--timeout", "30m", "image", "import", "other", "/tmp/other.raw")
        host.succeed(f"systemd-run --unit=copy --property=Type=exec --setenv=PATH=$PATH {copy}")
        admitted = "journalctl -u berth-privd-storage.service | grep -c 'admit-image'"
        host.wait_until_succeeds(f"test $({admitted}) -ge 2", timeout=600)
        host.succeed(berth("vm", "start", "two"), timeout=120)
        host.succeed("systemctl is-active copy.service")
        host.succeed(f"{slow} CPUQuota=")
        host.wait_until_succeeds("! systemctl is-active copy.service", timeout=900)
        assert prop("copy.service", "Result") == "success"
        two.boot_id()

    with subtest("a disk that points at a file of root is refused"):
        three = Vm("three", 2203)
        three.boot_id()
        host.succeed(berth("vm", "stop", "three", "--force"), timeout=300)
        disk = f"find {volumes} -type f -uid {three.uid} -exec sh -c 'head -c 3 {{}} | grep -q QFI' \\; -print"
        disk = host.succeed(disk).strip()
        # A VMM may write whatever it likes into its own disk.
        create = "qemu-img create -f qcow2 -o data_file=/root/secret,data_file_raw=on"
        host.succeed(f"{create} /tmp/evil.qcow2 1M", f"echo {shlex.quote(SECRET)} > /root/secret")
        host.succeed(f"cat /tmp/evil.qcow2 > {disk}")
        asked = time.monotonic()
        host.fail(berth("vm", "start", "three"), timeout=300)
        # Long before anybody would give up on a VMM that is only slow.
        assert time.monotonic() - asked < 40
        host.fail(f"systemctl is-active {three.unit}")
        host.succeed(f"journalctl -u {three.unit} | grep 'refused to start'")
        assert host.succeed("cat /root/secret").strip() == SECRET

    with subtest("a deleted VM leaves nothing"):
        host.succeed(berth("vm", "set", "three", "--protected", "off"), timeout=300)
        host.succeed(berth("vm", "delete", "three"), timeout=300)
        host.fail(f"test -e /var/lib/berth/vm/{three.id}")
        host.fail(f"test -e /run/berth/vm/{three.id}")
        assert host.succeed(f"find /var/lib/berth -uid {three.uid}") == ""
        assert host.succeed(f"systemctl list-units --all --plain --no-legend '*{three.id}*'") == ""

    with subtest("VMs shut down and come back with their host, in order"):
        four = Vm("four", 2204, order=0)
        host.succeed(berth("vm", "stop", "four", "--force"), timeout=300)
        for vm in [one, two]:
            host.succeed(vm.ssh("rm -f /state/shut-down && sync"))
        before = {vm.name: vm.boot_id() for vm in [one, two]}
        host.shutdown()
        host.start()
        host.wait_for_unit("berth-autostart.service")
        for vm in [one, two]:
            assert vm.boot_id() != before[vm.name]
            host.succeed(vm.ssh("test -e /state/shut-down"))
        started = [int(prop(vm.unit, "ActiveEnterTimestampMonotonic")) for vm in [two, one]]
        assert started == sorted(started), started
        # Somebody stopped it, so it stays down although it is the first in order.
        assert prop(four.unit, "ActiveState") == "inactive"

    with subtest("an upgrade leaves VMs and their programs alone"):
        before, old = one.run(), one.program()
        old_daemon = prop("berthd.service", "ExecStart")
        switch = "/run/current-system/specialisation/next/bin/switch-to-configuration test"
        host.succeed(switch, timeout=300)
        host.wait_for_unit("berthd.service")
        assert "berth-node-next" in prop("berthd.service", "ExecStart") != old_daemon
        assert one.run() == before
        # The old programs stay in the store for as long as a VM needs them.
        roots = host.succeed("readlink --canonicalize /nix/var/nix/gcroots/berth/*").split()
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
