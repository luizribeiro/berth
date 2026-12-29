# The appliance takes a new version of itself, goes back to the one before, and does so on its own
# when a new one does not work.
#
# shows node.update node.rollback on any
# refuses node.update on any
{ pkgs, roost }:
let
  inherit (pkgs) lib;
  image = roost.testPackages.appliance-image-test;
  version =
    version: modules: (image.variant ([ { system.image.version = version; } ] ++ modules)).update;
  stuckBefore = target: sleep: {
    before = [ target ];
    requiredBy = [ target ];
    unitConfig.DefaultDependencies = false;
    serviceConfig = {
      Type = "oneshot";
      ExecStart = "${sleep} infinity";
    };
  };
  # The initrd loads its units again while it mounts the image of /etc, if nothing keeps it from that.
  # Only afterwards does systemd read what udev said meanwhile: first that the loop device is not
  # ready, because it had no file yet. The search for the disk is what would then be cut short.
  slowReload.boot.initrd.systemd = {
    services = {
      roost-own-disk = {
        preStart = "sleep 5";
        postStart = "test ! -e /dev/disk/updates-was-retriggered";
      };
      initrd-parse-etc.preStart = ''
        SECONDS=0
        until [[ $(systemctl show --property=SubState --value /run/nixos-etc-metadata) == mounting ]]; do
          ((SECONDS < 2)) || break
        done
      '';
    };
    contents = {
      # Or udev waits for systemd whenever it reads its rules again.
      "/etc/udev/udev.conf".text = "resolve_names=never";
      "/etc/systemd/system-generators/slow".source = pkgs.writeScript "slow" ''
        #!/bin/sh
        /bin/sleep 2
      '';
      "/etc/modprobe.d/slow.conf".text = ''
        install loop /bin/sleep 0.5 && /bin/modprobe --ignore-install loop && /bin/sleep 0.5
      '';
    };
  };
  # The update medium has no partitions. A change here means we also retriggered whole disks.
  slowReload.boot.initrd.services.udev.rules = ''
    ACTION=="change", SUBSYSTEM=="block", ENV{DEVTYPE}=="disk", ATTRS{serial}=="updates", TEST=="/run/udev/rules.d/90-roost-own-disk.rules", SYMLINK+="disk/updates-was-retriggered"
  '';
  updates =
    pkgs.runCommand "updates.img"
      {
        nativeBuildInputs = [
          pkgs.erofs-utils
          pkgs.jq
        ];
      }
      ''
        mkdir updates
        ln -s ${version "0.2.0" [ slowReload ]} updates/good
        ln -s ${
          version "0.3.0" [
            {
              systemd.services = {
                roostd.serviceConfig.ExecStart = lib.mkForce (lib.getExe' pkgs.coreutils "false");
                roost-system-well.serviceConfig.TimeoutStartSec = lib.mkForce "30s";
              };
            }
          ]
        } updates/broken
        ln -s ${
          version "0.4.0" [
            {
              # As if it had no driver for the network card.
              systemd.network.networks."50-ethernet".matchConfig.Type = lib.mkForce "wlan";
              systemd.services.roost-system-well.serviceConfig.TimeoutStartSec = lib.mkForce "30s";
            }
          ]
        } updates/deaf
        ln -s ${
          version "0.5.0" [
            {
              roost.appliance.patience = "45s";
              systemd.services.stuck = stuckBefore "sysinit.target" (lib.getExe' pkgs.coreutils "sleep");
            }
          ]
        } updates/stuck
        ln -s ${
          version "0.6.0" [
            {
              roost.appliance.patience = "45s";
              boot.initrd.systemd.services.stuck = stuckBefore "initrd-fs.target" "/bin/sleep";
            }
          ]
        } updates/stuck-early
        cp --recursive --dereference --no-preserve=mode updates copied
        # Somebody changed one block, and the description still belongs to what it was.
        mkdir copied/changed
        cp copied/broken/* copied/changed
        printf x | dd of=copied/changed/system.raw bs=1 seek=200M count=1 conv=notrunc status=none
        mkdir copied/older
        ln -s ../good/system.raw copied/older
        jq '.sources.roost = 1000' copied/good/system.json > copied/older/system.json
        mkfs.erofs $out copied
      '';

  # The private key 1, whose public key is the generator of P-256. Everybody knows it.
  authority =
    pkgs.runCommand "authority.pem"
      {
        nativeBuildInputs = [
          pkgs.openssl
          pkgs.xxd
        ];
      }
      ''
        key=30310201010420$(printf %064x 1)a00a06082a8648ce3d030107
        xxd -revert -plain <<< "$key" > key.der
        openssl pkcs8 -topk8 -nocrypt -inform DER -in key.der -out $out
      '';
  seed = ''
    [node]
    name = "attic"

    [node.fleet.admins.alice]
    authority = "A2sX0fLhLEJH-Lzm5WOkQPJ3A32BLeszoPShOUXYmMKW"
    devices.laptop = "A3zyexiNA09-ilI4AwS1GsPAiWnid_IbNaYLSPxHZpl4"
  '';
in
{
  name = "roost-appliance-update";

  nodes.machine = ../appliance/test-machine.nix;

  testScript = ''
    IMAGE = "${image.file}"
    QEMU_IMG = "${lib.getExe' pkgs.qemu_kvm "qemu-img"}"
    ${builtins.readFile ../appliance/test-driver.py}

    machine = globals()["machine"]
    first = "${image.config.system.image.version}"
    RESTARTS = "reboot: Restarting system"


    def update_command(name):
        machine.succeed(
            "mkdir -p /run/updates",
            "mountpoint -q /run/updates || mount -t erofs /dev/disk/by-id/virtio-updates /run/updates",
        )
        # Where only a test has it: a person keeps it, and updates the node from another machine.
        key = shlex.quote(Path("${authority}").read_text())
        machine.succeed(f"umask 077; printf %s {key} > /run/authority.pem")
        return f"roost node update attic /run/updates/{name} --authority-key /run/authority.pem"


    def update(name):
        machine.succeed(f"{update_command(name)} --no-wait", timeout=600)


    def restarted():
        """Waits until the machine has gone down and come up again."""
        machine.wait_for_console_text(RESTARTS, timeout=timedelta(minutes=5))
        machine.connected = False
        machine.wait_for_unit("roost-system-settle.service", timeout=timedelta(minutes=5))


    def expect(running, other, succeeded):
        """Waits until the last change has ended, and returns what the node says about it."""
        def has_ended(_):
            _, answer = machine.execute("roost --output json node show attic")
            try:
                now = json.loads(answer)["status"]["os"]
            except json.JSONDecodeError:
                return False
            last = now["lastChange"] or {"succeeded": None}
            return not now["trial"] and last["succeeded"] is not None

        retry(has_ended, timeout=timedelta(minutes=5))
        now = roost(machine, "node", "show", "attic")["status"]["os"]
        t.assertEqual(
            (running, other, succeeded),
            (now["imageVersion"], now["otherVersion"], now["lastChange"]["succeeded"]),
            now["lastChange"]["message"],
        )
        t.assertEqual("ok", now["verity"])
        return now["lastChange"]["message"]


    with subtest("a node that belongs to somebody"):
        updates = "-drive if=none,id=updates,format=raw,readonly=on,file=${updates}"
        updates += " -device virtio-blk-pci,drive=updates,serial=updates"
        credential = seed_credential("attic", ${builtins.toJSON seed})
        boot(machine, new_disk("attic"), f"{updates} {credential}", allow_reboot=True)
        machine.wait_for_file("/var/lib/roost-os/claimed", timeout=timedelta(minutes=5))
        before = roost(machine, "node", "show", "attic")["status"]
        t.assertEqual(first, before["os"]["imageVersion"])
        t.assertIsNone(before["os"]["otherVersion"])
        t.assertIsNone(before["os"]["lastChange"])
        machine.fail("roost node rollback attic --no-wait")

    with subtest("an update runs, and the node is the same"):
        update("good")
        restarted()
        # On the first of its two tries. See slowReload.
        tried = "/sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f"
        t.assertIn("+1-1.efi", machine.succeed(f"tr --delete '\\0' < {tried}"))
        expect("0.2.0", first, True)
        after = roost(machine, "node", "show", "attic")["status"]
        t.assertEqual(before["id"], after["id"])
        t.assertNotEqual(before["os"]["bootId"], after["os"]["bootId"])
        t.assertEqual("", machine.succeed("systemctl list-units --failed --plain --quiet"))

    with subtest("bytes that nobody signed change nothing"):
        loops = machine.succeed("ls -d /sys/block/loop*/loop || true")
        update("changed")
        # From the moment that roostd takes another request, it knows what became of this one.
        request = "/var/lib/roost/daemon/system/request"
        machine.succeed(
            f"until [ -e {request} ]; do sleep 0.01; done; while [ -e {request} ]; do :; done; "
            "grep -q 'is not the system that was signed' /run/roost-os/status.json",
            timeout=120,
        )
        code, said = machine.execute(f"{update_command('changed')} 2>&1", timeout=600)
        t.assertNotEqual(0, code)
        t.assertIn("is not the system that was signed", said)
        expect("0.2.0", first, False)
        # A loop device would keep the space of the image.
        t.assertEqual(loops, machine.succeed("ls -d /sys/block/loop*/loop || true"))

    with subtest("whatever ends a change, it is not tried again"):
        # The pipe opens when the change begins to read it, and says nothing until the change is stopped.
        machine.succeed(
            f"mkfifo {request}",
            f"timeout 60 sh -c 'exec 3> {request}; systemctl stop roost-system-change'",
            f"test ! -e {request}",
        )
        t.assertIn("the journal of the node says why", expect("0.2.0", first, False))
        # As if the disk was full.
        machine.succeed(
            "mkdir /var/lib/roost-os/last-change.new",
            f"echo nonsense > {request}",
            f"timeout 60 sh -c 'while [ -e {request} ]; do sleep 0.1; done'",
            "rmdir /var/lib/roost-os/last-change.new",
        )

    with subtest("back to the version before"):
        machine.succeed("roost node rollback attic --no-wait")
        restarted()
        expect(first, "0.2.0", True)

    with subtest("a version whose daemon does not start is given up without anybody"):
        update("broken")
        # Two attempts, and then the one that is known to work.
        for _ in range(3):
            restarted()
        t.assertIn("0.3.0 did not get well", expect(first, "0.3.0", False))
        code, said = machine.execute("roost node rollback attic 2>&1", timeout=300)
        t.assertNotEqual(0, code)
        t.assertIn("0.3.0 did not work here", said)
        expect(first, "0.3.0", False)

    with subtest("a version that has no network is given up too"):
        update("deaf")
        restarted()
        # As if it had come in just before the restart. It must not touch the version that works.
        machine.succeed("echo rollback > /var/lib/roost/daemon/system/request")
        for _ in range(2):
            restarted()
        t.assertIn("0.4.0 did not get well", expect(first, "0.4.0", False))
        machine.succeed(
            "journalctl --unit roost-system-change.service | grep '0.4.0 is still on trial'"
        )

    for name, version in [("stuck", "0.5.0"), ("stuck-early", "0.6.0")]:
        with subtest(f"a version that waits for ever is given up too: {name}"):
            update(name)
            # It gets nowhere, so there is nobody to ask before the third restart.
            for _ in range(2):
                machine.wait_for_console_text(RESTARTS, timeout=timedelta(minutes=5))
            restarted()
            t.assertIn(f"{version} did not get well", expect(first, version, False))

    with subtest("the next update still works, also if the node cannot restart by itself"):
        # Before /etc, where the unit is.
        mask = "/run/systemd/system.control/reboot.target"
        machine.succeed(
            f"mkdir -p {mask.rpartition('/')[0]}",
            f"ln -s /dev/null {mask}",
            "systemctl daemon-reload",
        )
        code, said = machine.execute(f"{update_command('good')} 2>&1", timeout=600)
        t.assertNotEqual(0, code)
        t.assertIn("0.2.0 starts with the next restart", said)
        # After the answer has got out.
        machine.succeed(
            f"rm {mask}", "systemctl daemon-reload", "systemd-run --on-active=1 systemctl reboot"
        )
        restarted()
        expect("0.2.0", first, True)

    with subtest("an older system needs somebody who asks for it"):
        older = update_command("older")
        code, said = machine.execute(f"{older} 2>&1", timeout=600)
        t.assertNotEqual(0, code)
        t.assertIn("an older roost than the one that runs", said)
        code, said = machine.execute(f"{older} --older 2>&1", timeout=600)
        t.assertNotEqual(0, code)
        t.assertIn("0.2.0 is what runs already", said)
  '';
}
