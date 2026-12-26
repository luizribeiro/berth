# The home node of a fleet of two declares objects for all of it: a VM that belongs on the other
# node, what happens while that one is down, and keys that others made.
{ pkgs, berth }:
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
        berth.nixosModules.berth
        (import ./lib/programs.nix { inherit pkgs berth; })
        ./lib/store.nix
      ];
      services.berth = {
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
  name = "berth-declarative-fleet";
  globalTimeout = 3600;

  nodes = {
    home = {
      imports = [ node ];
      services.berth = {
        images.guest = guestImage;
        users.ana.spec = { };
        acl.ana.spec = {
          path = "/projects/default";
          subject.user = "ana";
          role = "viewer";
        };
      };
      specialisation = lib.mapAttrs (_: objects: {
        configuration.services.berth = objects;
      }) configurations;
    };
    worker = {
      imports = [ node ];
      specialisation.rival.configuration.services.berth = {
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

    def berth(command, machine=home):
        return json.loads(machine.succeed(f"berth --output json {command}", timeout=300))


    def names(kind):
        return {item["metadata"]["name"] for item in berth(f"{kind} list")["items"]}


    start_all()
    base = home.succeed("readlink --canonicalize /run/current-system").strip()
    home.wait_for_unit("berth-converge.service")
    worker.wait_for_unit("berthd.service")

    with subtest("a fleet of two nodes"):
        home.succeed("berth fleet init --user admin --device console")
        invite = berth("fleet invite node")["token"]
        worker.succeed(f"echo {invite} | berth fleet join - --name worker")
        home.wait_until_succeeds(
            "berth --output json node show worker | grep '\"online\": *true'", timeout=120
        )
        # The worker declares nothing, which must not mean that nothing may exist.
        worker.succeed("systemctl restart berth-converge")
        t.assertIn("ana", names("access user"))

    with subtest("a declared VM runs where its entry says"):
        t.assertEqual(switch(home, base, "declared")["vms.web"], "created")
        web = berth("vm show web")
        t.assertEqual(web["status"]["node"]["name"], "worker")
        t.assertEqual(web["status"]["phase"], "running")

    with subtest("while its node is down, nothing is made in its place"):
        worker.succeed("systemctl stop berthd")
        outcomes = switch(home, base, "outage", works=False)
        for vm in ["vms.web", "vms.late"]:
            t.assertRegex(outcomes[vm], "^failed")
        worker.succeed("systemctl start berthd")
        # The service tries again by itself.
        home.wait_until_succeeds("systemctl is-active berth-converge", timeout=600)
        t.assertEqual(names("vm"), {"web", "late"})
        t.assertEqual(berth("vm show web")["metadata"]["id"], web["metadata"]["id"])
        t.assertEqual(berth("vm show web")["metadata"]["labels"], {"team": "nobody"})
        switch(home, base, "declared")
        t.assertEqual(names("vm"), {"web"})

    with subtest("a person logs in from another machine"):
        invite = berth("fleet invite device --user ana")["token"]
        fleet = berth("fleet status")["id"]
        der = bytes.fromhex(
            "3041020100301306072a8648ce3d020106082a8648ce3d030107042730250201010420"
        ) + (2).to_bytes(32, "big")
        label = "PRIVATE KEY"
        body = textwrap.fill(base64.b64encode(der).decode(), 64)
        pem = f"-----BEGIN {label}-----\n{body}\n-----END {label}-----\n"
        keys = "/root/laptop/berth/keys"
        worker.succeed(
            f"install --directory --mode 700 {keys}",
            f"umask 077; printf %s {shlex.quote(pem)} > {keys}/device-{fleet}.pem",
            f"echo {invite} | XDG_CONFIG_HOME=/root/laptop berth login - --device laptop",
        )

        def laptop(command):
            return worker.execute(f"XDG_CONFIG_HOME=/root/laptop berth {command}")[0]

        t.assertEqual(laptop("vm show web"), 0)
        t.assertEqual(laptop("vm stop web"), 3)
        t.assertEqual(berth("access device show laptop")["status"]["id"], "${laptop.id}")
        t.assertEqual(switch(home, base, "enrolled")["devices.laptop"], "updated (managedBy)")
        t.assertEqual(berth("access device show laptop")["metadata"]["managedBy"], "nix")

    with subtest("what joined by itself is given back and not removed"):
        outcomes = switch(home, base, "removed")
        t.assertEqual(outcomes["vms.web"], "deleted")
        for entry in ["nodes.worker", "devices.laptop"]:
            t.assertEqual(outcomes[entry], "released")
        t.assertEqual(names("node"), {"home", "worker"})
        for released in ["node show worker", "access device show laptop"]:
            t.assertIsNone(berth(released)["metadata"].get("managedBy"))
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
        web = berth("vm show web", worker)
        node = web["status"]["node"]
        t.assertEqual(node["name"], "worker")
        t.assertEqual(web["metadata"]["managedBy"], f"nix@{node['id']}")
        # Root of the home node may do everything in the fleet, and its service acts as root.
        t.assertRegex(switch(home, base, "declared", works=False)["vms.web"], "^failed")
        seen = home.succeed(
            "runuser --user berth-converge -- curl --silent --fail"
            " --unix-socket /run/berth/api.sock http://berth/v1/vms/web"
        )
        t.assertEqual(json.loads(seen)["metadata"]["id"], web["metadata"]["id"])
        t.assertNotIn("of-worker", seen)
        after = berth("vm show web", worker)
        t.assertEqual(after["spec"], web["spec"])
        switch(home, base, "removed")
        t.assertEqual(berth("vm show web", worker)["metadata"]["id"], web["metadata"]["id"])
  '';
}
