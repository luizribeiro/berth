# Backups of a node in system mode, and what becomes of them and of the VM when a disk is full, is torn
# out in the middle, or roostd is killed.
#
# shows vm.backup backup.restore vm.restore on tcg-x86_64
# refuses vm.backup backup.restore on tcg-x86_64
{ pkgs, roost }:
let
  keys = import "${pkgs.path}/nixos/tests/ssh-keys.nix" pkgs;
in
{
  name = "roost-backup";
  globalTimeout = 3600;

  nodes.host = {
    imports = [
      roost.nixosModules.roost
      (import ./lib/programs.nix { inherit pkgs roost; })
    ];

    services.roost = {
      enable = true;
      node = {
        name = "attic";
        storageRoots = [ "/srv/disks" ];
        backupRoots.usb.path = "/mnt/usb/roost";
      };
    };
    systemd.tmpfiles.rules = [ "d /srv/disks 0755 root root -" ];
    environment = {
      etc = {
        "guest.qcow2".source = import ./lib/guest.nix { inherit pkgs; };
        "guest-key" = {
          source = keys.snakeOilEd25519PrivateKey;
          mode = "0400";
        };
      };
      # What restore.sh needs, and jq.
      systemPackages = [
        pkgs.age
        pkgs.jq
        pkgs.openssl
        pkgs.zstd
      ];
    };
    virtualisation = {
      cores = 4;
      memorySize = 4096;
      diskSize = 8192;
      # One for backups, and one that is too small for a VM.
      emptyDiskImages = [
        1024
        128
      ];
      qemu.options = [ "-cpu host" ];
    };
  };

  testScript = ''
    import json
    import shlex
    from datetime import timedelta

    USB = "/mnt/usb"
    STORE = f"{USB}/roost"
    SMALL = "/srv/disks/small"
    LARGE = "/srv/disks/large"
    # How much of the second disk of the guest is written, in MiB.
    DATA = 100
    BACK_UP = ("vm", "backup", "web", "--stop")


    def roost(*args):
        return shlex.join(["roost", *args])


    def read(*args):
        return json.loads(host.succeed(roost("--output", "json", *args), timeout=600))


    def phase():
        status = read("vm", "show", "web")["status"]
        return status["phase"] if status["lock"] is None else "locked"


    def ssh(command):
        options = "-n -F none -i /etc/guest-key -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5"
        command = f"ssh {options} -p 2201 guest@127.0.0.1 {shlex.quote(command)}"
        return host.wait_until_succeeds(command, timeout=600).strip()


    def fill(byte_source="/dev/urandom"):
        ssh(f"rm -f /state/shut-down && dd if={byte_source} of=/dev/vdb bs=1M count={DATA} && sync")


    def checksum():
        return ssh(f"head -c {DATA << 20} /dev/vdb | md5sum").split()[0]


    def in_the_middle_of(step, command):
        """Runs it as soon as the newest operation is there. Without a pause, because a step can be short."""
        jq = f"[.items[-1].steps[-1] | select(.name == \"{step}\" and .state == \"running\")] | length == 1"
        there = f"roost --output json op list | jq --exit-status '{jq}' > /dev/null"
        host.succeed(f"until {there}; do :; done; {command}", timeout=300)


    def wait_for_restart():
        with host.nested("waiting for the guest after a failed backup"):
            retry(lambda _: phase() == "running", timeout=timedelta(minutes=5))
            # The unit can be running before the guest can handle another shutdown.
            ssh("test -e /state/shut-down")


    def backups():
        listed = read("backup", "list")
        return [backup["id"] for backup in listed["items"] if backup["problem"] is None]


    def volumes(pool):
        return host.succeed(f"ls {pool}/volumes | grep -v toml || true").split()


    def mount():
        host.succeed(f"mount /dev/mapper/usb {USB}")


    host.start()
    host.wait_for_unit("roostd.service")
    host.wait_for_unit("multi-user.target")
    host.succeed(roost("image", "import", "guest", "/etc/guest.qcow2"), timeout=300)
    spec = {
        "memory": {"mib": 256},
        "cpu": {"vcpus": 1},
        "disks": {
            "root": {"source": {"image": "guest"}, "bootOrder": 1},
            "data": {"source": "blank", "size": 1},
        },
        "nics": {
            "lan": {
                "network": "user",
                "forwards": {"ssh": {"hostPort": 2201, "guestPort": 22}},
            }
        },
        "cloudInit": {
            "user": "guest",
            "sshAuthorizedKeys": ["${keys.snakeOilEd25519PublicKey}"],
        },
        "protected": False,
    }
    host.succeed(f"echo {shlex.quote(json.dumps(spec))} > /tmp/web.json")
    host.succeed(roost("vm", "create", "web", "--file", "/tmp/web.json"), timeout=300)
    fill()
    first_content = checksum()

    with subtest("the key is on the sheet, and roost has only its public half"):
        host.fail(roost("backup", "init", "--file", "/root/sheet") + " < /dev/null")
        # The test driver logs the full command text.
        extract = "grep -oE 'AGE-SECRET-KEY-PQ-1[[:alnum:]]+' /root/sheet"
        host.succeed(f"{extract} | tail -c 9 | roost backup init --file /root/sheet")
        status, _ = host.execute(f"{extract} | grep -raFq -f - /var/lib/roost")
        assert status == 1, status

    with subtest("without its disk there is no backup, and nothing on the disk of the host"):
        refused = host.fail(roost(*BACK_UP) + " 2>&1")
        assert "mount its disk" in refused, refused
        assert phase() == "running"
        host.fail(f"test -e {USB}")

    with subtest("a disk that is mounted later is good at once"):
        sectors = host.succeed("blockdev --getsz /dev/vdb").strip()
        table = f"0 {sectors} linear /dev/vdb 0"
        host.succeed(f"dmsetup create usb --table '{table}'")
        host.succeed(f"mkfs.ext4 -q /dev/mapper/usb && mkdir --parents {USB}")
        mount()
        host.succeed(f"install -d -o roost -g roost -m 700 {STORE}")
        host.succeed(roost(*BACK_UP), timeout=900)
        assert len(backups()) == 1
        # Nobody but roostd reads it, not even the account of the VM.
        assert host.succeed(f"find {STORE} -not -user roost").strip() == ""
        assert ssh("test -e /state/shut-down && echo yes") == "yes"

    with subtest("a full disk costs the backup and not the VM"):
        fill()
        host.succeed(f"fallocate -l $(($(stat -f -c '%a * %S' {USB}) - (40 << 20))) {USB}/junk")
        full = host.fail(roost(*BACK_UP) + " 2>&1", timeout=900)
        print(full)
        assert "is full" in full, full
        wait_for_restart()
        assert len(backups()) == 1
        assert host.succeed(f"find {STORE} -name '*unfinished*' -o -name '*partial*'").strip() == ""
        host.succeed(f"rm {USB}/junk")
        host.succeed(roost(*BACK_UP), timeout=900)
        assert len(backups()) == 2

    with subtest("a disk that is torn out in the middle takes only the backup that is being made"):
        fill()
        host.succeed(roost(*BACK_UP, "--no-wait"))
        in_the_middle_of("read", "dmsetup wipe_table --force --noflush usb")
        wait_for_restart()
        failed = read("op", "list")["items"][-1]
        assert failed["state"] == "failed", failed
        print(failed["error"]["detail"])
        assert backups() == []
        host.succeed(f"umount --lazy {USB}")
        host.succeed(f"dmsetup suspend --noflush usb && dmsetup load usb --table '{table}' && dmsetup resume usb")
        host.succeed("fsck.ext4 -p /dev/mapper/usb || test $? = 1")
        mount()
        assert len(backups()) == 2
        host.succeed(roost(*BACK_UP), timeout=900)
        ids = backups()
        assert len(ids) == 3

    with subtest("a pool that is full gets no half of a VM"):
        host.succeed(f"mkfs.ext4 -q /dev/vdc && mkdir --parents {SMALL} && mount /dev/vdc {SMALL}")
        host.succeed(roost("storage", "set", "small", "--path", f"{SMALL}/pool"))
        restore = roost("vm", "restore", "web", "--key", "/root/sheet", "--backup", ids[0], "--as", "copy")
        full = host.fail(f"{restore} --storage small 2>&1", timeout=900)
        print(full)
        assert [vm["metadata"]["name"] for vm in read("vm", "list")["items"]] == ["web"]
        assert volumes(f"{SMALL}/pool") == []

    with subtest("roostd that is killed while it writes the disks leaves a whole VM or none"):
        # Its pool is one that only `storageRoots` lets the programs reach.
        host.succeed(roost("storage", "set", "large", "--path", LARGE))
        restore += " --storage large"
        host.succeed(f"{restore} --no-wait")
        in_the_middle_of("write", "systemctl kill --signal=KILL roostd.service")
        nothing_runs = "[.items[] | select(.state == \"running\")] == []"
        host.wait_until_succeeds(f"roost --output json op list | jq --exit-status '{nothing_runs}'", timeout=300)
        if len(read("vm", "list")["items"]) == 1:
            host.succeed(restore, timeout=900)
        assert len(volumes(LARGE)) > 1
        host.succeed(roost("vm", "backup", "copy"), timeout=900)
        host.succeed(roost("vm", "stop", "web"), timeout=300)

    with subtest("the VM has its old content again, also one that is made by hand"):
        over = roost("vm", "restore", "web", "--key", "/root/sheet", "--backup", ids[0], "--over", "--yes")
        host.succeed(over, timeout=900)
        host.succeed(roost("vm", "start", "web"), timeout=300)
        assert checksum() == first_content

        opened = host.succeed(roost("backup", "open", STORE, ids[0], "--key", "/root/sheet") + " 2>&1")
        command = next(line for line in opened.splitlines() if line.endswith(" data data.raw"))
        host.succeed(command.replace("KEYFILE", "/root/sheet"), timeout=900)
        content = host.succeed(f"head -c {DATA << 20} data.raw | md5sum")
        assert content.split()[0] == first_content

    with subtest("the programs that see the disks can do little else"):
        for unit in ["roost-backup", "roost-restore"]:
            unit = f"{unit}@{read('vm', 'show', 'web')['metadata']['id']}.service"
            host.succeed(f"systemd-analyze security --threshold=20 {unit}")
  '';
}
