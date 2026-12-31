# What a NixOS configuration declares is there after a switch, on one node without internet: a VM
# with its network, disks and image, and who may do what. Also updates, drift, removal, and how
# little the service that does all this may do itself.
#
# shows fleet.declarative image.import vm.create access.authorization on tcg-x86_64
{ pkgs, roost }:
let
  inherit (pkgs) lib;
  keys = import "${pkgs.path}/nixos/tests/ssh-keys.nix" pkgs;
  guest = import ./lib/guest.nix { inherit pkgs; };

  web = {
    cpu.vcpus = 1;
    memory.mib = 256;
    disks = {
      root.source.image = "guest";
      state.source.volume = "data";
    };
    nics.lan.forwards.ssh = {
      hostPort = 2201;
      guestPort = 22;
    };
    stop.gracefulTimeoutSeconds = 180;
  };
  # The same, but for what only one VM can have. The manifest says the lifetime by itself.
  webByHand = lib.recursiveUpdate web {
    persistent = true;
    disks.state.source.volume = "data-by-hand";
    nics.lan.forwards.ssh.hostPort = 2202;
  };
  small = {
    cpu.vcpus = 1;
    memory.mib = 128;
    disks.root.source.image = "guest";
    runStrategy = "halted";
  };

  starter = {
    privileges = [
      "vm.read"
      "vm.power"
      # To wait until the VM is up or down.
      "operation.read"
    ];
  };
  startsWeb = {
    path = "/projects/default";
    subject.user = "ana";
    role = "starter";
  };
  runner = {
    project = "default";
    bind = [ "web" ];
    privileges = [ "vm.create" ];
    ceilings = {
      maxVms = 2;
      maxTtlSeconds = 3600;
    };
  };

  declared = {
    roles.starter.spec = starter;
    acl.ana-starts-web.spec = startsWeb;
    grants.runner.spec = runner;
    storagePools.fast.spec.path = "/srv/disks/fast";
    volumes.data.spec = {
      # The root disk has 1 GiB.
      size = 2;
      storage = "fast";
    };
    vms.web.spec = web;
  };
  # On top of what the node always has.
  configurations = {
    inherit declared;
    changed = lib.recursiveUpdate declared {
      roles.starter.spec.privileges = starter.privileges ++ [ "vm.console" ];
      vms.web = {
        labels.team = "ops";
        spec.memory.mib = 288;
      };
    };
    applied = lib.recursiveUpdate declared {
      vms.web = {
        restart = "apply";
        spec.memory.mib = 320;
      };
    };
    once = lib.recursiveUpdate declared {
      vms.once = {
        spec = small;
        onRemove = "deleteData";
      };
    };
    broken = lib.recursiveUpdate declared {
      vms.homeless.spec = lib.recursiveUpdate small { disks.root.source.image = "nothing"; };
    };
    disposable = lib.recursiveUpdate declared { volumes.data.onRemove = "deleteData"; };
    removed = { };
  };

  json = name: value: pkgs.writeText "${name}.json" (builtins.toJSON value);
in
{
  name = "roost-declarative";
  globalTimeout = 3600;

  nodes.attic = {
    imports = [
      roost.nixosModules.roost
      (import ./lib/programs.nix { inherit pkgs roost; })
      ./lib/store.nix
    ];

    services.roost = {
      enable = true;
      # Can be made to end at a certain step.
      clientPackage = lib.mkForce roost.testPackages.roost-failpoints;
      node.storageRoots = [ "/srv/disks" ];
      images.guest = {
        source.file = "${guest}";
        format = "qcow2";
      };
      users.ana.spec.localUids.attic = 1000;
    };
    users.users.ana = {
      isNormalUser = true;
      uid = 1000;
    };
    specialisation = lib.mapAttrs (_: objects: {
      configuration.services.roost = objects;
    }) configurations;

    systemd.tmpfiles.rules = [ "d /srv/disks 0755 root root -" ];
    environment = {
      etc."guest-key" = {
        source = keys.snakeOilEd25519PrivateKey;
        mode = "0400";
      };
      systemPackages = [ pkgs.curl ];
    };
    virtualisation = {
      cores = 4;
      memorySize = 4096;
      diskSize = 8192;
      qemu.options = [ "-cpu host" ];
    };
  };

  testScript = ''
    import base64
    import json

    ${builtins.readFile ./lib/converge.py}

    def roost(command):
        return json.loads(attic.succeed(f"roost --output json {command}", timeout=300))


    def spec(command):
        """As the API sent it, so that also the order of the fields counts."""
        return json.dumps(roost(command)["spec"])


    def as_ana(command):
        return attic.execute(f"runuser --user ana -- roost {command}", timeout=300)[0]


    def names(kind):
        return {item["metadata"]["name"] for item in roost(f"{kind} list")["items"]}


    def ssh(command, port=2201):
        # The configuration of the system is in the store, and ssh refuses it where one user owns that.
        # Without -n it would read from the shell that the test driver uses.
        options = "-n -F none -i /etc/guest-key -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5"
        connect = f"ssh {options} -p {port} guest@127.0.0.1 {shlex.quote(command)}"
        return attic.wait_until_succeeds(connect, timeout=600).strip()


    def boot_id(port=2201):
        return ssh("cat /proc/sys/kernel/random/boot_id", port)


    def request(user, method, path, body=None, options=""):
        """The status of a request over the socket."""
        data = "" if body is None else f"--json {shlex.quote(json.dumps(body))}"
        return attic.succeed(
            f"runuser --user {user} -- curl --silent --max-time 20 --output /dev/null"
            f" --write-out '%{{http_code}}' --unix-socket /run/roost/api.sock"
            f" --request {method} {data} {options} 'http://roost{path}'"
        ).strip()


    attic.start()
    base = attic.succeed("readlink --canonicalize /run/current-system").strip()
    # The machine is online as soon as one interface has an address. A VM that starts before there is
    # a route for IPv4 gets no address from passt, and none later.
    attic.wait_until_succeeds("ip -4 route show default | grep --quiet .", timeout=120)

    with subtest("an image from the store is uploaded when the machine boots"):
        attic.wait_for_unit("roost-converge.service")
        t.assertEqual(names("image"), {"guest"})
        t.assertEqual(names("vm"), set())

    with subtest("a switch makes a VM with its disks and its network"):
        outcomes = switch(attic, base, "declared")
        made = {"vms.web", "volumes.data", "storagePools.fast", "roles.starter", "acl.ana-starts-web", "grants.runner"}
        t.assertEqual({entry for entry, outcome in outcomes.items() if outcome == "created"}, made)
        web = roost("vm show web")
        node = web["status"]["node"]["id"]
        t.assertEqual(web["metadata"]["managedBy"], f"nix@{node}")
        t.assertEqual(web["status"]["phase"], "running")
        # Through the port that the entry forwards.
        first = boot_id()
        t.assertEqual(ssh("cat /sys/class/block/vd?/size | grep -c '^4194304$'"), "1")
        attic.succeed("test -n \"$(find /srv/disks/fast/volumes -type f)\"")

    with subtest("the same VM made through the API is the same"):
        attic.succeed("roost volume set data-by-hand --size 2G --storage fast")
        attic.succeed("roost vm create web-by-hand --file ${json "web" webByHand}", timeout=600)
        by_hand = roost("vm show web-by-hand")["spec"]
        by_hand["disks"]["state"]["source"]["volume"] = "data"
        by_hand["nics"]["lan"]["forwards"]["ssh"]["hostPort"] = 2201
        # Also the order of the fields.
        t.assertEqual(json.dumps(roost("vm show web")["spec"]), json.dumps(by_hand))
        boot_id(port=2202)

    with subtest("so are a role, an ACL entry and a grant"):
        for kind, name, file in [
            ("access role", "starter", "${json "role" starter}"),
            ("access acl", "ana-starts-web", "${json "acl" startsWeb}"),
            ("grant", "runner", "${json "grant" runner}"),
        ]:
            make = "create" if kind == "grant" else "set"
            attic.succeed(f"roost {kind} {make} by-hand --file {file}")
            t.assertEqual(spec(f"{kind} show {name}"), spec(f"{kind} show by-hand"), kind)
        bound = roost("grant show runner")["status"]["bound"]
        t.assertEqual([vm["vm"] for vm in bound], [web["metadata"]["id"]])
        attic.succeed("roost grant delete by-hand", "roost access acl delete by-hand", "roost access role delete by-hand")

    with subtest("a user can do exactly what the ACL entry says"):
        t.assertEqual(as_ana("vm show web"), 0)
        t.assertEqual(as_ana("vm stop web --force"), 0)
        t.assertEqual(as_ana("vm start web"), 0)
        first = boot_id()
        for denied in [
            "vm delete web",
            "vm set web --cpus 2",
            "vm console web < /dev/null",
            "vm create other",
            "access user set ben",
            "access role set starter --allow vm.delete",
        ]:
            t.assertEqual(as_ana(denied), 3, denied)

    with subtest("nothing is written when nothing has changed"):
        since = cursor(attic)
        attic.succeed("systemctl restart roost-converge")
        outcomes = report(attic, since)
        t.assertEqual(
            set(outcomes), made | {"images.guest", "users.ana"}
        )
        t.assertEqual(set(outcomes.values()), {"unchanged"})
        t.assertEqual(boot_id(), first)

    with subtest("a stopped VM is no drift, and stays stopped"):
        attic.succeed("roost vm stop web", timeout=300)
        since = cursor(attic)
        attic.succeed("systemctl restart roost-converge")
        t.assertEqual(report(attic, since)["vms.web"], "unchanged")
        t.assertEqual(roost("vm show web")["status"]["phase"], "stopped")
        attic.succeed("roost vm start web", timeout=300)
        first = boot_id()

    with subtest("a declared VM is not changed by accident"):
        attic.fail("roost vm set web --memory 200M")

    with subtest("drift is reported and repaired"):
        role = spec("access role show starter")
        attic.succeed("roost vm set web --memory 200M --label by=hand --force")
        attic.succeed("roost access role set starter --allow vm.delete --force")
        diff = "apply diff --manager nix --prune --state-dir /var/lib/roost-converge"
        found = roost(f"{diff} --file /etc/roost/manifest.json")
        drift = {item["entry"]: item["outcome"] for item in found["objects"] if item["outcome"] != "unchanged"}
        fields = {"fields": ["labels.by", "spec.memory.mib"]}
        t.assertEqual(
            drift,
            {"vms.web": {"updated": fields}, "roles.starter": {"updated": {"fields": ["spec.privileges"]}}},
        )
        attic.succeed("systemctl restart roost-converge")
        repaired = roost("vm show web")
        t.assertEqual(repaired["spec"], web["spec"])
        t.assertEqual(repaired["metadata"]["labels"], {})
        t.assertEqual(spec("access role show starter"), role)

    with subtest("a change that needs a restart waits for one"):
        outcomes = switch(attic, base, "changed")
        t.assertEqual(outcomes["roles.starter"], "updated (spec.privileges)")
        t.assertEqual(outcomes["vms.web"], "updated, needs a restart (labels.team, spec.memory.mib)")
        changed = roost("vm show web")
        t.assertEqual(changed["metadata"]["id"], web["metadata"]["id"])
        t.assertEqual(changed["metadata"]["labels"], {"team": "ops"})
        t.assertNotEqual(changed["status"]["pendingRestart"], [])
        t.assertEqual(boot_id(), first)

    with subtest("or restarts the VM, if its entry says so"):
        outcome = switch(attic, base, "applied")["vms.web"]
        t.assertEqual(outcome, "updated and restarted (labels.team, spec.memory.mib)")
        t.assertEqual(roost("vm show web")["status"]["pendingRestart"], [])
        t.assertNotEqual(boot_id(), first)
        t.assertGreater(int(ssh("awk '/^MemTotal/ { print $2 }' /proc/meminfo")), 256 * 1024)
        switch(attic, base, "declared")

    with subtest("the service can do nothing that is not in the manifest"):
        user = "roost-converge"
        declared = json.loads(attic.succeed("cat /etc/roost/manifest.json"))["vms"]["web"]
        # Every declared VM is persistent. The manifest may leave that out, and the service says it.
        entry = {"labels": declared["labels"], "spec": declared["spec"] | {"persistent": True}}
        evil = json.loads(json.dumps(entry))
        evil["spec"]["nics"]["lan"]["forwards"]["ssh"]["hostAddress"] = "0.0.0.0"
        manager = "--header 'roost-manager: nix'"
        t.assertEqual(request(user, "GET", "/v1/vms/web"), "200")
        t.assertEqual(request(user, "PUT", "/v1/vms/web", entry, manager), "200")
        t.assertEqual(request(user, "PUT", "/v1/vms/web", evil, manager), "403")
        create = {"name": "evil", "spec": ${builtins.toJSON small}}
        t.assertEqual(request(user, "POST", "/v1/vms", create, manager), "403")
        t.assertEqual(request(user, "DELETE", "/v1/vms/web", options=manager), "403")
        t.assertEqual(request(user, "DELETE", "/v1/vms/web-by-hand", options=manager), "403")
        t.assertEqual(request(user, "POST", "/v1/vms/web/stop", options=manager), "403")
        role = {"spec": {"privileges": ["vm.delete"]}}
        entry = {"spec": ${builtins.toJSON (startsWeb // { role = "admin"; })}}
        t.assertEqual(request(user, "PUT", "/v1/access/roles/evil", role, manager), "403")
        t.assertEqual(request(user, "PUT", "/v1/access/roles/starter", role, manager), "403")
        t.assertEqual(request(user, "DELETE", "/v1/access/roles/starter", options=manager), "403")
        t.assertEqual(request(user, "PUT", "/v1/access/acl/evil", entry, manager), "403")
        t.assertEqual(request(user, "PUT", "/v1/access/acl/ana-starts-web", entry, manager), "403")
        t.assertEqual(
            request(user, "PUT", "/v1/storage-pools/evil", {"spec": {"path": "/srv/disks/evil"}}, manager),
            "403",
        )
        exec_ls = "request=%7B%22argv%22%3A%5B%22ls%22%5D%7D"
        nonce = base64.b64encode(bytes(16)).decode()
        upgrade = (
            "--header 'connection: upgrade' --header 'upgrade: websocket'"
            f" --header 'sec-websocket-version: 13' --header 'sec-websocket-key: {nonce}'"
        )
        for stream in ["console", f"exec?{exec_ls}"]:
            t.assertEqual(request(user, "GET", f"/v1/vms/web/{stream}", options=upgrade), "403", stream)
        # Everybody else gets even less.
        t.assertEqual(request("nobody", "GET", "/v1/vms/web"), "403")

    with subtest("a service that dies after it made a VM finds it again"):
        attic.succeed("systemctl set-environment ROOST_FAILPOINTS=converge.after_create=abort")
        attic.fail(f"{base}/specialisation/once/bin/switch-to-configuration test", timeout=300)
        attic.succeed("systemctl stop roost-converge", "systemctl unset-environment ROOST_FAILPOINTS")
        once = roost("vm show once")["metadata"]["id"]
        t.assertEqual(switch(attic, base, "once")["vms.once"], "unchanged")
        found = [vm["metadata"] for vm in roost("vm list")["items"]]
        t.assertEqual([vm["id"] for vm in found if vm["name"] == "once"], [once])

    with subtest("what cannot be done is named, and the rest is done"):
        outcomes = switch(attic, base, "broken", works=False)
        t.assertRegex(outcomes["vms.homeless"], "^failed: .*nothing")
        # It got its former size back, and nobody has restarted it since.
        t.assertEqual(outcomes["vms.web"], "updated, needs a restart (memory.mib)")
        t.assertEqual(outcomes["vms.once"], "deleted")

    def unused_volumes():
        """The name of each volume that no VM has, with its id."""
        volumes = roost("volume list")["items"]
        unused = [each["metadata"] for each in volumes if each["status"]["attachedTo"] is None]
        return {volume["name"]: volume["id"] for volume in unused}


    # Also what the start of an older generation does, which knows none of these entries.
    with subtest("removal takes only what Nix made, and keeps the data"):
        data = roost("volume show data")["metadata"]["id"]
        outcomes = switch(attic, base, "removed")
        t.assertEqual(outcomes["vms.web"], "deleted")
        t.assertEqual(names("vm"), {"web-by-hand"})
        boot_id(port=2202)
        t.assertRegex(outcomes["volumes.data"], "^kept: .*roost volume delete")
        t.assertRegex(outcomes["storagePools.fast"], "^kept: ")
        # The other one is the root disk of the VM.
        kept = unused_volumes()
        t.assertEqual((len(kept), kept["data"]), (2, data))
        for kind, declared in [("access role", "starter"), ("access acl", "ana-starts-web"), ("grant", "runner")]:
            t.assertNotIn(declared, names(kind))
        t.assertEqual(as_ana("vm start web-by-hand"), 3)

    with subtest("an entry that comes back finds its data"):
        outcomes = switch(attic, base, "declared")
        t.assertEqual(outcomes["volumes.data"], "unchanged")
        t.assertEqual(outcomes["vms.web"], "created")
        t.assertEqual(roost("volume show data")["metadata"]["id"], data)
        boot_id()

    with subtest("data goes with an entry that said so"):
        switch(attic, base, "disposable")
        outcomes = switch(attic, base, "removed")
        t.assertEqual(outcomes["volumes.data"], "deleted")
        t.assertNotIn("data", names("volume"))
  '';
}
