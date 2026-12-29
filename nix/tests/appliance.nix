# The image of the appliance on one machine: what it checks and refuses at boot, what its first
# start keeps, and who may configure it.
#
# shows node.appliance node.seed node.show on any
{ pkgs, roost }:
let
  inherit (pkgs) lib;
  image = roost.packages.appliance-image-test;
  shipped = roost.packages.appliance-image.variant [
    (import ./lib/programs.nix { inherit pkgs roost; })
    {
      roost.appliance = {
        package = roost.packages.roost-os;
        # The same for every commit, so that only what changes an image builds it again.
        sources = {
          roost = 2;
          nixpkgs = 2;
        };
      };
    }
  ];
  closure =
    image: "${pkgs.closureInfo { rootPaths = [ image.config.system.build.toplevel ]; }}/store-paths";

  # The generator of P-256 and its double, so everybody knows the private keys.
  authority = "A2sX0fLhLEJH-Lzm5WOkQPJ3A32BLeszoPShOUXYmMKW";
  laptop = "A3zyexiNA09-ilI4AwS1GsPAiWnid_IbNaYLSPxHZpl4";
  seed = pkgs.writeText "roost.seed" ''
    [node]
    name = "attic"
    listen.iroh = "0.0.0.0:7845"

    [node.fleet.admins.alice]
    authority = "${authority}"
    devices.laptop = "${laptop}"
  '';
  relay = pkgs.writeText "settings.json" (
    builtins.toJSON {
      relay = {
        bind = "127.0.0.1:3340";
        url = "http://127.0.0.1:3340";
      };
    }
  );
  otherSeed =
    builtins.replaceStrings [ "attic" "alice" authority laptop ] [ "cellar" "mallory" laptop authority ]
      seed.text;
in
{
  name = "roost-appliance";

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

    with subtest("without a seed the node is a fleet of its own and says so on the console"):
        boot(machine, new_disk("unclaimed"))
        machine.wait_for_unit(booted)
        machine.wait_for_unit("roostd.service")
        machine.wait_for_console_text("nobody has claimed this node", timeout=timedelta(minutes=5))
        t.assertFalse(roost(machine, "fleet", "status")["claimed"])
        t.assertEqual("", machine.succeed("systemctl list-units --failed --plain --quiet"))

    with subtest("the console says what is wrong with a seed, and a correct one still works"):
        def apply(seed):
            store = f"echo {shlex.quote(seed)} > /run/credstore/roost.seed"
            machine.succeed("mkdir -p /run/credstore", store)
            # systemd allows only so many attempts in a short time.
            machine.execute("systemctl reset-failed roost-seed.service roostd.service")
            machine.execute("systemctl restart roost-seed.service")
            machine.execute("systemctl restart --no-block roostd.service")

        for seed, answer in [
            ("nodes = 1", "roost.seed is refused: line 1: unknown field .nodes."),
            ("node.nome = 'attic'", "unknown field .nome."),
        ]:
            apply(seed)
            machine.wait_for_console_text(answer, timeout=timedelta(minutes=5))
        # A disk with the right label, but nothing that can be mounted.
        machine.succeed(
            "rm /run/credstore/roost.seed",
            "ln -s ../../mapper/usr /dev/disk/by-label/ROOST-SEED",
        )
        machine.execute("systemctl restart roost-seed.service")
        machine.succeed("journalctl --unit roost-seed --grep 'has no FAT file system'")
        machine.succeed("rm /dev/disk/by-label/ROOST-SEED")

    with subtest("a second seed in the first seconds does not say who updates the node"):
        machine.succeed("systemctl stop roost-claimed.timer")
        apply(Path("${seed}").read_text())
        machine.wait_until_succeeds("roost --output json fleet status | jq -e .claimed")
        apply(${builtins.toJSON otherSeed})
        machine.wait_until_succeeds("roost fleet status && grep mallory /etc/roost/node.toml")
        machine.succeed("systemctl start roost-claimed.timer")
        machine.wait_for_file("/var/lib/roost-os/claimed", timeout=timedelta(minutes=5))
        t.assertEqual("${authority}\n", machine.succeed("cat /var/lib/roost-os/seed/keys"))
        machine.shutdown()

    medium = Path(os.environ["TMPDIR"]) / "medium.img"
    subprocess.run(["${lib.getExe' pkgs.coreutils "truncate"}", "-s", "8M", medium], check=True)
    subprocess.run(
        ["${lib.getExe' pkgs.dosfstools "mkfs.vfat"}", "-n", "ROOST-SEED", medium], check=True
    )
    mtools = "${lib.getExe' pkgs.mtools "mtools"}"
    subprocess.run([mtools, "-c", "mcopy", "-i", medium, "${seed}", "::roost.seed"], check=True)
    disk = new_disk("attic")

    with subtest("the first start applies the seed on a disk and erases it"):
        boot(
            machine,
            disk,
            f"-drive if=none,id=seed,format=raw,file={medium} -device virtio-blk-pci,drive=seed",
        )
        machine.wait_for_unit(booted)
        machine.wait_for_unit("roostd.service")
        machine.wait_until_succeeds(
            "journalctl --unit roost-claimed.service --grep 'erased roost.seed from the medium'",
            timeout=timedelta(minutes=5),
        )
        fleet = roost(machine, "fleet", "status")
        t.assertTrue(fleet["claimed"])
        t.assertEqual(["${authority}"], [each["key"] for each in fleet["authorities"]])
        node = roost(machine, "node", "show", "attic")
        t.assertEqual("attic", node["metadata"]["name"])
        t.assertEqual("0.0.0.0:7845", node["status"]["hostConfig"]["listen"])
        listing = subprocess.run(
            [mtools, "-c", "mdir", "-b", "-i", medium, "::"], capture_output=True, text=True
        )
        t.assertNotIn("roost.seed", listing.stdout)
        t.assertNotIn(b"alice", medium.read_bytes())

    with subtest("the API describes the system"):
        t.assertEqual("${image.config.system.image.version}", node["status"]["os"]["imageVersion"])
        t.assertEqual("ok", node["status"]["os"]["verity"])
        t.assertTrue(node["status"]["os"]["rootReadOnly"])
        boot_id = machine.succeed("cat /proc/sys/kernel/random/boot_id").strip()
        t.assertEqual(boot_id, node["status"]["os"]["bootId"])
        for option, expected in [("rw", False), ("ro", True)]:
            machine.succeed(f"mount -o remount,{option} /", "systemctl start roost-os-status.service")
            answer = roost(machine, "node", "show", "attic")["status"]["os"]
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
        var = "/dev/disk/by-roost/var"
        table = machine.succeed(
            f"lsblk --json --bytes --output NAME,PARTLABEL,SIZE $(lsblk -no PKNAME --paths {var})"
        )
        parts = json.loads(table)["blockdevices"][0]["children"]
        labels = [part["partlabel"] for part in parts]
        t.assertEqual(
            ["roost-esp", "store-verity", "store", "_empty", "_empty", "roost-var"], labels
        )
        t.assertEqual(
            [part["size"] for part in parts[1:3]], [part["size"] for part in parts[3:5]]
        )

    with subtest("nobody can log in and nothing listens on TCP"):
        t.assertEqual("", machine.succeed("ss --no-header --tcp --listening --numeric"))
        machine.fail("test -e /run/wrappers")
        for unit in ["*getty*", "sshd*", "nix-daemon*"]:
            t.assertEqual("", machine.succeed(f"systemctl list-units --all --plain -q '{unit}'"))
        machine.succeed("ss --no-header --udp --listening --numeric | grep -w 0.0.0.0:7845")

    with subtest("the daemons run under their own accounts"):
        relay = shlex.quote(Path("${relay}").read_text())
        machine.succeed(f"printf %s {relay} | roost node settings attic --file -")
        machine.wait_for_unit("roost-relay.service")

        def account(unit):
            pid = machine.succeed(f"systemctl show --property=MainPID --value {unit}").strip()
            status = machine.succeed(f"cat /proc/{pid}/status")
            fields = dict(line.split(":\t", 1) for line in status.splitlines() if ":\t" in line)
            uid = fields["Uid"].split()[0]
            name = machine.succeed(f"id --name --user {uid}").strip()
            return name, int(fields["CapEff"], 16)

        t.assertEqual(("roost", 0), account("roostd.service"))
        t.assertEqual(("roost-relay", 0), account("roost-relay.service"))
        for instance in ["core", "storage"]:
            t.assertEqual("root", account(f"roost-privd-{instance}.service")[0])

    with subtest("a second start keeps /var, and ignores another seed and the /var of another disk"):
        machine_id = machine.succeed("cat /etc/machine-id")
        config = machine.succeed("cat /etc/roost/node.toml")
        machine.shutdown()
        stick = Path(os.environ["TMPDIR"]) / "stick.img"
        with stick.open("wb") as file:
            file.truncate(64 << 20)
        table = 'label: gpt\ntype=linux, name="roost-var"\n'
        sfdisk = "${lib.getExe' pkgs.util-linux "sfdisk"}"
        subprocess.run([sfdisk, "--quiet", stick], input=table, text=True, check=True)
        with_stick = f"-drive if=none,id=stick,format=raw,file={stick}"
        with_stick += " -device virtio-blk-pci,drive=stick"
        other_seed = seed_credential("other", ${builtins.toJSON otherSeed})
        boot(machine, disk, f"{with_stick} {other_seed}")
        machine.wait_for_unit(booted)
        machine.wait_for_unit("roostd.service")
        # Otherwise nothing would be there to ignore.
        machine.succeed("systemd-creds --system cat roost.seed | grep mallory")
        again = roost(machine, "node", "show", "attic")
        t.assertEqual(node["status"]["id"], again["status"]["id"])
        t.assertEqual(node["metadata"]["name"], again["metadata"]["name"])
        t.assertNotEqual(boot_id, again["status"]["os"]["bootId"])
        t.assertEqual(config, machine.succeed("cat /etc/roost/node.toml"))
        t.assertEqual(fleet, roost(machine, "fleet", "status"))
        t.assertEqual(machine_id, machine.succeed("cat /etc/machine-id"))
        machine.succeed("[ $(journalctl --list-boots --quiet | wc -l) = 2 ]")
        machine.succeed("[ $(lsblk --noheadings --list --output PARTLABEL | grep -c roost-var) = 2 ]")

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
        machine.succeed("systemctl start roost-os-status.service")
        t.assertEqual("corrupt", roost(machine, "node", "show", "attic")["status"]["os"]["verity"])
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

    with subtest("a node does not guess which of two disks with the same system is its own"):
        stranger = Path(os.environ["TMPDIR"]) / "unclaimed.qcow2"
        with_stranger = f"-drive if=none,id=stranger,file={stranger}"
        with_stranger += " -device virtio-blk-pci,drive=stranger"
        boot(machine, new_disk("attic-2"), with_stranger)
        message = "The node does not start: another disk has the same system"
        machine.wait_for_console_text(message, timeout=timedelta(minutes=5))
        machine.crash()
  '';
}
