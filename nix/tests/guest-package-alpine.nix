# shows agent.install agent.update agent.uninstall on any when direct-qemu
context@{ roost, ... }:
import ../guest/package/test.nix {
  image = roost.testPackages.alpine-cloud-image;
  package = "apk";
  update = "apk add --allow-untrusted";
  remove = "apk del roost-agent";
  installed = "apk info --installed roost-agent";
} context
