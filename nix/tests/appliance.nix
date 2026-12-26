# The image of the appliance on one machine: what it checks and refuses at boot, and what its first
# start keeps.
{ pkgs, berth }:
let
  inherit (pkgs) lib;
  image = berth.packages.appliance-image-test;
  shipped = berth.packages.appliance-image.variant [
    (import ./lib/programs.nix { inherit pkgs berth; })
  ];
  closure =
    image: "${pkgs.closureInfo { rootPaths = [ image.config.system.build.toplevel ]; }}/store-paths";

  relay = pkgs.writeText "settings.json" (
    builtins.toJSON {
      relay = {
        bind = "127.0.0.1:3340";
        url = "http://127.0.0.1:3340";
      };
    }
  );
in
{
  name = "berth-appliance";

  nodes.machine = ../appliance/test-machine.nix;

  testScript = ''
    IMAGE = "${image.file}"
    QEMU_IMG = "${lib.getExe' pkgs.qemu_kvm "qemu-img"}"
    QEMU_IO = "${lib.getExe' pkgs.qemu_kvm "qemu-io"}"
    ${builtins.readFile ../appliance/test-driver.py}

    machine = globals()["machine"]
    booted = "multi-user.target"


    def partition(name):
        layout = json.loads((Path(IMAGE).parent / "repart-output.json").read_text())
        return next(entry for entry in layout if entry["label"] == name)


    def scribble(disk, offset, length):
        """Overwrites a part of the disk of a machine that is off."""
        command = f"write -P 0x5a {offset} {length}"
        subprocess.run([QEMU_IO, "-f", "qcow2", "-c", command, disk], check=True)


    with subtest("the shipped image has no way in for the test driver, and no other"):
        doors = ["unit-backdoor", "getty", "-openssh-", "unit-sshd", "-nix-2"]
        shipped = Path("${closure shipped}").read_text()
        for door in doors:
            t.assertNotIn(door, shipped)
        # So the search finds a door where there is one.
        t.assertIn("unit-backdoor", Path("${closure image}").read_text())

    disk = new_disk("appliance")

    with subtest("the first start makes a node that is a fleet of its own"):
        boot(machine, disk)
        machine.wait_for_unit(booted)
        machine.wait_for_unit("berthd.service")
        fleet = berth(machine, "fleet", "status")
        t.assertFalse(fleet["claimed"])
        node = berth(machine, "node", "show", "appliance")
        t.assertEqual("", machine.succeed("systemctl list-units --failed --plain --quiet"))

    with subtest("the API describes the system"):
        t.assertEqual("${image.config.system.image.version}", node["status"]["os"]["imageVersion"])
        t.assertEqual("ok", node["status"]["os"]["verity"])
        t.assertTrue(node["status"]["os"]["rootReadOnly"])
        boot_id = machine.succeed("cat /proc/sys/kernel/random/boot_id").strip()
        t.assertEqual(boot_id, node["status"]["os"]["bootId"])
        for option, expected in [("rw", False), ("ro", True)]:
            machine.succeed(f"mount -o remount,{option} /", "systemctl start berth-os-status.service")
            answer = berth(machine, "node", "show", "appliance")["status"]["os"]
            t.assertEqual(expected, answer["rootReadOnly"])

    with subtest("nothing but /var can be written"):
        machine.succeed("findmnt --type tmpfs --options ro /")
        for path in ["/", "/etc", "/usr", "/nix/store", "/root"]:
            machine.fail(f"touch {path}/written")
        machine.succeed("dmsetup status usr | grep -w verity | grep -w V")
        source = machine.succeed("df --output=source /nix/store | tail -n 1").strip()
        t.assertEqual("/dev/mapper/usr", source)
        t.assertEqual("", machine.succeed("systemctl list-units --failed --plain --quiet"))

    with subtest("the disk has room for the next version"):
        var = "/dev/disk/by-berth/var"
        table = machine.succeed(
            f"lsblk --json --bytes --output NAME,PARTLABEL,SIZE $(lsblk -no PKNAME --paths {var})"
        )
        parts = json.loads(table)["blockdevices"][0]["children"]
        labels = [part["partlabel"] for part in parts]
        t.assertEqual(
            ["berth-esp", "store-verity", "store", "_empty", "_empty", "berth-var"], labels
        )
        t.assertEqual(
            [part["size"] for part in parts[1:3]], [part["size"] for part in parts[3:5]]
        )

    with subtest("nobody can log in and nothing listens on TCP"):
        t.assertEqual("", machine.succeed("ss --no-header --tcp --listening --numeric"))
        machine.fail("test -e /run/wrappers")
        for unit in ["*getty*", "sshd*", "nix-daemon*"]:
            t.assertEqual("", machine.succeed(f"systemctl list-units --all --plain -q '{unit}'"))

    with subtest("the daemons run under their own accounts"):
        machine.succeed("berth node settings appliance --file ${relay}")
        machine.wait_for_unit("berth-relay.service")

        def account(unit):
            pid = machine.succeed(f"systemctl show --property=MainPID --value {unit}").strip()
            status = machine.succeed(f"cat /proc/{pid}/status")
            fields = dict(line.split(":\t", 1) for line in status.splitlines() if ":\t" in line)
            uid = fields["Uid"].split()[0]
            name = machine.succeed(f"id --name --user {uid}").strip()
            return name, int(fields["CapEff"], 16)

        t.assertEqual(("berth", 0), account("berthd.service"))
        t.assertEqual(("berth-relay", 0), account("berth-relay.service"))
        for instance in ["core", "storage"]:
            t.assertEqual("root", account(f"berth-privd-{instance}.service")[0])

    with subtest("a second start keeps /var"):
        machine_id = machine.succeed("cat /etc/machine-id")
        machine.shutdown()
        boot(machine, disk)
        machine.wait_for_unit(booted)
        machine.wait_for_unit("berthd.service")
        again = berth(machine, "node", "show", "appliance")
        t.assertEqual(node["status"]["id"], again["status"]["id"])
        t.assertEqual(node["metadata"]["name"], again["metadata"]["name"])
        t.assertNotEqual(boot_id, again["status"]["os"]["bootId"])
        t.assertEqual(fleet, berth(machine, "fleet", "status"))
        t.assertEqual(machine_id, machine.succeed("cat /etc/machine-id"))
        machine.succeed("[ $(journalctl --list-boots --quiet | wc -l) = 2 ]")

    with subtest("damage that a running system finds is reported"):
        # The last block, which no file is in.
        block = int(machine.succeed("blockdev --getsize64 /dev/mapper/usr")) // 4096 - 1
        read = f"dd if=/dev/mapper/usr of=/dev/null bs=4096 skip={block} count=1 iflag=direct"
        machine.succeed(read)
        machine.succeed(
            f"dd if=/dev/urandom of=/dev/disk/by-partlabel/store bs=4096 seek={block} count=1"
            " oflag=direct conv=notrunc"
        )
        machine.fail(read)
        machine.succeed("systemctl start berth-os-status.service")
        t.assertEqual("corrupt", berth(machine, "node", "show", "appliance")["status"]["os"]["verity"])
        machine.shutdown()

    with subtest("a damaged system does not start"):
        damaged = new_disk("damaged")
        store = partition("store")
        scribble(damaged, store["offset"], 1 << 20)
        success = "Reached target Multi-User System"
        t.assertIn(success, machine.get_console_log())
        # The driver's part of the image lets a device take five minutes to appear.
        boot(
            machine,
            damaged,
            "-smbios type=11,value=io.systemd.stub.kernel-cmdline-extra="
            "systemd.default_device_timeout_sec=60",
        )
        for symptom in [
            "device-mapper: verity: .* data block .* is corrupted",
            "Dependency failed for .*Initrd",
        ]:
            machine.wait_for_console_text(symptom, timeout=timedelta(minutes=5))
        # Only the log of this start.
        t.assertNotIn(success, machine.get_console_log())
        machine.crash()
  '';
}
