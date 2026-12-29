# The home node of a fleet of two declares objects for all of it: a VM that belongs on the other
# node, what happens while that one is down, and keys that others made.
#
# shows fleet.declarative placement.plan key.revoke on tcg-x86_64>tcg-x86_64
{ pkgs, roost }:
let
  inherit (pkgs) lib;

  # The double of the generator of P-256, so everybody knows the private key. It belongs to the
  # device that logs in, whose id has to be known before the test runs.
  laptop = {
    publicKey = "A3zyexiNA09-ilI4AwS1GsPAiWnid_IbNaYLSPxHZpl4";
    id = "d_m4c4r4tgc3t6h5cvmyipbg2sga";
  };

  node =
    { config, ... }:
    {
      imports = [
        roost.nixosModules.roost
        (import ./lib/programs.nix { inherit pkgs roost; })
        ./lib/store.nix
      ];
      services.roost = {
        enable = true;
        openFirewall = true;
        # Others learn this address, which one that stands for all interfaces would not tell them.
        node.listen.iroh = "${config.networking.primaryIPAddress}:7845";
      };
      virtualisation = {
        cores = 2;
        memorySize = 2048;
        diskSize = 8192;
        qemu.options = [ "-cpu host" ];
      };
    };

  guestImage = {
    source.file = "${import ./lib/guest.nix { inherit pkgs; }}";
    format = "qcow2";
  };

  web = {
    cpu.vcpus = 1;
    memory.mib = 128;
    disks.root.source.image = "guest";
    placement.target.pool = "quiet";
  };

  declared = {
    nodes.worker.spec.pools = [ "quiet" ];
    vms.web.spec = web;
  };
  # On top of what the node always has.
  configurations = {
    inherit declared;
    outage = lib.recursiveUpdate declared {
      vms = {
        web.labels.team = "nobody";
        late = {
          spec = web;
          onRemove = "deleteData";
        };
      };
    };
    enrolled = lib.recursiveUpdate declared {
      devices.laptop = {
        adopt = true;
        spec = {
          user = "ana";
          inherit (laptop) publicKey;
        };
      };
    };
    removed = { };
    revoked.revokedKeys = [ laptop.id ];
  };
in
{
  name = "roost-declarative-fleet";
  globalTimeout = 3600;

  nodes = {
    home = {
      imports = [ node ];
      services.roost = {
        images.guest = guestImage;
        users.ana.spec = { };
        acl.ana.spec = {
          path = "/projects/default";
          subject.user = "ana";
          role = "viewer";
        };
      };
      specialisation = lib.mapAttrs (_: objects: {
        configuration.services.roost = objects;
      }) configurations;
    };
    worker = {
      imports = [ node ];
      specialisation.rival.configuration.services.roost = {
        images.guest = guestImage;
        vms.web.spec = removeAttrs web [ "placement" ] // {
          cloudInit.userData = "password: of-worker";
        };
      };
    };
  };

  testScript = ''
    import base64
    import json
    import textwrap

    ${builtins.readFile ./lib/converge.py}

    def roost(command, machine=home):
        return json.loads(machine.succeed(f"roost --output json {command}", timeout=300))


    def names(kind):
        return {item["metadata"]["name"] for item in roost(f"{kind} list")["items"]}


    start_all()
    base = home.succeed("readlink --canonicalize /run/current-system").strip()
    home.wait_for_unit("roost-converge.service")
    worker.wait_for_unit("roostd.service")

    with subtest("a fleet of two nodes"):
        home.succeed("roost fleet init --user admin --device console")
        t.assertEqual(roost("context show")["kind"], "system")
        home.succeed("roost context use home")
        invite = roost("fleet invite node")["token"]
        worker.succeed(f"echo {invite} | roost fleet join - --name worker")
        home.wait_until_succeeds(
            "roost --output json node show worker | grep '\"online\": *true'", timeout=120
        )
        # The worker declares nothing, which must not mean that nothing may exist.
        worker.succeed("systemctl restart roost-converge")
        t.assertIn("ana", names("access user"))

    with subtest("a declared VM runs where its entry says"):
        t.assertEqual(switch(home, base, "declared")["vms.web"], "created")
        web = roost("vm show web")
        t.assertEqual(web["status"]["node"]["name"], "worker")
        t.assertEqual(web["status"]["phase"], "running")

    with subtest("while its node is down, nothing is made in its place"):
        worker.succeed("systemctl stop roostd")
        outcomes = switch(home, base, "outage", works=False)
        for vm in ["vms.web", "vms.late"]:
            t.assertRegex(outcomes[vm], "^failed")
        worker.succeed("systemctl start roostd")
        # The service tries again by itself.
        home.wait_until_succeeds("systemctl is-active roost-converge", timeout=600)
        t.assertEqual(names("vm"), {"web", "late"})
        t.assertEqual(roost("vm show web")["metadata"]["id"], web["metadata"]["id"])
        t.assertEqual(roost("vm show web")["metadata"]["labels"], {"team": "nobody"})
        switch(home, base, "declared")
        t.assertEqual(names("vm"), {"web"})

    with subtest("a person logs in from another machine"):
        invite = roost("fleet invite device --user ana")["token"]
        fleet = roost("fleet status")["id"]
        der = bytes.fromhex(
            "3041020100301306072a8648ce3d020106082a8648ce3d030107042730250201010420"
        ) + (2).to_bytes(32, "big")
        label = "PRIVATE KEY"
        body = textwrap.fill(base64.b64encode(der).decode(), 64)
        pem = f"-----BEGIN {label}-----\n{body}\n-----END {label}-----\n"
        keys = "/root/laptop/roost/keys"
        worker.succeed(
            f"install --directory --mode 700 {keys}",
            f"umask 077; printf %s {shlex.quote(pem)} > {keys}/device-{fleet}.pem",
            f"echo {invite} | XDG_CONFIG_HOME=/root/laptop roost login - --device laptop",
        )
        client = "XDG_CONFIG_HOME=/root/laptop roost"
        selected = json.loads(worker.succeed(f"{client} --output json context show"))
        t.assertEqual(selected["kind"], "system")
        worker.succeed(f"{client} context use home")

        def laptop(command):
            return worker.execute(f"{client} {command}")[0]

        t.assertEqual(laptop("vm show web"), 0)
        t.assertEqual(laptop("vm stop web"), 3)
        t.assertEqual(roost("access device show laptop")["status"]["id"], "${laptop.id}")
        t.assertEqual(switch(home, base, "enrolled")["devices.laptop"], "updated (managedBy)")
        t.assertEqual(roost("access device show laptop")["metadata"]["managedBy"], "nix")

    with subtest("what joined by itself is given back and not removed"):
        outcomes = switch(home, base, "removed")
        t.assertEqual(outcomes["vms.web"], "deleted")
        for entry in ["nodes.worker", "devices.laptop"]:
            t.assertEqual(outcomes[entry], "released")
        t.assertEqual(names("node"), {"home", "worker"})
        for released in ["node show worker", "access device show laptop"]:
            t.assertIsNone(roost(released)["metadata"].get("managedBy"))
        t.assertEqual(laptop("whoami"), 0)

    with subtest("a revoked key stops working, whoever let it in"):
        switch(home, base, "revoked")
        t.assertNotEqual(laptop("whoami"), 0)
        # Taking the line out does not bring it back.
        switch(home, base, "removed")
        t.assertNotEqual(laptop("whoami"), 0)

    with subtest("a VM of one name that two nodes declare stays with the first"):
        rival = worker.succeed("readlink --canonicalize /run/current-system").strip()
        t.assertEqual(switch(worker, rival, "rival")["vms.web"], "created")
        web = roost("vm show web", worker)
        node = web["status"]["node"]
        t.assertEqual(node["name"], "worker")
        t.assertEqual(web["metadata"]["managedBy"], f"nix@{node['id']}")
        # Root of the home node may do everything in the fleet, and its service acts as root.
        t.assertRegex(switch(home, base, "declared", works=False)["vms.web"], "^failed")
        seen = home.succeed(
            "runuser --user roost-converge -- curl --silent --fail"
            " --unix-socket /run/roost/api.sock http://roost/v1/vms/web"
        )
        t.assertEqual(json.loads(seen)["metadata"]["id"], web["metadata"]["id"])
        t.assertNotIn("of-worker", seen)
        after = roost("vm show web", worker)
        t.assertEqual(after["spec"], web["spec"])
        switch(home, base, "removed")
        t.assertEqual(roost("vm show web", worker)["metadata"]["id"], web["metadata"]["id"])
  '';
}
